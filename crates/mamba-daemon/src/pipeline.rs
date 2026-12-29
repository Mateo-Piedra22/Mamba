//! Orquestador del pipeline de video Zero-Copy GPU (`mamba-capture` → `mamba-encode` → `mamba-mux`).
//!
//! Actúa como **Composition Root** único: ninguno de los crates de dominio se conoce entre sí;
//! este módulo comparte el `ID3D11Device` multihilo entre captura y Media Foundation Async MFT
//! para mantener **0 bytes de video sin comprimir copiados al CPU**.

use std::collections::HashMap;
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mamba_audio::{ActiveAudioRecording, AtomicChannelControl, VuSharedSink};
use mamba_capture::sys::WindowsCaptureSource;
use mamba_capture::sys::d3d11::D3D11GpuContext;
use mamba_capture::sys::targets::WindowsTargetEnumerator;
use mamba_capture::{CaptureSessionConfig, FrameSource, TargetEnumerator};
use mamba_common::audio::{AudioChannelConfig, AudioTrackConfig};
use mamba_common::config::MambaConfig;
use mamba_common::constants::HNS_PER_SECOND;
use mamba_common::error::MambaError;
use mamba_common::ipc::{FivemAudioMode, ListCaptureTargetsResult, StartRecordingParams};
use mamba_common::media::{
    CaptureBackendKind, CaptureTarget, DEFAULT_GPU_TEXTURE_POOL_SIZE, RecordingStats,
    VideoEncodingConfig, normalizar_dimension_par,
};
use mamba_common::paths::validar_fuera_de_onedrive;
use mamba_common::types::{Hns, Milliseconds};
use mamba_encode::sys::{MfHardwareEncoder, WindowsEncoderDetector};
use mamba_encode::{EncoderDetector, VideoEncoder};
use mamba_mux::{AsyncFmp4Muxer, Fmp4Muxer, Fmp4MuxerConfig, MuxStats, inspeccionar_fmp4};
use mamba_replay::{PrependPlan, PrependStreamRebaser, ReplaySnapshot};
use mamba_watcher::recovery::{Fmp4PrefixValidator, ValidFmp4Prefix, ruta_temporal_grabacion};
use tracing::{error, info, warn};

use crate::sys::thread_prio::{elevar_hilo_captura, marca_temporal_local_compacta};

/// Contadores atómicos lock-free leídos desde `daemon.status` sin tocar mutex en el loop de cuadros.
#[derive(Debug, Default)]
pub struct LivePipelineTelemetry {
    /// Total de cuadros entregados por WGC/DXGI y procesados en VRAM.
    pub frames_captured: AtomicU64,
    /// Total de paquetes comprimidos emitidos por el encoder hardware.
    pub frames_encoded: AtomicU64,
    /// Total de cuadros descartados por contención del pool o disco lento.
    pub dropped_frames: AtomicU64,
}

/// Información inmutable de inicio de una grabación activa.
#[derive(Debug, Clone)]
pub struct RecordingStartupInfo {
    /// Identificador único de sesión.
    pub session_id: String,
    /// Ruta absoluta del archivo `.mp4` (`fMP4` crash-safe).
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
    /// Metadatos iniciales de la sesión.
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
        audio_plan: Option<AudioRecordingPlan>,
        prepend_plan: Option<PrependPlan>,
        privacy_paused: Arc<AtomicBool>,
    ) -> Result<Self, MambaError> {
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

        let encode_cfg = VideoEncodingConfig::desde_video_config(&video_cfg);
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
            hdr_to_sdr: video_cfg.hdr_to_sdr,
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
        let out_dir = resolver_carpeta_grabaciones(config, data_dir);
        let file_name = format!("Mamba_{}_{stamp}.mp4", sanitizar_nombre(&game_name));
        let file_path = out_dir.join(file_name);
        let part_path = ruta_temporal_grabacion(&file_path);
        let prepended_ms = prepend_plan
            .as_ref()
            .map_or(Milliseconds::ZERO, PrependPlan::prepended_duration_ms);

        let audio_tracks_for_mux = audio_plan
            .as_ref()
            .map(|p| p.tracks.clone())
            .unwrap_or_default();

        let mux_cfg = Fmp4MuxerConfig {
            width: out_width,
            height: out_height,
            fps: target_fps,
            codec: encode_cfg.codec,
            max_fragment_duration: encode_cfg.gop_duration_hns(),
            is_hdr: !video_cfg.hdr_to_sdr,
            io_queue_capacity: if audio_tracks_for_mux.is_empty() {
                24
            } else {
                128
            },
            audio_tracks: audio_tracks_for_mux,
        };

        let stop_flag = Arc::new(AtomicBool::new(false));
        let telemetry = Arc::new(LivePipelineTelemetry::default());
        let (init_tx, init_rx) =
            mpsc::sync_channel::<Result<(CaptureBackendKind, String), MambaError>>(1);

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
                )
            })
            .map_err(|source| MambaError::Io {
                contexto: "lanzar hilo de captura y codificación GPU".to_owned(),
                source,
            })?;

        let (actual_backend, encoder_name) = match init_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) => {
                let _ = worker.join();
                return Err(err);
            }
            Err(_) => {
                stop_flag.store(true, Ordering::Release);
                let _ = worker.join();
                return Err(MambaError::Captura {
                    detalle: "tiempo de espera agotado al inicializar el pipeline GPU Zero-Copy"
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
        })
    }

    /// Devuelve los metadatos iniciales de la sesión activa.
    #[must_use]
    pub const fn info(&self) -> &RecordingStartupInfo {
        &self.info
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
        self.telemetry.dropped_frames.load(Ordering::Relaxed)
    }

    /// Solicita detención limpia, drena el encoder hardware, cierra el `fMP4` y renombra
    /// atómicamente `*.mamba.part` → `.mp4`.
    pub fn detener(mut self) -> Result<FinishedRecording, MambaError> {
        self.stop_flag.store(true, Ordering::Release);
        let handle = self.worker.take().ok_or_else(|| MambaError::Captura {
            detalle: "la sesión de grabación ya fue detenida".to_owned(),
        })?;
        let mut stats = handle.join().map_err(|_| MambaError::Captura {
            detalle: "el hilo de captura/encoding GPU finalizó inesperadamente".to_owned(),
        })??;

        if self.part_path.exists() {
            if self.info.file_path.exists() {
                let _ = std::fs::remove_file(&self.info.file_path);
            }
            std::fs::rename(&self.part_path, &self.info.file_path).map_err(|source| {
                MambaError::Io {
                    contexto: format!(
                        "publicar grabación final {} -> {}",
                        self.part_path.display(),
                        self.info.file_path.display()
                    ),
                    source,
                }
            })?;
        }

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
            let _ = handle.join();
        }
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
    telemetry: &LivePipelineTelemetry,
    init_tx: mpsc::SyncSender<Result<(CaptureBackendKind, String), MambaError>>,
) -> Result<RecordingStats, MambaError> {
    let gpu = match D3D11GpuContext::crear() {
        Ok(g) => g,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return Err(MambaError::Captura {
                detalle: "fallo inicializando D3D11GpuContext".to_owned(),
            });
        }
    };

    let mut source = match WindowsCaptureSource::abrir(gpu.clone(), &capture_cfg) {
        Ok(s) => s,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return Err(MambaError::Captura {
                detalle: "fallo abriendo backend de captura WGC/DXGI".to_owned(),
            });
        }
    };

    let mut encoder = match MfHardwareEncoder::crear(gpu.device(), encode_cfg.clone()) {
        Ok(e) => e,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return Err(MambaError::Encoder {
                detalle: "fallo inicializando Media Foundation Async MFT".to_owned(),
            });
        }
    };

    let muxer = match AsyncFmp4Muxer::crear_archivo(file_path, mux_cfg) {
        Ok(m) => m,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return Err(MambaError::Muxer {
                detalle: "fallo creando archivo fMP4 de salida".to_owned(),
            });
        }
    };

    // Si hay Prepend Plan activo, volcamos primero los GOPs del Replay re-basados a Hns(0)
    let mut prepend_rebaser: Option<PrependStreamRebaser> = None;
    let audio_rebaser_shared: Option<Arc<std::sync::Mutex<PrependStreamRebaser>>> =
        if let Some(plan) = prepend_plan {
            let (pre_video, pre_audio, _chapters, rebaser) = plan.crear_rebaser();
            for pkt in pre_video {
                telemetry.frames_encoded.fetch_add(1, Ordering::Relaxed);
                muxer.enviar_bloqueante(pkt)?;
            }
            if let Ok(audio_tx) = muxer.clon_emisor_audio() {
                for apkt in pre_audio {
                    let _ = audio_tx.intentar_enviar(apkt);
                }
            }
            let shared = Arc::new(std::sync::Mutex::new(rebaser.clone()));
            prepend_rebaser = Some(rebaser);
            Some(shared)
        } else {
            None
        };

    // Si hay plan de audio multi-pista, arrancamos el mezclador MMCSS Pro Audio en paralelo
    let audio_session = if let Some(plan) = audio_plan
        && !plan.tracks.is_empty()
    {
        match muxer.clon_emisor_audio() {
            Ok(audio_tx) => {
                let privacy_audio = Arc::clone(&privacy_paused);
                let on_packet = Box::new(move |pkt| {
                    if privacy_audio.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    let final_pkt = if let Some(reb) = &audio_rebaser_shared {
                        if let Ok(mut guard) = reb.lock() {
                            guard.rebase_live_audio(pkt)
                        } else {
                            pkt
                        }
                    } else {
                        pkt
                    };
                    let _ = audio_tx.intentar_enviar(final_pkt)?;
                    Ok(())
                });
                match ActiveAudioRecording::iniciar(
                    plan.tracks,
                    plan.channels,
                    plan.live_controls,
                    plan.fivem_mode,
                    Hns::ZERO,
                    plan.vu_sink,
                    on_packet,
                ) {
                    Ok(ses) => Some(ses),
                    Err(err) => {
                        warn!(error = %err, "No se pudo iniciar captura de audio; continuando solo video");
                        None
                    }
                }
            }
            Err(err) => {
                warn!(error = %err, "No se pudo clonar canal de audio del muxer");
                None
            }
        }
    } else {
        None
    };

    let backend_kind = source.backend_kind();
    let encoder_name = encoder.info().name.clone();
    let _ = init_tx.send(Ok((backend_kind, encoder_name)));

    let timeout_ms = (1_000 / encode_cfg.fps.max(1)).clamp(4, 33);
    let mut last_pts = Hns(-1);

    // Hot loop de captura + codificación Zero-Copy GPU (sin copias VRAM->CPU ni locks bloqueantes)
    while !stop_flag.load(Ordering::Acquire) {
        if privacy_paused.load(Ordering::Acquire) {
            // Protección de privacidad en Alt-Tab: congelamos envío de cuadros sin bloquear ni perder la sesión
            thread::sleep(Duration::from_millis(25));
            continue;
        }
        match source.next_frame(timeout_ms) {
            Ok(Some(frame)) => {
                telemetry.frames_captured.fetch_add(1, Ordering::Relaxed);
                let pts = if frame.pts <= last_pts {
                    Hns(last_pts.raw().saturating_add(1))
                } else {
                    frame.pts
                };
                last_pts = pts;

                match encoder.encode(frame.pooled_texture.texture(), pts, frame.duration) {
                    Ok(packets) => {
                        // Liberamos el slot de textura VRAM antes de enviar al canal de disco
                        drop(frame);
                        for raw_pkt in packets {
                            let pkt = if let Some(rebaser) = &mut prepend_rebaser {
                                rebaser.rebase_live_video(raw_pkt)
                            } else {
                                raw_pkt
                            };
                            telemetry.frames_encoded.fetch_add(1, Ordering::Relaxed);
                            match muxer.intentar_enviar(pkt) {
                                Ok(true) => {}
                                Ok(false) => {
                                    telemetry.dropped_frames.fetch_add(1, Ordering::Relaxed);
                                }
                                Err(err) => {
                                    error!(error = %err, "Error enviando paquete al hilo I/O fMP4");
                                    return Err(err);
                                }
                            }
                        }
                    }
                    Err(err) => {
                        error!(error = %err, "Error codificando cuadro en GPU");
                        return Err(err);
                    }
                }
            }
            Ok(None) => {
                // Sin cuadro nuevo dentro de la ventana; esperamos el próximo Present sin busy-spin
            }
            Err(err) => {
                warn!(error = %err, "Fuente de captura finalizó con error durante la sesión");
                break;
            }
        }
    }

    // Drenado ordenado del audio multi-pista y del codificador hardware antes de cerrar el fMP4
    if let Some(audio_ses) = audio_session
        && let Err(err) = audio_ses.detener()
    {
        warn!(error = %err, "Error deteniendo sesión de audio al finalizar grabación");
    }

    if let Ok(remaining) = encoder.drain() {
        for raw_pkt in remaining {
            let pkt = if let Some(rebaser) = &mut prepend_rebaser {
                rebaser.rebase_live_video(raw_pkt)
            } else {
                raw_pkt
            };
            telemetry.frames_encoded.fetch_add(1, Ordering::Relaxed);
            if let Err(err) = muxer.enviar_bloqueante(pkt) {
                warn!(error = %err, "No se pudo volcar paquete final drenado al muxer");
                break;
            }
        }
    }

    let mux_stats = muxer.finalizar()?;
    Ok(RecordingStats {
        frames_captured: telemetry.frames_captured.load(Ordering::Relaxed),
        frames_encoded: telemetry.frames_encoded.load(Ordering::Relaxed),
        dropped_frames: telemetry.dropped_frames.load(Ordering::Relaxed),
        fragments_written: mux_stats.fragments_written,
        bytes_written: mux_stats.bytes_written,
        duration_ms: mux_stats.duration_ms,
    })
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
    if final_mp4_path.exists() {
        let _ = std::fs::remove_file(final_mp4_path);
    }
    std::fs::rename(&part_path, final_mp4_path).map_err(|source| MambaError::Io {
        contexto: format!(
            "publicar archivo Replay {} -> {}",
            part_path.display(),
            final_mp4_path.display()
        ),
        source,
    })?;

    Ok(stats)
}

/// Resuelve la carpeta de salida para grabaciones, clips de Replay y capturas de pantalla.
#[must_use]
pub fn resolver_carpeta_grabaciones(config: &MambaConfig, data_dir: &Path) -> PathBuf {
    if let Some(dir) = &config.storage.recordings_dir
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir);
    }

    if let Some(profile) = std::env::var_os("USERPROFILE") {
        let videos = PathBuf::from(profile).join("Videos").join("Mamba");
        if validar_fuera_de_onedrive(&videos, &[]).is_ok() {
            return videos;
        }
    }

    data_dir.join("recordings")
}

/// Sanitiza un nombre de juego/ventana para uso seguro como segmento de nombre de archivo Windows.
#[must_use]
pub fn sanitizar_nombre(nombre: &str) -> String {
    let limpio: String = nombre
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(36)
        .collect();
    let trimmed = limpio.trim_matches('_');
    if trimmed.is_empty() {
        "Captura".to_owned()
    } else {
        trimmed.to_owned()
    }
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

    while let Some(frame) = source.next_frame(16)? {
        captured += 1;
        let packets = encoder.encode(&(), frame.pts, frame.duration)?;
        for pkt in packets {
            encoded += 1;
            muxer.enviar_bloqueante(pkt)?;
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
        dropped_frames: 0,
        fragments_written: mux_stats.fragments_written,
        bytes_written: mux_stats.bytes_written,
        duration_ms: Milliseconds(mux_stats.duration_ms.raw()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mamba_common::config::VideoCodec;
    use mamba_mux::{inspeccionar_fmp4, truncar_y_validar_fmp4};

    #[test]
    fn pipeline_simulado_e2e_genera_fmp4_crash_safe_para_los_tres_codecs() -> Result<(), MambaError>
    {
        let dir = std::env::temp_dir().join(format!("mamba_e2e_sim_{}", std::process::id()));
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
        }
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn pipeline_gpu_real_zero_copy_y_crash_safety() -> Result<(), MambaError> {
        let targets = listar_objetivos_y_encoders()?;
        if !targets
            .encoders
            .iter()
            .any(|e| e.codec == VideoCodec::H264 && e.supports_hardware)
        {
            // Runner headless sin encoder hardware H.264: omitimos la parte física sin fallar CI
            return Ok(());
        }

        let dir = std::env::temp_dir().join(format!("mamba_e2e_gpu_{}", std::process::id()));
        let mut cfg = MambaConfig::default();
        cfg.storage.recordings_dir = Some(dir.to_string_lossy().into_owned());
        cfg.video.width = 1280;
        cfg.video.height = 720;
        cfg.video.fps = 60;
        cfg.video.gop_secs = 1; // 1 s GOP para generar múltiples fragmentos en 2.6 s de prueba

        let params = StartRecordingParams {
            game_name: Some("TestGpuM1".to_owned()),
            codec: Some(VideoCodec::H264),
            fps: Some(60),
            ..StartRecordingParams::default()
        };

        let session = ActiveRecordingSession::iniciar(&cfg, &dir, &params)?;
        std::thread::sleep(Duration::from_millis(2_600));
        let finished = session.detener()?;

        assert_eq!(finished.stats.dropped_frames, 0);
        // Si el escritorio estuvo activo con frames entregados, validamos fMP4 + crash-safety
        if finished.stats.frames_encoded > 0 {
            let raw = std::fs::read(&finished.info.file_path).map_err(|source| MambaError::Io {
                contexto: "leer mp4 real GPU".to_owned(),
                source,
            })?;
            let insp = inspeccionar_fmp4(&raw)?;
            assert!(insp.has_ftyp && insp.has_moov);
            assert!(!insp.complete_fragments.is_empty());
            assert!(insp.timestamps_monotonicos());

            if insp.complete_fragments.len() >= 2 {
                let tras_crash = truncar_y_validar_fmp4(&raw, raw.len().saturating_sub(256))?;
                assert!(tras_crash.has_ftyp && tras_crash.has_moov);
                assert!(!tras_crash.complete_fragments.is_empty());
                assert!(tras_crash.timestamps_monotonicos());
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn pipeline_benchmark_gpu_real_1080p60_zero_copy_y_crash() -> Result<(), MambaError> {
        use mamba_capture::sys::d3d11::{GpuProcessorConfig, GpuVideoProcessor};
        use mamba_common::config::VideoConfig;

        let targets = listar_objetivos_y_encoders()?;
        if !targets
            .encoders
            .iter()
            .any(|e| e.codec == VideoCodec::H264 && e.supports_hardware)
        {
            return Ok(());
        }

        let dir = std::env::temp_dir().join(format!("mamba_bench_gpu_{}", std::process::id()));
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
        let _ = sampler.cpu_pct();

        let frame_dur = encode_cfg.frame_duration_hns();
        let mut encoded_frames = 0u64;
        let mut dropped = 0u64;
        let inicio = std::time::Instant::now();

        for idx in 0..180u64 {
            let pts = Hns(i64::try_from(idx).unwrap_or(0) * frame_dur.raw());
            let captured = proc.procesar_frame(&src_tex, None, pts, frame_dur)?;
            if let Some(frame) = captured {
                let packets =
                    encoder.encode(frame.pooled_texture.texture(), frame.pts, frame.duration)?;
                drop(frame);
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

        // Simulación de crash (corte abrupto en mitad del último fragmento)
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

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
