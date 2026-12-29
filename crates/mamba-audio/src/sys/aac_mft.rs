//! Codificador nativo **AAC-LC** sobre Windows **Media Foundation AAC Encoder MFT**.
//!
//! Convierte bloques PCM Float32 48 kHz estéreo del mezclador lock-free a PCM16 intercalado
//! y los codifica a paquetes AAC-LC crudos (`MF_MT_AAC_PAYLOAD_TYPE = 0`, sin ADTS)
//! más su `AudioSpecificConfig` real para empaquetado directo en `mamba-mux` (`mp4a`/`esds`).
//!
//! - No normaliza silenciosamente el bitrate: exige uno de los valores oficiales del MFT.
//! - Renegocia el tipo de salida ante `MF_E_TRANSFORM_STREAM_CHANGE` con límite de intentos.
//! - Reutiliza samples/buffers COM de entrada y salida para evitar asignaciones por bloque.

use mamba_common::audio::{
    AUDIO_CHANNELS_STEREO, AudioCodec, AudioTrackConfig, EncodedAudioPacket,
};
use mamba_common::constants::AUDIO_SAMPLE_RATE_HZ;
use mamba_common::error::MambaError;
use mamba_common::types::{BitrateKbps, Hns, Samples, TrackIndex};
use tracing::warn;
use windows::Win32::Media::MediaFoundation::{
    IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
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

const MAX_RENEGOCIACIONES_POR_DRENADO: u32 = 4;
const INPUT_CAPACITY_BYTES: u32 = (480 * 4) as u32;

/// Codificador AAC-LC basado en Windows Media Foundation MFT (1 instancia por pista activa).
pub struct MfAacEncoder {
    _com: AudioComGuard,
    _mf: MfAudioGuard,
    mft: IMFTransform,
    track_config: AudioTrackConfig,
    provides_samples: bool,
    output_buf_size: u32,
    pcm16_scratch: Vec<u8>,
    input_sample: IMFSample,
    input_buffer: IMFMediaBuffer,
    input_capacity: u32,
    output_sample: Option<IMFSample>,
    output_capacity: u32,
}

impl MfAacEncoder {
    /// Crea e inicializa un codificador AAC-LC 48 kHz Estéreo vía Media Foundation MFT.
    pub fn nuevo(
        track: TrackIndex,
        name: impl Into<String>,
        bitrate_kbps: BitrateKbps,
    ) -> Result<Self, MambaError> {
        let effective_kbps = validar_bitrate_mf_aac(bitrate_kbps.raw())?;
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
        if activadores.is_empty() {
            return Err(MambaError::Audio {
                detalle: "Windows Media Foundation no expuso ningún codificador AAC-LC MFT"
                    .to_owned(),
            });
        }

        // `MFT_ENUM_FLAG_SORTANDFILTER` ordena los MFT por preferencia del sistema (Microsoft AAC
        // Encoder primero). Probamos en orden hasta activar uno que responda.
        let mut ultimo_error = String::new();
        let mut mft_opt: Option<IMFTransform> = None;
        for activador in &activadores {
            // SAFETY: activa el objeto COM `IMFTransform` del codificador AAC-LC nativo de Windows.
            match unsafe { activador.ActivateObject::<IMFTransform>() } {
                Ok(mft) => {
                    mft_opt = Some(mft);
                    break;
                }
                Err(e) => {
                    ultimo_error = e.to_string();
                    warn!(error = %e, "Activador de AAC MFT no pudo instanciarse; probando siguiente");
                }
            }
        }
        let mft = mft_opt.ok_or_else(|| MambaError::Audio {
            detalle: format!(
                "no se pudo activar ningún codificador AAC-LC MFT (último error: {ultimo_error})"
            ),
        })?;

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
        let asc = leer_audio_specific_config(&mft)?;

        // 4. Consultamos tamaño de buffer de salida requerido
        let (provides_samples, output_buf_size) = leer_info_salida(&mft)?;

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

        // SAFETY: crea sample y buffer de entrada reutilizables.
        let input_buffer = unsafe { MFCreateMemoryBuffer(INPUT_CAPACITY_BYTES) }.map_err(|e| {
            MambaError::Audio {
                detalle: format!("MFCreateMemoryBuffer entrada AAC falló: {e}"),
            }
        })?;
        let input_sample = unsafe { MFCreateSample() }.map_err(|e| MambaError::Audio {
            detalle: format!("MFCreateSample entrada AAC falló: {e}"),
        })?;
        // SAFETY: adjunta el buffer de entrada al sample reutilizable.
        unsafe { input_sample.AddBuffer(&input_buffer) }.map_err(|e| MambaError::Audio {
            detalle: format!("AddBuffer entrada AAC falló: {e}"),
        })?;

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
            pcm16_scratch: Vec::with_capacity(INPUT_CAPACITY_BYTES as usize),
            input_sample,
            input_buffer,
            input_capacity: INPUT_CAPACITY_BYTES,
            output_sample: None,
            output_capacity: 0,
        })
    }

    /// Renegocia el tipo de salida tras `MF_E_TRANSFORM_STREAM_CHANGE`.
    fn renegociar_tipo_salida(&mut self) -> Result<(), MambaError> {
        let mut ultimo_error = String::new();
        let mut tipo_elegido: Option<IMFMediaType> = None;
        for index in 0..8u32 {
            // SAFETY: consulta tipos de salida disponibles del MFT.
            match unsafe { self.mft.GetOutputAvailableType(0, index) } {
                Ok(tipo) => {
                    tipo_elegido = Some(tipo);
                    break;
                }
                Err(e) => {
                    ultimo_error = e.to_string();
                    break;
                }
            }
        }
        let tipo = tipo_elegido.ok_or_else(|| MambaError::Audio {
            detalle: format!("AAC MFT no expuso tipo de salida tras STREAM_CHANGE: {ultimo_error}"),
        })?;
        // SAFETY: fija el nuevo tipo de salida negociado en el MFT.
        unsafe { self.mft.SetOutputType(0, &tipo, 0) }.map_err(|e| MambaError::Audio {
            detalle: format!("SetOutputType en renegociación AAC falló: {e}"),
        })?;
        let (provides_samples, output_buf_size) = leer_info_salida(&self.mft)?;
        self.provides_samples = provides_samples;
        if output_buf_size != self.output_buf_size {
            self.output_buf_size = output_buf_size;
            self.output_sample = None;
            self.output_capacity = 0;
        }
        let asc = leer_audio_specific_config(&self.mft)?;
        self.track_config.codec_private_data = asc;
        Ok(())
    }

    fn obtener_sample_salida(&mut self) -> Result<IMFSample, MambaError> {
        let necesita_recrear = self
            .output_sample
            .as_ref()
            .is_none_or(|_| self.output_capacity != self.output_buf_size);
        if necesita_recrear {
            // SAFETY: crea buffer de salida con el tamaño vigente del MFT.
            let buffer = unsafe { MFCreateMemoryBuffer(self.output_buf_size) }.map_err(|e| {
                MambaError::Audio {
                    detalle: format!("MFCreateMemoryBuffer salida AAC falló: {e}"),
                }
            })?;
            let sample = unsafe { MFCreateSample() }.map_err(|e| MambaError::Audio {
                detalle: format!("MFCreateSample salida AAC falló: {e}"),
            })?;
            // SAFETY: adjunta el buffer de salida al sample reutilizable.
            unsafe { sample.AddBuffer(&buffer) }.map_err(|e| MambaError::Audio {
                detalle: format!("IMFSample::AddBuffer salida AAC falló: {e}"),
            })?;
            self.output_sample = Some(sample);
            self.output_capacity = self.output_buf_size;
        }
        self.output_sample.clone().ok_or_else(|| MambaError::Audio {
            detalle: "sample de salida AAC no disponible".to_owned(),
        })
    }

    fn drenar_salidas(&mut self) -> Result<Vec<EncodedAudioPacket>, MambaError> {
        let mut out_packets = Vec::with_capacity(2);
        let aac_frame_dur = duracion_aac_48k();

        let mut renegociaciones = 0u32;
        loop {
            let sample_opt = if self.provides_samples {
                None
            } else {
                Some(self.obtener_sample_salida()?)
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
                    renegociaciones += 1;
                    if renegociaciones > MAX_RENEGOCIACIONES_POR_DRENADO {
                        return Err(MambaError::Audio {
                            detalle: format!(
                                "AAC MFT no convergió tras {MAX_RENEGOCIACIONES_POR_DRENADO} STREAM_CHANGE"
                            ),
                        });
                    }
                    self.renegociar_tipo_salida()?;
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
        let pts_raw = unsafe { sample.GetSampleTime() }.map_err(|e| MambaError::Audio {
            detalle: format!("AAC MFT no devolvió timestamp de salida: {e}"),
        })?;
        // SAFETY: duración opcional; si el MFT no la informa usamos la duración exacta AAC.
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

        if byte_len > self.input_capacity {
            // SAFETY: redimensiona única vez el buffer de entrada cuando el bloque excede 480 frames.
            let buffer =
                unsafe { MFCreateMemoryBuffer(byte_len) }.map_err(|e| MambaError::Audio {
                    detalle: format!("MFCreateMemoryBuffer entrada AAC falló: {e}"),
                })?;
            // SAFETY: reemplaza el buffer adjunto del sample reutilizable.
            unsafe {
                self.input_sample
                    .RemoveAllBuffers()
                    .and_then(|()| self.input_sample.AddBuffer(&buffer))
            }
            .map_err(|e| MambaError::Audio {
                detalle: format!("rearmar sample de entrada AAC falló: {e}"),
            })?;
            self.input_buffer = buffer;
            self.input_capacity = byte_len;
        }

        {
            let mut lock = MfAudioBufferLock::bloquear(&self.input_buffer)?;
            let dst = lock.as_mut_capacity_slice()?;
            if dst.len() < self.pcm16_scratch.len() {
                return Err(MambaError::Audio {
                    detalle: format!(
                        "buffer de entrada AAC insuficiente: {} < {}",
                        dst.len(),
                        self.pcm16_scratch.len()
                    ),
                });
            }
            dst[..self.pcm16_scratch.len()].copy_from_slice(&self.pcm16_scratch);
        }
        // SAFETY: registra longitud válida y marcas temporales en el sample reutilizable.
        unsafe {
            self.input_buffer
                .SetCurrentLength(byte_len)
                .map_err(|e| MambaError::Audio {
                    detalle: format!("SetCurrentLength entrada AAC falló: {e}"),
                })?;
            self.input_sample
                .SetSampleTime(pts.raw())
                .map_err(|e| MambaError::Audio {
                    detalle: format!("SetSampleTime entrada AAC falló: {e}"),
                })?;
            let dur_hns = Samples(u64::try_from(frames).unwrap_or(480))
                .to_hns(AUDIO_SAMPLE_RATE_HZ)
                .unwrap_or(Hns(100_000))
                .raw();
            self.input_sample
                .SetSampleDuration(dur_hns)
                .map_err(|e| MambaError::Audio {
                    detalle: format!("SetSampleDuration entrada AAC falló: {e}"),
                })?;
        }

        // SAFETY: ingiere el sample PCM16 en el MFT; si no acepta, drenamos y reintentamos una vez.
        let mut res = unsafe { self.mft.ProcessInput(0, &self.input_sample, 0) };
        if let Err(e) = &res
            && e.code() == MF_E_NOTACCEPTING
        {
            let _ = self.drenar_salidas()?;
            // SAFETY: reintento tras vaciar salida pendiente.
            res = unsafe { self.mft.ProcessInput(0, &self.input_sample, 0) };
        }
        res.map_err(|e| MambaError::Audio {
            detalle: format!("ProcessInput AAC MFT falló: {e}"),
        })?;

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

fn duracion_aac_48k() -> Hns {
    Samples(1024)
        .to_hns(AUDIO_SAMPLE_RATE_HZ)
        .unwrap_or(Hns(213_333))
}

fn leer_info_salida(mft: &IMFTransform) -> Result<(bool, u32), MambaError> {
    // SAFETY: consulta `GetOutputStreamInfo` del MFT configurado.
    let out_info_stream = unsafe { mft.GetOutputStreamInfo(0) }.map_err(|e| MambaError::Audio {
        detalle: format!("GetOutputStreamInfo falló en AAC MFT: {e}"),
    })?;
    let provides_samples =
        (out_info_stream.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;
    let output_buf_size = if out_info_stream.cbSize == 0 {
        4096
    } else {
        out_info_stream.cbSize
    };
    Ok((provides_samples, output_buf_size))
}

/// Valida explícitamente el bitrate AAC-LC contra la lista oficial del MFT de Windows.
/// No normaliza en silencio: devuelve error tipado si el valor no es nativo.
pub fn validar_bitrate_mf_aac(kbps: u32) -> Result<u32, MambaError> {
    match kbps {
        96 | 128 | 160 | 192 => Ok(kbps),
        otro => Err(MambaError::Validacion {
            campo: "audio.track_bitrate_kbps".to_owned(),
            detalle: format!(
                "AAC-LC MFT de Windows solo soporta 96/128/160/192 kbps; recibido {otro} kbps"
            ),
        }),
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

fn leer_audio_specific_config(mft: &IMFTransform) -> Result<Vec<u8>, MambaError> {
    // SAFETY: consultamos el tipo de salida efectivo tras `SetOutputType`.
    let out_type = unsafe { mft.GetOutputCurrentType(0) }.map_err(|e| MambaError::Audio {
        detalle: format!("GetOutputCurrentType AAC falló: {e}"),
    })?;
    let mut blob = [0u8; 64];
    let mut len = 0u32;
    // SAFETY: `MF_MT_USER_DATA` en AAC MFT contiene 12 bytes de cabecera `HEAACWAVEINFO`
    // seguidos del `AudioSpecificConfig` real (típicamente 2 bytes: `0x11, 0x90`).
    unsafe { out_type.GetBlob(&MF_MT_USER_DATA, &mut blob, Some(&mut len)) }.map_err(|e| {
        MambaError::Audio {
            detalle: format!("AAC MFT no expuso MF_MT_USER_DATA con AudioSpecificConfig: {e}"),
        }
    })?;
    let total = len as usize;
    if total > 12 && total <= blob.len() {
        Ok(blob[12..total].to_vec())
    } else {
        Err(MambaError::Audio {
            detalle: format!(
                "AudioSpecificConfig AAC inválido en MF_MT_USER_DATA (largo {total} bytes)"
            ),
        })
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
        assert_eq!(cfg.bitrate_kbps, BitrateKbps(192));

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

    #[test]
    fn bitrate_aac_no_soportado_devuelve_error_explicito() {
        assert!(validar_bitrate_mf_aac(192).is_ok());
        assert!(validar_bitrate_mf_aac(320).is_err());
        assert!(MfAacEncoder::nuevo(TrackIndex::MASTER, "Master", BitrateKbps(320)).is_err());
    }
}
