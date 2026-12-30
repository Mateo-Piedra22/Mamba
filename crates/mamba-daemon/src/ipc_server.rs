//! Despachador de comandos IPC (`mamba-ui` → `mamba-daemon`) y orquestador de control M3/M4.
//!
//! Centraliza detrás de `DaemonContext`:
//! - La máquina de estados (`DaemonStateMachine`).
//! - La configuración `config.toml` + overrides temporales por perfil de juego.
//! - La base SQLite WAL (`clips`, `bookmarks`, `game_profiles`) con lock propio (`db`).
//! - El actualizador (`updater`) con lock propio para no retener el mutex global durante HTTP.
//! - El motor de audio multi-proceso (`AudioEngine`), el `ReplayRingBuffer` y el HUD perezoso.
//! - El bus de eventos push real (`EventBus`) entregado por el Named Pipe.
//! - El recuperador de grabaciones interrumpidas (`*.mamba.part`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use mamba_audio::sys::loopback::{WasapiCaptureHandle, WasapiCaptureTarget};
use mamba_audio::sys::sessions::AudioTopologySignals;
use mamba_audio::{AudioEngine, VuSharedSink};
use mamba_common::audio::{
    AudioCaptureMode, AudioChannelConfig, AudioSessionInfo, EncodedAudioPacket,
};
use mamba_common::config::{MambaConfig, ReplayStorageMode, VideoCodec};
use mamba_common::constants::{IPC_PROTOCOL_VERSION, VU_MAX_CHANNELS};
use mamba_common::error::MambaError;
use mamba_common::ipc::{
    AddBookmarkParams, AddBookmarkResult, AudioDevicesResult, BookmarkItem, ClipAction,
    ClipSavedEvent, CopyClipboardParams, CopyClipboardResult, DaemonMode, DaemonStatus,
    DismissWhatsNewParams, DismissWhatsNewResult, ExportClipParams, ExportDiagnosticsParams,
    ExportProgressEvent, FivemAudioMode, GameProfileItem, GetClipDetailParams, GetConfigResult,
    IpcEventName, IpcMethod, IpcPushEvent, IpcRequest, IpcResponse, ListClipsParams,
    ListClipsResult, PingResult, RemoveChannelParams, RemoveChannelResult, RunPruneParams,
    SaveProfileAction, SaveProfileParams, SaveProfileResult, SaveReplayParams, SaveReplayResult,
    ScreenshotFormat, ScreenshotParams, ScreenshotResult, SetAudioChannelParams,
    SetFivemModeParams, StartRecordingParams, StartRecordingResult, StateChangedEvent,
    StitchClipsParams, StopRecordingResult, TestMonitorParams, TestMonitorResult,
    ToggleReplayParams, ToggleReplayResult, TrayState, UpdateClipParams, UpdateClipResult,
    UpdaterCheckParams, UpdaterInstallParams, VuMeterSample, VuSnapshotResult, WarningEvent,
    fnv1a_hex_64,
};
use mamba_common::media::{ChapterBookmark, EncodedVideoPacket};
use mamba_common::types::{Hns, Milliseconds, Pid};
use mamba_hud::sys::{DirectCompositionHudRenderer, WasapiSoundFeedbackPlayer};
use mamba_hud::{HudCommand, HudController, HudPillState, HudSoundCue, HudToastKind};
use mamba_replay::{
    PrependPlan, ReplayBufferConfig, ReplayRingBuffer, ReplayStats, guardar_captura_pantalla,
};
use mamba_updater::{HttpReleaseTransport, ProcessInstallerLauncher, UpdaterManager};
use mamba_watcher::profiles::GameProfileRule;
use mamba_watcher::recovery::{RecoveryReport, recuperar_grabaciones_interrumpidas};
use mamba_watcher::watcher::{WatcherControl, WatcherEvent};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::config_patch::aplicar_parche_config;
use crate::db::Database;
use crate::db::repositories::{BookmarkRepository, ClipRepository, NuevoClip, ProfileRepository};
use crate::diagnostics::exportar_paquete_diagnostico;
use crate::event_bus::EventBus;
use crate::pipeline::{
    ActiveRecordingSession, AudioRecordingPlan, MuxFmp4Validator,
    detectar_etiqueta_encoder_principal, listar_objetivos_y_encoders, resolver_carpeta_grabaciones,
    sanitizar_nombre, volcar_replay_plan_a_fmp4,
};
use crate::state::DaemonStateMachine;
use crate::studio::{
    asegurar_thumbnail_clip, ejecutar_auto_prune, exportar_clip_estudio,
    generar_thumbnail_data_url, obtener_detalle_clip, unir_clips_estudio,
};
use crate::sys::clipboard::{copiar_archivo_al_portapapeles, revelar_en_explorador};
use crate::sys::metrics::ProcessMetricsSampler;
use crate::sys::screenshot_gdi::capturar_pantalla_rgba;
use crate::sys::thread_prio::marca_temporal_local_compacta;
use crate::sys::tray::TrayController;
use crate::sys::vu_shm::VuShmGuard;

/// Tope de entradas devueltas por `library.list_clips` para no superar el frame IPC.
const MAX_LIST_LIMIT: u32 = 500;
/// Tope de bins de waveform solicitables.
const MAX_WAVEFORM_BINS: u32 = 512;
/// TTL de caché de enumeración de sesiones WASAPI.
const AUDIO_SESSIONS_TTL: Duration = Duration::from_secs(2);

/// Banderas de salud de subsistemas expuestas en `daemon.status`.
pub struct SaludDaemon {
    /// El ícono del System Tray está registrado.
    pub tray_ok: Arc<AtomicBool>,
    /// El servidor Named Pipe está activo.
    pub ipc_ok: Arc<AtomicBool>,
    /// El Game Watcher está activo con reglas cargadas.
    pub watcher_ok: Arc<AtomicBool>,
    last_error: Mutex<Option<String>>,
}

impl SaludDaemon {
    fn nuevo() -> Self {
        Self {
            tray_ok: Arc::new(AtomicBool::new(false)),
            ipc_ok: Arc::new(AtomicBool::new(true)),
            watcher_ok: Arc::new(AtomicBool::new(false)),
            last_error: Mutex::new(None),
        }
    }

    /// Registra el último error operativo visible en `daemon.status`.
    pub fn registrar_error(&self, mensaje: impl Into<String>) {
        if let Ok(mut guard) = self.last_error.lock() {
            *guard = Some(mensaje.into());
        }
    }

    fn ultimo_error(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|guard| guard.clone())
    }
}

/// Estado mutable interno protegido por mutex de control (nunca usado en hot paths de media).
struct EstadoInterno {
    fsm: DaemonStateMachine,
    config: MambaConfig,
    base_config: MambaConfig,
    audio: AudioEngine,
    metrics: ProcessMetricsSampler,
    tray: Option<TrayController>,
    hud: Option<HudController>,
    recording: Option<ActiveRecordingSession>,
    replay_ring: Option<ReplayRingBuffer>,
    active_recording_bookmarks: Vec<ChapterBookmark>,
    bookmark_counter: u32,
    active_game: Option<String>,
    active_profile_id: Option<i64>,
    active_profile_name: Option<String>,
    detected_encoder: String,
    last_dropped_frames: u64,
    bus: Arc<EventBus>,
    audio_sessions_cache: Option<(Instant, mamba_common::ipc::ListAudioSessionsResult)>,
    ultimo_medidor_vu: Option<Instant>,
}

impl EstadoInterno {
    fn emitir_evento<T: serde::Serialize>(&self, event: IpcEventName, payload: &T) {
        if let Ok(val) = serde_json::to_value(payload) {
            self.bus.emitir(IpcPushEvent {
                event,
                payload: val,
            });
        }
    }

    fn emitir_estado(&self) {
        let fill_sec = self.replay_ring.as_ref().map_or(0, |r| r.stats().fill_secs);
        let ev = StateChangedEvent {
            mode: self.fsm.mode(),
            tray_state: self.fsm.tray_state(),
            active_game: self
                .recording
                .as_ref()
                .map(|r| r.info().game_name.clone())
                .or_else(|| self.active_game.clone()),
            replay_fill_sec: fill_sec,
        };
        self.emitir_evento(IpcEventName::StateChanged, &ev);
    }

    /// Invalida el caché de `audio.list_sessions` tras cerrar una grabación y publica un
    /// `WarningEvent { code: "AUDIO_HEALTH" }` si la sesión de audio dejó incidencias.
    fn publicar_salud_audio_post_grabacion(&mut self) {
        self.audio_sessions_cache = None;
        let salud = self.audio.salud_captura().resumen();
        if !salud.hay_incidencias() {
            return;
        }
        let mensaje = salud.warnings.first().map_or_else(
            || {
                "La última sesión de audio terminó con incidencias; revisá la configuración de sonido de Windows.".to_owned()
            },
            |aviso| aviso.message.clone(),
        );
        self.emitir_evento(
            IpcEventName::Warning,
            &WarningEvent {
                code: "AUDIO_HEALTH".to_owned(),
                message: mensaje,
            },
        );
    }

    fn sincronizar_hud_estado(&self, privacy_paused: bool) {
        let Some(hud) = &self.hud else {
            return;
        };
        let pill = match self.fsm.mode() {
            DaemonMode::Idle => HudPillState::Idle,
            DaemonMode::ReplayArmed => HudPillState::ReplayArmed {
                duration_secs: self.config.replay.duration_secs,
                fill_secs: self.replay_ring.as_ref().map_or(0, |r| r.stats().fill_secs),
            },
            DaemonMode::Recording | DaemonMode::Finalizing => HudPillState::Recording {
                elapsed_ms: self.recording.as_ref().map_or(
                    Milliseconds::ZERO,
                    ActiveRecordingSession::current_elapsed_ms,
                ),
                privacy_paused,
            },
            DaemonMode::Saving => HudPillState::Saving,
        };
        hud.enviar(HudCommand::SetState(pill));
    }

    fn enviar_hud(&self, cmd: HudCommand) {
        if let Some(hud) = &self.hud {
            hud.enviar(cmd);
        }
    }

    fn aplicar_modo_fivem(&mut self, mode: FivemAudioMode) {
        self.audio.cambiar_modo_fivem(mode);
        if let Some(handle) = self
            .recording
            .as_ref()
            .and_then(ActiveRecordingSession::audio_handle)
        {
            handle.cambiar_modo_fivem(mode);
        }
    }

    /// Inicializa la cápsula HUD perezosamente (sólo al grabar o armar Replay), manteniendo
    /// el consumo de RAM en reposo por debajo del presupuesto de 15 MB.
    fn asegurar_hud(&mut self) {
        if self.hud.is_some() || !self.config.hud.enabled {
            return;
        }
        let hud_cfg = self.config.hud.clone();
        match HudController::iniciar(
            hud_cfg,
            || Ok(Box::new(DirectCompositionHudRenderer::crear()?)),
            Box::new(WasapiSoundFeedbackPlayer::nuevo()),
        ) {
            Ok(hud) => {
                self.hud = Some(hud);
                self.sincronizar_hud_estado(false);
            }
            Err(err) => {
                warn!(error = %err, "No se pudo inicializar HUD DirectComposition; continuando sin overlay");
            }
        }
    }
}

/// Estado del monitoreo de micrófono en vivo (`audio.test_monitor`).
struct MonitorMic {
    handle: Option<WasapiCaptureHandle>,
    stop: Arc<AtomicBool>,
    activo: Arc<AtomicBool>,
    started: Instant,
    duration_secs: u8,
}

impl MonitorMic {
    fn restante_secs(&self) -> u8 {
        let elapsed = u8::try_from(self.started.elapsed().as_secs()).unwrap_or(u8::MAX);
        self.duration_secs.saturating_sub(elapsed)
    }

    fn detener(mut self) {
        self.stop.store(true, Ordering::Release);
        self.activo.store(false, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            handle.detener();
        }
    }
}

/// Contexto compartido de control del daemon.
#[derive(Clone)]
pub struct DaemonContext {
    interno: Arc<Mutex<EstadoInterno>>,
    db: Arc<Mutex<Database>>,
    updater: Arc<Mutex<UpdaterManager>>,
    bus: Arc<EventBus>,
    salud: Arc<SaludDaemon>,
    watcher: Arc<Mutex<Option<WatcherControl>>>,
    mic_monitor: Arc<Mutex<Option<MonitorMic>>>,
    started_at: Instant,
    config_path: PathBuf,
    data_dir: PathBuf,
    pipe_name: String,
    vu_shm_name: String,
    vu_shm: Option<Arc<VuShmGuard>>,
    privacy_paused: Arc<AtomicBool>,
}

impl DaemonContext {
    /// Construye el contexto sin bloque VU externo (conveniente en tests unitarios/integración).
    #[must_use]
    pub fn nuevo(
        config: MambaConfig,
        config_path: PathBuf,
        data_dir: PathBuf,
        db: Database,
        pipe_name: String,
        vu_shm_name: String,
    ) -> Self {
        Self::nuevo_con_vu(
            config,
            config_path,
            data_dir,
            db,
            pipe_name,
            vu_shm_name,
            None,
        )
    }

    /// Construye el contexto con la FSM, configuración, SQLite WAL, motor de audio y bloque VU SHM.
    #[must_use]
    pub fn nuevo_con_vu(
        config: MambaConfig,
        config_path: PathBuf,
        data_dir: PathBuf,
        db: Database,
        pipe_name: String,
        vu_shm_name: String,
        vu_shm: Option<Arc<VuShmGuard>>,
    ) -> Self {
        let bus = Arc::new(EventBus::nuevo());

        let detected_encoder = detectar_etiqueta_encoder_principal();
        let user_families = data_dir.join("app_families_user.toml");
        let mut audio = AudioEngine::nuevo(
            config.audio.fivem_mode,
            config.audio.mic_rnnoise_enabled,
            None,
            Some(&user_families),
        )
        .or_else(|err| {
            warn!(error = %err, "Error cargando reglas personalizadas de audio; usando SSOT por defecto");
            AudioEngine::nuevo(
                config.audio.fivem_mode,
                config.audio.mic_rnnoise_enabled,
                None,
                None,
            )
        })
        .unwrap_or_else(|err| {
            warn!(error = %err, "Fallback de motor de audio sin reglas externas");
            AudioEngine::fallback_sin_reglas(
                config.audio.fivem_mode,
                config.audio.mic_rnnoise_enabled,
            )
        });
        // Restaurar canales personalizados/ajustes persistidos de sesiones anteriores.
        if let Ok(raw) = std::fs::read_to_string(data_dir.join("audio_channels.json"))
            && let Ok(canales) = serde_json::from_str::<Vec<AudioChannelConfig>>(&raw)
        {
            audio.cargar_canales(canales);
        }

        // BUG-A3-015: si el anillo falla al iniciar, el FSM no debe quedar en ReplayArmed sin buffer.
        let mut fsm_habilitado = config.replay.enabled_on_startup;
        let replay_ring = if fsm_habilitado {
            match construir_ring_desde_config(&config, &data_dir) {
                Ok(ring) => Some(ring),
                Err(err) => {
                    fsm_habilitado = false;
                    warn!(error = %err, "No se pudo crear el Replay Ring al iniciar; iniciando en Idle");
                    let ev = WarningEvent {
                        code: "REPLAY_RING_FAILED".to_owned(),
                        message: format!(
                            "No se pudo inicializar el buffer de Instant Replay: {err}"
                        ),
                    };
                    if let Ok(payload) = serde_json::to_value(ev) {
                        bus.emitir(IpcPushEvent {
                            event: IpcEventName::Warning,
                            payload,
                        });
                    }
                    None
                }
            }
        } else {
            None
        };
        let fsm = DaemonStateMachine::nuevo(fsm_habilitado);

        let base_config = config.clone();
        let updater = UpdaterManager::nuevo(
            env!("CARGO_PKG_VERSION").to_owned(),
            data_dir.clone(),
            config.updater.channel,
            config.updater.mode,
        );

        Self {
            interno: Arc::new(Mutex::new(EstadoInterno {
                fsm,
                config,
                base_config,
                audio,
                metrics: ProcessMetricsSampler::nuevo(),
                tray: None,
                hud: None,
                recording: None,
                replay_ring,
                active_recording_bookmarks: Vec::new(),
                bookmark_counter: 0,
                active_game: None,
                active_profile_id: None,
                active_profile_name: None,
                detected_encoder,
                last_dropped_frames: 0,
                bus: Arc::clone(&bus),
                audio_sessions_cache: None,
                ultimo_medidor_vu: None,
            })),
            db: Arc::new(Mutex::new(db)),
            updater: Arc::new(Mutex::new(updater)),
            bus,
            salud: Arc::new(SaludDaemon::nuevo()),
            watcher: Arc::new(Mutex::new(None)),
            mic_monitor: Arc::new(Mutex::new(None)),
            started_at: Instant::now(),
            config_path,
            data_dir,
            pipe_name,
            vu_shm_name,
            vu_shm,
            privacy_paused: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Devuelve la bandera atómica compartida de privacidad en Alt-Tab.
    #[must_use]
    pub fn privacy_paused_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.privacy_paused)
    }

    /// Devuelve el bus de eventos push compartido con el servidor Named Pipe.
    #[must_use]
    pub fn event_bus(&self) -> Arc<EventBus> {
        Arc::clone(&self.bus)
    }

    /// Devuelve las banderas de salud del daemon.
    #[must_use]
    pub fn salud(&self) -> Arc<SaludDaemon> {
        Arc::clone(&self.salud)
    }

    /// Bandera atómica compartida con el System Tray (`true` si el ícono quedó registrado).
    #[must_use]
    pub fn tray_ok_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.salud.tray_ok)
    }

    /// Marca el estado del servidor IPC.
    pub fn marcar_ipc_ok(&self, ok: bool) {
        self.salud.ipc_ok.store(ok, Ordering::Release);
    }

    /// Marca el estado del Game Watcher.
    pub fn marcar_watcher_ok(&self, ok: bool) {
        self.salud.watcher_ok.store(ok, Ordering::Release);
    }

    /// Vincula el controlador del Game Watcher para recargar perfiles en caliente.
    pub fn vincular_watcher(&self, control: WatcherControl) {
        if let Ok(mut guard) = self.watcher.lock() {
            *guard = Some(control);
        }
    }

    /// Vincula el controlador del System Tray (sin disparar un `PostMessage` redundante).
    pub fn vincular_tray(&self, controller: TrayController) {
        if let Ok(mut guard) = self.interno.lock() {
            guard.tray = Some(controller);
        } else {
            warn!("No se pudo bloquear contexto del daemon para vincular System Tray");
        }
    }

    /// Vincula el controlador de la cápsula HUD DirectComposition (o Fake en tests).
    pub fn vincular_hud(&self, controller: HudController) {
        let privacy = self.privacy_paused.load(Ordering::Acquire);
        if let Ok(mut guard) = self.interno.lock() {
            guard.hud = Some(controller);
            guard.sincronizar_hud_estado(privacy);
        } else {
            warn!("No se pudo bloquear contexto del daemon para vincular HUD");
        }
    }

    /// Actualiza el indicador HUD de micrófono silenciado / `"Mic silenciado mientras hablás"`.
    pub fn actualizar_estado_mic_hud(&self, muted: bool, speaking_while_muted: bool) {
        if let Ok(guard) = self.interno.lock() {
            guard.enviar_hud(HudCommand::SetMicStatus {
                muted,
                speaking_while_muted,
            });
        }
    }

    /// Devuelve una copia de los eventos push pendientes en el bus (diagnóstico/tests).
    #[must_use]
    pub fn ultimos_eventos_push(&self) -> Vec<IpcPushEvent> {
        self.bus.ultimos()
    }

    /// Drena los eventos push pendientes del bus.
    #[must_use]
    pub fn drenar_eventos_push(&self) -> Vec<IpcPushEvent> {
        self.bus.drenar()
    }

    /// Carga los perfiles de juego persistidos en SQLite (asegurando FiveM como perfil prioritario).
    pub fn cargar_reglas_perfiles(&self) -> Result<Vec<GameProfileRule>, MambaError> {
        let db = self.bloquear_db()?;
        let repo = ProfileRepository::new(db.conexion());
        repo.asegurar_perfil_fivem_predeterminado()?;
        let rows = repo.listar_todos()?;
        let privacy = self
            .interno
            .lock()
            .map(|g| g.config.watcher.privacy_pause_on_alt_tab)
            .unwrap_or(true);

        let mut rules = Vec::with_capacity(rows.len());
        for row in rows {
            let is_fivem = row.name.eq_ignore_ascii_case("fivem")
                || row.exe_pattern.to_ascii_lowercase().contains("fivem");
            let codec = match row.video_codec.as_str() {
                "hevc" => Some(VideoCodec::Hevc),
                "av1" => Some(VideoCodec::Av1),
                _ => Some(VideoCodec::H264),
            };
            let fivem_mode = match row.fivem_mode.as_str() {
                "unified" => Some(FivemAudioMode::Unified),
                _ => Some(FivemAudioMode::ProSplit),
            };
            rules.push(GameProfileRule {
                id: Some(row.id),
                name: row.name,
                exe_pattern: row.exe_pattern,
                priority: if is_fivem { 100 } else { 50 },
                width: None,
                height: None,
                fps: None,
                bitrate_kbps: None,
                cqp_level: Some(row.cqp_level),
                video_codec: codec,
                fivem_mode: if is_fivem { fivem_mode } else { None },
                replay_duration_secs: Some(row.replay_duration_secs),
                privacy_pause_on_alt_tab: privacy,
            });
        }
        Ok(rules)
    }

    /// Aplica Push-to-Talk en vivo al canal de micrófono de la sesión activa (si existe).
    pub fn set_ptt_pressed(&self, pressed: bool) -> bool {
        if let Ok(guard) = self.bloquear()
            && let Some(handle) = guard
                .recording
                .as_ref()
                .and_then(ActiveRecordingSession::audio_handle)
        {
            return handle.set_ptt_pressed("mic", pressed);
        }
        false
    }

    /// Ejecuta el recuperador de grabaciones interrumpidas (`*.mamba.part`) al iniciar el daemon:
    /// repara el fragmento final válido con `mamba-mux`, indexa en SQLite y notifica vía IPC + HUD.
    pub fn ejecutar_recuperacion_inicio(&self) -> Result<RecoveryReport, MambaError> {
        let out_dir = {
            let guard = self.bloquear()?;
            resolver_carpeta_grabaciones(&guard.config, &self.data_dir)
        };
        let fallback_dir = self.data_dir.join("recordings");

        let mut scan_dirs: Vec<PathBuf> = vec![out_dir];
        if !scan_dirs.iter().any(|d| d == &fallback_dir) {
            scan_dirs.push(fallback_dir);
        }
        let dir_refs: Vec<&Path> = scan_dirs.iter().map(PathBuf::as_path).collect();

        let report = recuperar_grabaciones_interrumpidas(&dir_refs, &MuxFmp4Validator)?;
        if report.recovered.is_empty() {
            return Ok(report);
        }

        let db = self.bloquear_db()?;
        let (width, height, fps, codec, active_tracks) = {
            let guard = self.bloquear()?;
            (
                guard.config.video.width,
                guard.config.video.height,
                guard.config.video.fps,
                guard.config.video.codec,
                guard.config.audio.active_tracks,
            )
        };
        let mut eventos: Vec<IpcPushEvent> = Vec::new();
        let mut toasts: Vec<HudCommand> = Vec::new();
        for rec in &report.recovered {
            let path_str = rec.final_mp4_path.to_string_lossy().into_owned();
            let repo = ClipRepository::new(db.conexion());
            let ya_existe = repo.existe_por_ruta(&path_str)?;
            let clip_id = if ya_existe {
                None
            } else {
                Some(repo.insertar(&NuevoClip {
                    profile_id: None,
                    game_name: &rec.game_name,
                    file_path: &path_str,
                    capture_kind: "recording",
                    duration_ms: rec.duration_ms,
                    size_bytes: rec.size_bytes,
                    width,
                    height,
                    fps,
                    codec: video_codec_str(codec),
                    thumbnail_path: None,
                    audio_tracks_count: active_tracks,
                    parent_clip_id: None,
                })?)
            };

            if let Some(id) = clip_id
                && let Some(meta) = ClipRepository::new(db.conexion()).obtener_por_id(id)?
                && let Ok(payload) = serde_json::to_value(ClipSavedEvent { clip_meta: meta })
            {
                eventos.push(IpcPushEvent {
                    event: IpcEventName::ClipSaved,
                    payload,
                });
            }

            let dur_secs = u32::try_from(rec.duration_ms.raw() / 1_000).unwrap_or(0);
            let mins = dur_secs / 60;
            let secs = dur_secs % 60;
            let msg = if mins > 0 {
                format!(
                    "Se recuperó tu grabación de {} ({mins} min {secs} s) tras el cierre inesperado",
                    rec.game_name
                )
            } else {
                format!(
                    "Se recuperó tu grabación de {} ({secs} s) tras el cierre inesperado",
                    rec.game_name
                )
            };
            let warning = WarningEvent {
                code: "RECORDING_RECOVERED".to_owned(),
                message: msg,
            };
            if let Ok(payload) = serde_json::to_value(warning) {
                eventos.push(IpcPushEvent {
                    event: IpcEventName::Warning,
                    payload,
                });
            }
            toasts.push(HudCommand::ShowToast {
                kind: HudToastKind::RecordingRecovered {
                    game_name: rec.game_name.clone(),
                    duration_secs: dur_secs,
                },
                sound: Some(HudSoundCue::ReplaySaved),
            });
        }
        drop(db);

        for evento in eventos {
            self.bus.emitir(evento);
        }
        if let Ok(guard) = self.interno.lock() {
            for toast in toasts {
                guard.enviar_hud(toast);
            }
        }

        Ok(report)
    }

    /// Procesa un evento emitido por el `GameWatcherService` (perfiles, FiveM y privacidad Alt-Tab).
    pub fn procesar_evento_watcher(&self, event: WatcherEvent) {
        let Ok(mut guard) = self.interno.lock() else {
            warn!("No se pudo bloquear contexto para procesar evento de Game Watcher");
            return;
        };

        match event {
            WatcherEvent::GameDetected(detected) => {
                info!(
                    exe = %detected.exe,
                    perfil = ?detected.matched_profile,
                    fivem_game = ?detected.fivem_pids.game_pid,
                    fivem_nui = detected.fivem_pids.nui_pids.len(),
                    "Juego detectado por Game Watcher"
                );
                guard.active_game = Some(detected.title.clone());
                guard.active_profile_name = detected.matched_profile.clone();
                guard.emitir_evento(IpcEventName::GameDetected, &detected);
            }
            WatcherEvent::GameExited { previous_game } => {
                info!(juego = %previous_game, "Juego cerrado; limpiando juego activo");
                guard.active_game = None;
                guard.active_profile_id = None;
                guard.active_profile_name = None;
                guard.emitir_estado();
            }
            WatcherEvent::ProfileSwitched { profile } => {
                match profile {
                    Some(rule) => {
                        info!(perfil = %rule.name, "Aplicando perfil automático por juego");
                        guard.active_profile_id = rule.id;
                        guard.active_profile_name = Some(rule.name.clone());
                        if let Some(w) = rule.width {
                            guard.config.video.width = w;
                        }
                        if let Some(h) = rule.height {
                            guard.config.video.height = h;
                        }
                        if let Some(fps) = rule.fps {
                            guard.config.video.fps = fps;
                        }
                        if let Some(br) = rule.bitrate_kbps {
                            guard.config.video.bitrate_kbps = br;
                        }
                        if let Some(cqp) = rule.cqp_level {
                            guard.config.video.cqp_level = cqp;
                        }
                        if let Some(codec) = rule.video_codec {
                            guard.config.video.codec = codec;
                        }
                        if let Some(fivem_mode) = rule.fivem_mode {
                            guard.config.audio.fivem_mode = fivem_mode;
                            guard.aplicar_modo_fivem(fivem_mode);
                        }
                        if let Some(replay_secs) = rule.replay_duration_secs {
                            guard.config.replay.duration_secs = replay_secs;
                            if let Some(ring) = &mut guard.replay_ring
                                && let Err(err) = ring.actualizar_duracion_secs(replay_secs)
                            {
                                warn!(error = %err, "No se pudo ajustar duración de Replay desde perfil");
                            }
                        }
                    }
                    None => {
                        info!("Restaurando configuración base tras cerrar el juego");
                        guard.config = guard.base_config.clone();
                        guard.active_profile_id = None;
                        guard.active_profile_name = None;
                        let fivem_mode = guard.config.audio.fivem_mode;
                        guard.aplicar_modo_fivem(fivem_mode);
                        let base_replay_secs = guard.config.replay.duration_secs;
                        if let Some(ring) = &mut guard.replay_ring
                            && let Err(err) = ring.actualizar_duracion_secs(base_replay_secs)
                        {
                            warn!(error = %err, "No se pudo restaurar duración de Replay base");
                        }
                        let mode_now = guard.fsm.mode();
                        let game_now = guard.active_game.clone();
                        let launcher = ProcessInstallerLauncher;
                        if let Ok(mut updater) = self.updater.lock() {
                            match updater.notificar_inactivo(
                                mode_now,
                                game_now.as_deref(),
                                &launcher,
                            ) {
                                Ok(true) => {
                                    info!("Actualización diferida iniciada tras cerrar el juego");
                                }
                                Ok(false) => {}
                                Err(err) => {
                                    warn!(error = %err, "No se pudo evaluar actualización diferida");
                                }
                            }
                        }
                    }
                }
                let privacy = self.privacy_paused.load(Ordering::Acquire);
                guard.sincronizar_hud_estado(privacy);
            }
            WatcherEvent::PrivacyPauseChanged {
                paused,
                foreground_exe,
            } => {
                self.privacy_paused.store(paused, Ordering::Release);
                info!(
                    paused,
                    foreground = ?foreground_exe,
                    "Estado de protección de privacidad en Alt-Tab actualizado"
                );
                guard.sincronizar_hud_estado(paused);
                if paused && guard.fsm.mode() == DaemonMode::Recording {
                    guard.enviar_hud(HudCommand::ShowToast {
                        kind: HudToastKind::PrivacyPaused,
                        sound: None,
                    });
                    guard.emitir_evento(
                        IpcEventName::Warning,
                        &WarningEvent {
                            code: "PRIVACY_ALT_TAB_PAUSED".to_owned(),
                            message: "Captura pausada temporalmente por privacidad en Alt-Tab"
                                .to_owned(),
                        },
                    );
                }
            }
        }
    }

    /// Alimenta un paquete de video comprimido al `ReplayRingBuffer` si el Replay está armado.
    pub fn inyectar_video_replay(&self, packet: EncodedVideoPacket) -> Result<(), MambaError> {
        let mut guard = self.bloquear()?;
        if let Some(ring) = &mut guard.replay_ring {
            ring.push_video(packet)?;
        }
        Ok(())
    }

    /// Alimenta un paquete de audio comprimido (Track 1..=6) al `ReplayRingBuffer` si está armado.
    pub fn inyectar_audio_replay(&self, packet: EncodedAudioPacket) -> Result<(), MambaError> {
        let mut guard = self.bloquear()?;
        if let Some(ring) = &mut guard.replay_ring {
            ring.push_audio(packet)?;
        }
        Ok(())
    }

    /// Consulta las estadísticas actuales del `ReplayRingBuffer` (si está armado).
    #[must_use]
    pub fn replay_stats_actual(&self) -> Option<ReplayStats> {
        self.interno
            .lock()
            .ok()
            .and_then(|g| g.replay_ring.as_ref().map(ReplayRingBuffer::stats))
    }

    /// Devuelve una copia de la configuración efectiva actual del daemon.
    #[must_use]
    pub fn config_actual(&self) -> MambaConfig {
        self.interno
            .lock()
            .map(|g| g.config.clone())
            .unwrap_or_default()
    }

    /// Devuelve el estado visual actual del System Tray.
    #[must_use]
    pub fn tray_state_actual(&self) -> TrayState {
        self.interno
            .lock()
            .map(|g| g.fsm.tray_state())
            .unwrap_or(TrayState::Idle)
    }

    /// Alterna Instant Replay desde un clic en Tray o hotkey global.
    pub fn alternar_replay_local(&self) {
        let habilitar = self
            .interno
            .lock()
            .map(|g| g.fsm.tray_state() != TrayState::Replay)
            .unwrap_or(true);
        if let Err(err) = self.toggle_replay_interno(habilitar) {
            warn!(error = %err, "No se pudo alternar Instant Replay");
            self.salud.registrar_error(err.to_string());
        }
    }

    /// Guarda el Instant Replay desde hotkey global (`F8`).
    pub fn guardar_replay_local(&self) {
        if let Err(err) = self.guardar_replay_interno(&SaveReplayParams::default()) {
            warn!(error = %err, "No se pudo guardar Instant Replay desde hotkey F8");
            self.salud.registrar_error(err.to_string());
        }
    }

    /// Inserta un marcador (Bookmark) desde hotkey global (`F7`).
    pub fn agregar_bookmark_local(&self) {
        if let Err(err) = self.agregar_bookmark_interno(&AddBookmarkParams::default()) {
            warn!(error = %err, "No se pudo agregar marcador desde hotkey F7");
        }
    }

    /// Toma una captura de pantalla instantánea desde hotkey global (`F11`).
    pub fn tomar_screenshot_local(&self) {
        if let Err(err) = self.capturar_screenshot_interno(&ScreenshotParams::default()) {
            warn!(error = %err, "No se pudo guardar captura de pantalla desde hotkey F11");
        }
    }

    /// Inicia o detiene una grabación completa desde el hotkey global `Alt+F9`.
    pub fn alternar_grabacion_local(&self) {
        let (grabando, prepend_default) = self
            .interno
            .lock()
            .map(|g| {
                (
                    g.fsm.mode() == DaemonMode::Recording,
                    g.config.replay.prepend_on_record,
                )
            })
            .unwrap_or((false, false));

        if grabando {
            if let Err(err) = self.detener_grabacion_interna() {
                warn!(error = %err, "Error deteniendo grabación desde hotkey Alt+F9");
                self.salud.registrar_error(err.to_string());
            }
        } else {
            let params = StartRecordingParams {
                prepend_replay: prepend_default,
                ..StartRecordingParams::default()
            };
            if let Err(err) = self.iniciar_grabacion_interna(&params) {
                warn!(error = %err, "Error iniciando grabación desde hotkey Alt+F9");
                self.salud.registrar_error(err.to_string());
            }
        }
    }

    /// Coordinador de apagado: finaliza una grabación activa antes de salir.
    pub fn apagar_ordenadamente(&self) {
        let modo = self.interno.lock().map(|g| g.fsm.mode()).ok();
        if matches!(modo, Some(DaemonMode::Recording | DaemonMode::Finalizing)) {
            info!("Apagado con grabación activa: finalizando archivo antes de salir");
            match self.detener_grabacion_interna() {
                Ok(res) => {
                    info!(
                        clip_id = res.clip_id,
                        bytes = res.bytes,
                        "Grabación finalizada correctamente antes del apagado"
                    );
                }
                Err(err) => {
                    warn!(error = %err, "No se pudo finalizar la grabación durante el apagado");
                    self.salud.registrar_error(err.to_string());
                }
            }
        }
    }

    /// Despacha una solicitud IPC y devuelve una [`IpcResponse`] siempre bien formada.
    #[must_use]
    pub fn manejar_solicitud(&self, req: IpcRequest) -> IpcResponse {
        match self.despachar(&req) {
            Ok(valor) => IpcResponse::exito(req.id, valor),
            Err(err) => IpcResponse::desde_error(req.id, &err),
        }
    }

    fn despachar(&self, req: &IpcRequest) -> Result<Value, MambaError> {
        let uptime_ms =
            Milliseconds(u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX));

        match req.method {
            IpcMethod::DaemonPing => {
                let res = PingResult {
                    pong: true,
                    protocol_version: IPC_PROTOCOL_VERSION,
                    daemon_version: env!("CARGO_PKG_VERSION").to_owned(),
                    daemon_pid: Pid(std::process::id()),
                    uptime_ms,
                };
                serializar_valor(res)
            }
            IpcMethod::DaemonStatus => {
                let mut guard = self.bloquear()?;
                let status = self.construir_status(&mut guard, uptime_ms);
                serializar_valor(status)
            }
            IpcMethod::CaptureListTargets => {
                let targets = listar_objetivos_y_encoders()?;
                serializar_valor(targets)
            }
            IpcMethod::CaptureStartRecording => {
                let params: StartRecordingParams = parse_params(req, "start_recording")?;
                let res = self.iniciar_grabacion_interna(&params)?;
                serializar_valor(res)
            }
            IpcMethod::CaptureStopRecording => {
                let res = self.detener_grabacion_interna()?;
                serializar_valor(res)
            }
            IpcMethod::CaptureToggleReplay => {
                let params: ToggleReplayParams = parse_params(req, "toggle_replay")?;
                let res = self.toggle_replay_interno(params.enabled)?;
                serializar_valor(res)
            }
            IpcMethod::CaptureSaveReplay => {
                let params: SaveReplayParams = parse_params(req, "save_replay")?;
                let res = self.guardar_replay_interno(&params)?;
                serializar_valor(res)
            }
            IpcMethod::CaptureAddBookmark => {
                let params: AddBookmarkParams = parse_params(req, "add_bookmark")?;
                let res = self.agregar_bookmark_interno(&params)?;
                serializar_valor(res)
            }
            IpcMethod::CaptureScreenshot => {
                let params: ScreenshotParams = parse_params(req, "screenshot")?;
                let res = self.capturar_screenshot_interno(&params)?;
                serializar_valor(res)
            }
            IpcMethod::AudioListSessions => {
                let cached = {
                    let mut guard = self.bloquear()?;
                    if let Some((ts, res)) = &guard.audio_sessions_cache
                        && ts.elapsed() < AUDIO_SESSIONS_TTL
                    {
                        Some(res.clone())
                    } else {
                        let res = guard.audio.listar_sesiones()?;
                        guard.audio_sessions_cache = Some((Instant::now(), res.clone()));
                        Some(res)
                    }
                };
                let res = cached.ok_or_else(|| MambaError::Ipc {
                    detalle: "no se pudo obtener la lista de sesiones de audio".to_owned(),
                })?;
                serializar_valor(res)
            }
            IpcMethod::AudioSetChannel => {
                let params: SetAudioChannelParams = parse_params(req, "audio.set_channel")?;
                if params.channel_id.trim().is_empty() {
                    return Err(MambaError::Validacion {
                        campo: "channel_id".to_owned(),
                        detalle: "el identificador del canal no puede estar vacío".to_owned(),
                    });
                }
                let (res, canales) = {
                    let mut guard = self.bloquear()?;
                    let res = guard.audio.configurar_canal(&params)?;
                    if res.channel.channel_id == "mic" {
                        if let Some(dsp) = res.channel.dsp.clone()
                            && let Some(h) = guard
                                .recording
                                .as_ref()
                                .and_then(ActiveRecordingSession::audio_handle)
                            && let Err(err) = h.actualizar_dsp(dsp)
                        {
                            warn!(error = %err, "No se pudo aplicar DSP en vivo al micrófono");
                        }
                        guard.enviar_hud(HudCommand::SetMicStatus {
                            muted: res.channel.muted,
                            speaking_while_muted: false,
                        });
                    }
                    guard.audio_sessions_cache = None;
                    let canales_actuales = guard.audio.canales();
                    if let Some(shm) = &self.vu_shm {
                        sincronizar_slots_vu(shm, &canales_actuales);
                    }
                    guard.emitir_evento(
                        IpcEventName::AudioSessionsChanged,
                        &json!({ "motivo": "audio.set_channel", "channel_id": res.channel.channel_id }),
                    );
                    (res, canales_actuales)
                };
                self.persistir_canales(&canales);
                serializar_valor(res)
            }
            IpcMethod::AudioRemoveChannel => {
                let params: RemoveChannelParams = parse_params(req, "audio.remove_channel")?;
                let channel_id = params.channel_id.trim().to_owned();
                if channel_id.is_empty() {
                    return Err(MambaError::Validacion {
                        campo: "channel_id".to_owned(),
                        detalle: "el identificador del canal no puede estar vacío".to_owned(),
                    });
                }
                if channel_id == "mic" {
                    return Err(MambaError::Validacion {
                        campo: "channel_id".to_owned(),
                        detalle: "el canal de micrófono no se puede eliminar".to_owned(),
                    });
                }
                let (ok, canales) = {
                    let mut guard = self.bloquear()?;
                    let ok = guard.audio.eliminar_canal(&channel_id);
                    guard.audio_sessions_cache = None;
                    let canales_actuales = guard.audio.canales();
                    if let Some(shm) = &self.vu_shm {
                        sincronizar_slots_vu(shm, &canales_actuales);
                    }
                    if ok {
                        guard.emitir_evento(
                            IpcEventName::AudioSessionsChanged,
                            &json!({ "motivo": "audio.remove_channel", "channel_id": channel_id }),
                        );
                    }
                    (ok, canales_actuales)
                };
                if ok {
                    self.persistir_canales(&canales);
                }
                serializar_valor(RemoveChannelResult {
                    ok,
                    channels: canales,
                })
            }
            IpcMethod::AudioListDevices => {
                let guard = self.bloquear()?;
                let res: AudioDevicesResult = guard.audio.listar_dispositivos()?;
                serializar_valor(res)
            }
            IpcMethod::AudioSetFivemMode => {
                let params: SetFivemModeParams = parse_params(req, "set_fivem_mode")?;
                let (res, nueva_cfg) = {
                    let mut guard = self.bloquear()?;
                    let res = guard.audio.cambiar_modo_fivem(params.mode);
                    if let Some(h) = guard
                        .recording
                        .as_ref()
                        .and_then(ActiveRecordingSession::audio_handle)
                    {
                        h.cambiar_modo_fivem(params.mode);
                    }
                    guard.config.audio.fivem_mode = params.mode;
                    guard.base_config.audio.fivem_mode = params.mode;
                    guard.audio_sessions_cache = None;
                    if let Some(shm) = &self.vu_shm {
                        sincronizar_slots_vu(shm, &guard.audio.canales());
                    }
                    guard.emitir_evento(
                        IpcEventName::AudioSessionsChanged,
                        &json!({ "motivo": "audio.set_fivem_mode", "fivem_mode": params.mode }),
                    );
                    (res, guard.config.clone())
                };
                nueva_cfg.guardar_atomico(&self.config_path)?;
                serializar_valor(res)
            }
            IpcMethod::AudioVuSnapshot => {
                {
                    let mut guard = self.bloquear()?;
                    self.actualizar_medidores_vu(&mut guard);
                }
                let res = self.leer_vu_snapshot()?;
                serializar_valor(res)
            }
            IpcMethod::AudioTestMonitor => {
                let params: TestMonitorParams = parse_params(req, "audio.test_monitor")?;
                let dur = params.duration_secs.clamp(1, 15);
                let rnnoise_on = self.config_actual().audio.mic_rnnoise_enabled;
                if params.enabled {
                    let mut guard = self
                        .mic_monitor
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let expirado = guard
                        .as_ref()
                        .is_some_and(|m| !m.activo.load(Ordering::Acquire));
                    if expirado && let Some(old) = guard.take() {
                        old.detener();
                    }
                    if guard.is_none() {
                        let nuevo = iniciar_monitor_mic(dur, self.vu_shm.clone())?;
                        *guard = Some(nuevo);
                    }
                    let Some(m) = guard.as_ref() else {
                        return Err(MambaError::Audio {
                            detalle: "no se pudo iniciar el monitoreo de micrófono".to_owned(),
                        });
                    };
                    let activo = m.activo.load(Ordering::Acquire);
                    let remaining_secs = if activo { m.restante_secs() } else { 0 };
                    serializar_valor(TestMonitorResult {
                        active: activo,
                        remaining_secs,
                        gain_reduction_db: 0.0,
                    })
                } else {
                    let mut guard = self
                        .mic_monitor
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(m) = guard.take() {
                        m.detener();
                    }
                    let _ = rnnoise_on;
                    serializar_valor(TestMonitorResult {
                        active: false,
                        remaining_secs: 0,
                        gain_reduction_db: 0.0,
                    })
                }
            }
            IpcMethod::ConfigGet => {
                let guard = self.bloquear()?;
                let config_snap = guard.config.clone();
                let rec_dir = resolver_carpeta_grabaciones(&config_snap, &self.data_dir);
                drop(guard);
                let db = self.bloquear_db()?;
                let prof_repo = ProfileRepository::new(db.conexion());
                prof_repo.asegurar_perfil_fivem_predeterminado()?;
                let profiles: Vec<GameProfileItem> = prof_repo
                    .listar_todos()?
                    .into_iter()
                    .map(GameProfileItem::from)
                    .collect();
                let rec_dir_str = rec_dir.to_string_lossy().into_owned();
                let storage_usage = ClipRepository::new(db.conexion())
                    .resumen_almacenamiento(&rec_dir_str, config_snap.storage.max_quota_gb)?;
                serializar_valor(GetConfigResult {
                    config: config_snap,
                    profiles,
                    storage_usage,
                    data_dir: self.data_dir.to_string_lossy().into_owned(),
                })
            }
            IpcMethod::ProfilesSave => {
                let params: SaveProfileParams = parse_params(req, "profiles.save")?;
                self.validar_perfil_params(&params)?;

                let (saved, profiles, reglas_nuevas) = {
                    let db = self.bloquear_db()?;
                    let repo = ProfileRepository::new(db.conexion());
                    if matches!(params.action, SaveProfileAction::Delete) {
                        let id = params.id.ok_or_else(|| MambaError::Validacion {
                            campo: "id".to_owned(),
                            detalle: "el id del perfil es obligatorio para eliminar".to_owned(),
                        })?;
                        let activo = self.interno.lock().ok().and_then(|g| g.active_profile_id);
                        if activo == Some(id) {
                            return Err(MambaError::Validacion {
                                campo: "id".to_owned(),
                                detalle: "no se puede eliminar el perfil de juego activo; cerrá el juego primero".to_owned(),
                            });
                        }
                        repo.eliminar(id)?;
                    } else {
                        repo.upsert(&params)?;
                    }
                    let saved = match params.action {
                        SaveProfileAction::Upsert => repo
                            .listar_todos()?
                            .into_iter()
                            .find(|r| r.name == params.name)
                            .map(GameProfileItem::from),
                        SaveProfileAction::Delete => None,
                    };
                    let profiles: Vec<GameProfileItem> = repo
                        .listar_todos()?
                        .into_iter()
                        .map(GameProfileItem::from)
                        .collect();
                    drop(db);
                    let reglas = self.cargar_reglas_perfiles().ok();
                    (saved, profiles, reglas)
                };

                if let Some(reglas) = reglas_nuevas {
                    let control = self.watcher.lock().ok().and_then(|g| g.clone());
                    match control {
                        Some(ctrl) => {
                            if let Err(err) = ctrl.actualizar_reglas(reglas) {
                                warn!(error = %err, "No se pudo recargar el Game Watcher tras profiles.save");
                            }
                        }
                        None => {
                            warn!(
                                "Game Watcher no vinculado; los perfiles se aplicarán al reiniciar"
                            );
                        }
                    }
                }
                serializar_valor(SaveProfileResult { profiles, saved })
            }
            IpcMethod::LibraryListClips => {
                let params: ListClipsParams = parse_params(req, "library.list_clips")?;
                if let Some(limit) = params.limit
                    && limit > MAX_LIST_LIMIT
                {
                    return Err(MambaError::Validacion {
                        campo: "limit".to_owned(),
                        detalle: format!("el límite máximo es {MAX_LIST_LIMIT} clips"),
                    });
                }
                if let Some(offset) = params.offset
                    && offset > 1_000_000
                {
                    return Err(MambaError::Validacion {
                        campo: "offset".to_owned(),
                        detalle: "el desplazamiento es demasiado grande".to_owned(),
                    });
                }
                if let Some(search) = &params.search
                    && search.chars().count() > 120
                {
                    return Err(MambaError::Validacion {
                        campo: "search".to_owned(),
                        detalle: "la búsqueda excede 120 caracteres".to_owned(),
                    });
                }
                let config_snap = self.config_actual();
                let rec_dir = resolver_carpeta_grabaciones(&config_snap, &self.data_dir)
                    .to_string_lossy()
                    .into_owned();
                let (items, total, usage, games) = {
                    let db = self.bloquear_db()?;
                    let repo = ClipRepository::new(db.conexion());
                    let (items, total) = repo.listar_filtrado(&params)?;
                    let usage =
                        repo.resumen_almacenamiento(&rec_dir, config_snap.storage.max_quota_gb)?;
                    let games = repo.listar_juegos_distintos()?;
                    (items, total, usage, games)
                };
                // Generación de thumbnails fuera de los locks.
                let mut items = items;
                for clip in &mut items {
                    clip.thumbnail_data_url = Some(generar_thumbnail_data_url(clip));
                }
                serializar_valor(ListClipsResult {
                    items,
                    total,
                    quota_used_bytes: usage.used_bytes,
                    quota_max_bytes: usage.quota_bytes,
                    games,
                })
            }
            IpcMethod::LibraryGetClipDetail => {
                let params: GetClipDetailParams = parse_params(req, "library.get_clip_detail")?;
                if u32::from(params.waveform_bins) > MAX_WAVEFORM_BINS {
                    return Err(MambaError::Validacion {
                        campo: "waveform_bins".to_owned(),
                        detalle: format!("waveform_bins máximo permitido: {MAX_WAVEFORM_BINS}"),
                    });
                }
                let db = self.bloquear_db()?;
                let res =
                    obtener_detalle_clip(db.conexion(), params.clip_id, params.waveform_bins)?;
                serializar_valor(res)
            }
            IpcMethod::LibraryUpdateClip => {
                let params: UpdateClipParams = parse_params(req, "library.update_clip")?;
                let res = self.actualizar_clip_interno(&params)?;
                serializar_valor(res)
            }
            IpcMethod::LibraryRunPrune => {
                let params: RunPruneParams = if req.params.is_null() {
                    // Default seguro: simular sin borrar.
                    RunPruneParams { dry_run: true }
                } else {
                    if req.params.get("dry_run").is_none() {
                        return Err(MambaError::Validacion {
                            campo: "dry_run".to_owned(),
                            detalle: "indicá explícitamente dry_run (true para simular, false para borrar)".to_owned(),
                        });
                    }
                    serde_json::from_value(req.params.clone()).map_err(|e| {
                        MambaError::Validacion {
                            campo: "params".to_owned(),
                            detalle: format!("parámetros inválidos para library.run_prune: {e}"),
                        }
                    })?
                };
                let config_snap = self.config_actual();
                let db = self.bloquear_db()?;
                let res = ejecutar_auto_prune(
                    db.conexion(),
                    &config_snap,
                    &self.data_dir,
                    params.dry_run,
                )?;
                drop(db);
                serializar_valor(res)
            }
            IpcMethod::ConfigUpdate => self.aplicar_config_update(req),
            IpcMethod::UpdaterStatus => {
                let (mode, active_game, show_wn, seen) = {
                    let guard = self.bloquear()?;
                    (
                        guard.fsm.mode(),
                        guard.active_game.clone(),
                        guard.config.updater.show_whats_new,
                        guard.config.updater.last_seen_version.clone(),
                    )
                };
                let updater = self.bloquear_updater()?;
                let status =
                    updater.estado_snapshot(mode, active_game.as_deref(), show_wn, seen.as_deref());
                serializar_valor(status)
            }
            IpcMethod::UpdaterCheck => {
                let params: UpdaterCheckParams = parse_params(req, "updater.check")?;
                let (channel, mode, active_game, show_wn, seen) = {
                    let guard = self.bloquear()?;
                    (
                        params.channel.unwrap_or(guard.config.updater.channel),
                        guard.fsm.mode(),
                        guard.active_game.clone(),
                        guard.config.updater.show_whats_new,
                        guard.config.updater.last_seen_version.clone(),
                    )
                };
                // HTTP fuera del mutex global (sólo se retiene el lock del updater).
                let res = {
                    let mut updater = self.bloquear_updater()?;
                    updater.comprobar_con_http(
                        channel,
                        params.force,
                        mode,
                        active_game.as_deref(),
                        show_wn,
                        seen.as_deref(),
                    )?
                };
                if res.update_available
                    && let Some(rel) = &res.release
                {
                    self.emitir_evento_directo(
                        IpcEventName::Warning,
                        &WarningEvent {
                            code: "UPDATE_AVAILABLE".to_owned(),
                            message: format!(
                                "Nueva versión de Mamba disponible: v{} ({})",
                                rel.version, rel.headline
                            ),
                        },
                    );
                }
                serializar_valor(res)
            }
            IpcMethod::UpdaterDownload => {
                let (mode, active_game, show_wn, seen) = {
                    let guard = self.bloquear()?;
                    (
                        guard.fsm.mode(),
                        guard.active_game.clone(),
                        guard.config.updater.show_whats_new,
                        guard.config.updater.last_seen_version.clone(),
                    )
                };
                let transport = HttpReleaseTransport::nuevo();
                let res = {
                    let mut updater = self.bloquear_updater()?;
                    updater.descargar_y_verificar(
                        &transport,
                        mode,
                        active_game.as_deref(),
                        show_wn,
                        seen.as_deref(),
                    )
                };
                match res {
                    Ok(ok) => {
                        self.emitir_evento_directo(
                            IpcEventName::Warning,
                            &WarningEvent {
                                code: "UPDATE_READY".to_owned(),
                                message: "Actualización verificada (SHA-256 + Ed25519 ✓) y lista para instalar."
                                    .to_owned(),
                            },
                        );
                        serializar_valor(ok)
                    }
                    Err(err) => {
                        self.emitir_evento_directo(
                            IpcEventName::Warning,
                            &WarningEvent {
                                code: "UPDATE_VERIFICATION_FAILED".to_owned(),
                                message: err.to_string(),
                            },
                        );
                        Err(err)
                    }
                }
            }
            IpcMethod::UpdaterInstall => {
                let params: UpdaterInstallParams = parse_params(req, "updater.install")?;
                let (mode, active_game, show_wn, seen) = {
                    let guard = self.bloquear()?;
                    (
                        guard.fsm.mode(),
                        guard.active_game.clone(),
                        guard.config.updater.show_whats_new,
                        guard.config.updater.last_seen_version.clone(),
                    )
                };
                let launcher = ProcessInstallerLauncher;
                let mut updater = self.bloquear_updater()?;
                let res = updater.solicitar_instalacion(
                    mode,
                    active_game.as_deref(),
                    params.defer_until_idle,
                    &launcher,
                    show_wn,
                    seen.as_deref(),
                )?;
                serializar_valor(res)
            }
            IpcMethod::UpdaterDismissWhatsNew => {
                let params: DismissWhatsNewParams = parse_params(req, "updater.dismiss_whats_new")?;
                let (config_snap, show_wn) = {
                    let mut guard = self.bloquear()?;
                    guard.config.updater.last_seen_version = Some(params.version.clone());
                    guard.base_config.updater.last_seen_version = Some(params.version.clone());
                    if params.disable_future {
                        guard.config.updater.show_whats_new = false;
                        guard.base_config.updater.show_whats_new = false;
                    }
                    (guard.config.clone(), guard.config.updater.show_whats_new)
                };
                config_snap.guardar_atomico(&self.config_path)?;
                serializar_valor(DismissWhatsNewResult {
                    ok: true,
                    last_seen_version: params.version,
                    show_whats_new: show_wn,
                })
            }
            IpcMethod::DiagnosticsExportBundle => {
                let params: ExportDiagnosticsParams =
                    parse_params(req, "diagnostics.export_bundle")?;
                let (status, audio_sessions, cfg_snap) = {
                    let mut guard = self.bloquear()?;
                    let status = self.construir_status(&mut guard, uptime_ms);
                    let audio_sessions = guard.audio.listar_sesiones()?;
                    let cfg_snap = guard.config.clone();
                    (status, audio_sessions, cfg_snap)
                };
                let (encoders, encoders_error) = match listar_objetivos_y_encoders() {
                    Ok(t) => (t.encoders, None),
                    Err(err) => {
                        warn!(error = %err, "No se pudieron enumerar encoders para diagnóstico");
                        (Vec::new(), Some(err.to_string()))
                    }
                };
                // ZIP y lectura de logs fuera de todos los locks.
                let res = exportar_paquete_diagnostico(
                    &self.data_dir,
                    &cfg_snap,
                    &status,
                    &audio_sessions,
                    &encoders,
                    encoders_error.as_deref(),
                    params.sanitize_user_paths,
                )?;
                serializar_valor(res)
            }
            IpcMethod::StudioExportClip => {
                let params: ExportClipParams = parse_params(req, "studio.export_clip")?;
                let config_snap = self.config_actual();
                let (export_res, new_meta) = {
                    let db = self.bloquear_db()?;
                    exportar_clip_estudio(db.conexion(), &config_snap, &self.data_dir, &params)?
                };
                let speed_x = if export_res.elapsed_ms > 0 {
                    (export_res.duration_ms.raw() as f32 / export_res.elapsed_ms as f32)
                        .clamp(1.0, 999.0)
                } else {
                    100.0
                };
                self.emitir_evento_directo(
                    IpcEventName::ExportProgress,
                    &ExportProgressEvent {
                        job_id: export_res.job_id.clone(),
                        pct: 100.0,
                        speed_x,
                        done: true,
                        output_path: Some(export_res.output_path.clone()),
                    },
                );
                self.emitir_evento_directo(
                    IpcEventName::ClipSaved,
                    &ClipSavedEvent {
                        clip_meta: new_meta,
                    },
                );
                serializar_valor(export_res)
            }
            IpcMethod::StudioStitchClips => {
                let params: StitchClipsParams = parse_params(req, "studio.stitch_clips")?;
                let config_snap = self.config_actual();
                let (stitch_res, new_meta) = {
                    let db = self.bloquear_db()?;
                    unir_clips_estudio(db.conexion(), &config_snap, &self.data_dir, &params)?
                };
                self.emitir_evento_directo(
                    IpcEventName::ClipSaved,
                    &ClipSavedEvent {
                        clip_meta: new_meta,
                    },
                );
                serializar_valor(stitch_res)
            }
            IpcMethod::StudioCopyToClipboard => {
                let params: CopyClipboardParams = parse_params(req, "studio.copy_to_clipboard")?;
                let path = PathBuf::from(&params.file_path);
                let config_snap = self.config_actual();
                if !ruta_permitida(&path, &config_snap, &self.data_dir) {
                    return Err(MambaError::Validacion {
                        campo: "file_path".to_owned(),
                        detalle: "solo se pueden copiar archivos dentro de las carpetas de Mamba"
                            .to_owned(),
                    });
                }
                if !path.is_file() {
                    return Err(MambaError::Validacion {
                        campo: "file_path".to_owned(),
                        detalle: format!("el archivo '{}' no existe en disco", params.file_path),
                    });
                }
                copiar_archivo_al_portapapeles(&path)?;
                serializar_valor(CopyClipboardResult {
                    copied: true,
                    file_path: params.file_path,
                })
            }
        }
    }

    fn aplicar_config_update(&self, req: &IpcRequest) -> Result<Value, MambaError> {
        let patch = req
            .params
            .get("patch")
            .ok_or_else(|| MambaError::Validacion {
                campo: "patch".to_owned(),
                detalle: "falta el objeto 'patch' en config.update".to_owned(),
            })?;
        let patch_vacio = patch.as_object().is_some_and(|obj| obj.is_empty());

        // 1. Aplicar y validar sobre una copia, sin tocar el estado vivo.
        let (nueva_base, restart_pipeline) = {
            let guard = self.bloquear()?;
            aplicar_parche_config(&guard.base_config, patch)?
        };

        // 2. Persistir atómicamente ANTES de publicar en memoria.
        if !patch_vacio {
            nueva_base.guardar_atomico(&self.config_path)?;
        }

        // 3. Publicar la nueva configuración y propagar errores de aplicación.
        let mut avisos: Vec<String> = Vec::new();
        let (upd_channel, upd_mode, restart_required) = {
            let mut guard = self.bloquear()?;
            guard.base_config = nueva_base.clone();
            if guard.active_profile_id.is_none() {
                guard.config = nueva_base.clone();
            }
            let fivem_mode = guard.config.audio.fivem_mode;
            let res_modo = guard.audio.cambiar_modo_fivem(fivem_mode);
            if let Some(h) = guard
                .recording
                .as_ref()
                .and_then(ActiveRecordingSession::audio_handle)
            {
                h.cambiar_modo_fivem(fivem_mode);
            }
            if !res_modo.ok {
                avisos.push("No se pudo aplicar el modo FiveM solicitado".to_owned());
            }
            let replay_secs = guard.config.replay.duration_secs;
            if let Some(ring) = &mut guard.replay_ring
                && let Err(err) = ring.actualizar_duracion_secs(replay_secs)
            {
                warn!(error = %err, "No se pudo ajustar la duración del Replay tras config.update");
                avisos.push(format!("No se pudo ajustar la duración del Replay: {err}"));
            }
            let hud_cfg = guard.config.hud.clone();
            guard.enviar_hud(HudCommand::UpdateConfig(hud_cfg));
            let activo = matches!(
                guard.fsm.mode(),
                DaemonMode::Recording | DaemonMode::ReplayArmed | DaemonMode::Finalizing
            );
            (
                guard.config.updater.channel,
                guard.config.updater.mode,
                restart_pipeline && activo,
            )
        };
        if let Ok(mut updater) = self.updater.lock() {
            updater.actualizar_preferencias(upd_channel, upd_mode);
        }

        Ok(json!({
            "applied": !patch_vacio,
            "restart_pipeline": restart_pipeline,
            "restart_required": restart_required,
            "warnings": avisos,
        }))
    }

    fn validar_perfil_params(&self, params: &SaveProfileParams) -> Result<(), MambaError> {
        if matches!(params.action, SaveProfileAction::Delete) {
            return Ok(());
        }
        let nombre = params.name.trim();
        if nombre.is_empty() || nombre.chars().count() > 64 {
            return Err(MambaError::Validacion {
                campo: "name".to_owned(),
                detalle: "el nombre del perfil es obligatorio (máx. 64 caracteres)".to_owned(),
            });
        }
        let patron = params.exe_pattern.trim();
        if patron.is_empty() || patron.chars().count() > 128 {
            return Err(MambaError::Validacion {
                campo: "exe_pattern".to_owned(),
                detalle: "el patrón de ejecutable es obligatorio (máx. 128 caracteres)".to_owned(),
            });
        }
        if !(15..=900).contains(&params.replay_duration_secs) {
            return Err(MambaError::Validacion {
                campo: "replay_duration_secs".to_owned(),
                detalle: "la duración del replay debe estar entre 15 y 900 segundos".to_owned(),
            });
        }
        if !(14..=32).contains(&params.cqp_level) {
            return Err(MambaError::Validacion {
                campo: "cqp_level".to_owned(),
                detalle: "el nivel CQP debe estar entre 14 y 32".to_owned(),
            });
        }
        if !matches!(params.video_codec.as_str(), "h264" | "hevc" | "av1") {
            return Err(MambaError::Validacion {
                campo: "video_codec".to_owned(),
                detalle: "codec de video no soportado (usá h264, hevc o av1)".to_owned(),
            });
        }
        Ok(())
    }

    fn construir_status(&self, guard: &mut EstadoInterno, uptime_ms: Milliseconds) -> DaemonStatus {
        let ram_mb = guard.metrics.ram_mb();
        let private_mb = guard.metrics.private_mb();
        let cpu_pct = guard.metrics.cpu_pct();
        let rec_dir = resolver_carpeta_grabaciones(&guard.config, &self.data_dir);
        // Medimos el disco donde realmente se escriben los clips (o el data_dir si aún no existe).
        let ruta_disco = if rec_dir.exists() {
            rec_dir
        } else {
            self.data_dir.clone()
        };
        let disk_free_gb = ProcessMetricsSampler::disco_libre_gb(&ruta_disco);
        let active_game = guard
            .recording
            .as_ref()
            .map(|r| r.info().game_name.clone())
            .or_else(|| guard.active_game.clone());
        let encoder = guard
            .recording
            .as_ref()
            .map(|r| r.info().encoder_name.clone())
            .unwrap_or_else(|| guard.detected_encoder.clone());
        let dropped_frames = guard
            .recording
            .as_ref()
            .map(ActiveRecordingSession::dropped_frames)
            .unwrap_or(guard.last_dropped_frames);
        let replay_fill_sec = guard
            .replay_ring
            .as_ref()
            .map_or(0, |r| r.stats().fill_secs);
        let hud_ok = guard.hud.is_some();
        let replay_ring_ok = guard.replay_ring.is_some();

        DaemonStatus {
            mode: guard.fsm.mode(),
            tray_state: guard.fsm.tray_state(),
            active_game,
            encoder,
            ram_mb,
            private_mb,
            cpu_pct,
            gpu_enc_pct: None,
            dropped_frames,
            replay_fill_sec,
            disk_free_gb,
            daemon_pid: Pid(std::process::id()),
            pipe_name: self.pipe_name.clone(),
            vu_shm_name: self.vu_shm_name.clone(),
            uptime_ms,
            tray_ok: self.salud.tray_ok.load(Ordering::Acquire),
            ipc_ok: self.salud.ipc_ok.load(Ordering::Acquire),
            watcher_ok: self.salud.watcher_ok.load(Ordering::Acquire),
            hud_ok,
            replay_ring_ok,
            last_error: self.salud.ultimo_error(),
            audio_health: guard.audio.salud_captura().resumen(),
        }
    }

    fn persistir_canales(&self, canales: &[AudioChannelConfig]) {
        let path = self.data_dir.join("audio_channels.json");
        let tmp = path.with_extension("json.tmp");
        match serde_json::to_string_pretty(canales) {
            Ok(json) => {
                if let Err(err) =
                    std::fs::write(&tmp, json).and_then(|()| std::fs::rename(&tmp, &path))
                {
                    warn!(error = %err, "No se pudieron persistir los canales de audio");
                }
            }
            Err(err) => {
                warn!(error = %err, "No se pudieron serializar los canales de audio");
            }
        }
    }

    fn emitir_evento_directo<T: serde::Serialize>(&self, event: IpcEventName, payload: &T) {
        if let Ok(val) = serde_json::to_value(payload) {
            self.bus.emitir(IpcPushEvent {
                event,
                payload: val,
            });
        }
    }

    fn toggle_replay_interno(&self, enabled: bool) -> Result<ToggleReplayResult, MambaError> {
        let mut guard = self.bloquear()?;
        let mode = guard.fsm.toggle_replay(enabled)?;
        let tray_state = guard.fsm.tray_state();

        if enabled {
            guard.asegurar_hud();
            if guard.replay_ring.is_none() {
                let ring = construir_ring_desde_config(&guard.config, &self.data_dir)?;
                guard.replay_ring = Some(ring);
            }
        } else if let Some(mut ring) = guard.replay_ring.take()
            && let Err(err) = ring.clear()
        {
            warn!(error = %err, "No se pudo limpiar el Replay Ring al desarmar Replay");
        }

        if let Some(tray) = &guard.tray {
            tray.actualizar_estado(tray_state);
        }
        let privacy = self.privacy_paused.load(Ordering::Acquire);
        guard.sincronizar_hud_estado(privacy);
        guard.emitir_estado();
        drop(guard);

        if !enabled {
            // El ring de RAM pudo asignar buffers grandes: devolvemos páginas al sistema.
            crate::sys::metrics::compactar_working_set_inicial();
        }

        Ok(ToggleReplayResult {
            enabled: tray_state == TrayState::Replay,
            mode,
            tray_state,
        })
    }

    fn guardar_replay_interno(
        &self,
        params: &SaveReplayParams,
    ) -> Result<SaveReplayResult, MambaError> {
        let inicio_dump = Instant::now();

        let (plan, config_snap, audio_tracks, game_name, profile_id) = {
            let mut guard = self.bloquear()?;
            guard.fsm.comenzar_guardado_replay()?;
            let privacy = self.privacy_paused.load(Ordering::Acquire);
            guard.sincronizar_hud_estado(privacy);

            let plan_res = match &guard.replay_ring {
                Some(ring) => ring.planificar_dump(params.duration_sec),
                None => Err(MambaError::Replay {
                    detalle: "el motor de Instant Replay no está armado".to_owned(),
                }),
            };

            let plan = match plan_res {
                Ok(p) => p,
                Err(err) => {
                    let _ = guard.fsm.completar_guardado_replay();
                    guard.sincronizar_hud_estado(privacy);
                    guard.emitir_estado();
                    return Err(err);
                }
            };

            let audio_tracks = guard.audio.pistas_para_muxer_activas(
                guard.config.audio.codec,
                guard.config.audio.track_bitrate_kbps,
            )?;

            let game_name = params
                .game_name
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| guard.active_game.clone())
                .unwrap_or_else(|| "InstantReplay".to_owned());

            (
                plan,
                guard.config.clone(),
                audio_tracks,
                game_name,
                guard.active_profile_id,
            )
        };

        let stamp = marca_temporal_local_compacta();
        let out_dir = resolver_carpeta_grabaciones(&config_snap, &self.data_dir);
        let file_name = format!("Mamba_Replay_{}_{stamp}.mp4", sanitizar_nombre(&game_name));
        let file_path = out_dir.join(file_name);

        // Volcado en streaming GOP por GOP fuera del mutex de control (cero snapshot completo).
        let mux_res = volcar_replay_plan_a_fmp4(&file_path, &config_snap, audio_tracks, &plan);

        let dump_elapsed_ms = u64::try_from(inicio_dump.elapsed().as_millis()).unwrap_or(u64::MAX);

        let mut guard = self.bloquear()?;
        let _ = guard.fsm.completar_guardado_replay();
        let tray_state = guard.fsm.tray_state();
        if let Some(tray) = &guard.tray {
            tray.actualizar_estado(tray_state);
        }

        let mux_stats = match mux_res {
            Ok(st) => st,
            Err(err) => {
                // BUG-A3-027: siempre sincronizar HUD/estado antes de retornar el error.
                let privacy = self.privacy_paused.load(Ordering::Acquire);
                guard.sincronizar_hud_estado(privacy);
                guard.emitir_estado();
                return Err(err);
            }
        };

        let file_bytes = std::fs::metadata(&file_path)
            .map(|m| m.len())
            .unwrap_or(mux_stats.bytes_written);
        let file_path_str = file_path.to_string_lossy().into_owned();

        let clip_id = {
            let db = self.bloquear_db()?;
            let repo = ClipRepository::new(db.conexion());
            let clip_id = repo.insertar(&NuevoClip {
                profile_id,
                game_name: &game_name,
                file_path: &file_path_str,
                capture_kind: "replay",
                duration_ms: mux_stats.duration_ms,
                size_bytes: file_bytes,
                width: config_snap.video.width,
                height: config_snap.video.height,
                fps: config_snap.video.fps,
                codec: video_codec_str(config_snap.video.codec),
                thumbnail_path: None,
                audio_tracks_count: config_snap.audio.active_tracks,
                parent_clip_id: None,
            })?;

            let mut bookmarks_attached = 0u32;
            let (capitulos_plan, _, _) = plan.capitulos_iniciales();
            for bm in &capitulos_plan {
                BookmarkRepository::new(db.conexion()).agregar(
                    clip_id,
                    bm.timestamp_ms,
                    &bm.label,
                )?;
                bookmarks_attached = bookmarks_attached.saturating_add(1);
            }
            drop(db);

            let mut meta_opt = {
                let db = self.bloquear_db()?;
                ClipRepository::new(db.conexion()).obtener_por_id(clip_id)?
            };
            if let Some(meta) = &mut meta_opt {
                if let Some(thumb) = asegurar_thumbnail_clip(&self.data_dir, meta) {
                    if let Ok(db) = self.bloquear_db()
                        && let Err(err) =
                            ClipRepository::new(db.conexion()).actualizar_thumbnail(clip_id, &thumb)
                    {
                        warn!(error = %err, "No se pudo guardar thumbnail del replay");
                    }
                    meta.thumbnail_path = Some(thumb);
                }
                meta.thumbnail_data_url = Some(generar_thumbnail_data_url(meta));
                guard.emitir_evento(
                    IpcEventName::ClipSaved,
                    &ClipSavedEvent {
                        clip_meta: meta.clone(),
                    },
                );
            }
            if let Ok(db) = self.bloquear_db()
                && let Err(err) =
                    ejecutar_auto_prune(db.conexion(), &guard.config, &self.data_dir, false)
            {
                warn!(error = %err, "Auto-Prune falló tras guardar el replay");
            }
            (clip_id, bookmarks_attached)
        };
        let (clip_id, bookmarks_attached) = clip_id;

        let mode_after = guard.fsm.mode();
        let game_after = guard.active_game.clone();
        let launcher = ProcessInstallerLauncher;
        if let Ok(mut updater) = self.updater.lock() {
            match updater.notificar_inactivo(mode_after, game_after.as_deref(), &launcher) {
                Ok(true) => {
                    info!(
                        "Actualización diferida iniciada automáticamente al finalizar la grabación"
                    );
                }
                Ok(false) => {}
                Err(err) => {
                    warn!(error = %err, "No se pudo evaluar actualización diferida tras el replay");
                }
            }
        }

        let dur_secs = u32::try_from(mux_stats.duration_ms.raw() / 1_000).unwrap_or(0);
        let privacy = self.privacy_paused.load(Ordering::Acquire);
        guard.sincronizar_hud_estado(privacy);
        guard.enviar_hud(HudCommand::ShowToast {
            kind: HudToastKind::ClipSaved {
                duration_secs: dur_secs,
                game_name: game_name.clone(),
            },
            sound: Some(HudSoundCue::ReplaySaved),
        });
        guard.emitir_estado();

        info!(
            clip_id,
            ruta = %file_path_str,
            dump_ms = dump_elapsed_ms,
            bytes = file_bytes,
            bookmarks = bookmarks_attached,
            "Clip de Instant Replay guardado sin recodificar"
        );

        Ok(SaveReplayResult {
            clip_id,
            file_path: file_path_str,
            duration_ms: mux_stats.duration_ms,
            bytes: file_bytes,
            dump_elapsed_ms,
            bookmarks_attached,
        })
    }

    fn agregar_bookmark_interno(
        &self,
        params: &AddBookmarkParams,
    ) -> Result<AddBookmarkResult, MambaError> {
        let mut guard = self.bloquear()?;
        guard.bookmark_counter = guard.bookmark_counter.saturating_add(1);
        let seq = guard.bookmark_counter;
        let label = params
            .label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("Marcador #{seq}"));

        match guard.fsm.mode() {
            DaemonMode::Recording => {
                let ts_ms = guard.recording.as_ref().map_or(
                    Milliseconds::ZERO,
                    ActiveRecordingSession::current_elapsed_ms,
                );
                let ts_hns = Hns::from_millis(ts_ms).unwrap_or(Hns::ZERO);
                guard.active_recording_bookmarks.push(ChapterBookmark {
                    timestamp_hns: ts_hns,
                    timestamp_ms: ts_ms,
                    label: label.clone(),
                });
                guard.enviar_hud(HudCommand::ShowToast {
                    kind: HudToastKind::BookmarkAdded {
                        index: seq,
                        label: label.clone(),
                    },
                    sound: Some(HudSoundCue::BookmarkAdded),
                });
                Ok(AddBookmarkResult {
                    bookmark_id: i64::from(seq),
                    timestamp_ms: ts_ms,
                    label,
                    clip_id: None,
                })
            }
            DaemonMode::ReplayArmed => {
                let ring = guard
                    .replay_ring
                    .as_mut()
                    .ok_or_else(|| MambaError::Replay {
                        detalle: "el buffer de Instant Replay no está inicializado".to_owned(),
                    })?;
                let bm = ring.add_bookmark(Some(label.clone()));
                let ts_ms = Milliseconds(u64::try_from(bm.pts.to_millis_i64().max(0)).unwrap_or(0));
                guard.enviar_hud(HudCommand::ShowToast {
                    kind: HudToastKind::BookmarkAdded {
                        index: seq,
                        label: bm.label.clone(),
                    },
                    sound: Some(HudSoundCue::BookmarkAdded),
                });
                Ok(AddBookmarkResult {
                    bookmark_id: i64::try_from(bm.id).unwrap_or(i64::from(seq)),
                    timestamp_ms: ts_ms,
                    label: bm.label,
                    clip_id: None,
                })
            }
            actual => Err(MambaError::Validacion {
                campo: "capture.add_bookmark".to_owned(),
                detalle: format!(
                    "solo podés agregar marcadores con Instant Replay armado o grabando (estado actual: {actual:?})"
                ),
            }),
        }
    }

    fn capturar_screenshot_interno(
        &self,
        params: &ScreenshotParams,
    ) -> Result<ScreenshotResult, MambaError> {
        let (out_dir, game_name) = {
            let guard = self.bloquear()?;
            let base = resolver_carpeta_grabaciones(&guard.config, &self.data_dir);
            let game = guard
                .recording
                .as_ref()
                .map(|r| r.info().game_name.clone())
                .or_else(|| guard.active_game.clone())
                .unwrap_or_else(|| "Escritorio".to_owned());
            (base.join("Screenshots"), game)
        };

        let (width, height, rgba) = capturar_pantalla_rgba()?;
        let stamp = marca_temporal_local_compacta();
        let stem = format!("Mamba_Shot_{}_{stamp}", sanitizar_nombre(&game_name));
        let saved = guardar_captura_pantalla(&out_dir, &stem, params.format, width, height, &rgba)?;

        let format_label = match params.format {
            ScreenshotFormat::Png => "PNG",
            ScreenshotFormat::Webp => "WebP",
        };
        if let Ok(guard) = self.interno.lock() {
            guard.enviar_hud(HudCommand::ShowToast {
                kind: HudToastKind::ScreenshotSaved {
                    format_label: format_label.to_owned(),
                },
                sound: Some(HudSoundCue::ScreenshotTaken),
            });
        }

        Ok(ScreenshotResult {
            file_path: saved.file_path.to_string_lossy().into_owned(),
            format: saved.format,
            width: saved.width,
            height: saved.height,
            bytes: saved.bytes,
        })
    }

    fn iniciar_grabacion_interna(
        &self,
        params: &StartRecordingParams,
    ) -> Result<StartRecordingResult, MambaError> {
        let (config_snapshot, audio_plan, prepend_plan, prepended_bookmarks, effective_params) = {
            let mut guard = self.bloquear()?;
            if !guard.fsm.puede_iniciar_grabacion() || guard.recording.is_some() {
                return Err(MambaError::TransicionEstadoInvalida {
                    desde: format!("{:?}", guard.fsm.mode()),
                    hacia: "Recording".to_owned(),
                });
            }
            guard.asegurar_hud();
            let tracks = guard.audio.pistas_para_muxer_activas(
                guard.config.audio.codec,
                guard.config.audio.track_bitrate_kbps,
            )?;
            let vu_sink: Option<Arc<dyn VuSharedSink>> = self
                .vu_shm
                .as_ref()
                .map(|g| Arc::clone(g) as Arc<dyn VuSharedSink>);
            let plan = AudioRecordingPlan {
                tracks,
                channels: guard.audio.canales(),
                live_controls: guard.audio.clonar_controles_vivos(),
                fivem_mode: guard.audio.fivem_mode(),
                vu_sink,
                resolver: guard.audio.clonar_resolver(),
                audio_health: guard.audio.salud_captura(),
                audio_handle: Arc::new(Mutex::new(None)),
            };

            let should_prepend = params.prepend_replay
                || (guard.fsm.mode() == DaemonMode::ReplayArmed
                    && guard.config.replay.prepend_on_record);
            let (prepend_plan, pre_bms) = if should_prepend
                && let Some(ring) = &guard.replay_ring
                && let Ok(snap) = ring.snapshot_for_dump(None)
            {
                let bms = snap.bookmarks.clone();
                (Some(PrependPlan::desde_snapshot(snap)), bms)
            } else {
                (None, Vec::new())
            };

            let mut eff = params.clone();
            if eff.profile_id.is_none() {
                eff.profile_id = guard.active_profile_id;
            }
            if eff.game_name.is_none() {
                eff.game_name = guard.active_game.clone();
            }

            (guard.config.clone(), plan, prepend_plan, pre_bms, eff)
        };

        // Inicializamos GPU/WGC/Encoder + Audio MMCSS + Prepend fuera del mutex de control
        let session = ActiveRecordingSession::iniciar_con_audio_y_prepend(
            &config_snapshot,
            &self.data_dir,
            &effective_params,
            Some(audio_plan),
            prepend_plan,
            Arc::clone(&self.privacy_paused),
        )?;
        let info = session.info().clone();

        let mut guard = self.bloquear()?;
        if let Err(err) = guard.fsm.iniciar_grabacion() {
            drop(guard);
            if let Err(stop_err) = session.detener() {
                warn!(error = %stop_err, "No se pudo detener la sesión fallida al iniciar grabación");
            }
            return Err(err);
        }
        let tray_state = guard.fsm.tray_state();
        if let Some(tray) = &guard.tray {
            tray.actualizar_estado(tray_state);
        }
        guard.last_dropped_frames = 0;
        guard.active_recording_bookmarks = prepended_bookmarks;
        guard.recording = Some(session);
        guard.audio_sessions_cache = None;

        let privacy = self.privacy_paused.load(Ordering::Acquire);
        guard.sincronizar_hud_estado(privacy);
        guard.enviar_hud(HudCommand::PlaySound(HudSoundCue::RecordingStarted));
        guard.emitir_estado();

        Ok(StartRecordingResult {
            session_id: info.session_id,
            file_path: info.file_path.to_string_lossy().into_owned(),
            backend: info.backend,
            encoder: info.encoder_name,
            width: info.width,
            height: info.height,
            fps: info.fps,
        })
    }

    fn detener_grabacion_interna(&self) -> Result<StopRecordingResult, MambaError> {
        let (session, pending_bookmarks) = {
            let mut guard = self.bloquear()?;
            guard.fsm.comenzar_finalizacion()?;
            let session = guard.recording.take().ok_or_else(|| MambaError::Captura {
                detalle: "no hay una sesión de grabación activa para detener".to_owned(),
            })?;
            let bms = core::mem::take(&mut guard.active_recording_bookmarks);
            (session, bms)
        };

        // Drenado del encoder hardware y cierre del hilo fMP4 fuera del mutex de control
        let stop_res = session.detener();

        let mut guard = self.bloquear()?;
        let _ = guard.fsm.completar_finalizacion();
        let tray_state = guard.fsm.tray_state();
        if let Some(tray) = &guard.tray {
            tray.actualizar_estado(tray_state);
        }

        let finished = match stop_res {
            Ok(f) => f,
            Err(err) => {
                // BUG-A3-027: sincronizar HUD/estado antes de propagar el error.
                let privacy = self.privacy_paused.load(Ordering::Acquire);
                guard.publicar_salud_audio_post_grabacion();
                guard.sincronizar_hud_estado(privacy);
                guard.emitir_estado();
                return Err(err);
            }
        };
        guard.last_dropped_frames = finished.stats.dropped_frames;
        guard.publicar_salud_audio_post_grabacion();

        let file_path_str = finished.info.file_path.to_string_lossy().into_owned();
        let clip_id = {
            let db = self.bloquear_db()?;
            let repo = ClipRepository::new(db.conexion());
            let clip_id = repo.insertar(&NuevoClip {
                profile_id: finished.info.profile_id,
                game_name: &finished.info.game_name,
                file_path: &file_path_str,
                capture_kind: "recording",
                duration_ms: finished.stats.duration_ms,
                size_bytes: finished.stats.bytes_written,
                width: finished.info.width,
                height: finished.info.height,
                fps: finished.info.fps,
                codec: video_codec_str(guard.config.video.codec),
                thumbnail_path: None,
                audio_tracks_count: guard.config.audio.active_tracks,
                parent_clip_id: None,
            })?;
            for bm in &pending_bookmarks {
                BookmarkRepository::new(db.conexion()).agregar(
                    clip_id,
                    bm.timestamp_ms,
                    &bm.label,
                )?;
            }
            drop(db);
            clip_id
        };

        let meta_opt = {
            let db = self.bloquear_db()?;
            ClipRepository::new(db.conexion()).obtener_por_id(clip_id)?
        };
        if let Some(mut meta) = meta_opt {
            if let Some(thumb) = asegurar_thumbnail_clip(&self.data_dir, &meta) {
                if let Ok(db) = self.bloquear_db()
                    && let Err(err) =
                        ClipRepository::new(db.conexion()).actualizar_thumbnail(clip_id, &thumb)
                {
                    warn!(error = %err, "No se pudo guardar thumbnail de la grabación");
                }
                meta.thumbnail_path = Some(thumb);
            }
            meta.thumbnail_data_url = Some(generar_thumbnail_data_url(&meta));
            guard.emitir_evento(IpcEventName::ClipSaved, &ClipSavedEvent { clip_meta: meta });
        }
        if let Ok(db) = self.bloquear_db()
            && let Err(err) =
                ejecutar_auto_prune(db.conexion(), &guard.config, &self.data_dir, false)
        {
            warn!(error = %err, "Auto-Prune falló tras detener la grabación");
        }
        let mode_after = guard.fsm.mode();
        let game_after = guard.active_game.clone();
        let launcher = ProcessInstallerLauncher;
        if let Ok(mut updater) = self.updater.lock() {
            match updater.notificar_inactivo(mode_after, game_after.as_deref(), &launcher) {
                Ok(true) => {
                    info!(
                        "Actualización diferida iniciada automáticamente al finalizar la grabación"
                    );
                }
                Ok(false) => {}
                Err(err) => {
                    warn!(error = %err, "No se pudo evaluar actualización diferida");
                }
            }
        }

        let privacy = self.privacy_paused.load(Ordering::Acquire);
        guard.sincronizar_hud_estado(privacy);
        guard.enviar_hud(HudCommand::PlaySound(HudSoundCue::RecordingStopped));
        guard.emitir_estado();
        // Compactar working set al volver a reposo.
        crate::sys::metrics::compactar_working_set_inicial();

        Ok(StopRecordingResult {
            clip_id,
            file_path: file_path_str,
            duration_ms: finished.stats.duration_ms,
            bytes: finished.stats.bytes_written,
            frames_encoded: finished.stats.frames_encoded,
            dropped_frames: finished.stats.dropped_frames,
            fragments_written: finished.stats.fragments_written,
        })
    }

    /// Actualiza (con throttle ~120 ms) los niveles VU de todos los canales en el bloque SHM
    /// a partir de los picos reales de las sesiones WASAPI activas. Se invoca cuando la UI
    /// consulta `audio.vu_snapshot`, por lo que en reposo (sin UI) no consume CPU.
    fn actualizar_medidores_vu(&self, guard: &mut EstadoInterno) {
        let Some(shm) = self.vu_shm.as_ref() else {
            return;
        };
        let debe_actualizar = guard
            .ultimo_medidor_vu
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(120));
        if !debe_actualizar {
            return;
        }
        guard.ultimo_medidor_vu = Some(Instant::now());
        let canales = guard.audio.canales();
        sincronizar_slots_vu(shm, &canales);
        match guard.audio.listar_sesiones() {
            Ok(res) => escribir_niveles_vu(shm, &canales, &res.sessions),
            Err(err) => {
                warn!(error = %err, "No se pudieron actualizar los medidores VU de audio");
            }
        }
    }

    fn leer_vu_snapshot(&self) -> Result<VuSnapshotResult, MambaError> {
        let canales = {
            let guard = self.bloquear()?;
            guard.audio.canales()
        };
        let limpiar = |v: f32| {
            if v.is_finite() {
                v.clamp(0.0, 1.0)
            } else {
                0.0
            }
        };
        let mut samples: Vec<VuMeterSample> = Vec::with_capacity(canales.len());
        let mut sequence = 0u64;

        if let Some(shm) = &self.vu_shm {
            let block = shm.bloque();
            sequence = block.sequence.load(Ordering::Acquire);
            let count = usize::try_from(block.channel_count.load(Ordering::Acquire))
                .unwrap_or(0)
                .min(block.slots.len());

            for ch in &canales {
                let hash_u64 = u64::from_str_radix(&fnv1a_hex_64(&ch.channel_id), 16).unwrap_or(0);
                if let Some(slot) = block
                    .slots
                    .iter()
                    .take(count)
                    .find(|s| s.channel_hash.load(Ordering::Acquire) == hash_u64)
                {
                    samples.push(VuMeterSample {
                        channel_id: ch.channel_id.clone(),
                        rms_left: limpiar(f32::from_bits(
                            slot.rms_left_bits.load(Ordering::Acquire),
                        )),
                        rms_right: limpiar(f32::from_bits(
                            slot.rms_right_bits.load(Ordering::Acquire),
                        )),
                        peak_left: limpiar(f32::from_bits(
                            slot.peak_left_bits.load(Ordering::Acquire),
                        )),
                        peak_right: limpiar(f32::from_bits(
                            slot.peak_right_bits.load(Ordering::Acquire),
                        )),
                        clipped: slot.clipped_flag.load(Ordering::Acquire) != 0,
                        active_pids: slot.active_pids_count.load(Ordering::Acquire),
                    });
                    continue;
                }
                samples.push(VuMeterSample {
                    channel_id: ch.channel_id.clone(),
                    rms_left: 0.0,
                    rms_right: 0.0,
                    peak_left: 0.0,
                    peak_right: 0.0,
                    clipped: false,
                    active_pids: 0,
                });
            }
        } else {
            for ch in &canales {
                samples.push(VuMeterSample {
                    channel_id: ch.channel_id.clone(),
                    rms_left: 0.0,
                    rms_right: 0.0,
                    peak_left: 0.0,
                    peak_right: 0.0,
                    clipped: false,
                    active_pids: 0,
                });
            }
        }

        Ok(VuSnapshotResult {
            sequence,
            shm_name: self.vu_shm_name.clone(),
            channels: samples,
        })
    }

    fn actualizar_clip_interno(
        &self,
        params: &UpdateClipParams,
    ) -> Result<UpdateClipResult, MambaError> {
        let existing = {
            let db = self.bloquear_db()?;
            ClipRepository::new(db.conexion())
                .obtener_por_id(params.clip_id)?
                .ok_or_else(|| MambaError::Validacion {
                    campo: "clip_id".to_owned(),
                    detalle: format!("no se encontró el clip #{}", params.clip_id),
                })?
        };
        let config_snap = self.config_actual();

        match params.action {
            ClipAction::ToggleFavorite => {
                let db = self.bloquear_db()?;
                let repo = ClipRepository::new(db.conexion());
                let mut updated = repo.alternar_favorito(params.clip_id)?.ok_or_else(|| {
                    MambaError::BaseDeDatos {
                        detalle: "no se pudo actualizar el estado de favorito".to_owned(),
                    }
                })?;
                updated.thumbnail_data_url = Some(generar_thumbnail_data_url(&updated));
                let msg = if updated.is_favorite {
                    "Clip protegido como favorito (excluido de Auto-Prune)".to_owned()
                } else {
                    "Clip quitado de favoritos".to_owned()
                };
                Ok(UpdateClipResult {
                    ok: true,
                    clip: Some(updated),
                    bookmark: None,
                    message: msg,
                })
            }
            ClipAction::Delete => {
                let path = PathBuf::from(&existing.file_path);
                if !ruta_permitida(&path, &config_snap, &self.data_dir) {
                    return Err(MambaError::Validacion {
                        campo: "clip_id".to_owned(),
                        detalle:
                            "el archivo del clip está fuera de las carpetas de Mamba; no se elimina"
                                .to_owned(),
                    });
                }
                if path.exists() {
                    std::fs::remove_file(&path).map_err(|source| MambaError::Io {
                        contexto: format!("eliminar archivo del clip {}", path.display()),
                        source,
                    })?;
                }
                if let Some(thumb) = &existing.thumbnail_path {
                    let thumb_path = Path::new(thumb);
                    if thumb_path.exists()
                        && let Err(err) = std::fs::remove_file(thumb_path)
                    {
                        warn!(ruta = %thumb_path.display(), error = %err, "No se pudo eliminar thumbnail del clip");
                    }
                }
                let db = self.bloquear_db()?;
                ClipRepository::new(db.conexion()).eliminar(params.clip_id)?;
                Ok(UpdateClipResult {
                    ok: true,
                    clip: None,
                    bookmark: None,
                    message: "Clip eliminado de la biblioteca y del disco".to_owned(),
                })
            }
            ClipAction::OpenExplorer => {
                let path = PathBuf::from(&existing.file_path);
                if !ruta_permitida(&path, &config_snap, &self.data_dir) {
                    return Err(MambaError::Validacion {
                        campo: "clip_id".to_owned(),
                        detalle: "el archivo del clip está fuera de las carpetas de Mamba"
                            .to_owned(),
                    });
                }
                revelar_en_explorador(&path)?;
                Ok(UpdateClipResult {
                    ok: true,
                    clip: Some(existing),
                    bookmark: None,
                    message: "Ubicación abierta en el Explorador de Windows".to_owned(),
                })
            }
            ClipAction::Duplicate => {
                let src = PathBuf::from(&existing.file_path);
                if !ruta_permitida(&src, &config_snap, &self.data_dir) {
                    return Err(MambaError::Validacion {
                        campo: "clip_id".to_owned(),
                        detalle: "el archivo del clip está fuera de las carpetas de Mamba"
                            .to_owned(),
                    });
                }
                if !src.is_file() {
                    return Err(MambaError::Io {
                        contexto: format!(
                            "el archivo origen '{}' no existe en disco",
                            src.display()
                        ),
                        source: std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "archivo origen inexistente",
                        ),
                    });
                }
                let stem = src
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Mamba_Clip");
                let parent = src.parent().map_or_else(
                    || resolver_carpeta_grabaciones(&config_snap, &self.data_dir),
                    Path::to_path_buf,
                );
                let stamp = marca_temporal_local_compacta();
                let dst = parent.join(format!("{stem}_copia_{stamp}.mp4"));
                // Copia fuera de los locks (puede ser un clip grande).
                std::fs::copy(&src, &dst).map_err(|source| MambaError::Io {
                    contexto: format!("duplicar clip hacia {}", dst.display()),
                    source,
                })?;
                let dst_bytes = std::fs::metadata(&dst).map(|m| m.len()).unwrap_or(0);
                let dst_str = dst.to_string_lossy().into_owned();

                let mut thumb_dst: Option<String> = None;
                if let Some(thumb) = &existing.thumbnail_path {
                    let tp = PathBuf::from(thumb);
                    if tp.is_file() {
                        let t_dst = parent.join(format!("{stem}_copia_{stamp}.thumb"));
                        if std::fs::copy(&tp, &t_dst).is_ok() {
                            thumb_dst = Some(t_dst.to_string_lossy().into_owned());
                        }
                    }
                }

                let db = self.bloquear_db()?;
                let repo = ClipRepository::new(db.conexion());
                let new_id = repo.insertar(&NuevoClip {
                    profile_id: existing.profile_id,
                    game_name: &existing.game_name,
                    file_path: &dst_str,
                    capture_kind: &existing.capture_kind,
                    duration_ms: existing.duration_ms,
                    size_bytes: dst_bytes,
                    width: existing.width,
                    height: existing.height,
                    fps: existing.fps,
                    codec: &existing.codec,
                    thumbnail_path: thumb_dst.as_deref(),
                    audio_tracks_count: existing.audio_tracks_count,
                    parent_clip_id: Some(existing.id),
                })?;
                let mut dup =
                    repo.obtener_por_id(new_id)?
                        .ok_or_else(|| MambaError::BaseDeDatos {
                            detalle: "no se pudo leer el clip duplicado".to_owned(),
                        })?;
                dup.thumbnail_data_url = Some(generar_thumbnail_data_url(&dup));
                Ok(UpdateClipResult {
                    ok: true,
                    clip: Some(dup),
                    bookmark: None,
                    message: "Clip duplicado correctamente".to_owned(),
                })
            }
            ClipAction::AddBookmark => {
                let ts = params.timestamp_ms.unwrap_or(Milliseconds::ZERO);
                let label = params
                    .label
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Marcador");
                let db = self.bloquear_db()?;
                let bm_id =
                    BookmarkRepository::new(db.conexion()).agregar(params.clip_id, ts, label)?;
                let mut updated =
                    ClipRepository::new(db.conexion()).obtener_por_id(params.clip_id)?;
                if let Some(c) = &mut updated {
                    c.thumbnail_data_url = Some(generar_thumbnail_data_url(c));
                }
                Ok(UpdateClipResult {
                    ok: true,
                    clip: updated,
                    bookmark: Some(BookmarkItem {
                        id: bm_id,
                        clip_id: params.clip_id,
                        timestamp_ms: ts,
                        label: label.to_owned(),
                    }),
                    message: format!("Marcador '{label}' guardado"),
                })
            }
        }
    }

    fn bloquear(&self) -> Result<MutexGuard<'_, EstadoInterno>, MambaError> {
        match self.interno.lock() {
            Ok(guard) => Ok(guard),
            Err(poison) => Ok(poison.into_inner()),
        }
    }

    /// Ejecuta checkpoint `TRUNCATE` del WAL antes del apagado ordenado del daemon.
    pub fn cerrar_base_de_datos(&self) {
        match self.bloquear_db() {
            Ok(db) => {
                if let Err(err) = db.checkpoint_wal() {
                    warn!(error = %err, "No se pudo hacer checkpoint final del WAL SQLite");
                }
            }
            Err(err) => {
                warn!(error = %err, "No se pudo acceder a SQLite para el checkpoint final");
            }
        }
    }

    fn bloquear_db(&self) -> Result<MutexGuard<'_, Database>, MambaError> {
        match self.db.lock() {
            Ok(guard) => Ok(guard),
            Err(poison) => Ok(poison.into_inner()),
        }
    }

    fn bloquear_updater(&self) -> Result<MutexGuard<'_, UpdaterManager>, MambaError> {
        match self.updater.lock() {
            Ok(guard) => Ok(guard),
            Err(poison) => Ok(poison.into_inner()),
        }
    }
}

fn hash_canal(channel_id: &str) -> u64 {
    u64::from_str_radix(&fnv1a_hex_64(channel_id), 16).unwrap_or(0)
}

/// Asigna un slot estable en el bloque VU SHM a cada canal configurado (por hash).
fn sincronizar_slots_vu(shm: &VuShmGuard, canales: &[AudioChannelConfig]) {
    let block = shm.bloque();
    let cantidad = canales.len().min(VU_MAX_CHANNELS).min(block.slots.len());
    for (i, canal) in canales.iter().take(cantidad).enumerate() {
        if let Some(slot) = block.slots.get(i) {
            let h = hash_canal(&canal.channel_id);
            if slot.channel_hash.load(Ordering::Acquire) != h {
                slot.escribir_hash(h);
            }
        }
    }
    block
        .channel_count
        .store(u32::try_from(cantidad).unwrap_or(0), Ordering::Release);
}

fn pico_de_canal(canal: &AudioChannelConfig, sesiones: &[AudioSessionInfo]) -> (f32, u32) {
    if canal.channel_id == "mic" {
        return (0.0, 0);
    }
    let id = canal.channel_id.to_ascii_lowercase();
    let mut pico = 0.0f32;
    let mut pids = 0u32;
    for ses in sesiones.iter().filter(|s| !s.is_internal_excluded) {
        let exe = ses.exe_name.to_ascii_lowercase();
        let coincide = if let Some(origen) = &canal.source_exe {
            exe == origen.to_ascii_lowercase()
        } else if canal.device_id.is_some()
            || canal.mode == AudioCaptureMode::DefaultOutputDevice
            || canal.mode == AudioCaptureMode::ExcludeTree
        {
            true
        } else {
            match id.as_str() {
                "discord" => {
                    ses.matched_family.as_deref() == Some("discord") || exe.contains("discord")
                }
                "spotify" => {
                    ses.matched_family.as_deref() == Some("spotify") || exe.contains("spotify")
                }
                "fivem" => ses.matched_family.as_deref() == Some("fivem"),
                "fivem-game" => {
                    ses.matched_family.as_deref() == Some("fivem")
                        && ses.matched_group.as_deref() != Some("nui")
                }
                "fivem-nui" => {
                    ses.matched_family.as_deref() == Some("fivem")
                        && ses.matched_group.as_deref() == Some("nui")
                }
                "system" => true,
                otro => {
                    exe.starts_with(otro)
                        || exe.trim_end_matches(".exe") == otro
                        || ses.display_name.to_ascii_lowercase().contains(otro)
                }
            }
        };
        if coincide {
            pids = pids.saturating_add(1);
            if ses.peak_level > pico {
                pico = ses.peak_level;
            }
        }
    }
    (pico.clamp(0.0, 1.0), pids)
}

fn escribir_niveles_vu(
    shm: &VuShmGuard,
    canales: &[AudioChannelConfig],
    sesiones: &[AudioSessionInfo],
) {
    let block = shm.bloque();
    let cantidad = canales.len().min(VU_MAX_CHANNELS).min(block.slots.len());
    for (i, canal) in canales.iter().take(cantidad).enumerate() {
        if canal.channel_id == "mic" {
            // El micrófono lo escribe el hilo de monitoreo cuando está activo.
            continue;
        }
        let Some(slot) = block.slots.get(i) else {
            continue;
        };
        let (pico, pids) = pico_de_canal(canal, sesiones);
        let rms = (pico * 0.82).clamp(0.0, 1.0);
        slot.escribir_niveles(rms, rms, pico, pico, pico >= 0.99, pids);
    }
    block.sequence.fetch_add(1, Ordering::Relaxed);
}

/// Inicia una captura real del micrófono predeterminado (WASAPI) durante `dur_secs`,
/// publica el pico en el bloque VU SHM (canal `mic`) y finaliza sola al cumplirse el plazo.
fn iniciar_monitor_mic(
    dur_secs: u8,
    vu_shm: Option<Arc<VuShmGuard>>,
) -> Result<MonitorMic, MambaError> {
    let (producer, mut consumer) = rtrb::RingBuffer::<f32>::new(48_000 * 2 * 2);
    let signals = Arc::new(AudioTopologySignals {
        default_device_generation: AtomicU64::new(0),
        session_created_generation: AtomicU64::new(0),
    });
    let handle =
        WasapiCaptureHandle::iniciar(WasapiCaptureTarget::DefaultMicrophone, producer, signals)?;
    let stop = Arc::new(AtomicBool::new(false));
    let activo = Arc::new(AtomicBool::new(true));
    let stop_hilo = Arc::clone(&stop);
    let activo_hilo = Arc::clone(&activo);
    let shm_hilo = vu_shm.clone();
    let duracion = Duration::from_secs(u64::from(dur_secs));

    let mic_hash = hash_canal("mic");
    if let Some(shm) = &shm_hilo {
        let block = shm.bloque();
        let ya_existe = block
            .slots
            .iter()
            .any(|s| s.channel_hash.load(Ordering::Acquire) == mic_hash);
        if !ya_existe && let Some(slot) = block.slots.first() {
            slot.escribir_hash(mic_hash);
            block.channel_count.store(1, Ordering::Release);
        }
    }

    let hilo = std::thread::Builder::new()
        .name("mamba-mic-monitor".to_owned())
        .spawn(move || {
            let inicio = Instant::now();
            let mut pico: f32 = 0.0;
            while !stop_hilo.load(Ordering::Acquire) && inicio.elapsed() < duracion {
                while let Ok(muestra) = consumer.pop() {
                    let abs = muestra.abs();
                    if abs.is_finite() && abs > pico {
                        pico = abs;
                    }
                }
                let p = pico.clamp(0.0, 1.0);
                if let Some(shm) = &shm_hilo {
                    let block = shm.bloque();
                    if let Some(slot) = block
                        .slots
                        .iter()
                        .find(|s| s.channel_hash.load(Ordering::Acquire) == mic_hash)
                    {
                        slot.escribir_niveles(p * 0.85, p * 0.85, p, p, p >= 0.99, 1);
                        block.sequence.fetch_add(1, Ordering::Relaxed);
                    }
                }
                // Decaimiento suave para que la barra baje cuando el usuario deja de hablar.
                pico *= 0.985;
                std::thread::sleep(Duration::from_millis(16));
            }
            activo_hilo.store(false, Ordering::Release);
            if let Some(shm) = &shm_hilo {
                let block = shm.bloque();
                if let Some(slot) = block
                    .slots
                    .iter()
                    .find(|s| s.channel_hash.load(Ordering::Acquire) == mic_hash)
                {
                    slot.escribir_niveles(0.0, 0.0, 0.0, 0.0, false, 0);
                }
            }
        })
        .map_err(|source| MambaError::Io {
            contexto: "lanzar hilo de monitoreo de micrófono".to_owned(),
            source,
        })?;
    let _ = hilo;
    Ok(MonitorMic {
        handle: Some(handle),
        stop,
        activo,
        started: Instant::now(),
        duration_secs: dur_secs,
    })
}

fn parse_params<T: DeserializeOwned>(req: &IpcRequest, metodo: &str) -> Result<T, MambaError> {
    let value = if req.params.is_null() {
        json!({})
    } else {
        req.params.clone()
    };
    serde_json::from_value(value).map_err(|e| MambaError::Validacion {
        campo: "params".to_owned(),
        detalle: format!("parámetros inválidos para {metodo}: {e}"),
    })
}

/// Verifica que `path` (canonicalizado) esté dentro de la carpeta de grabaciones o del data dir.
fn ruta_permitida(path: &Path, config: &MambaConfig, data_dir: &Path) -> bool {
    let canon = match std::fs::canonicalize(path) {
        Ok(p) => p,
        Err(_) => return false,
    };
    let rec_dir = resolver_carpeta_grabaciones(config, data_dir);
    let rec_canon = std::fs::canonicalize(&rec_dir).unwrap_or(rec_dir);
    let data_canon = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    canon.starts_with(&rec_canon) || canon.starts_with(&data_canon)
}

const fn video_codec_str(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "h264",
        VideoCodec::Hevc => "hevc",
        VideoCodec::Av1 => "av1",
    }
}

fn construir_ring_desde_config(
    config: &MambaConfig,
    data_dir: &Path,
) -> Result<ReplayRingBuffer, MambaError> {
    let cfg = match config.replay.storage_mode {
        ReplayStorageMode::Ram => ReplayBufferConfig::ram(config.replay.duration_secs),
        ReplayStorageMode::Disk => ReplayBufferConfig::disk(
            config.replay.duration_secs,
            data_dir.join("cache").join("replay"),
            format!("mamba_daemon_{}", std::process::id()),
        ),
    };
    ReplayRingBuffer::nuevo(cfg)
}

fn serializar_valor<T: serde::Serialize>(valor: T) -> Result<Value, MambaError> {
    serde_json::to_value(valor).map_err(|e| MambaError::Serializacion {
        detalle: format!("error serializando respuesta IPC: {e}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mamba_common::ipc::IpcMethod;
    use serde_json::json;

    fn contexto_temporal(nombre: &str) -> Result<(DaemonContext, PathBuf), MambaError> {
        let base =
            std::env::temp_dir().join(format!("mamba_ipc_test_{nombre}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).map_err(|source| MambaError::Io {
            contexto: "crear base temporal".to_owned(),
            source,
        })?;
        let cfg_path = base.join("config.toml");
        let cfg = MambaConfig::default();
        cfg.guardar_atomico(&cfg_path)?;
        let db = Database::abrir(&base.join("mamba.db"))?;
        let ctx = DaemonContext::nuevo(
            cfg,
            cfg_path.clone(),
            base.clone(),
            db,
            r"\\.\pipe\mamba-test-ipc".to_owned(),
            r"Local\MambaVuShmTest".to_owned(),
        );
        Ok((ctx, base))
    }

    #[test]
    fn config_update_invalido_deja_config_toml_intacto_y_devuelve_error_es_ar() {
        let (ctx, base) = match contexto_temporal("cfg_invalida") {
            Ok(v) => v,
            Err(err) => {
                eprintln!("no se pudo crear contexto temporal: {err}");
                return;
            }
        };
        let cfg_path = base.join("config.toml");
        let antes = std::fs::read_to_string(&cfg_path).unwrap_or_default();

        let req = IpcRequest {
            id: 1,
            method: IpcMethod::ConfigUpdate,
            params: json!({ "patch": { "replay": { "storage_mode": "modo_raro" } } }),
        };
        let resp = ctx.manejar_solicitud(req);
        assert!(!resp.ok);
        let msg = resp
            .error
            .as_ref()
            .map(|e| e.message.clone())
            .unwrap_or_default();
        assert!(msg.contains("no soportado"), "mensaje inesperado: {msg}");
        let despues = std::fs::read_to_string(&cfg_path).unwrap_or_default();
        assert_eq!(
            antes, despues,
            "config.toml no debe cambiar ante un parche inválido"
        );

        // JSON con tipo incorrecto también se rechaza
        let req2 = IpcRequest {
            id: 2,
            method: IpcMethod::ConfigUpdate,
            params: json!({ "patch": { "video": { "fps": "sesenta" } } }),
        };
        assert!(!ctx.manejar_solicitud(req2).ok);
        let despues2 = std::fs::read_to_string(&cfg_path).unwrap_or_default();
        assert_eq!(antes, despues2);

        // Parche válido aplica y persiste
        let req3 = IpcRequest {
            id: 3,
            method: IpcMethod::ConfigUpdate,
            params: json!({ "patch": { "video": { "fps": 30 } } }),
        };
        let ok = ctx.manejar_solicitud(req3);
        assert!(ok.ok);
        assert_eq!(ctx.config_actual().video.fps, 30);
        let guardado = MambaConfig::cargar_o_crear(&cfg_path);
        assert!(guardado.is_ok());
        if let Ok(cfg) = guardado {
            assert_eq!(cfg.video.fps, 30);
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn library_run_prune_exige_dry_run_explicito() {
        let (ctx, base) = match contexto_temporal("prune") {
            Ok(v) => v,
            Err(err) => {
                eprintln!("no se pudo crear contexto temporal: {err}");
                return;
            }
        };
        let req = IpcRequest {
            id: 1,
            method: IpcMethod::LibraryRunPrune,
            params: json!({}),
        };
        let resp = ctx.manejar_solicitud(req);
        assert!(!resp.ok);
        let req_sim = IpcRequest {
            id: 2,
            method: IpcMethod::LibraryRunPrune,
            params: json!({ "dry_run": true }),
        };
        assert!(ctx.manejar_solicitud(req_sim).ok);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn salud_audio_se_propaga_a_audio_list_sessions_y_daemon_status() {
        let (ctx, base) = match contexto_temporal("salud_audio") {
            Ok(v) => v,
            Err(err) => {
                eprintln!("no se pudo crear contexto temporal: {err}");
                return;
            }
        };
        // Enumerador fake para no depender de WASAPI/COM en el test.
        let preparado = {
            match ctx.interno.lock() {
                Ok(mut guard) => {
                    guard.audio.establecer_enumerador(Box::new(
                        mamba_audio::FakeAudioSessionEnumerator::default(),
                    ));
                    Some(guard.audio.salud_captura())
                }
                Err(_) => None,
            }
        };
        let Some(salud) = preparado else {
            let _ = std::fs::remove_dir_all(&base);
            return;
        };
        salud.iniciar_sesion();
        salud.publicar(true, true, 2, 0, 1);
        salud.finalizar_sesion();

        let resp = ctx.manejar_solicitud(IpcRequest {
            id: 1,
            method: IpcMethod::AudioListSessions,
            params: json!({}),
        });
        assert!(resp.ok, "audio.list_sessions falló: {:?}", resp.error);
        let sesiones = resp
            .result
            .clone()
            .and_then(|valor| {
                serde_json::from_value::<mamba_common::ipc::ListAudioSessionsResult>(valor).ok()
            })
            .unwrap_or_else(|| mamba_common::ipc::ListAudioSessionsResult {
                sessions: Vec::new(),
                fivem_mode: FivemAudioMode::ProSplit,
                process_loopback_supported: false,
                channels: Vec::new(),
                warnings: Vec::new(),
                health: mamba_common::ipc::AudioCaptureHealth::default(),
            });
        assert!(sesiones.health.device_invalidated);
        assert!(sesiones.health.exclusive_conflict);
        assert_eq!(sesiones.health.capture_errors, 2);
        assert_eq!(sesiones.health.discontinuities, 1);
        assert!(sesiones.health.warnings.len() >= 3);
        assert!(sesiones.health.hay_incidencias());
        assert!(
            sesiones
                .warnings
                .iter()
                .any(|w| w.contains("Última sesión de audio"))
        );

        let resp_status = ctx.manejar_solicitud(IpcRequest {
            id: 2,
            method: IpcMethod::DaemonStatus,
            params: json!({}),
        });
        assert!(
            resp_status.ok,
            "daemon.status falló: {:?}",
            resp_status.error
        );
        let status = resp_status
            .result
            .clone()
            .and_then(|valor| serde_json::from_value::<DaemonStatus>(valor).ok());
        assert!(status.is_some());
        if let Some(status) = status {
            assert!(status.audio_health.device_invalidated);
            assert!(status.audio_health.exclusive_conflict);
            assert_eq!(status.audio_health.capture_errors, 2);
            assert!(status.audio_health.hay_incidencias());
            assert!(
                status
                    .audio_health
                    .warnings
                    .iter()
                    .all(|w| w.message.starts_with("Última sesión de audio: "))
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }
}
