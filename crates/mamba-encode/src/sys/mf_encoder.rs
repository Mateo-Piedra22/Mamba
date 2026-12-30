//! Codificador de video por hardware **Media Foundation Async MFT** con ingesta directa
//! `ID3D11Texture2D` vía `IMFDXGIDeviceManager` (NVIDIA NVENC, AMD AMF, Intel QSV).
//!
//! Cero copias staging GPU→CPU: las texturas NV12/P010 entran directamente desde VRAM al MFT
//! mediante `MFCreateDXGISurfaceBuffer`; únicamente los paquetes NAL/OBU ya comprimidos (pocos KB)
//! se copian a RAM para el muxer `fMP4`.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::thread;
use std::time::{Duration, Instant};

use mamba_common::config::{RateControlMode, VideoCodec};
use mamba_common::error::MambaError;
use mamba_common::media::{
    EncodedVideoPacket, EncoderInfo, GpuSurfaceLease, VideoEncodingConfig, VideoPixelFormat,
};
use mamba_common::types::Hns;
use tracing::{debug, warn};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQuality,
    CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFCollection,
    IMFDXGIDeviceManager, IMFMediaEvent, IMFMediaEventGenerator, IMFMediaType, IMFSample,
    IMFTransform, MEError, METransformDrainComplete, METransformHaveOutput, METransformMarker,
    METransformNeedInput, MF_E_BUFFERTOOSMALL, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX,
    MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MFCreateDXGIDeviceManager,
    MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFNominalRange_16_235, MFSampleExtension_CleanPoint,
    MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE, MFT_OUTPUT_DATA_BUFFER_INCOMPLETE,
    MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoFormat_NV12,
    MFVideoFormat_P010, MFVideoInterlace_Progressive, MFVideoPrimaries_BT709,
    MFVideoPrimaries_BT2020, MFVideoTransFunc_709, MFVideoTransFunc_2084,
    MFVideoTransferMatrix_BT709, MFVideoTransferMatrix_BT2020_10, eAVEncAV1VProfile_Main_420_8,
    eAVEncAV1VProfile_Main_420_10, eAVEncCommonRateControlMode_CBR,
    eAVEncCommonRateControlMode_Quality, eAVEncCommonRateControlMode_UnconstrainedVBR,
    eAVEncH264VProfile_High, eAVEncH264VProfile_Main, eAVEncH265VProfile_Main_420_8,
    eAVEncH265VProfile_Main_420_10,
};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_I4, VT_UI4};
use windows::core::Interface;

use crate::sys::detect::{codec_a_mf_subtype, enumerar_activadores_hw};
use crate::sys::guards::{ComGuard, MfBufferLockGuard, MfGuard};
use crate::{VideoEncoder, cqp_a_calidad_mf};

const TIMEOUT_EVENTOS_POR_DEFECTO: Duration = Duration::from_secs(2);
const TIMEOUT_DRENADO_POR_DEFECTO: Duration = Duration::from_secs(5);
const ESPERA_SONDEO: Duration = Duration::from_millis(1);
const MAX_REINTENTOS_BUFFER: usize = 4;

#[derive(Debug, Clone, Copy)]
struct MetadatosEntrada {
    pts: Hns,
    duration: Hns,
}

enum ResultadoOutput {
    Paquete(EncodedVideoPacket),
    SinCuadro,
    NecesitaMasEntrada,
    CambioDeStream,
}

/// Codificador hardware Zero-Copy basado en Media Foundation Async MFT.
pub struct MfHardwareEncoder {
    _com: ComGuard,
    _mf: MfGuard,
    /// Mantiene vivo `IMFDXGIDeviceManager` durante toda la vida del MFT.
    _dxgi_manager: IMFDXGIDeviceManager,
    transform: IMFTransform,
    event_gen: IMFMediaEventGenerator,
    cfg: VideoEncodingConfig,
    info: EncoderInfo,
    mft_provides_samples: bool,
    output_buffer_size: u32,
    pending_need_input: u32,
    sequence_header: Option<Vec<u8>>,
    streaming_started: bool,
    leases_pendientes: VecDeque<GpuSurfaceLease>,
    metadatos_pendientes: VecDeque<MetadatosEntrada>,
    event_timeout: Duration,
    drain_timeout: Duration,
}

impl MfHardwareEncoder {
    /// Crea y configura el primer encoder hardware disponible para `cfg.codec`
    /// conectado en modo Zero-Copy al `d3d11_device` compartido.
    pub fn crear(
        d3d11_device: &ID3D11Device,
        cfg: VideoEncodingConfig,
    ) -> Result<Self, MambaError> {
        cfg.validar()?;
        if cfg.codec == VideoCodec::H264 && cfg.input_format == VideoPixelFormat::P010 {
            return Err(MambaError::Validacion {
                campo: "video.input_format".to_owned(),
                detalle: "H.264 no admite entrada P010; use NV12 o un codec 10-bit".to_owned(),
            });
        }
        let com = ComGuard::inicializar()?;
        let mf = MfGuard::iniciar()?;

        let candidatos = enumerar_activadores_hw(cfg.codec)?;
        if candidatos.is_empty() {
            return Err(MambaError::Encoder {
                detalle: format!(
                    "no se encontró ningún codificador hardware Media Foundation para {:?}",
                    cfg.codec
                ),
            });
        }

        let mut reset_token = 0u32;
        let mut manager = None;
        // SAFETY: `MFCreateDXGIDeviceManager` crea el gestor compartido D3D11/MF.
        unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut manager) }.map_err(|e| {
            MambaError::Encoder {
                detalle: format!("MFCreateDXGIDeviceManager falló: {e}"),
            }
        })?;
        let manager = manager.ok_or_else(|| MambaError::Encoder {
            detalle: "MFCreateDXGIDeviceManager no devolvió instancia".to_owned(),
        })?;

        // SAFETY: vincula el `ID3D11Device` multihilo de captura al gestor DXGI de MF.
        unsafe { manager.ResetDevice(d3d11_device, reset_token) }.map_err(|e| {
            MambaError::Encoder {
                detalle: format!("IMFDXGIDeviceManager::ResetDevice falló: {e}"),
            }
        })?;

        let mut cfg_efectivo = cfg;
        let mut ultimo_error = String::new();
        loop {
            for (info, activate) in &candidatos {
                match inicializar_mft(activate, &manager, &cfg_efectivo, info.clone()) {
                    Ok(mut enc_state) => {
                        enc_state.com = Some(com);
                        enc_state.mf = Some(mf);
                        return enc_state.finalizar(manager);
                    }
                    Err(err) => {
                        warn!(
                            encoder = %info.name,
                            error = %err,
                            "Candidato HW MFT rechazó la configuración; probando siguiente"
                        );
                        ultimo_error = err.to_string();
                    }
                }
            }
            // Si la fuente HDR/P010 fue rechazada por todos los MFT, degradamos explícitamente a
            // NV12 8-bit para no perder la grabación (se registra el formato efectivo en el encoder).
            if cfg_efectivo.input_format == VideoPixelFormat::P010 {
                cfg_efectivo.input_format = VideoPixelFormat::Nv12;
                warn!(
                    codec = ?cfg_efectivo.codec,
                    "Ningún MFT aceptó entrada P010; reintentando la negociación en NV12 8-bit"
                );
                continue;
            }
            break;
        }

        Err(MambaError::Encoder {
            detalle: format!(
                "ningún codificador hardware aceptó {:?} {}x{}@{} FPS: {}",
                cfg_efectivo.codec,
                cfg_efectivo.width,
                cfg_efectivo.height,
                cfg_efectivo.fps,
                ultimo_error
            ),
        })
    }

    /// Formato de superficie de entrada realmente negociado con el MFT (`P010` o `NV12`).
    #[must_use]
    pub const fn formato_entrada_efectivo(&self) -> VideoPixelFormat {
        self.cfg.input_format
    }

    /// Configura los timeouts de espera de eventos y de drenado (útil en pruebas).
    pub fn con_timeouts(mut self, event_timeout: Duration, drain_timeout: Duration) -> Self {
        self.event_timeout = event_timeout;
        self.drain_timeout = drain_timeout;
        self
    }

    fn bombear_eventos_sin_espera(
        &mut self,
        out_packets: &mut Vec<EncodedVideoPacket>,
    ) -> Result<bool, MambaError> {
        let mut drain_complete = false;
        loop {
            // SAFETY: lectura no bloqueante de eventos pendientes del Async MFT.
            match unsafe { self.event_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(ev) => {
                    if self.manejar_evento(&ev, out_packets)? {
                        drain_complete = true;
                    }
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(e) => {
                    return Err(MambaError::Encoder {
                        detalle: format!("error en GetEvent(NO_WAIT) del Async MFT: {e}"),
                    });
                }
            }
        }
        Ok(drain_complete)
    }

    fn manejar_evento(
        &mut self,
        ev: &IMFMediaEvent,
        out_packets: &mut Vec<EncodedVideoPacket>,
    ) -> Result<bool, MambaError> {
        // SAFETY: `ev` es una interfaz COM válida devuelta por el MFT.
        let ev_type = unsafe { ev.GetType() }.map_err(|e| MambaError::Encoder {
            detalle: format!("error leyendo tipo de evento MFT: {e}"),
        })?;

        if ev_type == METransformNeedInput.0 as u32 {
            self.pending_need_input = self.pending_need_input.saturating_add(1);
            Ok(false)
        } else if ev_type == METransformHaveOutput.0 as u32 {
            self.recolectar_salida(out_packets)?;
            Ok(false)
        } else if ev_type == METransformDrainComplete.0 as u32 {
            Ok(true)
        } else if ev_type == METransformMarker.0 as u32 {
            debug!("Async MFT emitió METransformMarker");
            Ok(false)
        } else if ev_type == MEError.0 as u32 {
            // SAFETY: `GetStatus` consulta el HRESULT de error adjunto al evento.
            let estado = unsafe { ev.GetStatus() };
            let detalle = match estado {
                Ok(hr) => format!("MFT reportó MEError con estado {hr:?}"),
                Err(err) => format!("MFT reportó MEError: {err}"),
            };
            Err(MambaError::Encoder { detalle })
        } else {
            Err(MambaError::Encoder {
                detalle: format!("evento MFT desconocido o inesperado: {ev_type:#x}"),
            })
        }
    }

    fn esperar_need_input(
        &mut self,
        out_packets: &mut Vec<EncodedVideoPacket>,
    ) -> Result<(), MambaError> {
        let deadline = Instant::now() + self.event_timeout;
        loop {
            self.bombear_eventos_sin_espera(out_packets)?;
            if self.pending_need_input > 0 {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(MambaError::Encoder {
                    detalle: format!(
                        "timeout de {} ms esperando METransformNeedInput del Async MFT",
                        self.event_timeout.as_millis()
                    ),
                });
            }
            thread::sleep(ESPERA_SONDEO);
        }
    }

    fn recolectar_salida(
        &mut self,
        out_packets: &mut Vec<EncodedVideoPacket>,
    ) -> Result<(), MambaError> {
        // Un `METransformHaveOutput` autoriza exactamente un `ProcessOutput`: algunos
        // drivers (AMD AMF) quedan en estado inválido si se los invoca de nuevo sin
        // otro evento pendiente. Si hay más salidas, el MFT emite nuevos eventos.
        // Antes de `STREAM_CHANGE` se reintenta una única vez tras renegociar el tipo.
        let mut reintento_cambio = false;
        loop {
            match self.procesar_un_output()? {
                ResultadoOutput::Paquete(pkt) => {
                    self.liberar_lease_consumido();
                    out_packets.push(pkt);
                }
                ResultadoOutput::SinCuadro => {
                    self.liberar_lease_consumido();
                }
                ResultadoOutput::NecesitaMasEntrada => {}
                ResultadoOutput::CambioDeStream => {
                    self.renegociar_salida_tras_cambio()?;
                    if !reintento_cambio {
                        reintento_cambio = true;
                        continue;
                    }
                }
            }
            return Ok(());
        }
    }

    fn liberar_lease_consumido(&mut self) {
        drop(self.leases_pendientes.pop_front());
        // Descarte explícito de la entrada de metadatos correlacionada con el lienzo consumido.
        let _metadatos_descartados = self.metadatos_pendientes.pop_front();
    }

    fn procesar_un_output(&mut self) -> Result<ResultadoOutput, MambaError> {
        let mut intentos = 0usize;
        loop {
            intentos += 1;
            let sample_opt = if self.mft_provides_samples {
                None
            } else {
                Some(crear_sample_memoria(
                    self.output_buffer_size.max(256 * 1024),
                )?)
            };

            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(sample_opt),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;

            // SAFETY: `buffers` contiene un `MFT_OUTPUT_DATA_BUFFER` válido; liberamos
            // explícitamente los `ManuallyDrop` tras la llamada sin importar el resultado.
            let res = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };

            let [mut out_buf] = buffers;
            // SAFETY: tomamos propiedad del `Option<IMFSample>` y soltamos `pEvents` inmediatamente.
            let sample_out = unsafe { ManuallyDrop::take(&mut out_buf.pSample) };
            // SAFETY: `pEvents` fue inicializado por nosotros o por `ProcessOutput`.
            let events = unsafe { ManuallyDrop::take(&mut out_buf.pEvents) };
            if let Some(events) = events {
                inspeccionar_eventos_salida(&events);
            }

            if let Err(err) = res {
                if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT {
                    return Ok(ResultadoOutput::NecesitaMasEntrada);
                }
                // Algunos drivers (AMD AMF) devuelven E_UNEXPECTED cuando no queda salida
                // pendiente en vez de MF_E_TRANSFORM_NEED_MORE_INPUT; equivale a esperar
                // el próximo evento HaveOutput.
                if err.code() == windows::Win32::Foundation::E_UNEXPECTED {
                    return Ok(ResultadoOutput::NecesitaMasEntrada);
                }
                if err.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                    return Ok(ResultadoOutput::CambioDeStream);
                }
                if err.code() == MF_E_BUFFERTOOSMALL {
                    if self.mft_provides_samples || intentos >= MAX_REINTENTOS_BUFFER {
                        return Err(MambaError::Encoder {
                            detalle: "MF_E_BUFFERTOOSMALL persistente en ProcessOutput".to_owned(),
                        });
                    }
                    let nuevo = self.output_buffer_size.max(256 * 1024).saturating_mul(2);
                    warn!(
                        anterior = self.output_buffer_size,
                        nuevo,
                        "MF_E_BUFFERTOOSMALL en encoder hardware; ampliando buffer de salida"
                    );
                    self.output_buffer_size = nuevo;
                    continue;
                }
                return Err(MambaError::Encoder {
                    detalle: format!("ProcessOutput del encoder hardware falló: {err}"),
                });
            }

            let flags_status = out_buf.dwStatus;
            if flags_status != 0 {
                const FORMAT_CHANGE: u32 = MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE.0 as u32;
                const INCOMPLETE: u32 = MFT_OUTPUT_DATA_BUFFER_INCOMPLETE.0 as u32;
                const NO_SAMPLE: u32 = MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32;
                if flags_status & FORMAT_CHANGE != 0 {
                    return Ok(ResultadoOutput::CambioDeStream);
                }
                if flags_status & NO_SAMPLE != 0 {
                    return Ok(ResultadoOutput::SinCuadro);
                }
                if flags_status & INCOMPLETE != 0 {
                    return Err(MambaError::Encoder {
                        detalle: "ProcessOutput devolvió MFT_OUTPUT_DATA_BUFFER_INCOMPLETE"
                            .to_owned(),
                    });
                }
                return Err(MambaError::Encoder {
                    detalle: format!(
                        "ProcessOutput devolvió dwStatus desconocido: {flags_status:#x}"
                    ),
                });
            }

            let Some(sample) = sample_out else {
                return Ok(ResultadoOutput::SinCuadro);
            };

            // SAFETY: convierte todos los sub-buffers del `IMFSample` a un buffer contiguo.
            let contiguous =
                unsafe { sample.ConvertToContiguousBuffer() }.map_err(|e| MambaError::Encoder {
                    detalle: format!("ConvertToContiguousBuffer falló: {e}"),
                })?;

            let data = {
                let lock = MfBufferLockGuard::bloquear(&contiguous)?;
                lock.as_slice().to_vec()
            };

            if data.is_empty() {
                return Ok(ResultadoOutput::SinCuadro);
            }

            let fallback = self.metadatos_pendientes.front().copied();
            // SAFETY: lectura de atributos temporales y clean point sobre `IMFSample` válido.
            let tiempo_mf = unsafe { sample.GetSampleTime() };
            let duracion_mf = unsafe { sample.GetSampleDuration() };
            let clean_point = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) };

            let pts = match tiempo_mf {
                Ok(v) => Hns(v),
                Err(err) => {
                    if let Some(meta) = fallback {
                        warn!(error = %err, "IMFSample sin timestamp; usando PTS de entrada FIFO");
                        meta.pts
                    } else {
                        return Err(MambaError::Encoder {
                            detalle: format!("IMFSample sin timestamp y cola FIFO vacía: {err}"),
                        });
                    }
                }
            };
            let duration = match duracion_mf {
                Ok(v) if v > 0 => Hns(v),
                Ok(_) | Err(_) => {
                    let d = fallback
                        .map(|m| m.duration)
                        .unwrap_or_else(|| self.cfg.frame_duration_hns());
                    warn!("IMFSample sin duración válida; usando duración de configuración");
                    d
                }
            };
            let is_keyframe = match clean_point {
                Ok(v) => v != 0,
                Err(err) => {
                    debug!(error = %err, "IMFSample sin CleanPoint; detectando keyframe por bitstream");
                    false
                }
            } || es_keyframe_bitstream(self.cfg.codec, &data);

            if is_keyframe {
                // SAFETY: consulta el tipo de salida vigente para refrescar el header de
                // secuencia tras producir el primer cuadro (algunos drivers lo actualizan tarde).
                if let Ok(tipo_actual) = unsafe { self.transform.GetOutputCurrentType(0) }
                    && let Some(refresco) = leer_sequence_header(&tipo_actual)
                    && self.sequence_header.as_deref() != Some(refresco.as_slice())
                {
                    debug!("Header de secuencia del MFT actualizado tras el primer keyframe");
                    self.sequence_header = Some(refresco);
                }
            }
            // Si el bitstream ya trae los parameter sets, el muxer debe tomarlos de ahí:
            // algunos drivers emiten un SPS en banda con metadatos de color distintos al
            // blob `MF_MT_MPEG_SEQUENCE_HEADER` y provocaría un falso conflicto en caliente.
            let private_data =
                if is_keyframe && !bitstream_contiene_parameter_sets(self.cfg.codec, &data) {
                    self.sequence_header.clone()
                } else {
                    None
                };
            return Ok(ResultadoOutput::Paquete(EncodedVideoPacket {
                pts,
                dts: pts,
                duration: Hns(duration.raw().max(1)),
                is_keyframe,
                codec: self.cfg.codec,
                data,
                codec_private_data: private_data,
            }));
        }
    }

    fn renegociar_salida_tras_cambio(&mut self) -> Result<(), MambaError> {
        let mut ultimo_error = None;
        let mut tipo_elegido = None;
        for idx in 0..4u32 {
            // SAFETY: consulta tipos de salida disponibles tras `STREAM_CHANGE`.
            match unsafe { self.transform.GetOutputAvailableType(0, idx) } {
                Ok(t) => {
                    let subtype = unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.unwrap_or_default();
                    if subtype == codec_a_mf_subtype(self.cfg.codec) {
                        // SAFETY: configura el tipo de salida validado del MFT.
                        match unsafe { self.transform.SetOutputType(0, &t, 0) } {
                            Ok(()) => {
                                tipo_elegido = Some(t);
                                break;
                            }
                            Err(e) => ultimo_error = Some(e),
                        }
                    }
                }
                Err(e) => {
                    ultimo_error = Some(e);
                    break;
                }
            }
        }
        let new_type = tipo_elegido.ok_or_else(|| MambaError::Encoder {
            detalle: format!(
                "no se pudo renegociar salida tras STREAM_CHANGE: {}",
                ultimo_error
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "sin tipos compatibles".to_owned())
            ),
        })?;

        validar_tipo_salida(&new_type, self.cfg.codec)?;
        self.sequence_header = leer_sequence_header(&new_type);
        configurar_codec_api(&self.transform, &self.cfg)?;

        // Verificar que la entrada siga siendo compatible; si no, reaplicarla.
        let entrada_ok = unsafe { self.transform.GetInputCurrentType(0) }
            .ok()
            .and_then(|t| unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.ok())
            .is_some_and(|s| {
                if self.cfg.input_format == VideoPixelFormat::P010 {
                    s == MFVideoFormat_P010
                } else {
                    s == MFVideoFormat_NV12
                }
            });
        if !entrada_ok {
            let in_type = construir_input_media_type(&self.cfg)?;
            // SAFETY: reaplica el tipo de entrada NV12/P010 tras el cambio de formato.
            unsafe { self.transform.SetInputType(0, &in_type, 0) }.map_err(|e| {
                MambaError::Encoder {
                    detalle: format!("SetInputType tras STREAM_CHANGE falló: {e}"),
                }
            })?;
        }

        // SAFETY: consulta requisitos de muestra de salida tras renegociar.
        let out_info =
            unsafe { self.transform.GetOutputStreamInfo(0) }.map_err(|e| MambaError::Encoder {
                detalle: format!("GetOutputStreamInfo tras STREAM_CHANGE falló: {e}"),
            })?;
        self.mft_provides_samples =
            (out_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        self.output_buffer_size = out_info.cbSize;
        Ok(())
    }

    fn enviar_end_streaming(&mut self) {
        if !self.streaming_started {
            return;
        }
        // SAFETY: notifica al MFT el fin de la fase de streaming antes de liberarlo.
        if let Err(err) = unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0)
        } {
            warn!(error = %err, "NOTIFY_END_STREAMING falló en encoder hardware");
        }
        self.streaming_started = false;
    }
}

impl VideoEncoder for MfHardwareEncoder {
    type Surface = ID3D11Texture2D;

    fn info(&self) -> &EncoderInfo {
        &self.info
    }

    fn encode(
        &mut self,
        surface: &Self::Surface,
        pts: Hns,
        duration: Hns,
    ) -> Result<Vec<EncodedVideoPacket>, MambaError> {
        self.encode_con_lease(surface, Box::new(|| {}), pts, duration)
    }

    fn encode_con_lease(
        &mut self,
        surface: &Self::Surface,
        lease: GpuSurfaceLease,
        pts: Hns,
        duration: Hns,
    ) -> Result<Vec<EncodedVideoPacket>, MambaError> {
        let mut packets = Vec::new();
        self.esperar_need_input(&mut packets)?;

        // SAFETY: `MFCreateDXGISurfaceBuffer` envuelve la textura VRAM sin copiar bytes al CPU.
        let buffer = unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, surface, 0, false) }
            .map_err(|e| MambaError::Encoder {
                detalle: format!("MFCreateDXGISurfaceBuffer falló: {e}"),
            })?;

        // SAFETY: `MFCreateSample` crea un contenedor COM vacío para el buffer DXGI.
        let sample = unsafe { MFCreateSample() }.map_err(|e| MambaError::Encoder {
            detalle: format!("MFCreateSample falló: {e}"),
        })?;

        // SAFETY: adjunta el buffer VRAM y estampa marcas temporales exactas QPC/HNS.
        unsafe {
            sample.AddBuffer(&buffer).map_err(|e| MambaError::Encoder {
                detalle: format!("IMFSample::AddBuffer falló: {e}"),
            })?;
            sample
                .SetSampleTime(pts.raw())
                .map_err(|e| MambaError::Encoder {
                    detalle: format!("IMFSample::SetSampleTime falló: {e}"),
                })?;
            sample
                .SetSampleDuration(duration.raw().max(1))
                .map_err(|e| MambaError::Encoder {
                    detalle: format!("IMFSample::SetSampleDuration falló: {e}"),
                })?;
        }
        self.metadatos_pendientes
            .push_back(MetadatosEntrada { pts, duration });
        // El lease se retiene hasta que salga el paquete correspondiente o se cierre la sesión.
        self.leases_pendientes.push_back(lease);

        if let Err(err) = unsafe { self.transform.ProcessInput(0, &sample, 0) } {
            drop(self.leases_pendientes.pop_back());
            let _metadatos_descartados = self.metadatos_pendientes.pop_back();
            return Err(MambaError::Encoder {
                detalle: format!("IMFTransform::ProcessInput hardware falló: {err}"),
            });
        }

        self.pending_need_input = self.pending_need_input.saturating_sub(1);
        self.bombear_eventos_sin_espera(&mut packets)?;
        Ok(packets)
    }

    fn force_keyframe(&mut self) -> Result<(), MambaError> {
        let codec_api = self
            .transform
            .cast::<ICodecAPI>()
            .map_err(|e| MambaError::Encoder {
                detalle: format!("MFT no implementa ICodecAPI para forzar keyframe: {e}"),
            })?;
        let var = VARIANT::from(1u32);
        // SAFETY: `SetValue` recibe un VARIANT válido para el GUID de keyframe forzado.
        unsafe { codec_api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &var) }.map_err(|e| {
            MambaError::Encoder {
                detalle: format!("ICodecAPI::SetValue(ForceKeyFrame) falló: {e}"),
            }
        })
    }

    fn drain(&mut self) -> Result<Vec<EncodedVideoPacket>, MambaError> {
        let mut packets = Vec::new();
        if !self.streaming_started {
            return Ok(packets);
        }

        // SAFETY: notifica fin de flujo y ordena drenado completo de cuadros pendientes.
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)
                .map_err(|e| MambaError::Encoder {
                    detalle: format!("NOTIFY_END_OF_STREAM falló: {e}"),
                })?;
            self.transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                .map_err(|e| MambaError::Encoder {
                    detalle: format!("COMMAND_DRAIN falló: {e}"),
                })?;
        }

        let deadline = Instant::now() + self.drain_timeout;
        let mut drenado_completo = false;
        loop {
            if self.bombear_eventos_sin_espera(&mut packets)? {
                drenado_completo = true;
                break;
            }
            if Instant::now() >= deadline {
                warn!(
                    timeout_ms = self.drain_timeout.as_millis(),
                    "Timeout esperando METransformDrainComplete del Async MFT"
                );
                break;
            }
            thread::sleep(ESPERA_SONDEO);
        }
        if !drenado_completo {
            debug!("Drenado del MFT finalizado sin evento DrainComplete dentro del plazo");
        }
        self.enviar_end_streaming();
        self.leases_pendientes.clear();
        self.metadatos_pendientes.clear();
        Ok(packets)
    }
}

impl Drop for MfHardwareEncoder {
    fn drop(&mut self) {
        self.enviar_end_streaming();
        self.leases_pendientes.clear();
        self.metadatos_pendientes.clear();
    }
}

struct PartialEncoderInit {
    com: Option<ComGuard>,
    mf: Option<MfGuard>,
    transform: IMFTransform,
    event_gen: IMFMediaEventGenerator,
    cfg: VideoEncodingConfig,
    info: EncoderInfo,
    mft_provides_samples: bool,
    output_buffer_size: u32,
    sequence_header: Option<Vec<u8>>,
}

impl PartialEncoderInit {
    fn finalizar(self, manager: IMFDXGIDeviceManager) -> Result<MfHardwareEncoder, MambaError> {
        let com = self.com.ok_or_else(|| MambaError::Encoder {
            detalle: "guarda COM ausente al finalizar encoder".to_owned(),
        })?;
        let mf = self.mf.ok_or_else(|| MambaError::Encoder {
            detalle: "guarda MF ausente al finalizar encoder".to_owned(),
        })?;
        Ok(MfHardwareEncoder {
            _com: com,
            _mf: mf,
            _dxgi_manager: manager,
            transform: self.transform,
            event_gen: self.event_gen,
            cfg: self.cfg,
            info: self.info,
            mft_provides_samples: self.mft_provides_samples,
            output_buffer_size: self.output_buffer_size,
            pending_need_input: 0,
            sequence_header: self.sequence_header,
            streaming_started: true,
            leases_pendientes: VecDeque::new(),
            metadatos_pendientes: VecDeque::new(),
            event_timeout: TIMEOUT_EVENTOS_POR_DEFECTO,
            drain_timeout: TIMEOUT_DRENADO_POR_DEFECTO,
        })
    }
}

fn inicializar_mft(
    activate: &windows::Win32::Media::MediaFoundation::IMFActivate,
    manager: &IMFDXGIDeviceManager,
    cfg: &VideoEncodingConfig,
    info: EncoderInfo,
) -> Result<PartialEncoderInit, MambaError> {
    // SAFETY: `ActivateObject` instancia el `IMFTransform` hardware seleccionado.
    let transform: IMFTransform =
        unsafe { activate.ActivateObject() }.map_err(|e| MambaError::Encoder {
            detalle: format!("ActivateObject falló para '{}': {e}", info.name),
        })?;

    // SAFETY: lectura de atributos estándar de desbloqueo Async MFT.
    let attrs = unsafe { transform.GetAttributes() }.map_err(|e| MambaError::Encoder {
        detalle: format!("GetAttributes del MFT falló: {e}"),
    })?;
    let is_async =
        unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }.map_err(|e| MambaError::Encoder {
            detalle: format!("MFT no expone MF_TRANSFORM_ASYNC: {e}"),
        })?;
    if is_async != 0 {
        // SAFETY: escribe el atributo de desbloqueo Async MFT.
        unsafe { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }.map_err(|e| {
            MambaError::Encoder {
                detalle: format!("no se pudo desbloquear MF_TRANSFORM_ASYNC_UNLOCK: {e}"),
            }
        })?;
    }

    // Vincular IMFDXGIDeviceManager (habilita ingesta Zero-Copy de ID3D11Texture2D)
    // SAFETY: `manager.as_raw()` es un puntero `IUnknown*` válido mientras `manager` permanezca vivo.
    unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize) }
        .map_err(|e| MambaError::Encoder {
            detalle: format!("MFT_MESSAGE_SET_D3D_MANAGER falló en '{}': {e}", info.name),
        })?;

    // Configurar parámetros de codificación vía ICodecAPI (rate control, GOP, baja latencia)
    configurar_codec_api(&transform, cfg)?;

    // 1. Tipo de salida obligatorio primero
    let out_type = construir_output_media_type(cfg, true)?;
    // SAFETY: configura el formato comprimido de salida en el stream 0.
    let out_res = unsafe { transform.SetOutputType(0, &out_type, 0) };
    if let Err(err_estricto) = out_res {
        debug!(error = %err_estricto, "SetOutputType estricto rechazado; reintentando perfil compatible");
        let fallback_out = construir_output_media_type(cfg, false)?;
        // SAFETY: reintento sin restricción de perfil estricto para máxima compatibilidad de driver.
        unsafe { transform.SetOutputType(0, &fallback_out, 0) }.map_err(|e| {
            MambaError::Encoder {
                detalle: format!("SetOutputType falló para '{}': {e}", info.name),
            }
        })?;
    }
    // 2. Tipo de entrada (NV12 o P010). Debe fijarse antes de leer el header de
    // secuencia efectivo: el driver AMF recién emite el SPS definitivo tras esto.
    let in_type = construir_input_media_type(cfg)?;
    // SAFETY: configura el formato de entrada NV12/P010 en el stream 0.
    unsafe { transform.SetInputType(0, &in_type, 0) }.map_err(|e| MambaError::Encoder {
        detalle: format!("SetInputType NV12/P010 falló para '{}': {e}", info.name),
    })?;

    // SAFETY: consulta el tipo de salida efectivo para validar lo negociado.
    let current_out =
        unsafe { transform.GetOutputCurrentType(0) }.map_err(|e| MambaError::Encoder {
            detalle: format!("GetOutputCurrentType falló para '{}': {e}", info.name),
        })?;
    validar_tipo_salida(&current_out, cfg.codec)?;
    let sequence_header = leer_sequence_header(&current_out);

    // SAFETY: consulta requisitos de asignación de muestra de salida del MFT.
    let out_info =
        unsafe { transform.GetOutputStreamInfo(0) }.map_err(|e| MambaError::Encoder {
            detalle: format!("GetOutputStreamInfo falló: {e}"),
        })?;
    // Solo PROVIDES_SAMPLES permite pSample = NULL; CAN_PROVIDE_SAMPLES no garantiza eso.
    let mft_provides_samples =
        (out_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;

    let event_gen: IMFMediaEventGenerator = transform.cast().map_err(|e| MambaError::Encoder {
        detalle: format!(
            "el MFT '{}' no implementa IMFMediaEventGenerator: {e}",
            info.name
        ),
    })?;

    // SAFETY: inicia la fase de streaming del Async MFT.
    unsafe {
        transform
            .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
            .map_err(|e| MambaError::Encoder {
                detalle: format!("NOTIFY_BEGIN_STREAMING falló: {e}"),
            })?;
        transform
            .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
            .map_err(|e| MambaError::Encoder {
                detalle: format!("NOTIFY_START_OF_STREAM falló: {e}"),
            })?;
    }

    debug!(
        encoder = %info.name,
        codec = ?cfg.codec,
        width = cfg.width,
        height = cfg.height,
        fps = cfg.fps,
        gop_frames = cfg.gop_frame_count(),
        provides_samples = mft_provides_samples,
        input_format = ?cfg.input_format,
        "Encoder hardware Media Foundation Async MFT iniciado en modo Zero-Copy"
    );

    Ok(PartialEncoderInit {
        com: None,
        mf: None,
        transform,
        event_gen,
        cfg: cfg.clone(),
        info,
        mft_provides_samples,
        output_buffer_size: out_info.cbSize,
        sequence_header,
    })
}

fn validar_tipo_salida(
    media_type: &IMFMediaType,
    codec_esperado: VideoCodec,
) -> Result<(), MambaError> {
    // SAFETY: lectura de atributos estándar sobre un `IMFMediaType` válido.
    let major =
        unsafe { media_type.GetGUID(&MF_MT_MAJOR_TYPE) }.map_err(|e| MambaError::Encoder {
            detalle: format!("tipo de salida sin MF_MT_MAJOR_TYPE: {e}"),
        })?;
    if major != MFMediaType_Video {
        return Err(MambaError::Encoder {
            detalle: "el MFT negoció un major type que no es video".to_owned(),
        });
    }
    // SAFETY: lectura de subtipo sobre un `IMFMediaType` válido.
    let subtype =
        unsafe { media_type.GetGUID(&MF_MT_SUBTYPE) }.map_err(|e| MambaError::Encoder {
            detalle: format!("tipo de salida sin MF_MT_SUBTYPE: {e}"),
        })?;
    if subtype != codec_a_mf_subtype(codec_esperado) {
        return Err(MambaError::Encoder {
            detalle: format!(
                "el MFT negoció subtipo {:?} distinto del codec solicitado {codec_esperado:?}",
                subtype
            ),
        });
    }
    Ok(())
}

fn configurar_codec_api(
    transform: &IMFTransform,
    cfg: &VideoEncodingConfig,
) -> Result<(), MambaError> {
    let codec_api = transform
        .cast::<ICodecAPI>()
        .map_err(|e| MambaError::Encoder {
            detalle: format!("MFT no implementa ICodecAPI: {e}"),
        })?;

    let bitrate_bps = cfg.bitrate_kbps.raw().saturating_mul(1_000);
    let max_bitrate_bps = bitrate_bps.saturating_add(bitrate_bps / 2);

    let set_u32 = |guid: &windows::core::GUID, val: u32, nombre: &str| -> Result<(), String> {
        let var = VARIANT::from(val);
        // SAFETY: `ICodecAPI::SetValue` recibe una referencia válida a `VARIANT`.
        unsafe { codec_api.SetValue(guid, &var) }
            .map_err(|e| format!("{nombre}: SetValue({val}) falló: {e}"))
    };
    let set_bool = |guid: &windows::core::GUID, val: bool, nombre: &str| -> Result<(), String> {
        let var = VARIANT::from(val);
        // SAFETY: `ICodecAPI::SetValue` recibe una referencia válida a `VARIANT`.
        unsafe { codec_api.SetValue(guid, &var) }
            .map_err(|e| format!("{nombre}: SetValue({val}) falló: {e}"))
    };
    let verificar_u32 =
        |guid: &windows::core::GUID, esperado: u32, nombre: &str| -> Result<(), String> {
            // SAFETY: `GetValue` escribe un `VARIANT` propiedad del llamador.
            let var = unsafe { codec_api.GetValue(guid) }
                .map_err(|e| format!("{nombre}: GetValue falló: {e}"))?;
            let obtenido = leer_u32_variant(&var)
                .ok_or_else(|| format!("{nombre}: GetValue devolvió un VARIANT no entero"))?;
            if obtenido != esperado {
                return Err(format!(
                    "{nombre}: valor efectivo {obtenido} distinto del solicitado {esperado}"
                ));
            }
            Ok(())
        };

    match cfg.rate_control {
        RateControlMode::Cqp => {
            let modo = eAVEncCommonRateControlMode_Quality.0 as u32;
            set_u32(&CODECAPI_AVEncCommonRateControlMode, modo, "RateControl")
                .map_err(|e| MambaError::Encoder { detalle: e })?;
            let calidad = cqp_a_calidad_mf(cfg.cqp_level);
            set_u32(&CODECAPI_AVEncCommonQuality, calidad, "Quality")
                .map_err(|e| MambaError::Encoder { detalle: e })?;
            verificar_u32(&CODECAPI_AVEncCommonRateControlMode, modo, "RateControl")
                .map_err(|e| MambaError::Encoder { detalle: e })?;
            verificar_u32(&CODECAPI_AVEncCommonQuality, calidad, "Quality")
                .map_err(|e| MambaError::Encoder { detalle: e })?;
        }
        RateControlMode::Vbr => {
            let modo = eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32;
            set_u32(&CODECAPI_AVEncCommonRateControlMode, modo, "RateControl")
                .map_err(|e| MambaError::Encoder { detalle: e })?;
            set_u32(&CODECAPI_AVEncCommonMeanBitRate, bitrate_bps, "MeanBitRate")
                .map_err(|e| MambaError::Encoder { detalle: e })?;
            set_u32(
                &CODECAPI_AVEncCommonMaxBitRate,
                max_bitrate_bps,
                "MaxBitRate",
            )
            .map_err(|e| MambaError::Encoder { detalle: e })?;
            verificar_u32(&CODECAPI_AVEncCommonRateControlMode, modo, "RateControl")
                .map_err(|e| MambaError::Encoder { detalle: e })?;
        }
        RateControlMode::Cbr => {
            let modo = eAVEncCommonRateControlMode_CBR.0 as u32;
            set_u32(&CODECAPI_AVEncCommonRateControlMode, modo, "RateControl")
                .map_err(|e| MambaError::Encoder { detalle: e })?;
            set_u32(&CODECAPI_AVEncCommonMeanBitRate, bitrate_bps, "MeanBitRate")
                .map_err(|e| MambaError::Encoder { detalle: e })?;
            verificar_u32(&CODECAPI_AVEncCommonRateControlMode, modo, "RateControl")
                .map_err(|e| MambaError::Encoder { detalle: e })?;
        }
    }

    let gop = cfg.gop_frame_count().max(1);
    set_u32(&CODECAPI_AVEncMPVGOPSize, gop, "GOP")
        .map_err(|e| MambaError::Encoder { detalle: e })?;
    verificar_u32(&CODECAPI_AVEncMPVGOPSize, gop, "GOP")
        .map_err(|e| MambaError::Encoder { detalle: e })?;

    set_u32(&CODECAPI_AVEncMPVDefaultBPictureCount, 0, "BPictureCount")
        .map_err(|e| MambaError::Encoder { detalle: e })?;
    verificar_u32(&CODECAPI_AVEncMPVDefaultBPictureCount, 0, "BPictureCount")
        .map_err(|e| MambaError::Encoder { detalle: e })?;

    if let Err(err) = set_bool(&CODECAPI_AVLowLatencyMode, true, "LowLatency") {
        warn!(error = %err, "MFT no admitió LowLatencyMode; se continúa y se reporta");
    }
    if let Err(err) = set_u32(&CODECAPI_AVEncCommonQualityVsSpeed, 33, "QualityVsSpeed") {
        debug!(error = %err, "MFT no admitió QualityVsSpeed");
    }
    Ok(())
}

fn leer_u32_variant(var: &VARIANT) -> Option<u32> {
    // SAFETY: leemos la unión según la etiqueta `vt` que el MFT escribió en el VARIANT.
    let inner: &windows::Win32::System::Variant::VARIANT_0_0 = unsafe { &var.Anonymous.Anonymous };
    if inner.vt == VT_UI4 {
        Some(unsafe { inner.Anonymous.ulVal })
    } else if inner.vt == VT_I4 {
        u32::try_from(unsafe { inner.Anonymous.lVal }).ok()
    } else if inner.vt == VT_BOOL {
        Some(u32::from(unsafe { inner.Anonymous.boolVal.0 != 0 }))
    } else {
        None
    }
}

fn construir_output_media_type(
    cfg: &VideoEncodingConfig,
    con_perfil_estricto: bool,
) -> Result<IMFMediaType, MambaError> {
    // SAFETY: `MFCreateMediaType` crea un descriptor COM vacío válido.
    let media_type = unsafe { MFCreateMediaType() }.map_err(|e| MambaError::Encoder {
        detalle: format!("MFCreateMediaType (salida) falló: {e}"),
    })?;

    let frame_size = pack_u64(cfg.width, cfg.height);
    let frame_rate = pack_u64(cfg.fps, 1);
    let aspect = pack_u64(1, 1);
    let bitrate_bps = cfg.bitrate_kbps.raw().saturating_mul(1_000);
    let es_10bit = cfg.input_format == VideoPixelFormat::P010;

    // SAFETY: escritura de atributos estándar sobre un `IMFMediaType` válido.
    unsafe {
        media_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| MambaError::Encoder {
                detalle: format!("error seteando MF_MT_MAJOR_TYPE: {e}"),
            })?;
        media_type
            .SetGUID(&MF_MT_SUBTYPE, &codec_a_mf_subtype(cfg.codec))
            .map_err(|e| MambaError::Encoder {
                detalle: format!("error seteando MF_MT_SUBTYPE: {e}"),
            })?;
        media_type
            .SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)
            .map_err(|e| MambaError::Encoder {
                detalle: format!("error seteando MF_MT_AVG_BITRATE: {e}"),
            })?;
        media_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| MambaError::Encoder {
                detalle: format!("error seteando MF_MT_INTERLACE_MODE: {e}"),
            })?;
        media_type
            .SetUINT64(&MF_MT_FRAME_SIZE, frame_size)
            .map_err(|e| MambaError::Encoder {
                detalle: format!("error seteando MF_MT_FRAME_SIZE: {e}"),
            })?;
        media_type
            .SetUINT64(&MF_MT_FRAME_RATE, frame_rate)
            .map_err(|e| MambaError::Encoder {
                detalle: format!("error seteando MF_MT_FRAME_RATE: {e}"),
            })?;
    }
    if let Err(err) = unsafe { media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, aspect) } {
        warn!(error = %err, "No se pudo fijar MF_MT_PIXEL_ASPECT_RATIO en salida");
    }

    let perfil = match cfg.codec {
        VideoCodec::H264 => {
            if con_perfil_estricto {
                eAVEncH264VProfile_High.0 as u32
            } else {
                eAVEncH264VProfile_Main.0 as u32
            }
        }
        VideoCodec::Hevc => {
            if es_10bit {
                eAVEncH265VProfile_Main_420_10.0 as u32
            } else {
                eAVEncH265VProfile_Main_420_8.0 as u32
            }
        }
        VideoCodec::Av1 => {
            if es_10bit {
                eAVEncAV1VProfile_Main_420_10.0 as u32
            } else {
                eAVEncAV1VProfile_Main_420_8.0 as u32
            }
        }
    };
    if let Err(err) = unsafe { media_type.SetUINT32(&MF_MT_MPEG2_PROFILE, perfil) } {
        if cfg.codec == VideoCodec::H264 && con_perfil_estricto {
            warn!(error = %err, "No se pudo fijar perfil H.264 High; se intentará fallback");
        } else {
            return Err(MambaError::Encoder {
                detalle: format!("error fijando perfil de codec {:?}: {err}", cfg.codec),
            });
        }
    }

    // Metadatos de color alineados con el pixel shader/video processor: SDR BT.709 studio,
    // HDR P010 BT.2020/PQ studio. Si el MFT los ignora, el SPS emitido puede diferir del
    // header de secuencia; se registran advertencias sin abortar negociación.
    let (primaries, transfer, matrix) = if es_10bit {
        (
            MFVideoPrimaries_BT2020.0 as u32,
            MFVideoTransFunc_2084.0 as u32,
            MFVideoTransferMatrix_BT2020_10.0 as u32,
        )
    } else {
        (
            MFVideoPrimaries_BT709.0 as u32,
            MFVideoTransFunc_709.0 as u32,
            MFVideoTransferMatrix_BT709.0 as u32,
        )
    };
    // SAFETY: atributos estándar sobre `IMFMediaType` de salida válido.
    unsafe {
        if let Err(err) = media_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, primaries) {
            warn!(error = %err, "No se pudo fijar MF_MT_VIDEO_PRIMARIES en salida");
        }
        if let Err(err) = media_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, transfer) {
            warn!(error = %err, "No se pudo fijar MF_MT_TRANSFER_FUNCTION en salida");
        }
        if let Err(err) = media_type.SetUINT32(&MF_MT_YUV_MATRIX, matrix) {
            warn!(error = %err, "No se pudo fijar MF_MT_YUV_MATRIX en salida");
        }
        if let Err(err) =
            media_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)
        {
            warn!(error = %err, "No se pudo fijar MF_MT_VIDEO_NOMINAL_RANGE en salida");
        }
    }

    Ok(media_type)
}

fn construir_input_media_type(cfg: &VideoEncodingConfig) -> Result<IMFMediaType, MambaError> {
    // SAFETY: `MFCreateMediaType` crea un descriptor COM vacío válido.
    let media_type = unsafe { MFCreateMediaType() }.map_err(|e| MambaError::Encoder {
        detalle: format!("MFCreateMediaType (entrada) falló: {e}"),
    })?;

    let subtype = match cfg.input_format {
        VideoPixelFormat::P010 => MFVideoFormat_P010,
        _ => MFVideoFormat_NV12,
    };

    let frame_size = pack_u64(cfg.width, cfg.height);
    let frame_rate = pack_u64(cfg.fps, 1);

    // SAFETY: escritura de atributos estándar NV12/P010 sobre `IMFMediaType` válido.
    unsafe {
        media_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| MambaError::Encoder {
                detalle: format!("error seteando MF_MT_MAJOR_TYPE entrada: {e}"),
            })?;
        media_type
            .SetGUID(&MF_MT_SUBTYPE, &subtype)
            .map_err(|e| MambaError::Encoder {
                detalle: format!("error seteando MF_MT_SUBTYPE entrada: {e}"),
            })?;
        media_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| MambaError::Encoder {
                detalle: format!("error seteando MF_MT_INTERLACE_MODE entrada: {e}"),
            })?;
        media_type
            .SetUINT64(&MF_MT_FRAME_SIZE, frame_size)
            .map_err(|e| MambaError::Encoder {
                detalle: format!("error seteando MF_MT_FRAME_SIZE entrada: {e}"),
            })?;
        media_type
            .SetUINT64(&MF_MT_FRAME_RATE, frame_rate)
            .map_err(|e| MambaError::Encoder {
                detalle: format!("error seteando MF_MT_FRAME_RATE entrada: {e}"),
            })?;
    }

    Ok(media_type)
}

fn crear_sample_memoria(capacidad: u32) -> Result<IMFSample, MambaError> {
    // SAFETY: crea un `IMFSample` y un `IMFMediaBuffer` de salida en memoria para MFTs que lo requieren.
    unsafe {
        let sample = MFCreateSample().map_err(|e| MambaError::Encoder {
            detalle: format!("MFCreateSample (salida) falló: {e}"),
        })?;
        let buffer = MFCreateMemoryBuffer(capacidad).map_err(|e| MambaError::Encoder {
            detalle: format!("MFCreateMemoryBuffer falló: {e}"),
        })?;
        sample.AddBuffer(&buffer).map_err(|e| MambaError::Encoder {
            detalle: format!("AddBuffer (salida) falló: {e}"),
        })?;
        Ok(sample)
    }
}

fn inspeccionar_eventos_salida(events: &IMFCollection) {
    // SAFETY: `GetElementCount` sobre una colección COM válida.
    match unsafe { events.GetElementCount() } {
        Ok(0) => {}
        Ok(cantidad) => {
            debug!(cantidad, "MFT devolvió eventos adjuntos en pEvents");
            for idx in 0..cantidad.min(8) {
                // SAFETY: índice dentro del rango informado por `GetElementCount`.
                if let Err(err) = unsafe { events.GetElement(idx) } {
                    debug!(error = %err, idx, "No se pudo leer elemento de pEvents");
                }
            }
        }
        Err(err) => debug!(error = %err, "No se pudo contar elementos de pEvents"),
    }
}

fn leer_sequence_header(media_type: &IMFMediaType) -> Option<Vec<u8>> {
    // SAFETY: consulta longitud de `MF_MT_MPEG_SEQUENCE_HEADER` si el MFT lo expone.
    let len = unsafe { media_type.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) }.ok()? as usize;
    if len == 0 {
        return None;
    }
    let mut buf = vec![0u8; len];
    let mut read = 0u32;
    // SAFETY: `buf` tiene tamaño exacto `len`.
    unsafe { media_type.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, Some(&mut read)) }.ok()?;
    buf.truncate(read as usize);
    Some(buf)
}

fn es_keyframe_bitstream(codec: VideoCodec, data: &[u8]) -> bool {
    match codec {
        VideoCodec::H264 => es_keyframe_h264(data),
        VideoCodec::Hevc => es_keyframe_hevc(data),
        VideoCodec::Av1 => es_keyframe_av1(data),
    }
}

/// Detecta si el paquete trae en banda todos los parameter sets necesarios para el muxer.
fn bitstream_contiene_parameter_sets(codec: VideoCodec, data: &[u8]) -> bool {
    match codec {
        VideoCodec::H264 => {
            let mut sps = false;
            let mut pps = false;
            for nalu in iterar_nal_annexb(data) {
                if let Some(&first) = nalu.first() {
                    match first & 0x1F {
                        7 => sps = true,
                        8 => pps = true,
                        _ => {}
                    }
                }
            }
            sps && pps
        }
        VideoCodec::Hevc => {
            let mut vps = false;
            let mut sps = false;
            let mut pps = false;
            for nalu in iterar_nal_annexb(data) {
                if nalu.len() >= 2 {
                    match (nalu[0] >> 1) & 0x3F {
                        32 => vps = true,
                        33 => sps = true,
                        34 => pps = true,
                        _ => {}
                    }
                }
            }
            vps && sps && pps
        }
        VideoCodec::Av1 => {
            let mut i = 0usize;
            while i < data.len() {
                let header = data[i];
                i += 1;
                let obu_type = (header >> 3) & 0x0F;
                let has_size = (header & 0x02) != 0;
                let mut size = 0usize;
                if has_size {
                    let mut shift = 0u32;
                    loop {
                        if i >= data.len() {
                            return false;
                        }
                        let b = data[i];
                        i += 1;
                        size |= usize::from(b & 0x7F) << shift;
                        if (b & 0x80) == 0 {
                            break;
                        }
                        shift += 7;
                        if shift > 28 {
                            return false;
                        }
                    }
                } else {
                    size = data.len().saturating_sub(i);
                }
                if i + size > data.len() {
                    return false;
                }
                if obu_type == 1 {
                    return true;
                }
                i += size;
            }
            false
        }
    }
}

fn iterar_nal_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut nalus = Vec::new();
    let mut i = 0usize;
    let mut inicio = None;
    while i + 2 < data.len() {
        let start3 = data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1;
        let start4 = i + 3 < data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1;
        let len = if start4 {
            4
        } else if start3 {
            3
        } else {
            i += 1;
            continue;
        };
        if let Some(ini) = inicio {
            nalus.push(&data[ini..i]);
        }
        i += len;
        inicio = Some(i);
    }
    if let Some(ini) = inicio
        && ini < data.len()
    {
        nalus.push(&data[ini..]);
    }
    nalus
}

fn es_keyframe_h264(data: &[u8]) -> bool {
    let nalus = iterar_nal_annexb(data);
    if !nalus.is_empty() {
        return nalus.iter().any(|n| !n.is_empty() && (n[0] & 0x1F) == 5);
    }
    // AVCC: prefijo de longitud de 4 bytes.
    if data.len() >= 5 {
        let len = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        if len > 0 && 4 + len <= data.len() {
            return (data[4] & 0x1F) == 5;
        }
    }
    false
}

fn es_keyframe_hevc(data: &[u8]) -> bool {
    let nalus = iterar_nal_annexb(data);
    nalus.iter().any(|n| {
        if n.len() < 2 {
            return false;
        }
        let tipo = (n[0] >> 1) & 0x3F;
        (16..=21).contains(&tipo)
    })
}

fn es_keyframe_av1(data: &[u8]) -> bool {
    let mut i = 0usize;
    while i < data.len() {
        let header = data[i];
        i += 1;
        let obu_type = (header >> 3) & 0x0F;
        let has_size = (header & 0x02) != 0;
        let mut size = 0usize;
        if has_size {
            let mut leido = 0usize;
            let mut shift = 0u32;
            loop {
                if i >= data.len() || leido > 7 {
                    return false;
                }
                let b = data[i];
                i += 1;
                leido += 1;
                size |= usize::from(b & 0x7F) << shift;
                if (b & 0x80) == 0 {
                    break;
                }
                shift += 7;
            }
        } else {
            size = data.len().saturating_sub(i);
        }
        if i + size > data.len() {
            return false;
        }
        let payload = &data[i..i + size];
        if (obu_type == 3 || obu_type == 6) && !payload.is_empty() {
            let b = payload[0];
            let show_existing = (b >> 7) & 1;
            let frame_type = (b >> 5) & 0x03;
            if show_existing == 0 && frame_type == 0 {
                return true;
            }
        }
        i += size;
    }
    false
}

#[must_use]
const fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detecta_keyframe_av1_por_frame_header_no_por_sequence_header() {
        // Sequence header + inter frame: NO debe considerarse keyframe.
        let inter = [0x0A, 0x02, 0x00, 0x00, 0x32, 0x01, 0x40];
        assert!(!es_keyframe_av1(&inter));
        // Sequence header + OBU_FRAME con frame_type=KEY_FRAME (0b0_00...) .
        let key = [0x0A, 0x02, 0x00, 0x00, 0x32, 0x01, 0x00];
        assert!(es_keyframe_av1(&key));
    }

    #[test]
    fn detecta_keyframes_h264_y_hevc_en_annex_b() {
        let h264_idr = [0, 0, 0, 1, 0x65, 0x88];
        assert!(es_keyframe_h264(&h264_idr));
        let h264_p = [0, 0, 0, 1, 0x41, 0x9A];
        assert!(!es_keyframe_h264(&h264_p));
        let hevc_idr = [0, 0, 0, 1, 0x26, 0x01];
        assert!(es_keyframe_hevc(&hevc_idr));
        let hevc_trail = [0, 0, 0, 1, 0x02, 0x01];
        assert!(!es_keyframe_hevc(&hevc_trail));
    }

    #[test]
    fn lee_enteros_desde_variant() {
        let ui = VARIANT::from(42u32);
        assert_eq!(leer_u32_variant(&ui), Some(42));
        let b = VARIANT::from(true);
        assert_eq!(leer_u32_variant(&b), Some(1));
    }
}
