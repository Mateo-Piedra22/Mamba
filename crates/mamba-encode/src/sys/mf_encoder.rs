//! Codificador de video por hardware **Media Foundation Async MFT** con ingesta directa
//! `ID3D11Texture2D` vía `IMFDXGIDeviceManager` (NVIDIA NVENC, AMD AMF, Intel QSV).
//!
//! Cero copias staging GPU→CPU: las texturas NV12/P010 entran directamente desde VRAM al MFT
//! mediante `MFCreateDXGISurfaceBuffer`; únicamente los paquetes NAL/OBU ya comprimidos (pocos KB)
//! se copian a RAM para el muxer `fMP4`.

use std::mem::ManuallyDrop;

use mamba_common::config::{RateControlMode, VideoCodec};
use mamba_common::error::MambaError;
use mamba_common::media::{EncodedVideoPacket, EncoderInfo, VideoEncodingConfig, VideoPixelFormat};
use mamba_common::types::Hns;
use tracing::{debug, warn};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQuality,
    CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize, CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform,
    MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, METransformDrainComplete, METransformHaveOutput,
    METransformNeedInput, MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK, MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video,
    MFSampleExtension_CleanPoint, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoFormat_NV12, MFVideoFormat_P010,
    MFVideoInterlace_Progressive, eAVEncCommonRateControlMode_CBR,
    eAVEncCommonRateControlMode_Quality, eAVEncCommonRateControlMode_UnconstrainedVBR,
    eAVEncH264VProfile_High, eAVEncH264VProfile_Main,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::Interface;

use crate::sys::detect::{codec_a_mf_subtype, enumerar_activadores_hw};
use crate::sys::guards::{ComGuard, MfBufferLockGuard, MfGuard};
use crate::{VideoEncoder, cqp_a_calidad_mf};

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
}

impl MfHardwareEncoder {
    /// Crea y configura el primer encoder hardware disponible para `cfg.codec`
    /// conectado en modo Zero-Copy al `d3d11_device` compartido.
    pub fn crear(
        d3d11_device: &ID3D11Device,
        cfg: VideoEncodingConfig,
    ) -> Result<Self, MambaError> {
        cfg.validar()?;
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

        let mut ultimo_error = String::new();
        for (info, activate) in candidatos {
            match inicializar_mft(&activate, &manager, &cfg, info.clone()) {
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

        Err(MambaError::Encoder {
            detalle: format!(
                "ningún codificador hardware aceptó {:?} {}x{}@{} FPS: {}",
                cfg.codec, cfg.width, cfg.height, cfg.fps, ultimo_error
            ),
        })
    }

    fn bombear_eventos_sin_espera(
        &mut self,
        out_packets: &mut Vec<EncodedVideoPacket>,
    ) -> Result<(), MambaError> {
        loop {
            // SAFETY: lectura no bloqueante de eventos pendientes del Async MFT.
            match unsafe { self.event_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(ev) => {
                    // SAFETY: `GetType` lee el identificador numérico `MediaEventType`.
                    let ev_type = unsafe { ev.GetType() }.map_err(|e| MambaError::Encoder {
                        detalle: format!("error leyendo tipo de evento MFT: {e}"),
                    })?;
                    self.manejar_evento(ev_type, out_packets)?;
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(e) => {
                    return Err(MambaError::Encoder {
                        detalle: format!("error en GetEvent(NO_WAIT) del Async MFT: {e}"),
                    });
                }
            }
        }
        Ok(())
    }

    fn esperar_need_input(
        &mut self,
        out_packets: &mut Vec<EncodedVideoPacket>,
    ) -> Result<(), MambaError> {
        self.bombear_eventos_sin_espera(out_packets)?;
        while self.pending_need_input == 0 {
            // SAFETY: espera bloqueante acotada por el MFT hardware hasta pedir entrada o emitir salida.
            let ev = unsafe {
                self.event_gen
                    .GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))
            }
            .map_err(|e| MambaError::Encoder {
                detalle: format!("error esperando METransformNeedInput del Async MFT: {e}"),
            })?;
            // SAFETY: lectura segura del tipo de evento COM válido.
            let ev_type = unsafe { ev.GetType() }.map_err(|e| MambaError::Encoder {
                detalle: format!("error leyendo tipo de evento MFT: {e}"),
            })?;
            self.manejar_evento(ev_type, out_packets)?;
        }
        Ok(())
    }

    fn manejar_evento(
        &mut self,
        ev_type: u32,
        out_packets: &mut Vec<EncodedVideoPacket>,
    ) -> Result<(), MambaError> {
        if ev_type == METransformNeedInput.0 as u32 {
            self.pending_need_input = self.pending_need_input.saturating_add(1);
        } else if ev_type == METransformHaveOutput.0 as u32 {
            if let Some(pkt) = self.recolectar_salida()? {
                out_packets.push(pkt);
            }
        }
        Ok(())
    }

    fn recolectar_salida(&mut self) -> Result<Option<EncodedVideoPacket>, MambaError> {
        let sample_opt = if self.mft_provides_samples {
            None
        } else {
            let sample = crear_sample_memoria(self.output_buffer_size.max(256 * 1024))?;
            Some(sample)
        };

        let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(sample_opt),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0u32;

        // SAFETY: `buffers` contiene un `MFT_OUTPUT_DATA_BUFFER` válido; liberamos explícitamente
        // los `ManuallyDrop` tras la llamada sin importar el resultado.
        let res = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };

        let [mut out_buf] = buffers;
        // SAFETY: tomamos propiedad del `Option<IMFSample>` y soltamos `pEvents` inmediatamente.
        let sample_out = unsafe { ManuallyDrop::take(&mut out_buf.pSample) };
        // SAFETY: `pEvents` fue inicializado por nosotros o por `ProcessOutput`.
        let _events = unsafe { ManuallyDrop::take(&mut out_buf.pEvents) };

        match res {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                self.renegociar_salida_tras_cambio()?;
                return Ok(None);
            }
            Err(e) => {
                return Err(MambaError::Encoder {
                    detalle: format!("ProcessOutput del encoder hardware falló: {e}"),
                });
            }
        }

        let Some(sample) = sample_out else {
            return Ok(None);
        };

        // SAFETY: convierte todos los sub-buffers del `IMFSample` a un buffer contiguo de salida.
        let contiguous =
            unsafe { sample.ConvertToContiguousBuffer() }.map_err(|e| MambaError::Encoder {
                detalle: format!("ConvertToContiguousBuffer falló: {e}"),
            })?;

        let lock = MfBufferLockGuard::bloquear(&contiguous)?;
        let data = lock.as_slice().to_vec();
        drop(lock);

        if data.is_empty() {
            return Ok(None);
        }

        // SAFETY: lectura de atributos temporales y clean point sobre `IMFSample` válido.
        let pts_raw = unsafe { sample.GetSampleTime() }.unwrap_or(0);
        // SAFETY: lectura de duración de muestra sobre `IMFSample` válido.
        let dur_raw = unsafe { sample.GetSampleDuration() }
            .unwrap_or_else(|_| self.cfg.frame_duration_hns().raw());
        // SAFETY: lectura de bandera `MFSampleExtension_CleanPoint` (Keyframe IDR).
        let is_keyframe = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }
            .map(|v| v != 0)
            .unwrap_or(false);

        let pts = Hns(pts_raw);
        let duration = Hns(dur_raw.max(1));

        Ok(Some(EncodedVideoPacket {
            pts,
            dts: pts,
            duration,
            is_keyframe,
            codec: self.cfg.codec,
            data,
            codec_private_data: if is_keyframe {
                self.sequence_header.clone()
            } else {
                None
            },
        }))
    }

    fn renegociar_salida_tras_cambio(&mut self) -> Result<(), MambaError> {
        // SAFETY: consulta el nuevo tipo de salida propuesto por el MFT tras `STREAM_CHANGE`.
        let new_type = unsafe { self.transform.GetOutputAvailableType(0, 0) }.map_err(|e| {
            MambaError::Encoder {
                detalle: format!("GetOutputAvailableType tras STREAM_CHANGE falló: {e}"),
            }
        })?;
        // SAFETY: aplica el tipo de salida renegociado.
        unsafe { self.transform.SetOutputType(0, &new_type, 0) }.map_err(|e| {
            MambaError::Encoder {
                detalle: format!("SetOutputType tras STREAM_CHANGE falló: {e}"),
            }
        })?;
        self.sequence_header = leer_sequence_header(&new_type);
        // SAFETY: `self.transform` es un `IMFTransform` válido con stream de salida 0 configurado.
        if let Ok(out_info) = unsafe { self.transform.GetOutputStreamInfo(0) } {
            let provides = (out_info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32)
                != 0;
            self.mft_provides_samples = provides;
            self.output_buffer_size = out_info.cbSize;
        }
        Ok(())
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
            self.transform
                .ProcessInput(0, &sample, 0)
                .map_err(|e| MambaError::Encoder {
                    detalle: format!("IMFTransform::ProcessInput hardware falló: {e}"),
                })?;
        }

        self.pending_need_input = self.pending_need_input.saturating_sub(1);
        self.bombear_eventos_sin_espera(&mut packets)?;
        Ok(packets)
    }

    fn drain(&mut self) -> Result<Vec<EncodedVideoPacket>, MambaError> {
        let mut packets = Vec::new();
        if !self.streaming_started {
            return Ok(packets);
        }

        // SAFETY: notifica fin de flujo y ordena drenado completo de cuadros pendientes en GPU.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }

        // Drenamos hasta recibir `METransformDrainComplete` (límite de seguridad 256 eventos)
        for _ in 0..256 {
            // SAFETY: espera eventos finales de drenado del Async MFT.
            let Ok(ev) = (unsafe {
                self.event_gen
                    .GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))
            }) else {
                break;
            };
            // SAFETY: `ev` es una instancia válida de `IMFMediaEvent` devuelta por `GetEvent`.
            let Ok(ev_type) = (unsafe { ev.GetType() }) else {
                break;
            };
            if ev_type == METransformDrainComplete.0 as u32 {
                break;
            }
            if ev_type == METransformHaveOutput.0 as u32
                && let Some(pkt) = self.recolectar_salida()?
            {
                packets.push(pkt);
            }
        }
        self.streaming_started = false;
        Ok(packets)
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

    // Desbloquear Async MFT (obligatorio en todos los encoders hardware D3D11)
    // SAFETY: lectura y escritura de atributos estándar de desbloqueo Async MFT.
    if let Ok(attrs) = unsafe { transform.GetAttributes() } {
        let is_async = unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0);
        if is_async != 0 {
            unsafe { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }.map_err(|e| {
                MambaError::Encoder {
                    detalle: format!("no se pudo desbloquear MF_TRANSFORM_ASYNC_UNLOCK: {e}"),
                }
            })?;
        }
    }

    // Vincular IMFDXGIDeviceManager (habilita ingesta Zero-Copy de ID3D11Texture2D)
    // SAFETY: `manager.as_raw()` es un puntero `IUnknown*` válido mientras `manager` permanezca vivo.
    unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize) }
        .map_err(|e| MambaError::Encoder {
            detalle: format!("MFT_MESSAGE_SET_D3D_MANAGER falló en '{}': {e}", info.name),
        })?;

    // Configurar parámetros de codificación vía ICodecAPI (rate control, GOP, baja latencia)
    configurar_codec_api(&transform, cfg);

    // 1. Tipo de salida obligatorio primero
    let out_type = construir_output_media_type(cfg, true)?;
    // SAFETY: configura el formato comprimido de salida en el stream 0.
    let out_res = unsafe { transform.SetOutputType(0, &out_type, 0) };
    if out_res.is_err() {
        let fallback_out = construir_output_media_type(cfg, false)?;
        // SAFETY: reintento sin restricción de perfil estricto para máxima compatibilidad de driver.
        unsafe { transform.SetOutputType(0, &fallback_out, 0) }.map_err(|e| {
            MambaError::Encoder {
                detalle: format!("SetOutputType falló para '{}': {e}", info.name),
            }
        })?;
    }

    // 2. Tipo de entrada (NV12 o P010)
    let in_type = construir_input_media_type(cfg)?;
    // SAFETY: configura el formato de entrada NV12/P010 en el stream 0.
    unsafe { transform.SetInputType(0, &in_type, 0) }.map_err(|e| MambaError::Encoder {
        detalle: format!("SetInputType NV12/P010 falló para '{}': {e}", info.name),
    })?;

    // SAFETY: consulta el tipo de salida actual sobre `transform` con stream 0 ya configurado.
    let sequence_header = unsafe { transform.GetOutputCurrentType(0) }
        .ok()
        .and_then(|t| leer_sequence_header(&t));

    // SAFETY: consulta requisitos de asignación de muestra de salida del MFT.
    let out_info =
        unsafe { transform.GetOutputStreamInfo(0) }.map_err(|e| MambaError::Encoder {
            detalle: format!("GetOutputStreamInfo falló: {e}"),
        })?;
    let mft_provides_samples = (out_info.dwFlags
        & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32)
        != 0;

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
        mft_provides_samples,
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

fn configurar_codec_api(transform: &IMFTransform, cfg: &VideoEncodingConfig) {
    let Ok(codec_api) = transform.cast::<ICodecAPI>() else {
        return;
    };

    let bitrate_bps = cfg.bitrate_kbps.raw().saturating_mul(1_000);
    let max_bitrate_bps = bitrate_bps.saturating_add(bitrate_bps / 2);

    let set_u32 = |guid: &windows::core::GUID, val: u32| {
        let var = VARIANT::from(val);
        // SAFETY: `ICodecAPI::SetValue` recibe una referencia válida a `VARIANT`.
        let _ = unsafe { codec_api.SetValue(guid, &var) };
    };
    let set_bool = |guid: &windows::core::GUID, val: bool| {
        let var = VARIANT::from(val);
        // SAFETY: `ICodecAPI::SetValue` recibe una referencia válida a `VARIANT`.
        let _ = unsafe { codec_api.SetValue(guid, &var) };
    };

    match cfg.rate_control {
        RateControlMode::Cqp => {
            set_u32(
                &CODECAPI_AVEncCommonRateControlMode,
                eAVEncCommonRateControlMode_Quality.0 as u32,
            );
            set_u32(
                &CODECAPI_AVEncCommonQuality,
                cqp_a_calidad_mf(cfg.cqp_level),
            );
        }
        RateControlMode::Vbr => {
            set_u32(
                &CODECAPI_AVEncCommonRateControlMode,
                eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32,
            );
            set_u32(&CODECAPI_AVEncCommonMeanBitRate, bitrate_bps);
            set_u32(&CODECAPI_AVEncCommonMaxBitRate, max_bitrate_bps);
        }
        RateControlMode::Cbr => {
            set_u32(
                &CODECAPI_AVEncCommonRateControlMode,
                eAVEncCommonRateControlMode_CBR.0 as u32,
            );
            set_u32(&CODECAPI_AVEncCommonMeanBitRate, bitrate_bps);
        }
    }

    set_bool(&CODECAPI_AVLowLatencyMode, true);
    set_u32(&CODECAPI_AVEncMPVGOPSize, cfg.gop_frame_count().max(1));
    set_u32(&CODECAPI_AVEncMPVDefaultBPictureCount, 0);
    set_u32(&CODECAPI_AVEncCommonQualityVsSpeed, 33);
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
        let _ = media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, aspect);

        if cfg.codec == VideoCodec::H264 {
            let profile = if con_perfil_estricto {
                eAVEncH264VProfile_High.0 as u32
            } else {
                eAVEncH264VProfile_Main.0 as u32
            };
            let _ = media_type.SetUINT32(&MF_MT_MPEG2_PROFILE, profile);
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

#[must_use]
const fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}
