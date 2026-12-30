//! Orquestador del pipeline de video Zero-Copy GPU (`mamba-capture` → `mamba-encode` → `mamba-mux`).
//!
//! Actúa como **Composition Root** único: ninguno de los crates de dominio se conoce entre sí;
//! este módulo comparte el `ID3D11Device` multihilo entre captura y Media Foundation Async MFT
//! para mantener **0 bytes de video sin comprimir copiados al CPU**.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::BufWriter;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mamba_audio::{
    ActiveAudioRecording, AtomicChannelControl, AudioHealthRegistry, AudioSessionHandle,
    ProcessFamilyResolver, VuSharedSink,
};
use mamba_capture::sys::WindowsCaptureSource;
use mamba_capture::sys::d3d11::D3D11GpuContext;
use mamba_capture::sys::targets::WindowsTargetEnumerator;
use mamba_capture::{CaptureSessionConfig, FrameSource, TargetEnumerator};
use mamba_common::audio::{AudioChannelConfig, AudioTrackConfig, EncodedAudioPacket};
use mamba_common::config::MambaConfig;
use mamba_common::constants::HNS_PER_SECOND;
use mamba_common::error::MambaError;
use mamba_common::ipc::{FivemAudioMode, ListCaptureTargetsResult, StartRecordingParams};
use mamba_common::media::{
    CaptureBackendKind, CaptureTarget, DEFAULT_GPU_TEXTURE_POOL_SIZE, EncodedVideoPacket,
    RecordingStats, VideoEncodingConfig, normalizar_dimension_par,
};
use mamba_common::paths::validar_fuera_de_onedrive;
use mamba_common::types::{Hns, Milliseconds};
use mamba_encode::sys::{MfHardwareEncoder, WindowsEncoderDetector};
use mamba_encode::{EncoderDetector, VideoEncoder};
use mamba_mux::{
    AsyncAudioPacketSender, AsyncFmp4Muxer, Fmp4Muxer, Fmp4MuxerConfig, MuxStats, inspeccionar_fmp4,
};
use mamba_replay::{DumpPlan, PrependPacket, PrependPlan, PrependStreamRebaser, ReplaySnapshot};
use mamba_watcher::recovery::{Fmp4PrefixValidator, ValidFmp4Prefix, ruta_temporal_grabacion};
use tracing::{error, info, warn};

use crate::sys::thread_prio::{elevar_hilo_captura, marca_temporal_local_compacta};

/// Guarda global de sesión única: impide dos grabaciones simultáneas desde cualquier llamador.
static SESION_ACTIVA: AtomicBool = AtomicBool::new(false);

/// Valor centinela de `AtomicI64` cuando el offset de Prepend aún no fue calculado por video.
const OFFSET_PREPEND_NO_SET: i64 = i64::MIN;

/// Cada cuántos descartes se emite una advertencia para no saturar los logs.
const LIMITE_AVISO_DESCARTES: u64 = 32;

/// Capacidad del canal acotado que entrega muestras de audio crudas al hilo de grabación.
const CAPACIDAD_PUENTE_AUDIO: usize = 64;

/// Tiempo máximo de espera del handshake de inicio.
const TIMEOUT_HANDSHAKE: Duration = Duration::from_secs(10);

/// Tiempo máximo de espera de la confirmación de cierre en `Drop`.
const TIMEOUT_CIERRE: Duration = Duration::from_secs(2);

/// Tiempo máximo de espera de la primera muestra de audio obligatoria.
const TIMEOUT_MUESTRAS_AUDIO: Duration = Duration::from_millis(350);

/// Contadores atómicos lock-free leídos desde `daemon.status` sin tocar mutex en el loop de cuadros.
#[derive(Debug, Default)]
pub struct LivePipelineTelemetry {
    /// Total de cuadros entregados por WGC/DXGI y aceptados para codificación.
    pub frames_captured: AtomicU64,
    /// Total de cuadros de video reales codificados (no paquetes NAL ni prepend).
    pub frames_encoded: AtomicU64,
    /// Total de paquetes de video antepuestos desde el Replay Buffer.
    pub prepend_packets: AtomicU64,
    /// Total de cuadros/paquetes descartados por cualquier causa.
    pub dropped_frames: AtomicU64,
    /// Paquetes de video descartados por backpressure o PTS no monótono.
    pub video_dropped: AtomicU64,
    /// Keyframes que no pudieron enviarse (deben abortar la sesión).
    pub keyframe_dropped: AtomicU64,
    /// Paquetes de audio descartados por cola llena o fallo de envío.
    pub audio_dropped: AtomicU64,
    /// Ventanas de cuadros omitidas durante la pausa de privacidad (Alt-Tab).
    pub privacy_dropped: AtomicU64,
    /// Estimación lock-free de ocupación de la cola acotada del muxer (0 = holgura).
    pub queue_depth: AtomicU64,
}

impl LivePipelineTelemetry {
    /// Devuelve los cuadros capturados aceptados.
    #[must_use]
    pub fn frames_captured(&self) -> u64 {
        self.frames_captured.load(Ordering::Relaxed)
    }

    /// Devuelve los cuadros de video reales codificados.
    #[must_use]
    pub fn frames_encoded(&self) -> u64 {
        self.frames_encoded.load(Ordering::Relaxed)
    }

    /// Devuelve los paquetes de video antepuestos desde el Replay.
    #[must_use]
    pub fn prepend_packets(&self) -> u64 {
        self.prepend_packets.load(Ordering::Relaxed)
    }

    /// Devuelve el total de descartes de todas las causas.
    #[must_use]
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }

    /// Devuelve los paquetes de video descartados.
    #[must_use]
    pub fn video_dropped(&self) -> u64 {
        self.video_dropped.load(Ordering::Relaxed)
    }

    /// Devuelve los keyframes perdidos.
    #[must_use]
    pub fn keyframe_dropped(&self) -> u64 {
        self.keyframe_dropped.load(Ordering::Relaxed)
    }

    /// Devuelve los paquetes de audio perdidos.
    #[must_use]
    pub fn audio_dropped(&self) -> u64 {
        self.audio_dropped.load(Ordering::Relaxed)
    }

    /// Devuelve las ventanas omitidas por pausa de privacidad.
    #[must_use]
    pub fn privacy_dropped(&self) -> u64 {
        self.privacy_dropped.load(Ordering::Relaxed)
    }

    /// Devuelve la estimación de profundidad de cola.
    #[must_use]
    pub fn queue_depth(&self) -> u64 {
        self.queue_depth.load(Ordering::Relaxed)
    }
}

fn registrar_cola_llena(telemetry: &LivePipelineTelemetry, capacidad: u64) {
    telemetry
        .queue_depth
        .fetch_max(capacidad, Ordering::Relaxed);
}

fn registrar_envio_exitoso(telemetry: &LivePipelineTelemetry) {
    let actual = telemetry.queue_depth.load(Ordering::Relaxed);
    if actual > 0 {
        telemetry.queue_depth.store(actual - 1, Ordering::Relaxed);
    }
}

fn registrar_descarte_audio(telemetry: &LivePipelineTelemetry, capacidad_cola: u64, motivo: &str) {
    telemetry.dropped_frames.fetch_add(1, Ordering::Relaxed);
    let total = telemetry
        .audio_dropped
        .fetch_add(1, Ordering::Relaxed)
        .saturating_add(1);
    registrar_cola_llena(telemetry, capacidad_cola);
    if total == 1 || total.is_multiple_of(LIMITE_AVISO_DESCARTES) {
        warn!(
            descartes = total,
            motivo, "Paquetes de audio descartados por presión de cola o error"
        );
    }
}

fn registrar_descarte_video(telemetry: &LivePipelineTelemetry, capacidad_cola: u64) {
    telemetry.dropped_frames.fetch_add(1, Ordering::Relaxed);
    let total = telemetry
        .video_dropped
        .fetch_add(1, Ordering::Relaxed)
        .saturating_add(1);
    registrar_cola_llena(telemetry, capacidad_cola);
    if total == 1 || total.is_multiple_of(LIMITE_AVISO_DESCARTES) {
        warn!(
            descartes = total,
            "Paquetes de video descartados por backpressure del muxer"
        );
    }
}

fn registrar_descarte_pts(telemetry: &LivePipelineTelemetry) {
    telemetry.dropped_frames.fetch_add(1, Ordering::Relaxed);
    let total = telemetry
        .video_dropped
        .fetch_add(1, Ordering::Relaxed)
        .saturating_add(1);
    if total == 1 || total.is_multiple_of(LIMITE_AVISO_DESCARTES) {
        warn!(
            descartes = total,
            "Cuadros descartados por timestamp no monótono"
        );
    }
}

fn registrar_descarte_privacidad(telemetry: &LivePipelineTelemetry) {
    telemetry.dropped_frames.fetch_add(1, Ordering::Relaxed);
    telemetry.privacy_dropped.fetch_add(1, Ordering::Relaxed);
}

/// Envía un paquete de video respetando la política de protección de keyframes.
///
/// Los keyframes jamás se descartan en silencio: se envían de forma bloqueante y un fallo
/// se contabiliza y propaga para abortar la sesión. Los paquetes delta se descartan con
/// telemetría si la cola acotada está llena.
fn enviar_paquete_video(
    packet: EncodedVideoPacket,
    muxer: &AsyncFmp4Muxer,
    telemetry: &LivePipelineTelemetry,
    capacidad_cola: u64,
) -> Result<(), MambaError> {
    if packet.is_keyframe {
        if let Err(err) = muxer.enviar_bloqueante(packet) {
            telemetry.keyframe_dropped.fetch_add(1, Ordering::Relaxed);
            registrar_descarte_pts(telemetry);
            registrar_cola_llena(telemetry, capacidad_cola);
            return Err(err);
        }
        registrar_envio_exitoso(telemetry);
        return Ok(());
    }
    match muxer.intentar_enviar(packet)? {
        true => registrar_envio_exitoso(telemetry),
        false => registrar_descarte_video(telemetry, capacidad_cola),
    }
    Ok(())
}

/// Declara en `moov` únicamente las pistas de audio con muestras reales confirmadas.
fn audio_tracks_coherentes(
    primer_paquete: Option<&EncodedAudioPacket>,
    planificadas: Vec<AudioTrackConfig>,
) -> Vec<AudioTrackConfig> {
    if primer_paquete.is_some() {
        planificadas
    } else {
        Vec::new()
    }
}

/// Publica `part` en `destino_deseado` sin sobrescribir jamás un archivo existente.
///
/// Si el destino ya existe, delega en [`crate::archivos::publicar_sin_sobrescribir`] para
/// elegir un nombre libre y devuelve la ruta final realmente publicada.
pub fn publicar_archivo(part: &Path, destino_deseado: &Path) -> Result<PathBuf, MambaError> {
    crate::archivos::publicar_sin_sobrescribir(part, destino_deseado)
}

/// Información inmutable de inicio de una grabación activa.
#[derive(Debug, Clone)]
pub struct RecordingStartupInfo {
    /// Identificador único de sesión.
    pub session_id: String,
    /// Ruta absoluta prevista del archivo `.mp4` (`fMP4` crash-safe).
    pub file_path: PathBuf,
    /// Nombre visible del juego o fuente capturada.
    pub game_name: String,
    /// Perfil de juego opcional asociado en SQLite.
    pub profile_id: Option<i64>,
    /// Backend efectivo utilizado (`Wgc` o `DxgiDesktopDuplication`).
    pub backend: CaptureBackendKind,
    /// Nombre del codificador hardware activo.
    pub encoder_name: String,
    /// Ancho de salida codificado.
    pub width: u32,
    /// Alto de salida codificado.
    pub height: u32,
    /// Cuadros por segundo objetivo.
    pub fps: u32,
}

/// Resultado consolidado al detener una sesión de grabación.
#[derive(Debug, Clone)]
pub struct FinishedRecording {
    /// Metadatos iniciales de la sesión (con `file_path` ya resuelto a la ruta publicada).
    pub info: RecordingStartupInfo,
    /// Estadísticas finales de cuadros, fragmentos y duración.
    pub stats: RecordingStats,
}

/// Plan de audio multi-pista (1..=6 pistas) adjuntado a una sesión de grabación.
pub struct AudioRecordingPlan {
    /// Pistas declaradas en `moov` (Track 1 siempre es Master Mix).
    pub tracks: Vec<AudioTrackConfig>,
    /// Canales configurados del mezclador.
    pub channels: Vec<AudioChannelConfig>,
    /// Controles atómicos lock-free compartidos con IPC para ajustes en vivo sin mutex.
    pub live_controls: HashMap<String, Arc<AtomicChannelControl>>,
    /// Modo actual del grupo inteligente FiveM (`Unified` o `ProSplit`).
    pub fivem_mode: FivemAudioMode,
    /// Bloque Shared Memory VU para publicar niveles a 60 Hz.
    pub vu_sink: Option<Arc<dyn VuSharedSink>>,
    /// Resolvedor de familias configurado (SSOT + overrides del usuario) para la sesión.
    pub resolver: Arc<ProcessFamilyResolver>,
    /// Registro lock-free de salud de captura compartido entre la sesión y el IPC del daemon.
    pub audio_health: Arc<AudioHealthRegistry>,
    /// Ranura compartida donde la sesión publica su handle de control en vivo.
    pub audio_handle: Arc<Mutex<Option<AudioSessionHandle>>>,
}

/// Validador estructural `fMP4` que conecta `mamba-watcher::recovery` con `mamba-mux::inspeccionar_fmp4`
/// desde el Composition Root (`mamba-daemon`) preservando el DAG acíclico.
#[derive(Debug, Default, Clone, Copy)]
pub struct MuxFmp4Validator;

impl Fmp4PrefixValidator for MuxFmp4Validator {
    fn validate(&self, data: &[u8]) -> Result<ValidFmp4Prefix, MambaError> {
        let insp = inspeccionar_fmp4(data)?;
        if !insp.has_ftyp || !insp.has_moov || insp.complete_fragments.is_empty() {
            return Ok(ValidFmp4Prefix {
                playable_prefix_bytes: 0,
                complete_fragments: 0,
                playable_duration_ms: Milliseconds::ZERO,
            });
        }
        Ok(ValidFmp4Prefix {
            playable_prefix_bytes: insp.playable_prefix_bytes,
            complete_fragments: u32::try_from(insp.complete_fragments.len()).unwrap_or(u32::MAX),
            playable_duration_ms: Milliseconds(insp.playable_duration_ms()),
        })
    }

    fn validar_archivo(&self, path: &std::path::Path) -> Result<ValidFmp4Prefix, MambaError> {
        let archivo = std::fs::File::open(path).map_err(|source| MambaError::Io {
            contexto: format!(
                "abrir grabación parcial {} para validación streaming",
                path.display()
            ),
            source,
        })?;
        let mut lector = mamba_mux::LectorFmp4Streaming::nuevo(archivo)?;
        let validacion = lector.validar_prefijo_parcial()?;
        let prefix =
            usize::try_from(validacion.playable_prefix_bytes).map_err(|_| MambaError::Replay {
                detalle: "el prefijo fMP4 recuperable excede el espacio de direcciones".to_owned(),
            })?;
        Ok(ValidFmp4Prefix {
            playable_prefix_bytes: prefix,
            complete_fragments: validacion.complete_fragments,
            playable_duration_ms: Milliseconds(validacion.duration_ms),
        })
    }
}

/// Guarda RAII que libera la bandera global de sesión única al terminar o fallar.
struct SesionUnicaGuard;

impl Drop for SesionUnicaGuard {
    fn drop(&mut self) {
        SESION_ACTIVA.store(false, Ordering::Release);
    }
}

fn adquirir_sesion_unica() -> Result<SesionUnicaGuard, MambaError> {
    SESION_ACTIVA
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .map_err(|_| MambaError::Captura {
            detalle: "ya hay una sesión de grabación activa; no se permite iniciar otra".to_owned(),
        })?;
    Ok(SesionUnicaGuard)
}

/// Indica si existe una sesión de grabación activa en este proceso.
#[cfg(test)]
fn sesion_activa() -> bool {
    SESION_ACTIVA.load(Ordering::Acquire)
}

/// Sesión de grabación de video Zero-Copy (con audio multi-pista, Prepend y privacidad Alt-Tab).
pub struct ActiveRecordingSession {
    info: RecordingStartupInfo,
    part_path: PathBuf,
    started_at: Instant,
    prepended_ms: Milliseconds,
    stop_flag: Arc<AtomicBool>,
    telemetry: Arc<LivePipelineTelemetry>,
    worker: Option<JoinHandle<Result<RecordingStats, MambaError>>>,
    done_rx: mpsc::Receiver<Result<RecordingStats, String>>,
    audio_handle: Arc<Mutex<Option<AudioSessionHandle>>>,
    _sesion: SesionUnicaGuard,
}

impl ActiveRecordingSession {
    /// Inicia el hilo dedicado de captura/codificación GPU sin pistas de audio (retrocompatible M1).
    pub fn iniciar(
        config: &MambaConfig,
        data_dir: &Path,
        params: &StartRecordingParams,
    ) -> Result<Self, MambaError> {
        Self::iniciar_con_audio(config, data_dir, params, None)
    }

    /// Inicia captura/codificación GPU Zero-Copy y audio multi-pista (retrocompatible M2).
    pub fn iniciar_con_audio(
        config: &MambaConfig,
        data_dir: &Path,
        params: &StartRecordingParams,
        audio_plan: Option<AudioRecordingPlan>,
    ) -> Result<Self, MambaError> {
        Self::iniciar_con_audio_y_prepend(
            config,
            data_dir,
            params,
            audio_plan,
            None,
            Arc::new(AtomicBool::new(false)),
        )
    }

    /// Inicia captura/codificación GPU Zero-Copy con audio multi-pista, anteposición opcional
    /// del Replay Buffer (`PrependPlan`) y bandera lock-free de privacidad en Alt-Tab.
    pub fn iniciar_con_audio_y_prepend(
        config: &MambaConfig,
        data_dir: &Path,
        params: &StartRecordingParams,
        mut audio_plan: Option<AudioRecordingPlan>,
        prepend_plan: Option<PrependPlan>,
        privacy_paused: Arc<AtomicBool>,
    ) -> Result<Self, MambaError> {
        let _sesion = adquirir_sesion_unica()?;
        let audio_handle: Arc<Mutex<Option<AudioSessionHandle>>> = Arc::new(Mutex::new(None));
        if let Some(plan) = audio_plan.as_mut() {
            plan.audio_handle = Arc::clone(&audio_handle);
        }
        let out_dir = preparar_carpeta_grabaciones(config, data_dir)?;

        let enumerator = WindowsTargetEnumerator;
        let (monitors, windows) = enumerator.listar_objetivos()?;
        let target = resolver_objetivo(&monitors, &windows, params.target_id.as_deref())?;

        let mut video_cfg = config.video.clone();
        if let Some(codec) = params.codec {
            video_cfg.codec = codec;
        }
        if let Some(fps) = params.fps {
            video_cfg.fps = fps;
        }
        if let Some(stretch) = params.stretch_4_3_to_16_9 {
            video_cfg.stretch_4_3_to_16_9 = stretch;
        }
        if let Some(hdr_to_sdr) = params.hdr_to_sdr {
            video_cfg.hdr_to_sdr = hdr_to_sdr;
        }
        if let Some(capture_cursor) = params.capture_cursor {
            video_cfg.capture_cursor = capture_cursor;
        }

        // Si el target es más chico o distinto y el usuario dejó el default 1920x1080,
        // respetamos `video_cfg.width/height` normalizado a múltiplo par.
        let out_width = normalizar_dimension_par(video_cfg.width);
        let out_height = normalizar_dimension_par(video_cfg.height);
        video_cfg.width = out_width;
        video_cfg.height = out_height;

        let source_hdr = mamba_capture::sys::targets::objetivo_es_hdr(&target);
        let decision_formato = mamba_common::media::CaptureFormatDecision::decidir(
            source_hdr,
            video_cfg.codec,
            video_cfg.hdr_to_sdr,
        );
        let mut encode_cfg = VideoEncodingConfig::desde_video_config(&video_cfg);
        encode_cfg.input_format = decision_formato.output_format;
        encode_cfg.validar()?;
        let target_fps = encode_cfg.fps;

        let backend = params.backend.unwrap_or(CaptureBackendKind::Wgc);
        let capture_cfg = CaptureSessionConfig {
            target: target.clone(),
            backend,
            output_width: out_width,
            output_height: out_height,
            target_fps: encode_cfg.fps,
            stretch_4_3_to_16_9: video_cfg.stretch_4_3_to_16_9,
            source_hdr: decision_formato.source_hdr,
            hdr_to_sdr: decision_formato.tone_map_to_sdr || video_cfg.hdr_to_sdr,
            capture_cursor: video_cfg.capture_cursor,
            texture_pool_size: DEFAULT_GPU_TEXTURE_POOL_SIZE,
        };
        capture_cfg.validar()?;

        let game_name = params
            .game_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| target.exe_name.clone())
            .unwrap_or_else(|| target.title.clone());

        let stamp = marca_temporal_local_compacta();
        let session_id = format!("rec-{stamp}-{}", std::process::id());
        let file_path =
            crate::archivos::nombre_unico(&out_dir, "Mamba", &sanitizar_nombre(&game_name), "mp4")?;
        let part_path = ruta_temporal_grabacion(&file_path);
        let prepended_ms = prepend_plan
            .as_ref()
            .map_or(Milliseconds::ZERO, PrependPlan::prepended_duration_ms);
        let audio_tracks_planificadas = audio_plan
            .as_ref()
            .map_or_else(Vec::new, |p| p.tracks.clone());

        let mux_cfg = Fmp4MuxerConfig {
            width: out_width,
            height: out_height,
            fps: target_fps,
            codec: encode_cfg.codec,
            max_fragment_duration: encode_cfg.gop_duration_hns(),
            is_hdr: encode_cfg.input_format == mamba_common::media::VideoPixelFormat::P010,
            // Se ajusta al audio realmente iniciado dentro del hilo de grabación.
            io_queue_capacity: if audio_tracks_planificadas.is_empty() {
                24
            } else {
                128
            },
            audio_tracks: audio_tracks_planificadas,
        };

        let stop_flag = Arc::new(AtomicBool::new(false));
        let telemetry = Arc::new(LivePipelineTelemetry::default());
        let (init_tx, init_rx) =
            mpsc::sync_channel::<Result<(CaptureBackendKind, String), String>>(1);
        let (done_tx, done_rx) = mpsc::sync_channel::<Result<RecordingStats, String>>(1);

        let stop_worker = Arc::clone(&stop_flag);
        let tel_worker = Arc::clone(&telemetry);
        let path_worker = part_path.clone();

        let worker = thread::Builder::new()
            .name("mamba-capture-enc".to_owned())
            .spawn(move || -> Result<RecordingStats, MambaError> {
                elevar_hilo_captura();
                ejecutar_hilo_grabacion_gpu(
                    capture_cfg,
                    encode_cfg,
                    mux_cfg,
                    audio_plan,
                    prepend_plan,
                    privacy_paused,
                    &path_worker,
                    &stop_worker,
                    &tel_worker,
                    init_tx,
                    done_tx,
                )
            })
            .map_err(|source| MambaError::Io {
                contexto: "lanzar hilo de captura y codificación GPU".to_owned(),
                source,
            })?;

        let (actual_backend, encoder_name) = match init_rx.recv_timeout(TIMEOUT_HANDSHAKE) {
            Ok(Ok(pair)) => pair,
            Ok(Err(causa)) => {
                stop_flag.store(true, Ordering::Release);
                if let Ok(Err(detalle)) = done_rx.try_recv() {
                    warn!(error = %detalle, "Causa adicional del fallo de inicialización");
                }
                registrar_join_error_si_termino(Some(worker));
                return Err(MambaError::Captura {
                    detalle: format!("fallo inicializando el pipeline GPU Zero-Copy: {causa}"),
                });
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                stop_flag.store(true, Ordering::Release);
                let causa = match done_rx.try_recv() {
                    Ok(Err(detalle)) => format!(" causa: {detalle}"),
                    Ok(Ok(_)) => String::new(),
                    Err(mpsc::TryRecvError::Empty) => {
                        " el hilo continúa inicializando y se solicitó cancelación".to_owned()
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        " el hilo de inicialización finalizó sin confirmación".to_owned()
                    }
                };
                registrar_join_error_si_termino(Some(worker));
                return Err(MambaError::Captura {
                    detalle: format!(
                        "tiempo de espera agotado al inicializar el pipeline GPU Zero-Copy{causa}"
                    ),
                });
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                stop_flag.store(true, Ordering::Release);
                registrar_join_error_si_termino(Some(worker));
                return Err(MambaError::Captura {
                    detalle: "el hilo de captura/encoding GPU cerró el canal de handshake sin notificar inicio"
                        .to_owned(),
                });
            }
        };

        let info = RecordingStartupInfo {
            session_id,
            file_path,
            game_name,
            profile_id: params.profile_id,
            backend: actual_backend,
            encoder_name,
            width: out_width,
            height: out_height,
            fps: target_fps,
        };

        info!(
            session = %info.session_id,
            file = %info.file_path.display(),
            backend = ?info.backend,
            encoder = %info.encoder_name,
            width = info.width,
            height = info.height,
            fps = info.fps,
            "Sesión de grabación Zero-Copy GPU iniciada"
        );

        Ok(Self {
            info,
            part_path,
            started_at: Instant::now(),
            prepended_ms,
            stop_flag,
            telemetry,
            worker: Some(worker),
            done_rx,
            audio_handle,
            _sesion,
        })
    }

    /// Devuelve el handle de control en vivo de la sesión de audio activa, si existe.
    #[must_use]
    pub fn audio_handle(&self) -> Option<AudioSessionHandle> {
        self.audio_handle
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Devuelve los metadatos iniciales de la sesión activa.
    #[must_use]
    pub const fn info(&self) -> &RecordingStartupInfo {
        &self.info
    }

    /// Devuelve los contadores lock-free del pipeline en vivo.
    #[must_use]
    pub fn telemetry(&self) -> &LivePipelineTelemetry {
        &self.telemetry
    }

    /// Devuelve el tiempo transcurrido exacto de la grabación (incluyendo duración antepuesta).
    #[must_use]
    pub fn current_elapsed_ms(&self) -> Milliseconds {
        let live_ms = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        Milliseconds(self.prepended_ms.raw().saturating_add(live_ms))
    }

    /// Devuelve la cantidad de cuadros perdidos medida lock-free hasta este instante.
    #[must_use]
    pub fn dropped_frames(&self) -> u64 {
        self.telemetry.dropped_frames()
    }

    /// Solicita detención limpia, drena el encoder hardware, cierra el `fMP4` y publica
    /// `*.mamba.part` sin sobrescribir ningún archivo previo.
    pub fn detener(mut self) -> Result<FinishedRecording, MambaError> {
        self.stop_flag.store(true, Ordering::Release);
        let handle = self.worker.take().ok_or_else(|| MambaError::Captura {
            detalle: "la sesión de grabación ya fue detenida".to_owned(),
        })?;

        let mut stats = match self.done_rx.recv_timeout(TIMEOUT_CIERRE) {
            Ok(Ok(stats)) => stats,
            Ok(Err(causa)) => {
                registrar_join_error_si_termino(Some(handle));
                return Err(MambaError::Captura {
                    detalle: format!("cierre de grabación fallido: {causa}"),
                });
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                warn!(
                    ruta = %self.part_path.display(),
                    "El hilo de grabación no confirmó el cierre; se desacopla y deja .part recuperable"
                );
                return Err(MambaError::Captura {
                    detalle:
                        "tiempo de espera agotado esperando el cierre ordenado de la grabación"
                            .to_owned(),
                });
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                registrar_join_error_si_termino(Some(handle));
                return Err(MambaError::Captura {
                    detalle: "el hilo de grabación terminó sin confirmar el cierre".to_owned(),
                });
            }
        };
        registrar_join_error_si_termino(Some(handle));

        let publicado = publicar_archivo(&self.part_path, &self.info.file_path)?;
        self.info.file_path = publicado;

        if let Ok(meta) = std::fs::metadata(&self.info.file_path) {
            stats.bytes_written = meta.len();
        }

        info!(
            session = %self.info.session_id,
            frames = stats.frames_encoded,
            dropped = stats.dropped_frames,
            fragments = stats.fragments_written,
            bytes = stats.bytes_written,
            duration_ms = stats.duration_ms.raw(),
            file = %self.info.file_path.display(),
            "Grabación Zero-Copy GPU finalizada limpiamente"
        );

        Ok(FinishedRecording {
            info: self.info.clone(),
            stats,
        })
    }
}

impl Drop for ActiveRecordingSession {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.worker.take() {
            match self.done_rx.recv_timeout(TIMEOUT_CIERRE) {
                Ok(Ok(_)) => {}
                Ok(Err(causa)) => {
                    warn!(error = %causa, "La grabación finalizó con errores al soltar la sesión");
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    warn!(
                        ruta = %self.part_path.display(),
                        "Cierre de sesión sin confirmación en 2 s; se desacopla el hilo y se deja .part recuperable"
                    );
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    error!(
                        ruta = %self.part_path.display(),
                        "El hilo de grabación terminó sin confirmación de cierre"
                    );
                }
            }
            registrar_join_error_si_termino(Some(handle));
        }
    }
}

fn registrar_join_error_si_termino(worker: Option<JoinHandle<Result<RecordingStats, MambaError>>>) {
    if let Some(handle) = worker
        && handle.is_finished()
        && let Err(panic) = handle.join()
    {
        error!(error = ?panic, "El hilo de captura/encoding GPU finalizó por pánico");
    }
}

/// Enumera monitores, ventanas y encoders hardware reales del sistema Windows.
pub fn listar_objetivos_y_encoders() -> Result<ListCaptureTargetsResult, MambaError> {
    let enumerator = WindowsTargetEnumerator;
    let (monitors, windows) = enumerator.listar_objetivos()?;
    let detector = WindowsEncoderDetector;
    let encoders = detector.detectar_encoders_hardware().unwrap_or_else(|err| {
        warn!(error = %err, "No se pudieron enumerar encoders hardware Media Foundation");
        Vec::new()
    });
    Ok(ListCaptureTargetsResult {
        monitors,
        windows,
        encoders,
    })
}

/// Detecta el nombre legible del codificador hardware principal disponible para `daemon.status`.
#[must_use]
pub fn detectar_etiqueta_encoder_principal() -> String {
    let detector = WindowsEncoderDetector;
    match detector.detectar_encoders_hardware() {
        Ok(list) if !list.is_empty() => {
            let primero = &list[0];
            format!("{} ({})", primero.vendor.etiqueta(), primero.name)
        }
        Ok(_) => "Sin encoder hardware Media Foundation detectado".to_owned(),
        Err(err) => {
            warn!(error = %err, "Error detectando encoders hardware al iniciar el daemon");
            "Detección GPU no disponible".to_owned()
        }
    }
}

/// Puente acotado lock-free entre el hilo de audio y el hilo de grabación.
///
/// El closure de audio no posee rebasers ni mutex: entrega paquetes crudos por un canal acotado
/// y el hilo de video aplica el offset de Prepend una vez calculado por el encoder.
struct EstadoAudioPuente {
    rx: mpsc::Receiver<EncodedAudioPacket>,
    iniciales: Vec<EncodedAudioPacket>,
    offset_hns: Option<Arc<AtomicI64>>,
    ultimo_pts: [i64; 6],
}

impl EstadoAudioPuente {
    fn nuevo(
        rx: mpsc::Receiver<EncodedAudioPacket>,
        offset_hns: Option<Arc<AtomicI64>>,
        audio_prepend: &[EncodedAudioPacket],
    ) -> Self {
        let mut ultimo_pts = [-1i64; 6];
        for pkt in audio_prepend {
            let idx = usize::from(pkt.track.raw().saturating_sub(1));
            if idx < 6 && pkt.pts.raw() > ultimo_pts[idx] {
                ultimo_pts[idx] = pkt.pts.raw();
            }
        }
        Self {
            rx,
            iniciales: Vec::new(),
            offset_hns,
            ultimo_pts,
        }
    }

    fn empujar_inicial(&mut self, pkt: EncodedAudioPacket) {
        self.iniciales.push(pkt);
    }

    fn drenar(
        &mut self,
        emisor: &AsyncAudioPacketSender,
        telemetry: &LivePipelineTelemetry,
        capacidad_cola: u64,
    ) -> Result<(), MambaError> {
        if let Some(offset) = &self.offset_hns
            && offset.load(Ordering::Acquire) == OFFSET_PREPEND_NO_SET
        {
            // Sin offset de video todavía no se puede empalmar el audio en vivo; los paquetes
            // permanecen en el canal acotado (capacidad 64 ≈ 640 ms de audio).
            return Ok(());
        }
        let iniciales = std::mem::take(&mut self.iniciales);
        let entrantes: Vec<EncodedAudioPacket> =
            iniciales.into_iter().chain(self.rx.try_iter()).collect();
        for raw in entrantes {
            let pkt = self.rebase_si_corresponde(raw);
            match emisor.intentar_enviar(pkt) {
                Ok(true) => registrar_envio_exitoso(telemetry),
                Ok(false) => {
                    registrar_descarte_audio(telemetry, capacidad_cola, "cola del muxer llena")
                }
                Err(err) => {
                    registrar_descarte_audio(telemetry, capacidad_cola, "canal de audio cerrado");
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    fn rebase_si_corresponde(&mut self, mut pkt: EncodedAudioPacket) -> EncodedAudioPacket {
        if let Some(offset) = &self.offset_hns {
            let delta = offset.load(Ordering::Acquire);
            if delta != OFFSET_PREPEND_NO_SET {
                let idx = usize::from(pkt.track.raw().saturating_sub(1));
                let mut pts = pkt.pts.raw().wrapping_add(delta);
                if idx < 6 {
                    if pts <= self.ultimo_pts[idx] {
                        pts = self.ultimo_pts[idx].saturating_add(pkt.duration.raw().max(1));
                    }
                    self.ultimo_pts[idx] = pts;
                }
                pkt.pts = Hns(pts);
            }
        }
        pkt
    }
}

/// Espera la primera muestra real del hilo de audio para no declarar pistas fantasma en `moov`.
fn esperar_muestras_audio(
    rx: &mpsc::Receiver<EncodedAudioPacket>,
    timeout: Duration,
) -> Result<EncodedAudioPacket, MambaError> {
    match rx.recv_timeout(timeout) {
        Ok(pkt) => Ok(pkt),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(MambaError::Captura {
            detalle: "la captura de audio falló antes de emitir muestras".to_owned(),
        }),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(MambaError::Captura {
            detalle: "no se recibieron muestras de audio dentro del tiempo de espera".to_owned(),
        }),
    }
}

/// Publica el offset calculado por el rebaser de video para que el puente de audio lo reutilice.
fn publicar_offset_prepend(offset: &AtomicI64, pts_crudo: Hns, pts_rebasado: Hns) {
    let delta = pts_rebasado.raw().wrapping_sub(pts_crudo.raw());
    match offset.compare_exchange(
        OFFSET_PREPEND_NO_SET,
        delta,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) | Err(_) => {}
    }
}

/// Guarda RAII de cierre ordenado del hilo de grabación.
///
/// Garantiza en `Drop` (incluso ante `?`, error o pánico): detener audio, drenar el encoder,
/// volcar el puente de audio y finalizar el muxer. Si la cabecera `fMP4` llegó a escribirse,
/// conserva `.part` como prefijo recuperable; si el error ocurrió antes, borra `.part`.
struct GrabacionGuard<E: VideoEncoder> {
    part_path: PathBuf,
    audio: Option<ActiveAudioRecording>,
    puente_audio: Option<(EstadoAudioPuente, AsyncAudioPacketSender)>,
    encoder: Option<E>,
    muxer: Option<AsyncFmp4Muxer>,
    rebaser: Option<PrependStreamRebaser>,
    telemetry: Arc<LivePipelineTelemetry>,
    capacidad_cola: u64,
    confirmacion: Option<mpsc::SyncSender<Result<RecordingStats, String>>>,
    cabecera_valida: bool,
    cerrado: bool,
    exito: bool,
    causa: Option<String>,
    stats: Option<RecordingStats>,
}

impl<E: VideoEncoder> GrabacionGuard<E> {
    fn nuevo(
        part_path: &Path,
        telemetry: Arc<LivePipelineTelemetry>,
        confirmacion: mpsc::SyncSender<Result<RecordingStats, String>>,
    ) -> Self {
        Self {
            part_path: part_path.to_path_buf(),
            audio: None,
            puente_audio: None,
            encoder: None,
            muxer: None,
            rebaser: None,
            telemetry,
            capacidad_cola: 24,
            confirmacion: Some(confirmacion),
            cabecera_valida: false,
            cerrado: false,
            exito: false,
            causa: None,
            stats: None,
        }
    }

    fn set_audio(&mut self, audio: ActiveAudioRecording) {
        self.audio = Some(audio);
    }

    fn set_puente_audio(&mut self, estado: EstadoAudioPuente, emisor: AsyncAudioPacketSender) {
        self.puente_audio = Some((estado, emisor));
    }

    fn set_encoder_muxer(&mut self, encoder: E, muxer: AsyncFmp4Muxer, capacidad_cola: u64) {
        self.encoder = Some(encoder);
        self.muxer = Some(muxer);
        self.capacidad_cola = capacidad_cola;
        self.cabecera_valida = true;
    }

    fn set_rebaser(&mut self, rebaser: PrependStreamRebaser) {
        self.rebaser = Some(rebaser);
    }

    const fn muxer(&self) -> Option<&AsyncFmp4Muxer> {
        self.muxer.as_ref()
    }

    fn encoder_mut(&mut self) -> Option<&mut E> {
        self.encoder.as_mut()
    }

    fn marcar_finalizado(&mut self) {
        self.exito = true;
    }

    fn marcar_error(&mut self, causa: &str) {
        self.exito = false;
        self.causa = Some(causa.to_owned());
        error!(
            causa,
            "Grabación marcada con error; se ejecutará cierre RAII"
        );
    }

    /// Aborta una sesión que nunca debió publicarse y elimina su `.part` tras el cierre ordenado.
    fn marcar_abortar_y_borrar_part(&mut self) {
        self.cabecera_valida = false;
        self.exito = false;
    }

    /// Ejecuta el cierre ordenado una sola vez y devuelve las estadísticas si no hubo errores.
    fn cerrar(&mut self) -> Result<RecordingStats, MambaError> {
        if self.cerrado {
            return self.stats.ok_or_else(|| MambaError::Captura {
                detalle: "el cierre de la grabación ya se ejecutó con errores".to_owned(),
            });
        }
        self.cerrado = true;
        let mut causas: Vec<String> = Vec::new();

        if let Some(audio) = self.audio.take() {
            match audio.detener() {
                Ok(audio_stats) => {
                    if audio_stats.capture_errors > 0
                        || audio_stats.frames_dropped > 0
                        || audio_stats.discontinuities > 0
                        || audio_stats.exclusive_conflict
                        || audio_stats.device_invalidated
                    {
                        warn!(
                            blocks_mixed = audio_stats.blocks_mixed,
                            packets_encoded = audio_stats.packets_encoded,
                            rebinds = audio_stats.rebinds_performed,
                            rebinds_failed = audio_stats.rebinds_failed,
                            blocks_dropped_catchup = audio_stats.blocks_dropped_catchup,
                            capture_errors = audio_stats.capture_errors,
                            frames_dropped = audio_stats.frames_dropped,
                            discontinuities = audio_stats.discontinuities,
                            exclusive_conflict = audio_stats.exclusive_conflict,
                            device_invalidated = audio_stats.device_invalidated,
                            "Sesión de audio finalizada con incidencias de salud"
                        );
                    } else {
                        info!(
                            blocks_mixed = audio_stats.blocks_mixed,
                            packets_encoded = audio_stats.packets_encoded,
                            rebinds = audio_stats.rebinds_performed,
                            "Sesión de audio finalizada sin incidencias"
                        );
                    }
                }
                Err(err) => {
                    causas.push(format!("detener audio: {err}"));
                    error!(error = %err, "Error deteniendo sesión de audio al finalizar grabación");
                }
            }
        }

        if let Some((mut estado, emisor)) = self.puente_audio.take()
            && let Err(err) = estado.drenar(&emisor, &self.telemetry, self.capacidad_cola)
        {
            causas.push(format!("drenar puente de audio: {err}"));
            error!(error = %err, "Error volcando las últimas muestras de audio al muxer");
        }

        if let Some(mut encoder) = self.encoder.take() {
            match encoder.drain() {
                Ok(remaining) => {
                    for raw_pkt in remaining {
                        let pkt = if let Some(rebaser) = &mut self.rebaser {
                            rebaser.rebase_live_video(raw_pkt)
                        } else {
                            raw_pkt
                        };
                        if let Some(muxer) = &self.muxer
                            && let Err(err) = muxer.enviar_bloqueante(pkt)
                        {
                            causas.push(format!("volcar paquete drenado: {err}"));
                            error!(error = %err, "No se pudo volcar paquete final drenado al muxer");
                            break;
                        }
                    }
                }
                Err(err) => {
                    causas.push(format!("drenar encoder: {err}"));
                    error!(error = %err, "Error drenando encoder hardware al cerrar grabación");
                }
            }
        }

        let mux_stats = if let Some(muxer) = self.muxer.take() {
            match muxer.finalizar() {
                Ok(stats) => stats,
                Err(err) => {
                    causas.push(format!("finalizar muxer fMP4: {err}"));
                    error!(error = %err, "Error finalizando archivo fMP4 al cerrar grabación");
                    MuxStats::default()
                }
            }
        } else {
            MuxStats::default()
        };

        let stats = RecordingStats {
            frames_captured: self.telemetry.frames_captured.load(Ordering::Relaxed),
            frames_encoded: self.telemetry.frames_encoded.load(Ordering::Relaxed),
            dropped_frames: self.telemetry.dropped_frames.load(Ordering::Relaxed),
            fragments_written: mux_stats.fragments_written,
            bytes_written: mux_stats.bytes_written,
            duration_ms: mux_stats.duration_ms,
        };

        let resultado = if self.exito && causas.is_empty() {
            Ok(stats)
        } else {
            let detalle = if causas.is_empty() {
                self.causa
                    .clone()
                    .unwrap_or_else(|| "cierre de grabación abortado".to_owned())
            } else {
                causas.join("; ")
            };
            Err(MambaError::Captura { detalle })
        };

        if !self.cabecera_valida {
            match std::fs::remove_file(&self.part_path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    warn!(
                        ruta = %self.part_path.display(),
                        error = %err,
                        "No se pudo limpiar .part tras un fallo antes de escribir cabecera válida"
                    );
                }
            }
        } else if resultado.is_err() {
            warn!(
                ruta = %self.part_path.display(),
                "Archivo .part finalizado con errores; se conserva como prefijo fMP4 recuperable"
            );
        }

        if let Some(tx) = self.confirmacion.take() {
            let mensaje = resultado
                .as_ref()
                .map(|_| stats)
                .map_err(|err| err.to_string());
            if let Err(err) = tx.send(mensaje) {
                warn!(
                    error = %err,
                    "No se pudo enviar la confirmación de cierre al hilo principal"
                );
            }
        }

        if resultado.is_ok() {
            self.stats = Some(stats);
        }
        resultado
    }
}

impl<E: VideoEncoder> Drop for GrabacionGuard<E> {
    fn drop(&mut self) {
        if !self.cerrado {
            if thread::panicking() {
                self.marcar_error("pánico en el hilo de grabación");
            }
            if let Err(err) = self.cerrar() {
                warn!(error = %err, "Cierre RAII de grabación finalizó con errores");
            }
        }
    }
}

fn notificar_error_inicio(
    init_tx: &mpsc::SyncSender<Result<(CaptureBackendKind, String), String>>,
    err: &MambaError,
) {
    if let Err(send_err) = init_tx.send(Err(err.to_string())) {
        warn!(
            error = %send_err,
            causa = %err,
            "El receptor del handshake descartó el error original de inicialización"
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn ejecutar_hilo_grabacion_gpu(
    capture_cfg: CaptureSessionConfig,
    encode_cfg: VideoEncodingConfig,
    mux_cfg: Fmp4MuxerConfig,
    audio_plan: Option<AudioRecordingPlan>,
    prepend_plan: Option<PrependPlan>,
    privacy_paused: Arc<AtomicBool>,
    file_path: &Path,
    stop_flag: &AtomicBool,
    telemetry: &Arc<LivePipelineTelemetry>,
    init_tx: mpsc::SyncSender<Result<(CaptureBackendKind, String), String>>,
    done_tx: mpsc::SyncSender<Result<RecordingStats, String>>,
) -> Result<RecordingStats, MambaError> {
    let mut guard =
        GrabacionGuard::<MfHardwareEncoder>::nuevo(file_path, Arc::clone(telemetry), done_tx);

    if stop_flag.load(Ordering::Acquire) {
        let err = MambaError::Captura {
            detalle: "la grabación fue cancelada antes de inicializar D3D11".to_owned(),
        };
        notificar_error_inicio(&init_tx, &err);
        guard.marcar_error(&err.to_string());
        return Err(err);
    }

    let gpu = match D3D11GpuContext::crear_para_target(&capture_cfg.target) {
        Ok(g) => g,
        Err(err) => {
            notificar_error_inicio(&init_tx, &err);
            guard.marcar_error(&err.to_string());
            return Err(err);
        }
    };

    let mut source = match WindowsCaptureSource::abrir(gpu.clone(), &capture_cfg) {
        Ok(s) => s,
        Err(err) => {
            notificar_error_inicio(&init_tx, &err);
            guard.marcar_error(&err.to_string());
            return Err(err);
        }
    };

    if stop_flag.load(Ordering::Acquire) {
        let err = MambaError::Captura {
            detalle: "la grabación fue cancelada al abrir la fuente de captura".to_owned(),
        };
        notificar_error_inicio(&init_tx, &err);
        guard.marcar_error(&err.to_string());
        return Err(err);
    }
    // Origen temporal del video: WGC/DXGI inician su reloj QPC al abrir la fuente.
    let origen_pts = Instant::now();

    let encoder = match MfHardwareEncoder::crear(gpu.device(), encode_cfg.clone()) {
        Ok(e) => e,
        Err(err) => {
            notificar_error_inicio(&init_tx, &err);
            guard.marcar_error(&err.to_string());
            return Err(err);
        }
    };
    let encoder_name = encoder.info().name.clone();
    let backend_kind = source.backend_kind();

    // El audio se inicia ANTES de crear el muxer y del handshake, pero sus muestras se entregan
    // por un canal acotado sin mutex: solo se declaran pistas en `moov` si llegan muestras reales.
    let audio_tracks_planificadas = mux_cfg.audio_tracks.clone();
    let mut audio_tracks_iniciadas = audio_tracks_planificadas.clone();
    let audio_requerido = !audio_tracks_planificadas.is_empty();
    let (audio_bridge_tx, audio_bridge_rx) =
        mpsc::sync_channel::<EncodedAudioPacket>(CAPACIDAD_PUENTE_AUDIO);
    let mut primer_paquete_audio: Option<EncodedAudioPacket> = None;

    if let Some(plan) = audio_plan
        && audio_requerido
    {
        let tel_audio = Arc::clone(telemetry);
        let privacy_audio = Arc::clone(&privacy_paused);
        let on_packet = Box::new(move |pkt: EncodedAudioPacket| {
            if privacy_audio.load(Ordering::Acquire) {
                tel_audio.privacy_dropped.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            match audio_bridge_tx.try_send(pkt) {
                Ok(()) => Ok(()),
                Err(mpsc::TrySendError::Full(_)) => {
                    registrar_descarte_audio(
                        &tel_audio,
                        u64::try_from(CAPACIDAD_PUENTE_AUDIO).unwrap_or(64),
                        "puente de audio lleno",
                    );
                    Ok(())
                }
                Err(mpsc::TrySendError::Disconnected(_)) => Err(MambaError::Audio {
                    detalle: "el hilo de grabación cerró el puente de audio".to_owned(),
                }),
            }
        });

        let base_pts_hns =
            Hns(i64::try_from(origen_pts.elapsed().as_nanos() / 100).unwrap_or(i64::MAX));
        match ActiveAudioRecording::iniciar(
            plan.tracks,
            plan.channels,
            plan.live_controls,
            plan.fivem_mode,
            base_pts_hns,
            plan.vu_sink,
            plan.resolver,
            plan.audio_health,
            on_packet,
        ) {
            Ok((ses, tracks_reales, handle)) => {
                if let Ok(mut slot) = plan.audio_handle.lock() {
                    *slot = Some(handle);
                }
                audio_tracks_iniciadas = tracks_reales;
                guard.set_audio(ses);
                // Si el usuario está en pausa de privacidad al arrancar, aguardamos sin fallar.
                for _ in 0..4 {
                    if !privacy_paused.load(Ordering::Acquire) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                match esperar_muestras_audio(&audio_bridge_rx, TIMEOUT_MUESTRAS_AUDIO) {
                    Ok(pkt) => primer_paquete_audio = Some(pkt),
                    Err(err) => {
                        notificar_error_inicio(&init_tx, &err);
                        guard.marcar_error(&err.to_string());
                        return Err(err);
                    }
                }
            }
            Err(err) => {
                notificar_error_inicio(&init_tx, &err);
                guard.marcar_error(&err.to_string());
                return Err(err);
            }
        }
    }

    let audio_tracks_reales =
        audio_tracks_coherentes(primer_paquete_audio.as_ref(), audio_tracks_iniciadas);
    let capacidad_cola: u64 = if audio_tracks_reales.is_empty() {
        24
    } else {
        128
    };
    let mut mux_cfg_final = mux_cfg;
    mux_cfg_final.audio_tracks = audio_tracks_reales;
    mux_cfg_final.io_queue_capacity = usize::try_from(capacidad_cola).unwrap_or(24);
    // El muxer declara HDR (`colr`) solo si el encoder negoció realmente P010 de 10 bits.
    mux_cfg_final.is_hdr =
        encoder.formato_entrada_efectivo() == mamba_common::media::VideoPixelFormat::P010;

    let muxer = match AsyncFmp4Muxer::crear_archivo(file_path, mux_cfg_final) {
        Ok(m) => m,
        Err(err) => {
            notificar_error_inicio(&init_tx, &err);
            guard.marcar_error(&err.to_string());
            return Err(err);
        }
    };
    guard.set_encoder_muxer(encoder, muxer, capacidad_cola);

    // Handshake INMEDIATO tras crear muxer/encoder/audio y ANTES del volcado de Prepend.
    if let Err(err) = init_tx.send(Ok((backend_kind, encoder_name))) {
        guard.marcar_abortar_y_borrar_part();
        guard.marcar_error(&format!("fallo enviando handshake de inicio: {err}"));
        return Err(MambaError::Captura {
            detalle: format!(
                "no se pudo notificar el inicio de la grabación al hilo principal: {err}"
            ),
        });
    }

    let mut rebaser_video: Option<PrependStreamRebaser> = None;
    let mut offset_hns: Option<Arc<AtomicI64>> = None;
    let mut emisor_audio: Option<AsyncAudioPacketSender> = None;
    if audio_requerido && let Some(m) = guard.muxer() {
        match m.clon_emisor_audio() {
            Ok(emisor) => emisor_audio = Some(emisor),
            Err(err) => {
                guard.marcar_error(&format!("clonar emisor de audio: {err}"));
                return Err(err);
            }
        }
    }

    let audio_prepend: Vec<EncodedAudioPacket> = if let Some(plan) = prepend_plan {
        let (pre_video, pre_audio, _chapters, rebaser) = plan.crear_rebaser();
        guard.set_rebaser(rebaser.clone());
        let offset = Arc::new(AtomicI64::new(OFFSET_PREPEND_NO_SET));
        offset_hns = Some(Arc::clone(&offset));
        rebaser_video = Some(rebaser);

        let muxer = guard.muxer().ok_or_else(|| MambaError::Muxer {
            detalle: "el muxer fMP4 no está disponible para volcar el Prepend".to_owned(),
        })?;
        for pkt in pre_video {
            if stop_flag.load(Ordering::Acquire) {
                let err = MambaError::Captura {
                    detalle: "grabación cancelada durante el volcado de Prepend".to_owned(),
                };
                guard.marcar_error(&err.to_string());
                return Err(err);
            }
            telemetry.prepend_packets.fetch_add(1, Ordering::Relaxed);
            if let Err(err) = muxer.enviar_bloqueante(pkt) {
                guard.marcar_error(&err.to_string());
                return Err(err);
            }
        }

        if let Some(emisor) = &emisor_audio {
            for apkt in pre_audio {
                if stop_flag.load(Ordering::Acquire) {
                    let err = MambaError::Captura {
                        detalle: "grabación cancelada durante el volcado de audio del Prepend"
                            .to_owned(),
                    };
                    guard.marcar_error(&err.to_string());
                    return Err(err);
                }
                telemetry.prepend_packets.fetch_add(1, Ordering::Relaxed);
                match emisor.intentar_enviar(apkt) {
                    Ok(true) => registrar_envio_exitoso(telemetry),
                    Ok(false) => {
                        registrar_descarte_audio(telemetry, capacidad_cola, "Prepend: cola llena")
                    }
                    Err(err) => {
                        registrar_descarte_audio(
                            telemetry,
                            capacidad_cola,
                            "Prepend: canal cerrado",
                        );
                        guard.marcar_error(&err.to_string());
                        return Err(err);
                    }
                }
            }
            Vec::new()
        } else {
            pre_audio
        }
    } else {
        Vec::new()
    };

    let mut estado_audio = if audio_requerido {
        let mut estado =
            EstadoAudioPuente::nuevo(audio_bridge_rx, offset_hns.clone(), &audio_prepend);
        if let Some(pkt) = primer_paquete_audio {
            estado.empujar_inicial(pkt);
        }
        if let Some(emisor) = &emisor_audio
            && let Err(err) = estado.drenar(emisor, telemetry, capacidad_cola)
        {
            guard.marcar_error(&err.to_string());
            return Err(err);
        }
        Some(estado)
    } else {
        None
    };

    // Bucle de captura + codificación Zero-Copy GPU (sin copias VRAM->CPU ni locks bloqueantes)
    let timeout_ms = (1_000 / encode_cfg.fps.max(1)).clamp(4, 16);
    let mut last_pts = Hns(-1);
    let mut coalesced_drops_previos = 0u64;
    let resultado: Result<(), MambaError> = (|| {
        while !stop_flag.load(Ordering::Acquire) {
            if privacy_paused.load(Ordering::Acquire) {
                registrar_descarte_privacidad(telemetry);
                // Espera corta y reactiva a `stop_flag` y al fin de la pausa (PRB-A4-006).
                for _ in 0..2 {
                    if stop_flag.load(Ordering::Acquire) || !privacy_paused.load(Ordering::Acquire)
                    {
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                continue;
            }
            match source.next_frame(timeout_ms) {
                Ok(Some(frame)) => {
                    telemetry.frames_captured.fetch_add(1, Ordering::Relaxed);
                    // Propagamos los cuadros absorbidos por coalescing del backend (WGC/DXGI).
                    let coalesced = source.coalesced_drops();
                    if coalesced > coalesced_drops_previos {
                        let delta = coalesced - coalesced_drops_previos;
                        coalesced_drops_previos = coalesced;
                        telemetry.dropped_frames.fetch_add(delta, Ordering::Relaxed);
                        telemetry.video_dropped.fetch_add(delta, Ordering::Relaxed);
                    }
                    // PTS no monótono: se descarta el cuadro, nunca se fabrica `last_pts + 1`.
                    if frame.pts <= last_pts {
                        registrar_descarte_pts(telemetry);
                        warn!(
                            pts = frame.pts.raw(),
                            last_pts = last_pts.raw(),
                            "Cuadro descartado por timestamp no monótono"
                        );
                        continue;
                    }
                    last_pts = frame.pts;
                    let pts = frame.pts;
                    let duration = frame.duration;

                    let encoder = guard.encoder_mut().ok_or_else(|| MambaError::Encoder {
                        detalle: "el encoder hardware ya fue liberado".to_owned(),
                    })?;
                    let (textura, lease) = frame.dividir_para_encode();
                    match encoder.encode_con_lease(&textura, lease, pts, duration) {
                        Ok(packets) => {
                            // El lease libera el slot VRAM recién cuando el MFT termina de leerlo.
                            drop(textura);
                            telemetry.frames_encoded.fetch_add(1, Ordering::Relaxed);
                            let muxer = guard.muxer().ok_or_else(|| MambaError::Muxer {
                                detalle: "el muxer fMP4 ya fue finalizado".to_owned(),
                            })?;
                            for raw_pkt in packets {
                                let pkt = if let Some(rebaser) = &mut rebaser_video {
                                    let pts_crudo = raw_pkt.pts;
                                    let rebased = rebaser.rebase_live_video(raw_pkt);
                                    if let Some(offset) = &offset_hns {
                                        publicar_offset_prepend(offset, pts_crudo, rebased.pts);
                                    }
                                    rebased
                                } else {
                                    raw_pkt
                                };
                                enviar_paquete_video(pkt, muxer, telemetry, capacidad_cola)?;
                            }
                            if let (Some(estado), Some(emisor)) = (&mut estado_audio, &emisor_audio)
                            {
                                estado.drenar(emisor, telemetry, capacidad_cola)?;
                            }
                        }
                        Err(err) => {
                            error!(error = %err, "Error codificando cuadro en GPU");
                            return Err(err);
                        }
                    }
                }
                Ok(None) => {
                    if let (Some(estado), Some(emisor)) = (&mut estado_audio, &emisor_audio) {
                        estado.drenar(emisor, telemetry, capacidad_cola)?;
                    }
                }
                Err(err) => {
                    error!(
                        error = %err,
                        capture_lost = true,
                        "Se perdió la fuente de captura durante la grabación"
                    );
                    return Err(err);
                }
            }
        }
        Ok(())
    })();

    if let Some(rebaser) = rebaser_video.take() {
        guard.set_rebaser(rebaser);
    }
    if let (Some(estado), Some(emisor)) = (estado_audio.take(), emisor_audio.take()) {
        guard.set_puente_audio(estado, emisor);
    }

    match resultado {
        Ok(()) => {
            guard.marcar_finalizado();
            guard.cerrar()
        }
        Err(err) => {
            guard.marcar_error(&err.to_string());
            Err(err)
        }
    }
}

fn resolver_objetivo(
    monitors: &[CaptureTarget],
    windows: &[CaptureTarget],
    target_id: Option<&str>,
) -> Result<CaptureTarget, MambaError> {
    if let Some(id) = target_id {
        if let Some(found) = monitors.iter().chain(windows.iter()).find(|t| t.id == id) {
            return Ok(found.clone());
        }
        return Err(MambaError::Validacion {
            campo: "target_id".to_owned(),
            detalle: format!("no se encontró la fuente de captura '{id}'"),
        });
    }

    monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .cloned()
        .ok_or_else(|| MambaError::Captura {
            detalle: "no se detectó ningún monitor disponible para capturar".to_owned(),
        })
}

/// Vuelca un [`DumpPlan`] de Replay en streaming sin materializar el snapshot completo.
///
/// El plan se ejecuta GOP por GOP fuera del lock del ring; cada paquete se escribe directo al
/// muxer fMP4 y el `.mamba.part` se publica atómicamente al terminar.
pub fn volcar_replay_plan_a_fmp4(
    final_mp4_path: &Path,
    config: &MambaConfig,
    audio_tracks: Vec<AudioTrackConfig>,
    plan: &DumpPlan,
) -> Result<MuxStats, MambaError> {
    if let Some(parent) = final_mp4_path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| MambaError::Io {
            contexto: format!("crear carpeta para clip Replay {}", parent.display()),
            source,
        })?;
    }

    let part_path = ruta_temporal_grabacion(final_mp4_path);
    let file = File::create(&part_path).map_err(|source| MambaError::Io {
        contexto: format!("crear archivo temporal Replay {}", part_path.display()),
        source,
    })?;
    let writer = BufWriter::with_capacity(256 * 1024, file);

    let tracks_presentes: Vec<AudioTrackConfig> = if plan.tiene_audio() {
        audio_tracks
    } else {
        Vec::new()
    };

    let mux_cfg = Fmp4MuxerConfig {
        width: normalizar_dimension_par(config.video.width),
        height: normalizar_dimension_par(config.video.height),
        fps: config.video.fps,
        codec: config.video.codec,
        max_fragment_duration: Hns(i64::from(config.video.gop_secs.max(1)) * HNS_PER_SECOND),
        is_hdr: !config.video.hdr_to_sdr,
        io_queue_capacity: 32,
        audio_tracks: tracks_presentes,
    };

    let mut muxer = Fmp4Muxer::nuevo(writer, mux_cfg)?;
    let (capitulos, _origin, _end) = plan.capitulos_iniciales();
    if !capitulos.is_empty() {
        muxer.establecer_capitulos(capitulos);
    }

    plan.for_each_paquete(&mut |item| match item {
        PrependPacket::Video(pkt) => muxer.escribir_paquete(&pkt),
        PrependPacket::Audio(pkt) => muxer.escribir_paquete_audio(&pkt),
    })?;

    let (_writer, stats) = muxer.finalizar()?;
    publicar_archivo(&part_path, final_mp4_path)?;
    Ok(stats)
}

/// Vuelca un [`ReplaySnapshot`] ya comprimido (video + 0..=6 pistas de audio + capítulos `chpl`)
/// directamente a un archivo `.mp4` (`fMP4` crash-safe) sin recodificar (`< 100 ms`).
pub fn volcar_replay_snapshot_a_fmp4(
    final_mp4_path: &Path,
    config: &MambaConfig,
    audio_tracks: Vec<AudioTrackConfig>,
    snapshot: &ReplaySnapshot,
) -> Result<MuxStats, MambaError> {
    if let Some(parent) = final_mp4_path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| MambaError::Io {
            contexto: format!("crear carpeta para clip Replay {}", parent.display()),
            source,
        })?;
    }

    let part_path = ruta_temporal_grabacion(final_mp4_path);
    let file = File::create(&part_path).map_err(|source| MambaError::Io {
        contexto: format!("crear archivo temporal Replay {}", part_path.display()),
        source,
    })?;
    let writer = BufWriter::with_capacity(256 * 1024, file);

    // Filtramos las pistas de audio realmente presentes en el snapshot (preservando Track 1 Master)
    let tracks_presentes: Vec<AudioTrackConfig> = if snapshot.audio.is_empty() {
        Vec::new()
    } else {
        audio_tracks
    };

    let mux_cfg = Fmp4MuxerConfig {
        width: normalizar_dimension_par(config.video.width),
        height: normalizar_dimension_par(config.video.height),
        fps: config.video.fps,
        codec: snapshot
            .video
            .first()
            .map_or(config.video.codec, |v| v.codec),
        max_fragment_duration: Hns(i64::from(config.video.gop_secs.max(1)) * HNS_PER_SECOND),
        is_hdr: !config.video.hdr_to_sdr,
        io_queue_capacity: 32,
        audio_tracks: tracks_presentes,
    };

    let mut muxer = Fmp4Muxer::nuevo(writer, mux_cfg)?;
    if !snapshot.bookmarks.is_empty() {
        muxer.establecer_capitulos(snapshot.bookmarks.clone());
    }

    // Intercalado cronológico exacto de video + audio por PTS para fragmentos alineados a IDR
    let mut audio_idx = 0usize;
    for v in &snapshot.video {
        while audio_idx < snapshot.audio.len() && snapshot.audio[audio_idx].pts <= v.pts {
            muxer.escribir_paquete_audio(&snapshot.audio[audio_idx])?;
            audio_idx += 1;
        }
        muxer.escribir_paquete(v)?;
    }
    while audio_idx < snapshot.audio.len() {
        muxer.escribir_paquete_audio(&snapshot.audio[audio_idx])?;
        audio_idx += 1;
    }

    let (_writer, stats) = muxer.finalizar()?;
    publicar_archivo(&part_path, final_mp4_path)?;
    Ok(stats)
}

/// Prepara y valida la carpeta de grabaciones antes de iniciar cualquier sesión.
///
/// Rechaza rutas vacías, relativas, con `..` o dentro de OneDrive, crea el directorio y
/// comprueba permisos de escritura con `create_new` + limpieza del archivo de prueba.
pub fn preparar_carpeta_grabaciones(
    config: &MambaConfig,
    data_dir: &Path,
) -> Result<PathBuf, MambaError> {
    let raices_onedrive: Vec<PathBuf> = ["OneDrive", "OneDriveCommercial", "OneDriveConsumer"]
        .iter()
        .filter_map(|clave| {
            std::env::var_os(clave)
                .filter(|valor| !valor.is_empty())
                .map(PathBuf::from)
        })
        .collect();
    let dir = if let Some(configurada) = config
        .storage
        .recordings_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let ruta = PathBuf::from(configurada);
        if !ruta.is_absolute() {
            return Err(MambaError::RutaInvalida {
                detalle: format!(
                    "recordings_dir debe ser una ruta absoluta: '{}'",
                    ruta.display()
                ),
            });
        }
        if ruta.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(MambaError::RutaInvalida {
                detalle: format!(
                    "recordings_dir no puede contener '..': '{}'",
                    ruta.display()
                ),
            });
        }
        validar_fuera_de_onedrive(&ruta, &raices_onedrive)?;
        ruta
    } else if let Some(profile) = std::env::var_os("USERPROFILE") {
        let videos = PathBuf::from(profile).join("Videos").join("Mamba");
        if validar_fuera_de_onedrive(&videos, &raices_onedrive).is_ok() {
            videos
        } else {
            data_dir.join("recordings")
        }
    } else {
        data_dir.join("recordings")
    };

    validar_fuera_de_onedrive(&dir, &raices_onedrive)?;
    std::fs::create_dir_all(&dir).map_err(|source| MambaError::Io {
        contexto: format!("crear carpeta de grabaciones {}", dir.display()),
        source,
    })?;

    let prueba = dir.join(format!(
        ".mamba-preflight-{}",
        crate::archivos::sufijo_unico()
    ));
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&prueba)
    {
        Ok(archivo) => drop(archivo),
        Err(source) => {
            return Err(MambaError::Io {
                contexto: format!("probar escritura en {}", dir.display()),
                source,
            });
        }
    }
    if let Err(err) = std::fs::remove_file(&prueba) {
        warn!(
            ruta = %prueba.display(),
            error = %err,
            "No se pudo borrar el archivo de prueba de escritura"
        );
    }
    Ok(dir)
}

/// Resuelve la carpeta de salida para grabaciones, clips de Replay y capturas de pantalla.
///
/// Conserva la firma `-> PathBuf` por compatibilidad con Studio; ante configuración inválida
/// cae a `data_dir.join("recordings")` registrando una advertencia.
#[must_use]
pub fn resolver_carpeta_grabaciones(config: &MambaConfig, data_dir: &Path) -> PathBuf {
    match preparar_carpeta_grabaciones(config, data_dir) {
        Ok(dir) => dir,
        Err(err) => {
            let respaldo = data_dir.join("recordings");
            warn!(
                error = %err,
                ruta = %respaldo.display(),
                "Carpeta de grabaciones configurada inválida; usando respaldo local"
            );
            respaldo
        }
    }
}

/// Hash FNV-1a de 64 bits sin dependencias para preservar información de nombres Unicode.
fn fnv1a64(texto: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in texto.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Indica si el nombre base es reservado por Windows (con o sin extensión).
fn es_nombre_reservado_windows(base: &str) -> bool {
    let normalizado = base.trim_end_matches([' ', '.']);
    if normalizado.is_empty() {
        return false;
    }
    let mayus = normalizado.to_ascii_uppercase();
    if matches!(mayus.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    if let Some(resto) = mayus
        .strip_prefix("COM")
        .or_else(|| mayus.strip_prefix("LPT"))
    {
        return matches!(resto, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9");
    }
    false
}

/// Sanitiza un nombre de juego/ventana para uso seguro como segmento de nombre de archivo Windows.
///
/// Rechaza nombres reservados (`CON`, `NUL`, `COM1..9`, `LPT1..9`), recorta espacios y puntos
/// finales, conserva información de Unicode y caracteres transformados mediante un sufijo hash
/// FNV-1a de 8 hexádigitos, y limita el resultado a 36 bytes.
#[must_use]
pub fn sanitizar_nombre(nombre: &str) -> String {
    const LONGITUD_MAXIMA: usize = 36;
    const LONGITUD_HASH: usize = 8;

    let original = nombre.trim();
    let reservado = es_nombre_reservado_windows(original.split('.').next().unwrap_or(""));
    let mut base = String::new();
    let mut transformado = reservado;

    for c in original.chars() {
        if c.is_ascii_alphanumeric() {
            base.push(c);
        } else {
            base.push('_');
            transformado = true;
        }
    }
    let limite_base = if transformado {
        LONGITUD_MAXIMA
            .saturating_sub(LONGITUD_HASH)
            .saturating_sub(1)
            .saturating_sub(if reservado { 10 } else { 0 })
    } else {
        LONGITUD_MAXIMA
    };
    base.truncate(limite_base);
    let base = base.trim_matches('_');

    if base.is_empty() && !reservado {
        return if transformado {
            let hash = fnv1a64(original);
            format!("Captura_{hash:0LONGITUD_HASH$x}")
        } else {
            "Captura".to_owned()
        };
    }

    let prefijo = if reservado { "Reservado_" } else { "" };
    let mut resultado = format!("{prefijo}{base}");
    if transformado {
        let hash = fnv1a64(original);
        resultado.push('_');
        resultado.push_str(&format!("{hash:0LONGITUD_HASH$x}"));
    }
    resultado.truncate(LONGITUD_MAXIMA);
    resultado.trim_end_matches('_').to_owned()
}

/// Ejecuta un pipeline completo determinista (*Fake* Capture → *Fake* Encoder → `AsyncFmp4Muxer`)
/// para validar la orquestación end-to-end en CI sin GPU física.
pub fn ejecutar_pipeline_simulado(
    archivo_salida: &Path,
    width: u32,
    height: u32,
    fps: u32,
    total_frames: u64,
    codec: mamba_common::config::VideoCodec,
) -> Result<RecordingStats, MambaError> {
    use mamba_capture::fake::FakeFrameSource;
    use mamba_common::config::{RateControlMode, VideoConfig};
    use mamba_common::media::VideoPixelFormat;
    use mamba_encode::fake::FakeVideoEncoder;

    let base_cfg = VideoConfig {
        width,
        height,
        fps,
        codec,
        rate_control: RateControlMode::Cqp,
        ..VideoConfig::default()
    };

    let encode_cfg = VideoEncodingConfig::desde_video_config(&base_cfg);
    encode_cfg.validar()?;

    let mut source = FakeFrameSource::nuevo(
        width,
        height,
        fps,
        DEFAULT_GPU_TEXTURE_POOL_SIZE,
        total_frames,
        VideoPixelFormat::Nv12,
    );
    let mut encoder = FakeVideoEncoder::nuevo(encode_cfg.clone())?;
    let muxer = AsyncFmp4Muxer::crear_archivo(
        archivo_salida,
        Fmp4MuxerConfig {
            width,
            height,
            fps,
            codec,
            max_fragment_duration: Hns(2 * HNS_PER_SECOND),
            is_hdr: false,
            io_queue_capacity: 16,
            audio_tracks: Vec::new(),
        },
    )?;

    let mut captured = 0u64;
    let mut encoded = 0u64;
    let telemetry = LivePipelineTelemetry::default();

    while let Some(frame) = source.next_frame(16)? {
        captured += 1;
        telemetry.frames_captured.fetch_add(1, Ordering::Relaxed);
        let packets = encoder.encode(&(), frame.pts, frame.duration)?;
        telemetry.frames_encoded.fetch_add(1, Ordering::Relaxed);
        for pkt in packets {
            encoded += 1;
            muxer.enviar_bloqueante(pkt)?;
            registrar_envio_exitoso(&telemetry);
        }
    }
    for pkt in encoder.drain()? {
        encoded += 1;
        muxer.enviar_bloqueante(pkt)?;
    }

    let mux_stats = muxer.finalizar()?;
    Ok(RecordingStats {
        frames_captured: captured,
        frames_encoded: encoded,
        dropped_frames: telemetry.dropped_frames(),
        fragments_written: mux_stats.fragments_written,
        bytes_written: mux_stats.bytes_written,
        duration_ms: Milliseconds(mux_stats.duration_ms.raw()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mamba_common::audio::AudioCodec;
    use mamba_common::config::{RateControlMode, VideoCodec, VideoConfig};
    use mamba_common::types::TrackIndex;
    use mamba_encode::fake::FakeVideoEncoder;
    use mamba_mux::truncar_y_validar_fmp4;

    fn limpiar_dir(dir: &Path) {
        if let Err(err) = std::fs::remove_dir_all(dir) {
            warn!(ruta = %dir.display(), error = %err, "No se pudo limpiar directorio temporal de test");
        }
    }

    fn dir_temporal(etiqueta: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mamba_{etiqueta}_{}_{}",
            std::process::id(),
            crate::archivos::sufijo_unico()
        ));
        if let Err(err) = std::fs::create_dir_all(&dir) {
            warn!(ruta = %dir.display(), error = %err, "No se pudo crear directorio temporal de test");
        }
        dir
    }

    fn configuracion_muxer_prueba(codec: VideoCodec) -> Fmp4MuxerConfig {
        Fmp4MuxerConfig {
            width: 320,
            height: 180,
            fps: 30,
            codec,
            max_fragment_duration: Hns(HNS_PER_SECOND),
            is_hdr: false,
            io_queue_capacity: 8,
            audio_tracks: Vec::new(),
        }
    }

    fn configuracion_encoder_prueba(codec: VideoCodec) -> VideoEncodingConfig {
        let cfg = VideoConfig {
            width: 320,
            height: 180,
            fps: 30,
            codec,
            rate_control: RateControlMode::Cqp,
            ..VideoConfig::default()
        };
        VideoEncodingConfig::desde_video_config(&cfg)
    }

    fn paquete_audio_prueba(track: u8, pts_hns: i64) -> EncodedAudioPacket {
        EncodedAudioPacket {
            track: TrackIndex::new(track).unwrap_or(TrackIndex::MASTER),
            pts: Hns(pts_hns),
            duration: Hns(213_333),
            codec: AudioCodec::AacLc,
            data: vec![0xAA; 16],
            codec_private_data: None,
        }
    }

    #[test]
    fn pipeline_simulado_e2e_genera_fmp4_crash_safe_para_los_tres_codecs() -> Result<(), MambaError>
    {
        let dir = dir_temporal("e2e_sim");
        for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
            let file = dir.join(format!("sim_{codec:?}.mp4"));
            let stats = ejecutar_pipeline_simulado(&file, 1920, 1080, 60, 240, codec)?;
            assert_eq!(stats.frames_captured, 240);
            assert_eq!(stats.frames_encoded, 240);
            assert_eq!(stats.dropped_frames, 0);
            assert_eq!(stats.fragments_written, 2);

            let bytes = std::fs::read(&file).map_err(|source| MambaError::Io {
                contexto: "leer mp4 simulado".to_owned(),
                source,
            })?;
            let insp = inspeccionar_fmp4(&bytes)?;
            assert!(insp.has_ftyp && insp.has_moov);
            assert_eq!(insp.complete_fragments.len(), 2);
            assert!(insp.timestamps_monotonicos());

            // Simulación de crash cortando a mitad del segundo fragmento
            let tras_crash = truncar_y_validar_fmp4(&bytes, bytes.len() - 200)?;
            assert!(tras_crash.has_ftyp && tras_crash.has_moov);
            assert_eq!(tras_crash.complete_fragments.len(), 1);
            assert!(tras_crash.timestamps_monotonicos());
            assert!(file.exists() && file.metadata().map(|m| m.len() > 0).unwrap_or(false));
        }
        // Grabación headless completa: sin `.mamba.part` huérfanos al terminar.
        let partes = std::fs::read_dir(&dir)
            .map_err(|source| MambaError::Io {
                contexto: "verificar ausencia de .mamba.part".to_owned(),
                source,
            })?
            .flatten()
            .filter(|e| e.path().to_string_lossy().ends_with(".mamba.part"))
            .count();
        assert_eq!(partes, 0, "quedaron archivos .mamba.part huérfanos");
        limpiar_dir(&dir);
        Ok(())
    }

    #[test]
    #[ignore = "requiere encoder hardware"]
    fn pipeline_gpu_real_zero_copy_y_crash_safety() -> Result<(), MambaError> {
        let dir = dir_temporal("e2e_gpu");
        let mut cfg = MambaConfig::default();
        cfg.storage.recordings_dir = Some(dir.to_string_lossy().into_owned());
        cfg.video.width = 1280;
        cfg.video.height = 720;
        cfg.video.fps = 60;
        cfg.video.gop_secs = 1;

        let params = StartRecordingParams {
            game_name: Some("TestGpuM1".to_owned()),
            codec: Some(VideoCodec::H264),
            fps: Some(60),
            ..StartRecordingParams::default()
        };

        let session = ActiveRecordingSession::iniciar(&cfg, &dir, &params)?;
        std::thread::sleep(Duration::from_secs(10));
        let finished = session.detener()?;

        println!(
            "GPU 10s stats: captured={} encoded={} dropped={}",
            finished.stats.frames_captured,
            finished.stats.frames_encoded,
            finished.stats.dropped_frames
        );
        // La contabilidad ahora incluye los cuadros absorbidos por coalescing de WGC; permitimos
        // como máximo 1 cuadro de arranque y exigimos que todos los capturados se codifiquen.
        assert!(
            finished.stats.dropped_frames <= 1,
            "coalescing excesivo en captura real 10 s: {}",
            finished.stats.dropped_frames
        );
        assert_eq!(
            finished.stats.frames_encoded, finished.stats.frames_captured,
            "todos los cuadros capturados deben llegar al encoder"
        );
        assert!(
            finished.stats.frames_encoded > 0,
            "la captura real de 10 s no entregó ningún cuadro"
        );
        let raw = std::fs::read(&finished.info.file_path).map_err(|source| MambaError::Io {
            contexto: "leer mp4 real GPU".to_owned(),
            source,
        })?;
        let insp = inspeccionar_fmp4(&raw)?;
        assert!(insp.has_ftyp && insp.has_moov);
        assert!(!insp.complete_fragments.is_empty());
        assert!(insp.timestamps_monotonicos());
        println!(
            "captura GPU 10 s: frames={} bytes={} fragmentos={}",
            finished.stats.frames_encoded,
            raw.len(),
            insp.complete_fragments.len()
        );

        if insp.complete_fragments.len() >= 2 {
            let tras_crash = truncar_y_validar_fmp4(&raw, raw.len().saturating_sub(256))?;
            assert!(tras_crash.has_ftyp && tras_crash.has_moov);
            assert!(!tras_crash.complete_fragments.is_empty());
            assert!(tras_crash.timestamps_monotonicos());
        }

        limpiar_dir(&dir);
        Ok(())
    }

    #[test]
    #[ignore = "requiere encoder hardware"]
    fn pipeline_benchmark_gpu_real_1080p60_zero_copy_y_crash() -> Result<(), MambaError> {
        use mamba_capture::sys::d3d11::{GpuProcessorConfig, GpuVideoProcessor};

        let dir = dir_temporal("bench_gpu");
        let file = dir.join("bench_1080p60_hw.mp4");

        let gpu = D3D11GpuContext::crear()?;
        let mut proc = GpuVideoProcessor::crear(
            gpu.clone(),
            GpuProcessorConfig {
                input_width: 1440,
                input_height: 1080,
                output_width: 1920,
                output_height: 1080,
                fps: 60,
                stretch_4_3_to_16_9: true,
                hdr_to_sdr: true,
                output_format: mamba_common::media::VideoPixelFormat::Nv12,
                pool_size: DEFAULT_GPU_TEXTURE_POOL_SIZE,
            },
        )?;

        let video_cfg = VideoConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            gop_secs: 1,
            ..VideoConfig::default()
        };
        let encode_cfg = VideoEncodingConfig::desde_video_config(&video_cfg);

        let mut encoder = MfHardwareEncoder::crear(gpu.device(), encode_cfg.clone())?;
        let muxer = AsyncFmp4Muxer::crear_archivo(
            &file,
            Fmp4MuxerConfig {
                width: 1920,
                height: 1080,
                fps: 60,
                codec: VideoCodec::H264,
                max_fragment_duration: Hns(HNS_PER_SECOND),
                is_hdr: false,
                io_queue_capacity: 24,
                audio_tracks: Vec::new(),
            },
        )?;

        // Textura fuente 4:3 (1440x1080) en VRAM pura (CPUAccessFlags = 0)
        let src_tex = gpu.crear_textura_vram_bgra8(1440, 1080)?;

        let mut sampler = crate::sys::metrics::ProcessMetricsSampler::nuevo();
        let _muestra_inicial = sampler.cpu_pct();

        let frame_dur = encode_cfg.frame_duration_hns();
        let mut encoded_frames = 0u64;
        let mut dropped = 0u64;
        let inicio = std::time::Instant::now();

        for idx in 0..180u64 {
            let pts = Hns(i64::try_from(idx).unwrap_or(0) * frame_dur.raw());
            let captured = proc.procesar_frame(&src_tex, None, pts, frame_dur)?;
            if let Some(frame) = captured {
                let pts_frame = frame.pts;
                let dur_frame = frame.duration;
                let (textura, lease) = frame.dividir_para_encode();
                let packets = encoder.encode_con_lease(&textura, lease, pts_frame, dur_frame)?;
                drop(textura);
                for pkt in packets {
                    encoded_frames += 1;
                    if !muxer.intentar_enviar(pkt)? {
                        dropped += 1;
                    }
                }
            } else {
                dropped += 1;
            }
            let target_elapsed = Duration::from_micros((idx + 1) * 16_666);
            if let Some(rest) = target_elapsed.checked_sub(inicio.elapsed()) {
                std::thread::sleep(rest);
            }
        }

        for pkt in encoder.drain()? {
            encoded_frames += 1;
            muxer.enviar_bloqueante(pkt)?;
        }

        let cpu_pct = sampler.cpu_pct();
        let ram_mb = sampler.ram_mb();
        let stats = muxer.finalizar()?;

        assert_eq!(dropped, 0);
        assert!(encoded_frames >= 170);
        assert!(stats.fragments_written >= 2);

        let raw = std::fs::read(&file).map_err(|source| MambaError::Io {
            contexto: "leer mp4 benchmark GPU".to_owned(),
            source,
        })?;
        let insp = inspeccionar_fmp4(&raw)?;
        assert!(insp.has_ftyp && insp.has_moov);
        assert!(insp.complete_fragments.len() >= 2);
        assert!(insp.timestamps_monotonicos());

        let tras_crash = truncar_y_validar_fmp4(&raw, raw.len().saturating_sub(512))?;
        assert!(tras_crash.has_ftyp && tras_crash.has_moov);
        assert!(!tras_crash.complete_fragments.is_empty());
        assert!(tras_crash.timestamps_monotonicos());

        eprintln!(
            "[BENCH M1 GPU 1080p60] Encoder={} | Frames={} | Dropped={} | Fragmentos={} | Bytes={} | CrashRecup={} frag ({} ms) | CPU={:.2}% | RAM={:.2} MB",
            encoder.info().name,
            encoded_frames,
            dropped,
            stats.fragments_written,
            raw.len(),
            tras_crash.complete_fragments.len(),
            tras_crash.playable_duration_ms(),
            cpu_pct,
            ram_mb
        );

        limpiar_dir(&dir);
        Ok(())
    }

    #[test]
    fn publicar_archivo_no_sobrescribe_y_preserva_ambos_clips() -> Result<(), MambaError> {
        let dir = dir_temporal("publicar");
        let destino = dir.join("Mamba_FiveM.mp4");
        let part_a = dir.join("a.mamba.part");
        let part_b = dir.join("b.mamba.part");
        std::fs::write(&part_a, b"clip-a").map_err(|source| MambaError::Io {
            contexto: "crear part a".to_owned(),
            source,
        })?;
        std::fs::write(&part_b, b"clip-b").map_err(|source| MambaError::Io {
            contexto: "crear part b".to_owned(),
            source,
        })?;

        let primero = publicar_archivo(&part_a, &destino)?;
        assert_eq!(primero, destino);
        let segundo = publicar_archivo(&part_b, &destino)?;
        assert_ne!(segundo, destino);
        assert!(primero.exists() && segundo.exists());
        assert!(!part_a.exists() && !part_b.exists());
        assert_eq!(
            std::fs::read(&primero).map_err(|source| MambaError::Io {
                contexto: "leer primero".to_owned(),
                source,
            })?,
            b"clip-a"
        );
        assert_eq!(
            std::fs::read(&segundo).map_err(|source| MambaError::Io {
                contexto: "leer segundo".to_owned(),
                source,
            })?,
            b"clip-b"
        );
        limpiar_dir(&dir);
        Ok(())
    }

    #[test]
    fn sanitizar_nombre_rechaza_reservados_y_recorta_bordes() {
        let reservados = [
            "CON", "con", "PRN", "AUX", "NUL", "COM1", "COM9", "LPT1", "LPT9", "CON.txt",
            "nul.mp4", "COM1  ", "LPT9.log",
        ];
        for nombre in reservados {
            let limpio = sanitizar_nombre(nombre);
            assert!(
                !es_nombre_reservado_windows(&limpio),
                "'{nombre}' produjo reservado '{limpio}'"
            );
            assert!(
                !limpio.ends_with([' ', '.']),
                "'{limpio}' termina en espacio/punto"
            );
            assert!(limpio.len() <= 36);
        }
        assert_eq!(sanitizar_nombre("FiveM"), "FiveM");
        let bordes = sanitizar_nombre("  FiveM...   ");
        assert!(bordes.starts_with("FiveM_"));
        assert!(!bordes.ends_with('_'));
        assert_eq!(sanitizar_nombre(""), "Captura");
    }

    #[test]
    fn sanitizar_nombre_preserva_unicode_y_evita_colisiones() {
        assert_ne!(sanitizar_nombre("FiveM"), sanitizar_nombre("Five M"));
        assert_ne!(sanitizar_nombre("FiveM"), sanitizar_nombre("FiveM🎮"));
        assert_ne!(sanitizar_nombre("Five M"), sanitizar_nombre("Five_M"));
        assert_eq!(
            sanitizar_nombre("ACCENTO_áéíóú"),
            sanitizar_nombre("ACCENTO_áéíóú")
        );
        let largo = "J".repeat(200);
        assert!(sanitizar_nombre(&largo).len() <= 36);
        let unicode_largo = format!("{}🎮", "Ñ".repeat(100));
        assert!(sanitizar_nombre(&unicode_largo).len() <= 36);
    }

    #[test]
    fn preparar_carpeta_grabaciones_valida_rutas_y_hace_preflight() -> Result<(), MambaError> {
        let data_dir = dir_temporal("data");
        let buena = dir_temporal("grabaciones");
        let mut cfg = MambaConfig::default();
        cfg.storage.recordings_dir = Some(buena.to_string_lossy().into_owned());
        assert_eq!(preparar_carpeta_grabaciones(&cfg, &data_dir)?, buena);

        cfg.storage.recordings_dir = Some(r"C:\Users\Test\OneDrive\Videos\Mamba".to_owned());
        assert!(matches!(
            preparar_carpeta_grabaciones(&cfg, &data_dir),
            Err(MambaError::RutaEnOneDrive { .. })
        ));
        assert_eq!(
            resolver_carpeta_grabaciones(&cfg, &data_dir),
            data_dir.join("recordings")
        );

        cfg.storage.recordings_dir = Some("grabaciones/relativas".to_owned());
        assert!(matches!(
            preparar_carpeta_grabaciones(&cfg, &data_dir),
            Err(MambaError::RutaInvalida { .. })
        ));

        cfg.storage.recordings_dir = Some(format!("{}\\..\\otra", buena.display()));
        assert!(matches!(
            preparar_carpeta_grabaciones(&cfg, &data_dir),
            Err(MambaError::RutaInvalida { .. })
        ));

        cfg.storage.recordings_dir = Some("   ".to_owned());
        assert!(preparar_carpeta_grabaciones(&cfg, &data_dir)?.is_absolute());

        limpiar_dir(&buena);
        limpiar_dir(&data_dir);
        Ok(())
    }

    #[test]
    fn guarda_de_sesion_unica_rechaza_doble_inicio() {
        assert!(!sesion_activa());
        let guarda = adquirir_sesion_unica();
        assert!(guarda.is_ok());
        assert!(sesion_activa());
        let segunda = adquirir_sesion_unica();
        assert!(segunda.is_err());
        drop(guarda);
        assert!(!sesion_activa());
        assert!(adquirir_sesion_unica().is_ok());
        assert!(!sesion_activa());
    }

    #[test]
    fn telemetria_lock_free_contabiliza_descartes_y_cola() {
        let tel = LivePipelineTelemetry::default();
        registrar_cola_llena(&tel, 8);
        assert_eq!(tel.queue_depth(), 8);
        registrar_envio_exitoso(&tel);
        assert_eq!(tel.queue_depth(), 7);
        registrar_descarte_video(&tel, 8);
        registrar_descarte_audio(&tel, 8, "test de telemetría");
        registrar_descarte_privacidad(&tel);
        tel.frames_captured.fetch_add(10, Ordering::Relaxed);
        tel.frames_encoded.fetch_add(9, Ordering::Relaxed);
        tel.prepend_packets.fetch_add(4, Ordering::Relaxed);
        assert_eq!(tel.video_dropped(), 1);
        assert_eq!(tel.audio_dropped(), 1);
        assert_eq!(tel.privacy_dropped(), 1);
        assert_eq!(tel.dropped_frames(), 3);
        assert_eq!(tel.queue_depth(), 8);
        assert_eq!(tel.frames_captured(), 10);
        assert_eq!(tel.frames_encoded(), 9);
        assert_eq!(tel.prepend_packets(), 4);
    }

    #[test]
    fn audio_tracks_coherentes_evita_pistas_fantasma_si_falla_el_audio() {
        use mamba_common::types::BitrateKbps;

        let planificadas = vec![AudioTrackConfig::estandar(
            TrackIndex::MASTER,
            "Master Mix",
            AudioCodec::AacLc,
            BitrateKbps(128),
        )];
        assert!(audio_tracks_coherentes(None, planificadas.clone()).is_empty());
        let muestra = paquete_audio_prueba(1, 0);
        assert_eq!(
            audio_tracks_coherentes(Some(&muestra), planificadas.clone()).len(),
            1
        );
        assert!(audio_tracks_coherentes(None, Vec::new()).is_empty());
    }

    /// Escritor que simula un fallo de disco para forzar el cierre del hilo I/O del muxer.
    struct EscritorQueFalla;

    impl std::io::Write for EscritorQueFalla {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("disco lleno simulado"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn enviar_paquete_video_protege_keyframe_y_registra_descarte() -> Result<(), MambaError> {
        let encode_cfg = configuracion_encoder_prueba(VideoCodec::H264);
        let dur = encode_cfg.frame_duration_hns();
        let tel = LivePipelineTelemetry::default();
        let muxer = AsyncFmp4Muxer::con_writer(
            EscritorQueFalla,
            configuracion_muxer_prueba(VideoCodec::H264),
        )?;

        // El hilo I/O falla al escribir y cierra el canal acotado; el keyframe debe propagar el error.
        let mut keyframe_perdido = false;
        for idx in 0..32u64 {
            let pts = Hns(i64::try_from(idx).unwrap_or(0) * dur.raw());
            let pkt = EncodedVideoPacket {
                pts,
                dts: pts,
                duration: dur,
                is_keyframe: true,
                codec: VideoCodec::H264,
                data: vec![0x65; 16],
                codec_private_data: None,
            };
            if enviar_paquete_video(pkt, &muxer, &tel, 8).is_err() {
                keyframe_perdido = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            keyframe_perdido,
            "El keyframe debió propagar el fallo del muxer"
        );
        assert_eq!(tel.keyframe_dropped(), 1);
        assert_eq!(tel.video_dropped(), 1);
        assert_eq!(tel.dropped_frames(), 1);
        Ok(())
    }

    #[test]
    fn esperar_muestras_audio_distingue_exito_fallo_y_timeout() {
        let (tx, rx) = mpsc::sync_channel(2);
        assert!(matches!(
            esperar_muestras_audio(&rx, Duration::from_millis(10)),
            Err(MambaError::Captura { .. })
        ));
        if let Err(err) = tx.send(paquete_audio_prueba(1, 0)) {
            warn!(error = %err, "Canal de prueba cerrado inesperadamente");
        }
        assert!(esperar_muestras_audio(&rx, Duration::from_millis(10)).is_ok());
        drop(tx);
        assert!(matches!(
            esperar_muestras_audio(&rx, Duration::from_millis(10)),
            Err(MambaError::Captura { .. })
        ));
    }

    #[test]
    fn puente_audio_sin_mutex_aplica_offset_y_mantiene_monotonia() -> Result<(), MambaError> {
        use mamba_common::types::BitrateKbps;

        let (tx, rx) = mpsc::sync_channel(8);
        let offset = Arc::new(AtomicI64::new(OFFSET_PREPEND_NO_SET));
        let mut estado = EstadoAudioPuente::nuevo(rx, Some(Arc::clone(&offset)), &[]);
        let mut cfg = configuracion_muxer_prueba(VideoCodec::H264);
        cfg.audio_tracks = vec![AudioTrackConfig::estandar(
            TrackIndex::MASTER,
            "Master Mix",
            AudioCodec::AacLc,
            BitrateKbps(128),
        )];
        let muxer = AsyncFmp4Muxer::con_writer(std::io::sink(), cfg)?;
        let emisor = muxer.clon_emisor_audio()?;

        if let Err(err) = tx.send(paquete_audio_prueba(1, 100)) {
            warn!(error = %err, "No se pudo enviar muestra al puente");
        }
        let tel = LivePipelineTelemetry::default();
        // Sin offset de video, los paquetes permanecen en el canal acotado sin rebasear.
        assert_eq!(
            estado
                .rebase_si_corresponde(paquete_audio_prueba(1, 100))
                .pts,
            Hns(100)
        );
        estado.drenar(&emisor, &tel, 8)?;
        assert_eq!(tel.audio_dropped(), 0);

        publicar_offset_prepend(&offset, Hns(100), Hns(1_000_100));
        assert_eq!(offset.load(Ordering::Acquire), 1_000_000);
        let primero = estado.rebase_si_corresponde(paquete_audio_prueba(1, 100));
        assert_eq!(primero.pts, Hns(1_000_100));
        let segundo = estado.rebase_si_corresponde(paquete_audio_prueba(1, 100));
        assert_eq!(segundo.pts, Hns(1_000_100 + 213_333));

        if let Err(err) = tx.send(paquete_audio_prueba(1, 100)) {
            warn!(error = %err, "No se pudo enviar muestra al puente");
        }
        estado.drenar(&emisor, &tel, 8)?;
        Ok(())
    }

    /// Codificador *Fake* que inyecta un fallo controlado en `drain()` sin GPU.
    struct EncoderConDrainFallido {
        interno: FakeVideoEncoder,
    }

    impl VideoEncoder for EncoderConDrainFallido {
        type Surface = ();

        fn info(&self) -> &mamba_common::media::EncoderInfo {
            self.interno.info()
        }

        fn encode(
            &mut self,
            surface: &Self::Surface,
            pts: Hns,
            duration: Hns,
        ) -> Result<Vec<EncodedVideoPacket>, MambaError> {
            self.interno.encode(surface, pts, duration)
        }

        fn drain(&mut self) -> Result<Vec<EncodedVideoPacket>, MambaError> {
            Err(MambaError::Encoder {
                detalle: "fallo inyectado en drain()".to_owned(),
            })
        }
    }

    #[test]
    fn grabacion_guard_cierre_ordenado_publica_part_recuperable() -> Result<(), MambaError> {
        let dir = dir_temporal("guard_ok");
        let part = dir.join("rec.mamba.part");
        let final_mp4 = dir.join("rec.mp4");
        let cfg = configuracion_muxer_prueba(VideoCodec::H264);
        let encode_cfg = configuracion_encoder_prueba(VideoCodec::H264);
        let mut encoder = FakeVideoEncoder::nuevo(encode_cfg.clone())?;
        let muxer = AsyncFmp4Muxer::crear_archivo(&part, cfg)?;
        let tel = Arc::new(LivePipelineTelemetry::default());
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let mut guard = GrabacionGuard::<FakeVideoEncoder>::nuevo(&part, tel.clone(), done_tx);

        let frame_dur = encode_cfg.frame_duration_hns();
        for idx in 0..35u64 {
            let pts = Hns(i64::try_from(idx).unwrap_or(0) * frame_dur.raw());
            for pkt in encoder.encode(&(), pts, frame_dur)? {
                muxer.enviar_bloqueante(pkt)?;
                tel.frames_encoded.fetch_add(1, Ordering::Relaxed);
            }
        }
        guard.set_encoder_muxer(encoder, muxer, 8);
        guard.marcar_finalizado();
        assert!(guard.cerrar().is_ok());
        assert!(matches!(done_rx.try_recv(), Ok(Ok(_))));

        let raw = std::fs::read(&part).map_err(|source| MambaError::Io {
            contexto: "leer part finalizado".to_owned(),
            source,
        })?;
        let insp = inspeccionar_fmp4(&raw)?;
        assert!(insp.has_ftyp && insp.has_moov);
        assert!(!insp.complete_fragments.is_empty());
        assert!(MuxFmp4Validator.validate(&raw)?.complete_fragments > 0);

        let publicado = publicar_archivo(&part, &final_mp4)?;
        assert_eq!(publicado, final_mp4);
        assert!(!part.exists());
        limpiar_dir(&dir);
        Ok(())
    }

    #[test]
    fn grabacion_guard_error_inyectado_en_drain_deja_part_recuperable() -> Result<(), MambaError> {
        let dir = dir_temporal("guard_drain_err");
        let part = dir.join("rec.mamba.part");
        let cfg = configuracion_muxer_prueba(VideoCodec::H264);
        let encode_cfg = configuracion_encoder_prueba(VideoCodec::H264);
        let interno = FakeVideoEncoder::nuevo(encode_cfg.clone())?;
        let mut encoder = EncoderConDrainFallido { interno };
        let muxer = AsyncFmp4Muxer::crear_archivo(&part, cfg)?;
        let tel = Arc::new(LivePipelineTelemetry::default());
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let mut guard =
            GrabacionGuard::<EncoderConDrainFallido>::nuevo(&part, tel.clone(), done_tx);

        let frame_dur = encode_cfg.frame_duration_hns();
        for idx in 0..35u64 {
            let pts = Hns(i64::try_from(idx).unwrap_or(0) * frame_dur.raw());
            for pkt in encoder.encode(&(), pts, frame_dur)? {
                muxer.enviar_bloqueante(pkt)?;
            }
        }
        guard.set_encoder_muxer(encoder, muxer, 8);
        guard.marcar_error("fallo inyectado antes del cierre");
        assert!(guard.cerrar().is_err());
        assert!(matches!(done_rx.try_recv(), Ok(Err(_))));
        drop(guard);

        // El .part finalizado conserva un prefijo fMP4 válido recuperable por el watcher.
        let raw = std::fs::read(&part).map_err(|source| MambaError::Io {
            contexto: "leer part recuperable".to_owned(),
            source,
        })?;
        let insp = inspeccionar_fmp4(&raw)?;
        assert!(insp.has_ftyp && insp.has_moov);
        assert!(!insp.complete_fragments.is_empty());
        limpiar_dir(&dir);
        Ok(())
    }

    #[test]
    fn grabacion_guard_error_antes_de_cabecera_borra_part() {
        let dir = dir_temporal("guard_init_err");
        let part = dir.join("rec.mamba.part");
        if let Err(err) = std::fs::write(&part, b"cabecera-invalida") {
            warn!(error = %err, "No se pudo crear part de prueba");
        }
        let tel = Arc::new(LivePipelineTelemetry::default());
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let mut guard = GrabacionGuard::<FakeVideoEncoder>::nuevo(&part, tel, done_tx);
        guard.marcar_error("fallo de inicialización antes de crear muxer");
        drop(guard);
        assert!(!part.exists());
        assert!(matches!(done_rx.try_recv(), Ok(Err(_))));
        limpiar_dir(&dir);
    }
}
