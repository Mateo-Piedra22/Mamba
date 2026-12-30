//! Tipos de dominio compartidos para el pipeline de video Zero-Copy GPU y contenedor `fMP4`.
//!
//! Este módulo permanece 100 % libre de `unsafe` y sin dependencias Win32/COM para preservar
//! la arquitectura hexagonal y el grafo acíclico de crates (`DAG`):
//! `mamba-capture`, `mamba-encode` y `mamba-mux` solo dependen de `mamba-common`.

use serde::{Deserialize, Serialize};

use crate::config::{RateControlMode, VideoCodec, VideoConfig};
use crate::constants::HNS_PER_SECOND;
use crate::error::MambaError;
use crate::types::{BitrateKbps, Hns, Milliseconds};

/// Tasas de cuadros por segundo oficiales soportadas por el pipeline hardware de Mamba.
pub const SUPPORTED_VIDEO_FPS: [u32; 6] = [30, 60, 90, 120, 144, 240];

/// Intervalo GOP / Keyframe IDR por defecto en segundos (alineado a fragmentos `fMP4 <= 2 s`).
pub const DEFAULT_GOP_SECS: u32 = 2;

/// Tamaño mínimo permitido del pool fijo de texturas NV12/P010 en VRAM.
pub const MIN_GPU_TEXTURE_POOL_SIZE: usize = 4;

/// Tamaño máximo permitido del pool fijo de texturas NV12/P010 en VRAM.
pub const MAX_GPU_TEXTURE_POOL_SIZE: usize = 6;

/// Tamaño por defecto del pool fijo de texturas NV12/P010 en VRAM (cero alocaciones por frame).
pub const DEFAULT_GPU_TEXTURE_POOL_SIZE: usize = 5;

/// Formato de píxel de una superficie de video en GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VideoPixelFormat {
    /// Superficie SDR de 8 bits por canal entregada por WGC / DXGI (`DXGI_FORMAT_B8G8R8A8_UNORM`).
    Bgra8,
    /// Superficie HDR de punto flotante (`DXGI_FORMAT_R16G16B16A16_FLOAT`).
    Rgba16Float,
    /// Plano YUV 4:2:0 de 8 bits para ingesta directa del encoder hardware (`DXGI_FORMAT_NV12`).
    #[default]
    Nv12,
    /// Plano YUV 4:2:0 de 10 bits para grabación HDR nativa (`DXGI_FORMAT_P010`).
    P010,
}

/// Tipo de origen capturable enumerado en Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureTargetKind {
    /// Monitor físico o pantalla completa.
    Monitor,
    /// Ventana individual (juego FiveM, aplicación, etc.).
    Window,
}

/// Descriptor portable de un monitor o ventana disponible para captura.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureTarget {
    /// Identificador estable para IPC (ej. `"monitor:0"` o `"window:00000000000102a4"`).
    pub id: String,
    /// Tipo de origen (`monitor` o `window`).
    pub kind: CaptureTargetKind,
    /// Nombre visible para el usuario en español / título de ventana.
    pub title: String,
    /// Nombre del ejecutable asociado (solo para ventanas cuando está disponible).
    pub exe_name: Option<String>,
    /// Ancho nativo actual en píxeles.
    pub width: u32,
    /// Alto nativo actual en píxeles.
    pub height: u32,
    /// Marca si es el monitor principal del sistema.
    pub is_primary: bool,
    /// Handle nativo Win32 opaco (`HMONITOR` o `HWND`) codificado como entero sin signo.
    pub handle_raw: u64,
}

/// Backend de captura de video utilizado en una sesión.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CaptureBackendKind {
    /// Windows Graphics Capture (primario: soporta ventana/monitor y `IsBorderRequired(false)`).
    #[default]
    Wgc,
    /// DXGI Desktop Duplication (fallback con manejo de `ACCESS_LOST` y `dirty rects`).
    DxgiDesktopDuplication,
    /// Fuente sintética en memoria para pruebas deterministas en CI sin GPU física.
    Fake,
}

/// Fabricante o motor de codificación de video por hardware detectado.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GpuVendor {
    /// Codificador hardware NVIDIA NVENC.
    NvidiaNvenc,
    /// Codificador hardware AMD AMF / VCN.
    AmdAmf,
    /// Codificador hardware Intel Quick Sync Video (QSV).
    IntelQsv,
    /// Otro codificador hardware MFT certificado por Media Foundation.
    #[default]
    HardwareGenerico,
    /// Codificador simulado determinista para tests en CI.
    Fake,
}

impl GpuVendor {
    /// Etiqueta corta legible para mostrar en la interfaz y telemetría.
    #[must_use]
    pub const fn etiqueta(self) -> &'static str {
        match self {
            Self::NvidiaNvenc => "NVIDIA NVENC",
            Self::AmdAmf => "AMD AMF",
            Self::IntelQsv => "Intel QSV",
            Self::HardwareGenerico => "GPU Hardware MFT",
            Self::Fake => "Simulador CI",
        }
    }
}

/// Capacidad de encoder hardware detectada en el sistema vía Media Foundation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncoderInfo {
    /// Fabricante del encoder hardware.
    pub vendor: GpuVendor,
    /// Nombre amigable reportado por el driver / MFT.
    pub name: String,
    /// Codec soportado por esta instancia MFT.
    pub codec: VideoCodec,
    /// Indica si corre sobre hardware dedicado (GPU) vía `IMFDXGIDeviceManager`.
    pub supports_hardware: bool,
    /// Identificador LUID del adaptador DXGI cuando el driver lo expone.
    pub adapter_luid: Option<u64>,
}

/// Contrato de liberación diferida de una superficie GPU prestada al encoder.
///
/// Permite que el encoder asíncrono retenga el slot del pool de VRAM hasta que el MFT
/// terminó de leer la textura, sin acoplar `mamba-encode` con `mamba-capture`.
pub type GpuSurfaceLease = Box<dyn FnOnce() + Send + 'static>;

/// Decisión única de formato efectivo de captura/codificación (SSOT captura ↔ encoder).
///
/// Deriva el formato real de VRAM a partir de si la fuente es HDR verdadero, el codec
/// elegido y el toggle `hdr_to_sdr`. Una fuente SDR nunca solicita `P010`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureFormatDecision {
    /// La fuente entrega realmente HDR (requiere textura `RGBA16F` en WGC).
    pub source_hdr: bool,
    /// El pipeline debe aplicar tone-mapping HDR→SDR en GPU antes del `VideoProcessor`.
    pub tone_map_to_sdr: bool,
    /// Formato de píxel real de la superficie en VRAM.
    pub output_format: VideoPixelFormat,
}

impl CaptureFormatDecision {
    /// Decide formato y tone-mapping para la combinación fuente/codec/configuración.
    ///
    /// - SDR: siempre `NV12`, sin tone-mapping.
    /// - HDR + `hdr_to_sdr` o codec 8-bit (H.264): tone-mapping obligatorio a `NV12`.
    /// - HDR + HEVC/AV1 + `hdr_to_sdr = false`: salida nativa `P010` de 10 bits.
    #[must_use]
    pub const fn decidir(source_hdr: bool, codec: VideoCodec, hdr_to_sdr: bool) -> Self {
        if !source_hdr {
            return Self {
                source_hdr: false,
                tone_map_to_sdr: false,
                output_format: VideoPixelFormat::Nv12,
            };
        }
        let codec_admite_10bits = matches!(codec, VideoCodec::Hevc | VideoCodec::Av1);
        if hdr_to_sdr || !codec_admite_10bits {
            Self {
                source_hdr: true,
                tone_map_to_sdr: true,
                output_format: VideoPixelFormat::Nv12,
            }
        } else {
            Self {
                source_hdr: true,
                tone_map_to_sdr: false,
                output_format: VideoPixelFormat::P010,
            }
        }
    }
}

/// Configuración completa de codificación de video para una sesión de grabación.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoEncodingConfig {
    /// Ancho de salida codificado (múltiplo par).
    pub width: u32,
    /// Alto de salida codificado (múltiplo par).
    pub height: u32,
    /// Cuadros por segundo objetivo (`30`, `60`, `90`, `120`, `144`, `240`).
    pub fps: u32,
    /// Codec de salida (`h264`, `hevc`, `av1`).
    pub codec: VideoCodec,
    /// Control de tasa (`cqp`, `vbr`, `cbr`).
    pub rate_control: RateControlMode,
    /// Cuantización CQP (`14..=32`, menor = mayor calidad).
    pub cqp_level: u8,
    /// Bitrate objetivo en kbps (VBR/CBR y estimación inicial).
    pub bitrate_kbps: BitrateKbps,
    /// Intervalo máximo entre Keyframes IDR en segundos (`1..=10`, default `2`).
    pub gop_secs: u32,
    /// Formato de superficie de entrada en VRAM (`Nv12` o `P010`).
    pub input_format: VideoPixelFormat,
}

impl VideoEncodingConfig {
    /// Construye la configuración de codificación desde el [`VideoConfig`] persistido.
    #[must_use]
    pub fn desde_video_config(cfg: &VideoConfig) -> Self {
        Self {
            width: normalizar_dimension_par(cfg.width),
            height: normalizar_dimension_par(cfg.height),
            fps: cfg.fps,
            codec: cfg.codec,
            rate_control: cfg.rate_control,
            cqp_level: cfg.cqp_level,
            bitrate_kbps: cfg.bitrate_kbps,
            gop_secs: cfg.gop_secs,
            // Sin detección real de fuente HDR el formato base es NV12; el pipeline lo
            // sincroniza con `CaptureSessionConfig::output_pixel_format()`.
            input_format: CaptureFormatDecision::decidir(false, cfg.codec, cfg.hdr_to_sdr)
                .output_format,
        }
    }

    /// Valida invariantes de resolución, FPS soportados, CQP y GOP.
    pub fn validar(&self) -> Result<(), MambaError> {
        if self.width < 16
            || self.height < 16
            || !self.width.is_multiple_of(2)
            || !self.height.is_multiple_of(2)
        {
            return Err(MambaError::Validacion {
                campo: "video.resolucion".to_owned(),
                detalle: format!(
                    "la resolución debe ser par y >= 16x16, recibida {}x{}",
                    self.width, self.height
                ),
            });
        }
        if !es_fps_soportado(self.fps) {
            return Err(MambaError::Validacion {
                campo: "video.fps".to_owned(),
                detalle: format!(
                    "FPS {} no soportado; valores válidos: {:?}",
                    self.fps, SUPPORTED_VIDEO_FPS
                ),
            });
        }
        if !(14..=32).contains(&self.cqp_level) {
            return Err(MambaError::Validacion {
                campo: "video.cqp_level".to_owned(),
                detalle: format!(
                    "el nivel CQP debe estar entre 14 y 32, recibido {}",
                    self.cqp_level
                ),
            });
        }
        if !(1..=10).contains(&self.gop_secs) {
            return Err(MambaError::Validacion {
                campo: "video.gop_secs".to_owned(),
                detalle: format!(
                    "el intervalo GOP debe estar entre 1 y 10 segundos, recibido {}",
                    self.gop_secs
                ),
            });
        }
        if self.bitrate_kbps.raw() < 500 {
            return Err(MambaError::Validacion {
                campo: "video.bitrate_kbps".to_owned(),
                detalle: "el bitrate de video debe ser al menos 500 kbps".to_owned(),
            });
        }
        Ok(())
    }

    /// Duración nominal exacta de un cuadro en unidades [`Hns`] (`100 ns`).
    #[must_use]
    pub fn frame_duration_hns(&self) -> Hns {
        let fps = i64::from(self.fps.max(1));
        Hns(HNS_PER_SECOND / fps)
    }

    /// Cantidad de cuadros por GOP (`fps * gop_secs`).
    #[must_use]
    pub const fn gop_frame_count(&self) -> u32 {
        self.fps.saturating_mul(self.gop_secs)
    }

    /// Duración objetivo de un fragmento `fMP4` alineado a GOP en unidades [`Hns`].
    #[must_use]
    pub const fn gop_duration_hns(&self) -> Hns {
        Hns((self.gop_secs as i64).saturating_mul(HNS_PER_SECOND))
    }
}

/// Paquete de video comprimido emitido por el encoder hardware (pocos KB en RAM).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedVideoPacket {
    /// Marca temporal de presentación exacta en unidades de 100 ns relativas al inicio.
    pub pts: Hns,
    /// Marca temporal de decodificación exacta en unidades de 100 ns.
    pub dts: Hns,
    /// Duración exacta del cuadro en unidades de 100 ns.
    pub duration: Hns,
    /// Indica si este paquete inicia en un Keyframe IDR (punto limpio de fragmento `fMP4`).
    pub is_keyframe: bool,
    /// Codec del bitstream comprimido.
    pub codec: VideoCodec,
    /// Payload comprimido (Annex-B o OBUs AV1).
    pub data: Vec<u8>,
    /// Datos privados de cabecera de secuencia (SPS/PPS/VPS o AV1 Config) cuando los provee el MFT.
    pub codec_private_data: Option<Vec<u8>>,
}

/// Capítulo o marcador temporal incrustable en metadatos del clip (`chpl` ISO-BMFF) y SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChapterBookmark {
    /// Instante exacto relativo al inicio del archivo (`Hns(0)`) en unidades de 100 ns.
    pub timestamp_hns: Hns,
    /// Instante en milisegundos para sincronización directa con SQLite y la UI.
    pub timestamp_ms: Milliseconds,
    /// Etiqueta descriptiva en español (ej. `"Marcador #1"`).
    pub label: String,
}

/// Métricas consolidadas de una sesión de grabación.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RecordingStats {
    /// Cantidad total de cuadros capturados desde la GPU.
    pub frames_captured: u64,
    /// Cantidad total de paquetes comprimidos emitidos por el encoder.
    pub frames_encoded: u64,
    /// Cuadros descartados por saturación o contención.
    pub dropped_frames: u64,
    /// Fragmentos `moof`+`mdat` volcados y sincronizados en disco (`fMP4`).
    pub fragments_written: u64,
    /// Bytes totales escritos en el archivo de salida.
    pub bytes_written: u64,
    /// Duración total exacta de la grabación en milisegundos.
    pub duration_ms: Milliseconds,
}

/// Verifica si una tasa de cuadros pertenece al conjunto soportado (`30..=240`).
#[must_use]
pub const fn es_fps_soportado(fps: u32) -> bool {
    matches!(fps, 30 | 60 | 90 | 120 | 144 | 240)
}

/// Ajusta una dimensión a número par >= 16 como exigen NV12/P010 y los encoders hardware.
#[must_use]
pub const fn normalizar_dimension_par(valor: u32) -> u32 {
    let clamped = if valor < 16 { 16 } else { valor };
    clamped & !1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valida_fps_y_calcula_duracion_exacta_hns() {
        let cfg = VideoEncodingConfig::desde_video_config(&VideoConfig::default());
        assert!(cfg.validar().is_ok());
        assert_eq!(cfg.fps, 60);
        assert_eq!(cfg.gop_secs, 2);
        assert_eq!(cfg.gop_frame_count(), 120);
        assert_eq!(cfg.frame_duration_hns(), Hns(166_666));
        assert_eq!(cfg.gop_duration_hns(), Hns(20_000_000));
    }

    #[test]
    fn decision_de_formato_sdr_siempre_nv12_y_hdr_respeta_codec() {
        for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
            for hdr_to_sdr in [true, false] {
                let sdr = CaptureFormatDecision::decidir(false, codec, hdr_to_sdr);
                assert!(!sdr.source_hdr);
                assert!(!sdr.tone_map_to_sdr);
                assert_eq!(sdr.output_format, VideoPixelFormat::Nv12);
            }
        }
        let h264_hdr = CaptureFormatDecision::decidir(true, VideoCodec::H264, false);
        assert!(h264_hdr.tone_map_to_sdr);
        assert_eq!(h264_hdr.output_format, VideoPixelFormat::Nv12);

        let hevc_sdr = CaptureFormatDecision::decidir(true, VideoCodec::Hevc, true);
        assert!(hevc_sdr.tone_map_to_sdr);
        assert_eq!(hevc_sdr.output_format, VideoPixelFormat::Nv12);

        for codec in [VideoCodec::Hevc, VideoCodec::Av1] {
            let hdr = CaptureFormatDecision::decidir(true, codec, false);
            assert!(hdr.source_hdr);
            assert!(!hdr.tone_map_to_sdr);
            assert_eq!(hdr.output_format, VideoPixelFormat::P010);
        }
    }

    #[test]
    fn rechaza_fps_no_soportado_y_dimension_impar() {
        let mut cfg = VideoEncodingConfig::desde_video_config(&VideoConfig::default());
        cfg.fps = 75;
        assert!(cfg.validar().is_err());

        cfg.fps = 60;
        cfg.width = 1919;
        assert!(cfg.validar().is_err());
    }
}
