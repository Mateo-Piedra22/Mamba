//! Puertos hexagonales de codificación de audio (AAC-LC / Opus) y adaptador determinista de pruebas.
//!
//! Permite codificar cada una de las hasta 6 pistas del mezclador (`48 kHz Float32 Stereo`)
//! a paquetes [`EncodedAudioPacket`] listos para [`mamba_mux`], con adaptador real Windows
//! Media Foundation AAC-LC MFT en [`crate::sys::aac_mft`]. El codificador sintético
//! [`FakeAudioEncoder`] queda aislado exclusivamente para pruebas (`cfg(test)` / feature
//! `fake-encoder`) y nunca se instancia en builds de producción.

#[cfg(any(test, feature = "fake-encoder"))]
use mamba_common::audio::AudioCodec;
use mamba_common::audio::{AudioTrackConfig, EncodedAudioPacket};
use mamba_common::constants::AUDIO_SAMPLE_RATE_HZ;
use mamba_common::error::MambaError;
#[cfg(any(test, feature = "fake-encoder"))]
use mamba_common::types::{BitrateKbps, TrackIndex};
use mamba_common::types::{Hns, Samples};

/// Puerto hexagonal para codificar bloques PCM Float32 estéreo 48 kHz de una pista en paquetes comprimidos.
pub trait AudioTrackEncoder {
    /// Configuración declarativa de la pista (incluye `codec_private_data` para `moov`).
    fn track_config(&self) -> AudioTrackConfig;

    /// Ingiere un bloque estéreo planar Float32 (`480` frames = 10 ms) con marca temporal exacta [`Hns`].
    fn encode_block(
        &mut self,
        left: &[f32],
        right: &[f32],
        pts: Hns,
    ) -> Result<Vec<EncodedAudioPacket>, MambaError>;

    /// Drena cualquier muestra remanente al detener la grabación.
    fn drain(&mut self) -> Result<Vec<EncodedAudioPacket>, MambaError>;
}

/// Codificador sintético determinista exclusivo de pruebas/benchmarks sin hardware de audio.
///
/// Genera payloads ficticios (NO decodificables) y está vetado de builds de producción:
/// [`crate::session::crear_codificador_pista`] devuelve error tipado si falta un encoder real.
#[cfg(any(test, feature = "fake-encoder"))]
pub struct FakeAudioEncoder {
    config: AudioTrackConfig,
    frame_samples: usize,
    pending_l: Vec<f32>,
    pending_r: Vec<f32>,
    start_pts: Option<Hns>,
    frame_index: u64,
}

#[cfg(any(test, feature = "fake-encoder"))]
impl FakeAudioEncoder {
    /// Crea un codificador sintético (AAC-LC 1024 muestras o formato de prueba por codec).
    pub fn nuevo(
        track: TrackIndex,
        name: impl Into<String>,
        codec: AudioCodec,
        bitrate_kbps: BitrateKbps,
    ) -> Result<Self, MambaError> {
        let config = AudioTrackConfig::estandar(track, name, codec, bitrate_kbps);
        config.validar()?;
        let frame_samples = codec.frame_samples_48k() as usize;
        Ok(Self {
            config,
            frame_samples,
            pending_l: Vec::with_capacity(frame_samples * 2),
            pending_r: Vec::with_capacity(frame_samples * 2),
            start_pts: None,
            frame_index: 0,
        })
    }

    /// Marca temporal exacta del inicio del frame `index` calculada con aritmética entera.
    fn pts_de_frame(&self, index: u64) -> Hns {
        let inicio = self.start_pts.unwrap_or(Hns::ZERO);
        let muestras = Samples(index.saturating_mul(self.frame_samples as u64));
        let offset = muestras.to_hns(AUDIO_SAMPLE_RATE_HZ).unwrap_or(Hns::ZERO);
        inicio.checked_add(offset).unwrap_or(inicio)
    }

    /// Duración exacta del frame `index` como diferencia de fronteras (sin truncamiento acumulado).
    fn duracion_de_frame(&self, index: u64) -> Hns {
        let inicio = self.pts_de_frame(index);
        let fin = self.pts_de_frame(index.saturating_add(1));
        fin.checked_sub(inicio).unwrap_or(Hns(200_000))
    }

    fn empaquetar_frame(&mut self, l: &[f32], r: &[f32], pts: Hns) -> EncodedAudioPacket {
        let energy: f32 = l
            .iter()
            .zip(r.iter())
            .map(|(&a, &b)| a * a + b * b)
            .sum::<f32>()
            / (l.len().max(1) as f32 * 2.0);
        let rms_u8 = (energy.sqrt().clamp(0.0, 1.0) * 255.0) as u8;
        let index = self.frame_index;
        let idx_byte = (index & 0xFF) as u8;
        self.frame_index = self.frame_index.saturating_add(1);
        let duration = self.duracion_de_frame(index);

        // Payload sintético exclusivo de pruebas (no es AAC ni Opus decodificable).
        let data = match self.config.codec {
            AudioCodec::Opus => vec![0xFC, rms_u8, idx_byte, 0x00, 0x00, 0x00, 0x00, 0x00],
            AudioCodec::AacLc => vec![0x21, 0x10, self.config.track.raw(), rms_u8, idx_byte, 0x00],
        };

        EncodedAudioPacket {
            track: self.config.track,
            pts,
            duration,
            codec: self.config.codec,
            data,
            codec_private_data: Some(self.config.codec_private_data.clone()),
        }
    }
}

#[cfg(any(test, feature = "fake-encoder"))]
impl AudioTrackEncoder for FakeAudioEncoder {
    fn track_config(&self) -> AudioTrackConfig {
        self.config.clone()
    }

    fn encode_block(
        &mut self,
        left: &[f32],
        right: &[f32],
        pts: Hns,
    ) -> Result<Vec<EncodedAudioPacket>, MambaError> {
        let len = left.len().min(right.len());
        if self.start_pts.is_none() {
            self.start_pts = Some(pts);
        }
        self.pending_l.extend_from_slice(&left[..len]);
        self.pending_r.extend_from_slice(&right[..len]);

        let mut packets = Vec::new();
        while self.pending_l.len() >= self.frame_samples {
            let index = self.frame_index;
            let frame_pts = self.pts_de_frame(index);
            let l_frame: Vec<f32> = self.pending_l.drain(..self.frame_samples).collect();
            let r_frame: Vec<f32> = self.pending_r.drain(..self.frame_samples).collect();
            packets.push(self.empaquetar_frame(&l_frame, &r_frame, frame_pts));
        }
        Ok(packets)
    }

    fn drain(&mut self) -> Result<Vec<EncodedAudioPacket>, MambaError> {
        if self.pending_l.is_empty() {
            return Ok(Vec::new());
        }
        self.pending_l.resize(self.frame_samples, 0.0);
        self.pending_r.resize(self.frame_samples, 0.0);
        let index = self.frame_index;
        let frame_pts = self.pts_de_frame(index);
        let l_frame: Vec<f32> = std::mem::take(&mut self.pending_l);
        let r_frame: Vec<f32> = std::mem::take(&mut self.pending_r);
        Ok(vec![self.empaquetar_frame(&l_frame, &r_frame, frame_pts)])
    }
}

/// Convierte un bloque planar Float32 `[-1.0, 1.0]` a PCM16 intercalado stereo (`[L0, R0, L1, R1, ...]`)
/// para ingesta en Media Foundation AAC-LC MFT sin overflow.
pub fn float32_planar_a_pcm16_intercalado(left: &[f32], right: &[f32], dst: &mut Vec<u8>) {
    let n = left.len().min(right.len());
    dst.clear();
    dst.reserve(n * 4);
    for i in 0..n {
        let l = float_a_i16(left[i]);
        let r = float_a_i16(right[i]);
        dst.extend_from_slice(&l.to_le_bytes());
        dst.extend_from_slice(&r.to_le_bytes());
    }
}

/// Duración exacta en HNS entre dos fronteras de bloque AAC-LC de 1024 muestras a 48 kHz.
#[must_use]
pub fn duracion_frame_aac_48k_hns(frames_previos: u64) -> Hns {
    let a = Samples(frames_previos.saturating_mul(1024))
        .to_hns(AUDIO_SAMPLE_RATE_HZ)
        .unwrap_or(Hns::ZERO);
    let b = Samples(frames_previos.saturating_add(1).saturating_mul(1024))
        .to_hns(AUDIO_SAMPLE_RATE_HZ)
        .unwrap_or(Hns::ZERO);
    b.checked_sub(a).unwrap_or(Hns(213_333))
}

#[inline]
fn float_a_i16(sample: f32) -> i16 {
    if !sample.is_finite() {
        return 0;
    }
    let scaled = (sample.clamp(-1.0, 1.0) * 32_767.0).round();
    #[allow(clippy::cast_possible_truncation)]
    {
        scaled.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_encoder_timestamps_exactos_sin_drift() -> Result<(), MambaError> {
        let mut encoder = FakeAudioEncoder::nuevo(
            TrackIndex::new(1)?,
            "Master",
            AudioCodec::AacLc,
            BitrateKbps(192),
        )?;
        let silencio = vec![0.0f32; 480];
        let mut paquetes = Vec::new();
        // 7 * 480 = 3360 muestras -> 3 frames AAC de 1024 muestras completos.
        for _ in 0..7 {
            paquetes.extend(encoder.encode_block(&silencio, &silencio, Hns(1_000_000))?);
        }
        assert_eq!(paquetes.len(), 3);
        assert_eq!(paquetes[0].pts, Hns(1_000_000));
        assert_eq!(paquetes[0].duration, Hns(213_333));
        assert_eq!(paquetes[1].pts, Hns(1_213_333));
        assert_eq!(paquetes[1].duration, Hns(213_333));
        assert_eq!(paquetes[2].pts, Hns(1_426_666));
        assert_eq!(paquetes[2].duration, Hns(213_334));
        let mut muestras_totales = 0i64;
        for paquete in &paquetes {
            muestras_totales += paquete.duration.raw();
            let _ = paquete;
        }
        // Tres frames AAC suman exactamente el tiempo de 3072 muestras.
        let exacto = Samples(3072)
            .to_hns(AUDIO_SAMPLE_RATE_HZ)
            .unwrap_or(Hns::ZERO)
            .raw();
        assert_eq!(muestras_totales, exacto);
        Ok(())
    }

    #[test]
    fn duracion_aac_alterna_sin_truncamiento_acumulado() {
        let total: i64 = (0..1000u64)
            .map(|i| duracion_frame_aac_48k_hns(i).raw())
            .sum();
        let esperado = Samples(1024 * 1000)
            .to_hns(AUDIO_SAMPLE_RATE_HZ)
            .unwrap_or(Hns::ZERO)
            .raw();
        assert_eq!(total, esperado);
    }
}
