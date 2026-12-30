//! Codificador y decodificador **AAC-LC** nativos sobre Windows **Media Foundation MFT**.
//!
//! Este módulo es el adaptador nativo que el Composition Root (`mamba-daemon`) usa para el
//! *Remix de Audio* y las *waveforms* reales de Studio en dominio PCM: `mamba-mux` expone los
//! puertos [`crate::AudioPcmPort`] sin dependencias nativas y aquí viven las implementaciones
//! `IMFTransform` (`MFT_CATEGORY_AUDIO_DECODER` / `MFT_CATEGORY_AUDIO_ENCODER`).
//!
//! Reglas de seguridad y calidad:
//! - PCM siempre `16-bit` intercalado `48 kHz` estéreo (invariante del proyecto).
//! - Todo código `unsafe` está documentado con `// SAFETY:`; las guardas RAII (`ComGuard`,
//!   `MfGuard`, `MfBufferLockGuard`, `ActivateArrayGuard`) liberan COM/Media Foundation.
//! - Se reutilizan `IMFSample`/`IMFMediaBuffer` de entrada y salida y se renegocia el tipo de
//!   salida ante `MF_E_TRANSFORM_STREAM_CHANGE` con un límite de intentos.
//! - No se normalizan bitrates en silencio: el `MfAacEncoder` acepta solo los bitrates nativos
//!   del MFT AAC de Windows (`96/128/160/192 kbps`).

use std::mem::ManuallyDrop;

use mamba_common::audio::{AUDIO_CHANNELS_STEREO, aac_lc_48k_stereo_specific_config};
use mamba_common::constants::AUDIO_SAMPLE_RATE_HZ;
use mamba_common::error::MambaError;
use mamba_common::types::Samples;
use tracing::warn;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_MT_USER_DATA, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Audio, MFT_CATEGORY_AUDIO_DECODER, MFT_CATEGORY_AUDIO_ENCODER,
    MFT_ENUM_FLAG, MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx,
};

use crate::sys::guards::{ActivateArrayGuard, ComGuard, MfBufferLockGuard, MfGuard};

/// Máximo de renegociaciones de tipo de salida toleradas por drenado.
const MAX_RENEGOCIACIONES: u32 = 4;
/// Capacidad por defecto del buffer de salida cuando el MFT no informa `cbSize`.
const CAPACIDAD_SALIDA_POR_DEFECTO: u32 = 64 * 1024;

/// Valida el formato PCM soportado por el dominio Studio (`48 kHz` estéreo).
fn validar_formato_pcm(sample_rate_hz: u32, channels: u16) -> Result<(), MambaError> {
    if sample_rate_hz != AUDIO_SAMPLE_RATE_HZ {
        return Err(MambaError::Audio {
            detalle: format!(
                "el dominio PCM de Studio solo admite {AUDIO_SAMPLE_RATE_HZ} Hz; recibido {sample_rate_hz} Hz"
            ),
        });
    }
    if channels != AUDIO_CHANNELS_STEREO {
        return Err(MambaError::Audio {
            detalle: format!(
                "el dominio PCM de Studio solo admite {AUDIO_CHANNELS_STEREO} canales (estéreo); recibido {channels}"
            ),
        });
    }
    Ok(())
}

/// Convierte una cantidad de muestras por canal a unidades `Hns` (`100 ns`).
fn muestras_a_hns(muestras: u64) -> i64 {
    Samples(muestras)
        .to_hns(AUDIO_SAMPLE_RATE_HZ)
        .map_or(0, |hns| hns.raw())
}

/// Enumeración tolerante de MFT para una categoría y par entrada/salida dados.
fn enumerar_mft(
    categoria: windows::core::GUID,
    entrada: MFT_REGISTER_TYPE_INFO,
    salida: MFT_REGISTER_TYPE_INFO,
) -> Result<Vec<IMFActivate>, MambaError> {
    let combinaciones = [
        MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
        MFT_ENUM_FLAG(0),
    ];
    let mut ultimo_error = String::new();
    for flags in combinaciones {
        let mut ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        // SAFETY: `MFTEnumEx` devuelve un arreglo COM cuya memoria se libera con `ActivateArrayGuard`.
        let res = unsafe {
            MFTEnumEx(
                categoria,
                flags,
                Some(&entrada),
                Some(&salida),
                &mut ptr,
                &mut count,
            )
        };
        match res {
            Ok(()) => {
                let guard = ActivateArrayGuard::desde_raw(ptr, usize::try_from(count).unwrap_or(0));
                let activadores = guard.clonar_activadores();
                if !activadores.is_empty() {
                    return Ok(activadores);
                }
            }
            Err(err) => {
                ultimo_error = err.to_string();
            }
        }
    }
    Err(MambaError::Audio {
        detalle: format!(
            "Windows Media Foundation no expuso ningún MFT de audio utilizable (último error: {ultimo_error})"
        ),
    })
}

/// Activa el primer `IMFTransform` que responda entre los activadores enumerados.
fn activar_primer_mft(activadores: &[IMFActivate]) -> Result<IMFTransform, MambaError> {
    let mut ultimo_error = String::new();
    for activador in activadores {
        // SAFETY: activa el objeto COM `IMFTransform` del MFT de audio correspondiente.
        match unsafe { activador.ActivateObject::<IMFTransform>() } {
            Ok(mft) => return Ok(mft),
            Err(err) => {
                ultimo_error = err.to_string();
                warn!(
                    error = %err,
                    "Activador de MFT de audio no pudo instanciarse; probando el siguiente"
                );
            }
        }
    }
    Err(MambaError::Audio {
        detalle: format!("no se pudo activar ningún MFT de audio (último error: {ultimo_error})"),
    })
}

/// Consulta si el MFT provee sus propios samples de salida y el tamaño de buffer requerido.
fn leer_info_salida(mft: &IMFTransform) -> Result<(bool, u32), MambaError> {
    // SAFETY: consulta `GetOutputStreamInfo` del stream 0 del MFT configurado.
    let info = unsafe { mft.GetOutputStreamInfo(0) }.map_err(|e| MambaError::Audio {
        detalle: format!("GetOutputStreamInfo falló en MFT de audio: {e}"),
    })?;
    let provides_samples = (info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;
    let buffer_size = if info.cbSize == 0 {
        CAPACIDAD_SALIDA_POR_DEFECTO
    } else {
        info.cbSize
    };
    Ok((provides_samples, buffer_size))
}

/// Construye el tipo de medio PCM16 `48 kHz` estéreo usado como entrada de encoder y salida de decoder.
fn construir_tipo_pcm(sample_rate_hz: u32, channels: u16) -> Result<IMFMediaType, MambaError> {
    let block_align = u32::from(channels) * 2;
    let avg_bytes = sample_rate_hz * block_align;
    // SAFETY: `MFCreateMediaType` crea un descriptor vacío de Media Foundation.
    let mt = unsafe { MFCreateMediaType() }.map_err(|e| MambaError::Audio {
        detalle: format!("MFCreateMediaType PCM falló: {e}"),
    })?;
    // SAFETY: atributos estándar documentados de audio PCM16.
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .and_then(|()| mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate_hz))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(channels)))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes))
    }
    .map_err(|e| MambaError::Audio {
        detalle: format!("error configurando tipo PCM16: {e}"),
    })?;
    Ok(mt)
}

/// Crea un `IMFSample` con un `IMFMediaBuffer` de la capacidad pedida.
fn crear_sample_con_buffer(capacidad: u32) -> Result<(IMFSample, IMFMediaBuffer), MambaError> {
    // SAFETY: `MFCreateMemoryBuffer` reserva memoria COM gestionada por el sample.
    let buffer = unsafe { MFCreateMemoryBuffer(capacidad) }.map_err(|e| MambaError::Audio {
        detalle: format!("MFCreateMemoryBuffer falló: {e}"),
    })?;
    // SAFETY: `MFCreateSample` crea un sample vacío válido.
    let sample = unsafe { MFCreateSample() }.map_err(|e| MambaError::Audio {
        detalle: format!("MFCreateSample falló: {e}"),
    })?;
    // SAFETY: adjunta el buffer recién creado al sample.
    unsafe { sample.AddBuffer(&buffer) }.map_err(|e| MambaError::Audio {
        detalle: format!("IMFSample::AddBuffer falló: {e}"),
    })?;
    Ok((sample, buffer))
}

/// Crea un `IMFSample` nuevo con los bytes dados, su marca temporal y duración opcional.
///
/// Se crea un sample por llamada porque los MFT de audio con latencia pueden retener el sample
/// de entrada hasta producir la salida (reutilizar un único buffer corrompería el bitstream).
fn crear_sample_entrada(
    bytes: &[u8],
    pts_hns: i64,
    dur_hns: Option<i64>,
) -> Result<IMFSample, MambaError> {
    if bytes.is_empty() {
        return Err(MambaError::Audio {
            detalle: "no se puede crear un sample de entrada vacío".to_owned(),
        });
    }
    let capacidad = u32::try_from(bytes.len()).map_err(|_| MambaError::Audio {
        detalle: "el bloque de entrada excede u32 bytes".to_owned(),
    })?;
    let (sample, buffer) = crear_sample_con_buffer(capacidad)?;
    let mut lock = MfBufferLockGuard::bloquear(&buffer)?;
    let dst = lock.as_mut_slice()?;
    if dst.len() < bytes.len() {
        return Err(MambaError::Audio {
            detalle: format!(
                "buffer de entrada insuficiente: {} < {} bytes",
                dst.len(),
                bytes.len()
            ),
        });
    }
    dst[..bytes.len()].copy_from_slice(bytes);
    drop(lock);
    // SAFETY: el buffer fue bloqueado y escrito con `capacidad` bytes válidos.
    unsafe { buffer.SetCurrentLength(capacidad) }.map_err(|e| MambaError::Audio {
        detalle: format!("IMFMediaBuffer::SetCurrentLength falló: {e}"),
    })?;
    // SAFETY: registra las marcas temporales en el sample COM recién creado.
    unsafe {
        sample
            .SetSampleTime(pts_hns)
            .map_err(|e| MambaError::Audio {
                detalle: format!("IMFSample::SetSampleTime falló: {e}"),
            })?;
        if let Some(dur) = dur_hns {
            sample
                .SetSampleDuration(dur)
                .map_err(|e| MambaError::Audio {
                    detalle: format!("IMFSample::SetSampleDuration falló: {e}"),
                })?;
        }
    }
    Ok(sample)
}

/// Codificador **AAC-LC** sobre Media Foundation MFT (PCM16 → frames AAC crudos sin ADTS).
pub struct MfAacEncoder {
    _com: ComGuard,
    _mf: MfGuard,
    mft: IMFTransform,
    provides_samples: bool,
    output_buf_size: u32,
    muestras_entrada: u64,
    audio_specific_config: Vec<u8>,
}

impl MfAacEncoder {
    /// Crea el codificador AAC-LC `48 kHz` estéreo con el bitrate nativo indicado.
    pub fn nuevo(
        sample_rate_hz: u32,
        channels: u16,
        bitrate_kbps: u32,
    ) -> Result<Self, MambaError> {
        validar_formato_pcm(sample_rate_hz, channels)?;
        let bitrate = validar_bitrate_aac(bitrate_kbps)?;
        let com = ComGuard::inicializar()?;
        let mf = MfGuard::iniciar()?;

        let entrada = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: MFAudioFormat_PCM,
        };
        let salida = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: MFAudioFormat_AAC,
        };
        let activadores = enumerar_mft(MFT_CATEGORY_AUDIO_ENCODER, entrada, salida)?;
        let mft = activar_primer_mft(&activadores)?;

        let tipo_entrada = construir_tipo_pcm(sample_rate_hz, channels)?;
        // SAFETY: configura el stream 0 de entrada del MFT AAC encoder.
        unsafe { mft.SetInputType(0, &tipo_entrada, 0) }.map_err(|e| MambaError::Audio {
            detalle: format!("SetInputType PCM16 falló en AAC MFT encoder: {e}"),
        })?;

        let avg_bytes_per_sec = bitrate.saturating_mul(1_000) / 8;
        let tipo_salida = construir_tipo_aac_salida(sample_rate_hz, channels, avg_bytes_per_sec)?;
        // SAFETY: configura el stream 0 de salida del MFT AAC encoder.
        unsafe { mft.SetOutputType(0, &tipo_salida, 0) }.map_err(|e| MambaError::Audio {
            detalle: format!("SetOutputType AAC-LC falló en AAC MFT encoder: {e}"),
        })?;

        let audio_specific_config = leer_audio_specific_config(&mft)?;
        let (provides_samples, output_buf_size) = leer_info_salida(&mft)?;

        // SAFETY: mensajes estándar de ciclo de vida Media Foundation del MFT.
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

        Ok(Self {
            _com: com,
            _mf: mf,
            mft,
            provides_samples,
            output_buf_size,
            muestras_entrada: 0,
            audio_specific_config,
        })
    }

    /// `AudioSpecificConfig` efectivo emitido por el MFT (`0x11 0x90` para AAC-LC 48 kHz estéreo).
    #[must_use]
    pub fn audio_specific_config(&self) -> &[u8] {
        &self.audio_specific_config
    }

    /// Codifica un bloque de PCM16 intercalado y devuelve los frames AAC crudos disponibles (`0..N`).
    ///
    /// El MFT puede retener muestras internamente (latencia de primado/encuadre); el remanente se
    /// obtiene llamando a [`Self::drenar`] al finalizar el stream.
    pub fn codificar(&mut self, pcm: &[i16]) -> Result<Vec<Vec<u8>>, MambaError> {
        if pcm.is_empty() {
            return Ok(Vec::new());
        }
        if !pcm.len().is_multiple_of(usize::from(AUDIO_CHANNELS_STEREO)) {
            return Err(MambaError::Audio {
                detalle: format!(
                    "bloque PCM con {} muestras impares para {} canales intercalados",
                    pcm.len(),
                    AUDIO_CHANNELS_STEREO
                ),
            });
        }
        let mut bytes = Vec::with_capacity(pcm.len() * 2);
        for muestra in pcm {
            bytes.extend_from_slice(&muestra.to_le_bytes());
        }
        let frames = u64::try_from(pcm.len() / usize::from(AUDIO_CHANNELS_STEREO)).unwrap_or(0);
        let pts_hns = muestras_a_hns(self.muestras_entrada);
        let dur_hns = muestras_a_hns(frames);
        let sample = crear_sample_entrada(&bytes, pts_hns, Some(dur_hns))?;

        let mut paquetes = Vec::new();
        // SAFETY: ingiere el sample PCM en el MFT; si no acepta, drenamos salida y reintentamos.
        let mut res = unsafe { self.mft.ProcessInput(0, &sample, 0) };
        if let Err(err) = &res
            && err.code() == MF_E_NOTACCEPTING
        {
            paquetes.extend(self.drenar_salida()?);
            // SAFETY: reintenta el ingreso tras vaciar la salida pendiente del MFT.
            res = unsafe { self.mft.ProcessInput(0, &sample, 0) };
        }
        drop(sample);
        res.map_err(|e| MambaError::Audio {
            detalle: format!("ProcessInput AAC MFT encoder falló: {e}"),
        })?;
        self.muestras_entrada = self.muestras_entrada.saturating_add(frames);

        paquetes.extend(self.drenar_salida()?);
        Ok(paquetes)
    }

    /// Drena los frames AAC remanentes del encoder y cierra el streaming del MFT.
    pub fn drenar(&mut self) -> Result<Vec<Vec<u8>>, MambaError> {
        // SAFETY: mensajes estándar de fin de stream antes de vaciar la salida pendiente.
        unsafe {
            self.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)
                .map_err(|e| MambaError::Audio {
                    detalle: format!("MFT_MESSAGE_NOTIFY_END_OF_STREAM falló: {e}"),
                })?;
            self.mft
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                .map_err(|e| MambaError::Audio {
                    detalle: format!("MFT_MESSAGE_COMMAND_DRAIN falló: {e}"),
                })?;
        }
        let paquetes = self.drenar_salida()?;
        // SAFETY: notifica fin de streaming; un fallo del MFT no invalida los paquetes ya extraídos.
        if let Err(err) = unsafe { self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0) } {
            warn!(error = %err, "MFT_MESSAGE_NOTIFY_END_STREAMING falló en AAC encoder");
        }
        Ok(paquetes)
    }

    fn obtener_sample_salida(&mut self) -> Result<IMFSample, MambaError> {
        // Se entrega un sample de salida nuevo en cada `ProcessOutput`: los MFT AAC de Windows
        // rechazan (`E_FAIL`) reutilizar un sample ya escrito en la llamada anterior.
        let (sample, _buffer) = crear_sample_con_buffer(self.output_buf_size)?;
        Ok(sample)
    }

    fn renegociar_tipo_salida(&mut self) -> Result<(), MambaError> {
        let mut ultimo_error = String::new();
        let mut elegido: Option<IMFMediaType> = None;
        for idx in 0..8u32 {
            // SAFETY: consulta los tipos de salida disponibles del MFT tras `STREAM_CHANGE`.
            match unsafe { self.mft.GetOutputAvailableType(0, idx) } {
                Ok(tipo) => {
                    elegido = Some(tipo);
                    break;
                }
                Err(err) => ultimo_error = err.to_string(),
            }
        }
        let tipo = elegido.ok_or_else(|| MambaError::Audio {
            detalle: format!(
                "AAC encoder no expuso tipo de salida tras STREAM_CHANGE: {ultimo_error}"
            ),
        })?;
        // SAFETY: fija el nuevo tipo de salida negociado en el MFT.
        unsafe { self.mft.SetOutputType(0, &tipo, 0) }.map_err(|e| MambaError::Audio {
            detalle: format!("SetOutputType en renegociación AAC falló: {e}"),
        })?;
        let (provides_samples, output_buf_size) = leer_info_salida(&self.mft)?;
        self.provides_samples = provides_samples;
        self.output_buf_size = output_buf_size;
        Ok(())
    }

    fn extraer_paquete(&self, sample: &IMFSample) -> Result<Option<Vec<u8>>, MambaError> {
        // SAFETY: consolida los buffers del sample COM en un bloque contiguo legible.
        let buffer =
            unsafe { sample.ConvertToContiguousBuffer() }.map_err(|e| MambaError::Audio {
                detalle: format!("ConvertToContiguousBuffer AAC encoder falló: {e}"),
            })?;
        let lock = MfBufferLockGuard::bloquear(&buffer)?;
        let bytes = lock.as_slice();
        if bytes.is_empty() {
            return Ok(None);
        }
        Ok(Some(bytes.to_vec()))
    }

    fn drenar_salida(&mut self) -> Result<Vec<Vec<u8>>, MambaError> {
        let mut paquetes = Vec::new();
        let mut renegociaciones = 0u32;
        loop {
            let sample_opt = if self.provides_samples {
                None
            } else {
                Some(self.obtener_sample_salida()?)
            };
            let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(sample_opt),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0u32;
            // SAFETY: invoca `ProcessOutput` con un único descriptor de salida válido.
            let res = unsafe {
                self.mft
                    .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status)
            };
            // Recupera la propiedad de `pSample`/`pEvents` para evitar fugas COM.
            // SAFETY: balancea exactamente los `ManuallyDrop::new` anteriores.
            let producido = ManuallyDrop::into_inner(out_buf.pSample);
            let eventos = ManuallyDrop::into_inner(out_buf.pEvents);
            drop(eventos);

            match res {
                Ok(()) => {
                    if let Some(sample) = producido
                        && let Some(bytes) = self.extraer_paquete(&sample)?
                    {
                        paquetes.push(bytes);
                    }
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    renegociaciones = renegociaciones.saturating_add(1);
                    if renegociaciones > MAX_RENEGOCIACIONES {
                        return Err(MambaError::Audio {
                            detalle: format!(
                                "AAC encoder no convergió tras {MAX_RENEGOCIACIONES} STREAM_CHANGE"
                            ),
                        });
                    }
                    self.renegociar_tipo_salida()?;
                    continue;
                }
                Err(err) => {
                    return Err(MambaError::Audio {
                        detalle: format!("ProcessOutput AAC encoder falló: {err}"),
                    });
                }
            }
        }
        Ok(paquetes)
    }
}

/// Decodificador **AAC-LC** sobre Media Foundation MFT (frames AAC crudos → PCM16 intercalado).
pub struct MfAacDecoder {
    _com: ComGuard,
    _mf: MfGuard,
    mft: IMFTransform,
    provides_samples: bool,
    output_buf_size: u32,
    muestras_entrada: u64,
    muestras_salida: u64,
}

impl MfAacDecoder {
    /// Crea el decodificador AAC-LC `48 kHz` estéreo (entrada `MFAudioFormat_AAC` crudo).
    pub fn nuevo(sample_rate_hz: u32, channels: u16) -> Result<Self, MambaError> {
        validar_formato_pcm(sample_rate_hz, channels)?;
        let com = ComGuard::inicializar()?;
        let mf = MfGuard::iniciar()?;

        let entrada = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: MFAudioFormat_AAC,
        };
        let salida = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: MFAudioFormat_PCM,
        };
        let activadores = enumerar_mft(MFT_CATEGORY_AUDIO_DECODER, entrada, salida)?;
        let mft = activar_primer_mft(&activadores)?;

        fijar_tipo_entrada_aac(&mft, sample_rate_hz, channels)?;
        fijar_tipo_salida_pcm(&mft, sample_rate_hz, channels)?;
        let (provides_samples, output_buf_size) = leer_info_salida(&mft)?;

        // SAFETY: mensajes estándar de ciclo de vida Media Foundation del decoder.
        unsafe {
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| MambaError::Audio {
                    detalle: format!("MFT_MESSAGE_NOTIFY_BEGIN_STREAMING falló en decoder: {e}"),
                })?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| MambaError::Audio {
                    detalle: format!("MFT_MESSAGE_NOTIFY_START_OF_STREAM falló en decoder: {e}"),
                })?;
        }

        Ok(Self {
            _com: com,
            _mf: mf,
            mft,
            provides_samples,
            output_buf_size,
            muestras_entrada: 0,
            muestras_salida: 0,
        })
    }

    /// Decodifica un frame AAC-LC crudo (sin ADTS) y devuelve PCM16 intercalado `48 kHz` estéreo.
    ///
    /// El AAC Decoder MFT de Windows entrega la salida con un frame de latencia: el primer
    /// paquete puede devolver `0` muestras y el remanente final se obtiene con [`Self::drenar`].
    pub fn decodificar(&mut self, paquete_aac: &[u8]) -> Result<Vec<i16>, MambaError> {
        if paquete_aac.is_empty() {
            return Ok(Vec::new());
        }
        let mut pcm = Vec::new();
        let mut reintentos = 0u32;
        loop {
            let pts_hns = muestras_a_hns(self.muestras_entrada.saturating_mul(1024));
            let dur_hns = muestras_a_hns(1024);
            let sample = crear_sample_entrada(paquete_aac, pts_hns, Some(dur_hns))?;
            // SAFETY: ingiere el paquete AAC en el decoder; si no acepta, drenamos y reintentamos.
            let res = unsafe { self.mft.ProcessInput(0, &sample, 0) };
            drop(sample);
            match res {
                Ok(()) => break,
                Err(err) if err.code() == MF_E_NOTACCEPTING && reintentos < 4 => {
                    reintentos = reintentos.saturating_add(1);
                    pcm.extend(self.drenar_salida()?);
                }
                Err(err) => {
                    return Err(MambaError::Audio {
                        detalle: format!("ProcessInput AAC decoder falló: {err}"),
                    });
                }
            }
        }
        self.muestras_entrada = self.muestras_entrada.saturating_add(1);

        pcm.extend(self.drenar_salida()?);
        Ok(pcm)
    }

    /// Drena el PCM remanente del decoder y cierra el streaming del MFT.
    pub fn drenar(&mut self) -> Result<Vec<i16>, MambaError> {
        // SAFETY: mensajes estándar de fin de stream antes de vaciar la salida pendiente.
        unsafe {
            self.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)
                .map_err(|e| MambaError::Audio {
                    detalle: format!("MFT_MESSAGE_NOTIFY_END_OF_STREAM falló en decoder: {e}"),
                })?;
            self.mft
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                .map_err(|e| MambaError::Audio {
                    detalle: format!("MFT_MESSAGE_COMMAND_DRAIN falló en decoder: {e}"),
                })?;
        }
        let pcm = self.drenar_salida()?;
        // SAFETY: notifica fin de streaming; un fallo del MFT no invalida el PCM ya extraído.
        if let Err(err) = unsafe { self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0) } {
            warn!(error = %err, "MFT_MESSAGE_NOTIFY_END_STREAMING falló en AAC decoder");
        }
        Ok(pcm)
    }

    fn obtener_sample_salida(&mut self) -> Result<IMFSample, MambaError> {
        // Se entrega un sample de salida nuevo en cada `ProcessOutput`: los MFT AAC de Windows
        // rechazan (`E_FAIL`) reutilizar un sample ya escrito en la llamada anterior.
        let (sample, _buffer) = crear_sample_con_buffer(self.output_buf_size)?;
        Ok(sample)
    }

    fn renegociar_tipo_salida(&mut self) -> Result<(), MambaError> {
        let mut ultimo_error = String::new();
        let mut elegido: Option<IMFMediaType> = None;
        for idx in 0..8u32 {
            // SAFETY: consulta los tipos de salida disponibles del decoder tras `STREAM_CHANGE`.
            match unsafe { self.mft.GetOutputAvailableType(0, idx) } {
                Ok(tipo) => {
                    // SAFETY: lee el subtipo del tipo de salida propuesto por el MFT.
                    let subtipo = unsafe { tipo.GetGUID(&MF_MT_SUBTYPE) }.unwrap_or_default();
                    if subtipo == MFAudioFormat_PCM {
                        elegido = Some(tipo);
                        break;
                    }
                }
                Err(err) => ultimo_error = err.to_string(),
            }
        }
        let tipo = elegido.ok_or_else(|| MambaError::Audio {
            detalle: format!("AAC decoder no expuso salida PCM tras STREAM_CHANGE: {ultimo_error}"),
        })?;
        // SAFETY: fija el nuevo tipo de salida PCM negociado en el MFT.
        unsafe { self.mft.SetOutputType(0, &tipo, 0) }.map_err(|e| MambaError::Audio {
            detalle: format!("SetOutputType en renegociación de decoder falló: {e}"),
        })?;
        let (provides_samples, output_buf_size) = leer_info_salida(&self.mft)?;
        self.provides_samples = provides_samples;
        self.output_buf_size = output_buf_size;
        Ok(())
    }

    fn acumular_pcm(&self, sample: &IMFSample, pcm: &mut Vec<i16>) -> Result<(), MambaError> {
        // SAFETY: consolida los buffers del sample PCM COM en un bloque contiguo legible.
        let buffer =
            unsafe { sample.ConvertToContiguousBuffer() }.map_err(|e| MambaError::Audio {
                detalle: format!("ConvertToContiguousBuffer AAC decoder falló: {e}"),
            })?;
        let lock = MfBufferLockGuard::bloquear(&buffer)?;
        let bytes = lock.as_slice();
        let frames = bytes.len() / 2;
        pcm.reserve(frames);
        for par in bytes.chunks_exact(2) {
            pcm.push(i16::from_le_bytes([par[0], par[1]]));
        }
        Ok(())
    }

    fn drenar_salida(&mut self) -> Result<Vec<i16>, MambaError> {
        let mut pcm = Vec::new();
        let mut renegociaciones = 0u32;
        loop {
            let sample_opt = if self.provides_samples {
                None
            } else {
                Some(self.obtener_sample_salida()?)
            };
            let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(sample_opt),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0u32;
            // SAFETY: invoca `ProcessOutput` con un único descriptor de salida válido.
            let res = unsafe {
                self.mft
                    .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status)
            };
            // Recupera la propiedad de `pSample`/`pEvents` para evitar fugas COM.
            // SAFETY: balancea exactamente los `ManuallyDrop::new` anteriores.
            let producido = ManuallyDrop::into_inner(out_buf.pSample);
            let eventos = ManuallyDrop::into_inner(out_buf.pEvents);
            drop(eventos);

            match res {
                Ok(()) => {
                    if let Some(sample) = producido {
                        self.acumular_pcm(&sample, &mut pcm)?;
                    }
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    renegociaciones = renegociaciones.saturating_add(1);
                    if renegociaciones > MAX_RENEGOCIACIONES {
                        return Err(MambaError::Audio {
                            detalle: format!(
                                "AAC decoder no convergió tras {MAX_RENEGOCIACIONES} STREAM_CHANGE"
                            ),
                        });
                    }
                    self.renegociar_tipo_salida()?;
                    continue;
                }
                Err(err) => {
                    return Err(MambaError::Audio {
                        detalle: format!("ProcessOutput AAC decoder falló: {err}"),
                    });
                }
            }
        }
        self.muestras_salida = self.muestras_salida.saturating_add(
            u64::try_from(pcm.len() / usize::from(AUDIO_CHANNELS_STEREO)).unwrap_or(0),
        );
        Ok(pcm)
    }
}

/// Valida que el bitrate AAC esté en la lista nativa del MFT de Windows (sin normalizar).
fn validar_bitrate_aac(kbps: u32) -> Result<u32, MambaError> {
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

fn construir_tipo_aac_salida(
    sample_rate_hz: u32,
    channels: u16,
    avg_bytes_per_sec: u32,
) -> Result<IMFMediaType, MambaError> {
    // SAFETY: `MFCreateMediaType` crea un descriptor vacío de Media Foundation.
    let mt = unsafe { MFCreateMediaType() }.map_err(|e| MambaError::Audio {
        detalle: format!("MFCreateMediaType salida AAC falló: {e}"),
    })?;
    // SAFETY: atributos oficiales documentados para AAC Encoder MFT.
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .and_then(|()| mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate_hz))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(channels)))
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
    // SAFETY: consulta el tipo de salida efectivo tras `SetOutputType`.
    let out_type = unsafe { mft.GetOutputCurrentType(0) }.map_err(|e| MambaError::Audio {
        detalle: format!("GetOutputCurrentType AAC falló: {e}"),
    })?;
    let mut blob = [0u8; 64];
    let mut len = 0u32;
    // SAFETY: `MF_MT_USER_DATA` del AAC encoder trae 12 bytes `HEAACWAVEINFO` + `AudioSpecificConfig`.
    unsafe { out_type.GetBlob(&MF_MT_USER_DATA, &mut blob, Some(&mut len)) }.map_err(|e| {
        MambaError::Audio {
            detalle: format!("AAC encoder no expuso MF_MT_USER_DATA con AudioSpecificConfig: {e}"),
        }
    })?;
    let total = usize::try_from(len).unwrap_or(0).min(blob.len());
    if total > 12 {
        Ok(blob[12..total].to_vec())
    } else {
        Err(MambaError::Audio {
            detalle: format!("AudioSpecificConfig AAC inválido en MF_MT_USER_DATA (largo {total})"),
        })
    }
}

/// Blob `MF_MT_USER_DATA` del AAC Decoder: 12 bytes de cabecera (`wPayloadType = 0` crudo,
/// `wAudioProfileLevelIndication`, `wStructType`, reservados) seguidos del `AudioSpecificConfig`.
fn blob_decoder_aac(asc: &[u8]) -> Vec<u8> {
    let mut blob = vec![0u8; 12];
    blob.extend_from_slice(asc);
    blob
}

/// Configura el tipo de entrada `MFAudioFormat_AAC` del decoder con el `AudioSpecificConfig`.
fn fijar_tipo_entrada_aac(
    mft: &IMFTransform,
    sample_rate_hz: u32,
    channels: u16,
) -> Result<(), MambaError> {
    let asc = aac_lc_48k_stereo_specific_config();
    let blobs = [blob_decoder_aac(&asc), asc.to_vec()];
    let mut ultimo_error = String::new();
    for blob in blobs {
        // SAFETY: `MFCreateMediaType` crea un descriptor vacío de Media Foundation.
        let mt = unsafe { MFCreateMediaType() }.map_err(|e| MambaError::Audio {
            detalle: format!("MFCreateMediaType entrada AAC falló: {e}"),
        })?;
        // SAFETY: atributos oficiales del tipo de entrada del AAC Decoder MFT.
        let cfg = unsafe {
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .and_then(|()| mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC))
                .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16))
                .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate_hz))
                .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(channels)))
                .and_then(|()| mt.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0))
                .and_then(|()| mt.SetBlob(&MF_MT_USER_DATA, &blob))
        };
        if let Err(err) = cfg {
            ultimo_error = err.to_string();
            continue;
        }
        // SAFETY: configura el stream 0 de entrada del decoder AAC.
        match unsafe { mft.SetInputType(0, &mt, 0) } {
            Ok(()) => return Ok(()),
            Err(err) => ultimo_error = err.to_string(),
        }
    }
    Err(MambaError::Audio {
        detalle: format!("SetInputType AAC falló en decoder MFT: {ultimo_error}"),
    })
}

/// Configura el tipo de salida PCM16 del decoder (con fallback a los tipos disponibles del MFT).
fn fijar_tipo_salida_pcm(
    mft: &IMFTransform,
    sample_rate_hz: u32,
    channels: u16,
) -> Result<(), MambaError> {
    let tipo_pcm = construir_tipo_pcm(sample_rate_hz, channels)?;
    // SAFETY: configura el stream 0 de salida del decoder AAC.
    if let Err(err) = unsafe { mft.SetOutputType(0, &tipo_pcm, 0) } {
        warn!(error = %err, "SetOutputType PCM16 directo falló en AAC decoder; probando tipos disponibles");
        let mut ultimo_error = err.to_string();
        for idx in 0..8u32 {
            // SAFETY: consulta los tipos de salida disponibles del decoder.
            let Ok(tipo) = (unsafe { mft.GetOutputAvailableType(0, idx) }) else {
                continue;
            };
            // SAFETY: lee el subtipo del tipo de salida propuesto por el MFT.
            let subtipo = unsafe { tipo.GetGUID(&MF_MT_SUBTYPE) }.unwrap_or_default();
            if subtipo != MFAudioFormat_PCM {
                ultimo_error = format!("tipo de salida no PCM ({subtipo:?})");
                continue;
            }
            // SAFETY: fija el tipo de salida PCM disponible en el decoder.
            match unsafe { mft.SetOutputType(0, &tipo, 0) } {
                Ok(()) => return Ok(()),
                Err(err) => ultimo_error = err.to_string(),
            }
        }
        return Err(MambaError::Audio {
            detalle: format!("SetOutputType PCM16 falló en AAC decoder MFT: {ultimo_error}"),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use core::f32::consts::PI;

    use super::*;

    fn pcm_seno(frames: usize) -> Vec<i16> {
        let mut pcm = Vec::with_capacity(frames * usize::from(AUDIO_CHANNELS_STEREO));
        for i in 0..frames {
            let t = i as f32 / AUDIO_SAMPLE_RATE_HZ as f32;
            let izq = (2.0 * PI * 440.0 * t).sin() * 0.35;
            let der = (2.0 * PI * 660.0 * t).sin() * 0.35;
            pcm.push((izq * f32::from(i16::MAX)).clamp(-32767.0, 32767.0) as i16);
            pcm.push((der * f32::from(i16::MAX)).clamp(-32767.0, 32767.0) as i16);
        }
        pcm
    }

    #[test]
    fn mf_aac_encoder_y_decoder_roundtrip_pcm_real_48khz_estereo() -> Result<(), MambaError> {
        let frames = 8 * 1024;
        let pcm_original = pcm_seno(frames);

        let mut encoder = MfAacEncoder::nuevo(AUDIO_SAMPLE_RATE_HZ, AUDIO_CHANNELS_STEREO, 192)?;
        assert!(!encoder.audio_specific_config().is_empty());
        let mut paquetes = encoder.codificar(&pcm_original)?;
        paquetes.extend(encoder.drenar()?);
        assert!(
            paquetes.len() >= 4,
            "se esperaban al menos 4 frames AAC reales, obtenidos {}",
            paquetes.len()
        );
        assert!(paquetes.iter().all(|p| !p.is_empty()));

        let mut decoder = MfAacDecoder::nuevo(AUDIO_SAMPLE_RATE_HZ, AUDIO_CHANNELS_STEREO)?;
        let mut pcm_decodificado = Vec::new();
        for paquete in &paquetes {
            pcm_decodificado.extend(decoder.decodificar(paquete)?);
        }
        pcm_decodificado.extend(decoder.drenar()?);

        let frames_decodificados = pcm_decodificado.len() / usize::from(AUDIO_CHANNELS_STEREO);
        assert!(
            frames_decodificados >= frames - 2 * 1024,
            "el decoder devolvió {frames_decodificados} frames de {frames} originales"
        );
        let pico = pcm_decodificado
            .iter()
            .map(|s| f32::from(*s).abs())
            .fold(0.0f32, f32::max);
        assert!(
            pico > 0.15 * 32_767.0 && pico < 0.7 * 32_767.0,
            "el pico decodificado {pico} no es coherente con la señal PCM original (0.35 de fondo de escala)"
        );
        Ok(())
    }

    #[test]
    fn mf_aac_encoder_rechaza_bitrate_no_nativo() {
        assert!(validar_bitrate_aac(192).is_ok());
        assert!(validar_bitrate_aac(320).is_err());
        assert!(MfAacEncoder::nuevo(AUDIO_SAMPLE_RATE_HZ, AUDIO_CHANNELS_STEREO, 320).is_err());
    }

    #[test]
    fn mf_aac_decoder_rechaza_formato_pcm_no_soportado() {
        assert!(validar_formato_pcm(44_100, AUDIO_CHANNELS_STEREO).is_err());
        assert!(validar_formato_pcm(AUDIO_SAMPLE_RATE_HZ, 1).is_err());
        assert!(MfAacDecoder::nuevo(44_100, AUDIO_CHANNELS_STEREO).is_err());
    }

    #[test]
    fn mf_aac_encoder_y_decoder_soportan_bloques_por_fragmento() -> Result<(), MambaError> {
        // Simula el remix de Studio: un bloque PCM por fragmento fMP4 (~0.68 s cada uno).
        let frames_por_bloque = 32 * 1024;
        let bloques = 3usize;
        let mut encoder = MfAacEncoder::nuevo(AUDIO_SAMPLE_RATE_HZ, AUDIO_CHANNELS_STEREO, 128)?;
        let mut paquetes = Vec::new();
        for bloque in 0..bloques {
            let pcm = pcm_seno(frames_por_bloque);
            let emitidos = encoder.codificar(&pcm)?;
            assert!(
                !emitidos.is_empty(),
                "el bloque {bloque} no produjo paquetes AAC"
            );
            paquetes.extend(emitidos);
        }
        paquetes.extend(encoder.drenar()?);
        assert!(paquetes.len() >= bloques * 16);

        let mut decoder = MfAacDecoder::nuevo(AUDIO_SAMPLE_RATE_HZ, AUDIO_CHANNELS_STEREO)?;
        let mut pcm = Vec::new();
        for paquete in &paquetes {
            pcm.extend(decoder.decodificar(paquete)?);
        }
        pcm.extend(decoder.drenar()?);
        let frames = pcm.len() / usize::from(AUDIO_CHANNELS_STEREO);
        let esperados = frames_por_bloque * bloques;
        assert!(
            frames >= esperados - 2 * 1024,
            "se esperaban ~{esperados} frames decodificados, obtenidos {frames}"
        );
        Ok(())
    }
}
