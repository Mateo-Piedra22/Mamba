//! Codificador nativo **AAC-LC** sobre Windows **Media Foundation AAC Encoder MFT**.
//!
//! Convierte bloques PCM Float32 48 kHz estéreo del mezclador lock-free a PCM16 intercalado
//! y los codifica a paquetes AAC-LC crudos (`MF_MT_AAC_PAYLOAD_TYPE = 0`, sin ADTS)
//! más su `AudioSpecificConfig` real para empaquetado directo en `mamba-mux` (`mp4a`/`esds`).

use mamba_common::audio::{
    AUDIO_CHANNELS_STEREO, AudioCodec, AudioTrackConfig, EncodedAudioPacket,
    aac_lc_48k_stereo_specific_config,
};
use mamba_common::constants::{AUDIO_SAMPLE_RATE_HZ, HNS_PER_SECOND};
use mamba_common::error::MambaError;
use mamba_common::types::{BitrateKbps, Hns, TrackIndex};
use windows::Win32::Media::MediaFoundation::{
    IMFMediaType, IMFSample, IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_MT_USER_DATA, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Audio, MFT_CATEGORY_AUDIO_ENCODER, MFT_ENUM_FLAG_LOCALMFT,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx,
};

use crate::audio_encoder::{AudioTrackEncoder, float32_planar_a_pcm16_intercalado};
use crate::sys::guards::{AudioActivateArrayGuard, AudioComGuard, MfAudioBufferLock, MfAudioGuard};

/// Codificador AAC-LC basado en Windows Media Foundation MFT (1 instancia por pista activa).
pub struct MfAacEncoder {
    _com: AudioComGuard,
    _mf: MfAudioGuard,
    mft: IMFTransform,
    track_config: AudioTrackConfig,
    provides_samples: bool,
    output_buf_size: u32,
    pcm16_scratch: Vec<u8>,
}

impl MfAacEncoder {
    /// Crea e inicializa un codificador AAC-LC 48 kHz Estéreo vía Media Foundation MFT.
    pub fn nuevo(
        track: TrackIndex,
        name: impl Into<String>,
        bitrate_kbps: BitrateKbps,
    ) -> Result<Self, MambaError> {
        let com = AudioComGuard::inicializar()?;
        let mf = MfAudioGuard::iniciar()?;

        let in_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: MFAudioFormat_PCM,
        };
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: MFAudioFormat_AAC,
        };

        let mut ptr = std::ptr::null_mut();
        let mut count = 0u32;
        // SAFETY: `MFTEnumEx` devuelve un arreglo COM cuya memoria se gestiona con `AudioActivateArrayGuard`.
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_AUDIO_ENCODER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&in_info),
                Some(&out_info),
                &mut ptr,
                &mut count,
            )
        }
        .map_err(|e| MambaError::Audio {
            detalle: format!("MFTEnumEx para AAC-LC falló: {e}"),
        })?;

        let guard = AudioActivateArrayGuard::desde_raw(ptr, count as usize);
        let activadores = guard.clonar_activadores();
        let activador = activadores.first().ok_or_else(|| MambaError::Audio {
            detalle: "Windows Media Foundation no expuso ningún codificador AAC-LC MFT".to_owned(),
        })?;

        // SAFETY: activa el objeto COM `IMFTransform` del codificador AAC-LC nativo de Windows.
        let mft: IMFTransform =
            unsafe { activador.ActivateObject() }.map_err(|e| MambaError::Audio {
                detalle: format!("no se pudo activar el codificador AAC-LC MFT: {e}"),
            })?;

        // El codificador AAC MFT de Windows soporta oficialmente 96, 128, 160 y 192 kbps
        let effective_kbps = normalizar_bitrate_mf_aac(bitrate_kbps.raw());
        let avg_bytes_per_sec = (effective_kbps * 1_000) / 8;

        // 1. Tipo de entrada: PCM16 48 kHz Estéreo
        let in_type = construir_tipo_pcm_entrada()?;
        // SAFETY: configura stream 0 de entrada del MFT.
        unsafe { mft.SetInputType(0, &in_type, 0) }.map_err(|e| MambaError::Audio {
            detalle: format!("SetInputType PCM16 48kHz falló en AAC MFT: {e}"),
        })?;

        // 2. Tipo de salida: AAC-LC raw (payload type 0) 48 kHz Estéreo
        let out_type = construir_tipo_aac_salida(avg_bytes_per_sec)?;
        // SAFETY: configura stream 0 de salida del MFT.
        unsafe { mft.SetOutputType(0, &out_type, 0) }.map_err(|e| MambaError::Audio {
            detalle: format!("SetOutputType AAC-LC falló en AAC MFT: {e}"),
        })?;

        // 3. Leemos `AudioSpecificConfig` real desde `GetOutputCurrentType` (`MF_MT_USER_DATA`)
        let asc = leer_audio_specific_config(&mft)
            .unwrap_or_else(|| aac_lc_48k_stereo_specific_config().to_vec());

        // 4. Consultamos tamaño de buffer de salida requerido
        // SAFETY: consulta `GetOutputStreamInfo` del MFT configurado.
        let out_info_stream =
            unsafe { mft.GetOutputStreamInfo(0) }.map_err(|e| MambaError::Audio {
                detalle: format!("GetOutputStreamInfo falló en AAC MFT: {e}"),
            })?;
        let provides_samples =
            (out_info_stream.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;
        let output_buf_size = out_info_stream.cbSize.max(4096);

        // 5. Iniciamos streaming del MFT
        // SAFETY: mensajes estándar de ciclo de vida Media Foundation.
        unsafe {
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| MambaError::Audio {
                    detalle: format!("MFT_MESSAGE_NOTIFY_BEGIN_STREAMING falló: {e}"),
                })?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| MambaError::Audio {
                    detalle: format!("MFT_MESSAGE_NOTIFY_START_OF_STREAM falló: {e}"),
                })?;
        }

        let mut track_config =
            AudioTrackConfig::estandar(track, name, AudioCodec::AacLc, BitrateKbps(effective_kbps));
        track_config.codec_private_data = asc;

        Ok(Self {
            _com: com,
            _mf: mf,
            mft,
            track_config,
            provides_samples,
            output_buf_size,
            pcm16_scratch: Vec::with_capacity(480 * 4),
        })
    }

    fn drenar_salidas(&mut self) -> Result<Vec<EncodedAudioPacket>, MambaError> {
        let mut out_packets = Vec::new();
        let aac_frame_dur = Hns((1024 * HNS_PER_SECOND) / i64::from(AUDIO_SAMPLE_RATE_HZ));

        loop {
            let sample_opt = if self.provides_samples {
                None
            } else {
                // SAFETY: creamos un sample y buffer de salida Media Foundation del tamaño exigido.
                let sample = unsafe { MFCreateSample() }.map_err(|e| MambaError::Audio {
                    detalle: format!("MFCreateSample salida AAC falló: {e}"),
                })?;
                let buffer =
                    unsafe { MFCreateMemoryBuffer(self.output_buf_size) }.map_err(|e| {
                        MambaError::Audio {
                            detalle: format!("MFCreateMemoryBuffer salida AAC falló: {e}"),
                        }
                    })?;
                unsafe { sample.AddBuffer(&buffer) }.map_err(|e| MambaError::Audio {
                    detalle: format!("IMFSample::AddBuffer salida AAC falló: {e}"),
                })?;
                Some(sample)
            };

            let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(sample_opt),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            };
            let mut status = 0u32;

            // SAFETY: invocamos `ProcessOutput` con 1 descriptor válido.
            let res = unsafe {
                self.mft
                    .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status)
            };

            // Recuperamos propiedad de `pSample` y `pEvents` para evitar fugas COM
            // SAFETY: `ManuallyDrop::into_inner` balancea el `ManuallyDrop::new` anterior.
            let produced_sample = std::mem::ManuallyDrop::into_inner(out_buf.pSample);
            let _events = std::mem::ManuallyDrop::into_inner(out_buf.pEvents);

            match res {
                Ok(()) => {
                    if let Some(sample) = produced_sample
                        && let Some(pkt) = self.extraer_paquete(&sample, aac_frame_dur)?
                    {
                        out_packets.push(pkt);
                    }
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    if let Some(asc) = leer_audio_specific_config(&self.mft) {
                        self.track_config.codec_private_data = asc;
                    }
                    continue;
                }
                Err(err) => {
                    return Err(MambaError::Audio {
                        detalle: format!("ProcessOutput AAC MFT falló: {err}"),
                    });
                }
            }
        }

        Ok(out_packets)
    }

    fn extraer_paquete(
        &self,
        sample: &IMFSample,
        default_dur: Hns,
    ) -> Result<Option<EncodedAudioPacket>, MambaError> {
        // SAFETY: consolida buffers del sample COM en un bloque contiguo.
        let buffer =
            unsafe { sample.ConvertToContiguousBuffer() }.map_err(|e| MambaError::Audio {
                detalle: format!("ConvertToContiguousBuffer AAC falló: {e}"),
            })?;
        let lock = MfAudioBufferLock::bloquear(&buffer)?;
        let bytes = lock.as_slice();
        if bytes.is_empty() {
            return Ok(None);
        }

        // SAFETY: lee marcas temporales exactas en HNS devueltas por el MFT.
        let pts_raw = unsafe { sample.GetSampleTime() }.unwrap_or(0);
        let dur_raw = unsafe { sample.GetSampleDuration() }.unwrap_or(default_dur.raw());

        Ok(Some(EncodedAudioPacket {
            track: self.track_config.track,
            pts: Hns(pts_raw),
            duration: Hns(dur_raw.max(1)),
            codec: AudioCodec::AacLc,
            data: bytes.to_vec(),
            codec_private_data: Some(self.track_config.codec_private_data.clone()),
        }))
    }
}

impl AudioTrackEncoder for MfAacEncoder {
    fn track_config(&self) -> AudioTrackConfig {
        self.track_config.clone()
    }

    fn encode_block(
        &mut self,
        left: &[f32],
        right: &[f32],
        pts: Hns,
    ) -> Result<Vec<EncodedAudioPacket>, MambaError> {
        let frames = left.len().min(right.len());
        if frames == 0 {
            return Ok(Vec::new());
        }
        float32_planar_a_pcm16_intercalado(
            &left[..frames],
            &right[..frames],
            &mut self.pcm16_scratch,
        );
        let byte_len = u32::try_from(self.pcm16_scratch.len()).map_err(|_| MambaError::Audio {
            detalle: "bloque PCM16 excede u32".to_owned(),
        })?;

        // SAFETY: crea sample y buffer Media Foundation de entrada.
        let sample = unsafe { MFCreateSample() }.map_err(|e| MambaError::Audio {
            detalle: format!("MFCreateSample entrada AAC falló: {e}"),
        })?;
        let buffer = unsafe { MFCreateMemoryBuffer(byte_len) }.map_err(|e| MambaError::Audio {
            detalle: format!("MFCreateMemoryBuffer entrada AAC falló: {e}"),
        })?;

        {
            let mut lock = MfAudioBufferLock::bloquear(&buffer)?;
            let dst = lock.as_mut_capacity_slice();
            let copy_len = dst.len().min(self.pcm16_scratch.len());
            dst[..copy_len].copy_from_slice(&self.pcm16_scratch[..copy_len]);
        }
        // SAFETY: registra longitud válida y adjunta buffer al sample.
        unsafe {
            buffer
                .SetCurrentLength(byte_len)
                .map_err(|e| MambaError::Audio {
                    detalle: format!("SetCurrentLength entrada AAC falló: {e}"),
                })?;
            sample.AddBuffer(&buffer).map_err(|e| MambaError::Audio {
                detalle: format!("AddBuffer entrada AAC falló: {e}"),
            })?;
            sample
                .SetSampleTime(pts.raw())
                .map_err(|e| MambaError::Audio {
                    detalle: format!("SetSampleTime entrada AAC falló: {e}"),
                })?;
            let dur_hns = (i64::try_from(frames).unwrap_or(480) * HNS_PER_SECOND)
                / i64::from(AUDIO_SAMPLE_RATE_HZ);
            sample
                .SetSampleDuration(dur_hns)
                .map_err(|e| MambaError::Audio {
                    detalle: format!("SetSampleDuration entrada AAC falló: {e}"),
                })?;
            self.mft
                .ProcessInput(0, &sample, 0)
                .map_err(|e| MambaError::Audio {
                    detalle: format!("ProcessInput AAC MFT falló: {e}"),
                })?;
        }

        self.drenar_salidas()
    }

    fn drain(&mut self) -> Result<Vec<EncodedAudioPacket>, MambaError> {
        // SAFETY: solicita al MFT drenar frames AAC remanentes en su buffer interno.
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        self.drenar_salidas()
    }
}

fn normalizar_bitrate_mf_aac(kbps: u32) -> u32 {
    // Windows Media Foundation AAC Encoder MFT acepta oficialmente 96, 128, 160 y 192 kbps
    if kbps <= 112 {
        96
    } else if kbps <= 144 {
        128
    } else if kbps <= 176 {
        160
    } else {
        192
    }
}

fn construir_tipo_pcm_entrada() -> Result<IMFMediaType, MambaError> {
    // SAFETY: `MFCreateMediaType` crea un descriptor vacío de Media Foundation.
    let mt = unsafe { MFCreateMediaType() }.map_err(|e| MambaError::Audio {
        detalle: format!("MFCreateMediaType entrada PCM falló: {e}"),
    })?;
    let block_align = u32::from(AUDIO_CHANNELS_STEREO) * 2;
    let avg_bytes = AUDIO_SAMPLE_RATE_HZ * block_align;
    // SAFETY: configura atributos estándar de audio PCM 16-bit 48 kHz Estéreo.
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .and_then(|()| mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE_HZ))
            .and_then(|()| {
                mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(AUDIO_CHANNELS_STEREO))
            })
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes))
    }
    .map_err(|e| MambaError::Audio {
        detalle: format!("error configurando tipo de entrada PCM16: {e}"),
    })?;
    Ok(mt)
}

fn construir_tipo_aac_salida(avg_bytes_per_sec: u32) -> Result<IMFMediaType, MambaError> {
    // SAFETY: crea tipo de salida AAC-LC raw para `mp4a`/`esds`.
    let mt = unsafe { MFCreateMediaType() }.map_err(|e| MambaError::Audio {
        detalle: format!("MFCreateMediaType salida AAC falló: {e}"),
    })?;
    // SAFETY: atributos oficiales documentados por Microsoft para AAC Encoder MFT.
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .and_then(|()| mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE_HZ))
            .and_then(|()| {
                mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(AUDIO_CHANNELS_STEREO))
            })
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes_per_sec))
            .and_then(|()| mt.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0))
            .and_then(|()| mt.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29))
    }
    .map_err(|e| MambaError::Audio {
        detalle: format!("error configurando tipo de salida AAC-LC: {e}"),
    })?;
    Ok(mt)
}

fn leer_audio_specific_config(mft: &IMFTransform) -> Option<Vec<u8>> {
    // SAFETY: consultamos el tipo de salida efectivo tras `SetOutputType`.
    let out_type = unsafe { mft.GetOutputCurrentType(0) }.ok()?;
    let mut blob = [0u8; 64];
    let mut len = 0u32;
    // SAFETY: `MF_MT_USER_DATA` en AAC MFT contiene 12 bytes de cabecera `HEAACWAVEINFO`
    // seguidos del `AudioSpecificConfig` real (típicamente 2 bytes: `0x11, 0x90`).
    unsafe { out_type.GetBlob(&MF_MT_USER_DATA, &mut blob, Some(&mut len)) }.ok()?;
    let total = len as usize;
    if total > 12 && total <= blob.len() {
        Some(blob[12..total].to_vec())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use core::f32::consts::PI;

    use super::*;

    #[test]
    fn mf_aac_encoder_codifica_audio_real_48khz_estereo() -> Result<(), MambaError> {
        let mut enc = MfAacEncoder::nuevo(TrackIndex::MASTER, "Master Mix", BitrateKbps(192))?;
        let cfg = enc.track_config();
        assert_eq!(cfg.codec, AudioCodec::AacLc);
        assert_eq!(cfg.sample_rate_hz, 48_000);
        assert!(!cfg.codec_private_data.is_empty());

        let mut left = [0.0f32; 480];
        let mut right = [0.0f32; 480];
        let mut total_pkts = Vec::new();

        // Codificamos 10 bloques de 10 ms (100 ms = 4800 muestras -> >= 4 frames AAC de 1024 muestras)
        for blk in 0..10 {
            for i in 0..480 {
                let t = (blk * 480 + i) as f32 / 48_000.0;
                left[i] = (2.0 * PI * 440.0 * t).sin() * 0.4;
                right[i] = (2.0 * PI * 880.0 * t).sin() * 0.4;
            }
            let pts = Hns((blk as i64) * 100_000);
            total_pkts.extend(enc.encode_block(&left, &right, pts)?);
        }
        total_pkts.extend(enc.drain()?);

        assert!(
            total_pkts.len() >= 4,
            "se esperaban >= 4 paquetes AAC-LC reales, obtenidos {}",
            total_pkts.len()
        );
        assert!(total_pkts.iter().all(|p| !p.data.is_empty()));
        Ok(())
    }
}
