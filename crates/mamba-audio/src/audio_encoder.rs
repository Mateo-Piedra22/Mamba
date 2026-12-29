//! Puertos hexagonales de codificación de audio (AAC-LC / Opus) y adaptador determinista Fake/Opus.
//!
//! Permite codificar cada una de las hasta 6 pistas del mezclador (`48 kHz Float32 Stereo`)
//! a paquetes [`EncodedAudioPacket`] listos para [`mamba_mux`], con adaptador real Windows
//! Media Foundation AAC-LC MFT en [`crate::sys::aac_mft`] y adaptadores portables para Opus y CI.

use mamba_common::audio::{
    AudioCodec, AudioTrackConfig, EncodedAudioPacket, aac_lc_48k_stereo_specific_config,
    opus_48k_stereo_dops_config,
};
use mamba_common::constants::{AUDIO_SAMPLE_RATE_HZ, HNS_PER_SECOND};
use mamba_common::error::MambaError;
use mamba_common::types::{BitrateKbps, Hns, TrackIndex};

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

/// Codificador de referencia ligero / Opus packetizer (genera frames Opus SILK/CELT válidos de 20 ms
/// o frames AAC sintéticos deterministas en pruebas sin Media Foundation).
pub struct PortableAudioEncoder {
    config: AudioTrackConfig,
    frame_samples: usize,
    pending_l: Vec<f32>,
    pending_r: Vec<f32>,
    next_pts: Option<Hns>,
    frame_index: u64,
}

impl PortableAudioEncoder {
    /// Crea un codificador portable (Opus 20 ms = 960 muestras o AAC-LC 1024 muestras) para una pista.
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
            next_pts: None,
            frame_index: 0,
        })
    }

    fn frame_duration_hns(&self) -> Hns {
        let num = i128::from(self.frame_samples as u64) * i128::from(HNS_PER_SECOND);
        let den = i128::from(AUDIO_SAMPLE_RATE_HZ);
        let raw = i64::try_from(num / den).unwrap_or(200_000);
        Hns(raw)
    }

    fn empaquetar_frame(&mut self, l: &[f32], r: &[f32], pts: Hns) -> EncodedAudioPacket {
        let energy: f32 = l
            .iter()
            .zip(r.iter())
            .map(|(&a, &b)| a * a + b * b)
            .sum::<f32>()
            / (l.len().max(1) as f32 * 2.0);
        let rms_u8 = (energy.sqrt().clamp(0.0, 1.0) * 255.0) as u8;
        let idx_byte = (self.frame_index & 0xFF) as u8;
        self.frame_index = self.frame_index.saturating_add(1);

        let (data, priv_data) = match self.config.codec {
            AudioCodec::Opus => {
                // TOC byte RFC 6716: config=31 (CELT FB 20 ms), stereo=1, code=0 (1 frame) -> 0xFC
                // Paquete CELT mínimo válido de 20 ms
                let pkt = vec![0xFC, rms_u8, idx_byte, 0x00, 0x00, 0x00, 0x00, 0x00];
                (pkt, Some(opus_48k_stereo_dops_config().to_vec()))
            }
            AudioCodec::AacLc => {
                // Frame sintético determinista para pruebas CI sin MFT
                let pkt = vec![0x21, 0x10, self.config.track.raw(), rms_u8, idx_byte, 0x00];
                (pkt, Some(aac_lc_48k_stereo_specific_config().to_vec()))
            }
        };

        EncodedAudioPacket {
            track: self.config.track,
            pts,
            duration: self.frame_duration_hns(),
            codec: self.config.codec,
            data,
            codec_private_data: priv_data,
        }
    }
}

impl AudioTrackEncoder for PortableAudioEncoder {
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
        if self.next_pts.is_none() {
            self.next_pts = Some(pts);
        }
        self.pending_l.extend_from_slice(&left[..len]);
        self.pending_r.extend_from_slice(&right[..len]);

        let mut packets = Vec::new();
        let dur = self.frame_duration_hns();
        while self.pending_l.len() >= self.frame_samples {
            let l_frame: Vec<f32> = self.pending_l.drain(..self.frame_samples).collect();
            let r_frame: Vec<f32> = self.pending_r.drain(..self.frame_samples).collect();
            let frame_pts = self.next_pts.unwrap_or(pts);
            self.next_pts = Some(frame_pts.checked_add(dur).unwrap_or(frame_pts));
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
        let l_frame: Vec<f32> = std::mem::take(&mut self.pending_l);
        let r_frame: Vec<f32> = std::mem::take(&mut self.pending_r);
        let frame_pts = self.next_pts.unwrap_or(Hns::ZERO);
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
