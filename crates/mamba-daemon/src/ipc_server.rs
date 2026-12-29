//! Despachador de comandos IPC (`mamba-ui` → `mamba-daemon`) y orquestador de control M3.
//!
//! Centraliza detrás de `DaemonContext`:
//! - La máquina de estados (`DaemonStateMachine`).
//! - La configuración `config.toml` + overrides temporales por perfil de juego.
//! - La base SQLite WAL (`clips`, `bookmarks`, `game_profiles`).
//! - El motor de audio multi-proceso (`AudioEngine`).
//! - El motor de Instant Replay (`ReplayRingBuffer` RAM/Disk + Prepend Buffer).
//! - La cápsula HUD DirectComposition (`HudController`) y el System Tray.
//! - El recuperador de grabaciones interrumpidas (`*.mamba.part`) y el bus acotado de eventos push.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use mamba_audio::{AudioEngine, VuSharedSink};
use mamba_common::audio::EncodedAudioPacket;
use mamba_common::config::{MambaConfig, ReplayStorageMode, VideoCodec};
use mamba_common::constants::IPC_PROTOCOL_VERSION;
use mamba_common::error::MambaError;
use mamba_common::ipc::{
    AddBookmarkParams, AddBookmarkResult, ClipSavedEvent, DaemonMode, DaemonStatus, FivemAudioMode,
    IpcEventName, IpcMethod, IpcPushEvent, IpcRequest, IpcResponse, ListClipsResult, PingResult,
    SaveReplayParams, SaveReplayResult, ScreenshotFormat, ScreenshotParams, ScreenshotResult,
    SetAudioChannelParams, SetFivemModeParams, StartRecordingParams, StartRecordingResult,
    StateChangedEvent, StopRecordingResult, ToggleReplayParams, ToggleReplayResult, TrayState,
    WarningEvent,
};
use mamba_common::media::{ChapterBookmark, EncodedVideoPacket};
use mamba_common::types::{Hns, Milliseconds, Pid};
use mamba_hud::{HudCommand, HudController, HudPillState, HudSoundCue, HudToastKind};
use mamba_replay::{
    PrependPlan, ReplayBufferConfig, ReplayRingBuffer, ReplayStats, guardar_captura_pantalla,
};
use mamba_watcher::profiles::GameProfileRule;
use mamba_watcher::recovery::{RecoveryReport, recuperar_grabaciones_interrumpidas};
use mamba_watcher::watcher::WatcherEvent;
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::db::Database;
use crate::db::repositories::{BookmarkRepository, ClipRepository, NuevoClip, ProfileRepository};
use crate::pipeline::{
    ActiveRecordingSession, AudioRecordingPlan, MuxFmp4Validator,
    detectar_etiqueta_encoder_principal, listar_objetivos_y_encoders, resolver_carpeta_grabaciones,
    sanitizar_nombre, volcar_replay_snapshot_a_fmp4,
};
use crate::state::DaemonStateMachine;
use crate::sys::metrics::ProcessMetricsSampler;
use crate::sys::screenshot_gdi::capturar_pantalla_rgba;
use crate::sys::thread_prio::marca_temporal_local_compacta;
use crate::sys::tray::TrayController;
use crate::sys::vu_shm::VuShmGuard;

const MAX_RETAINED_PUSH_EVENTS: usize = 128;

/// Estado mutable interno protegido por mutex de control (nunca usado en hot paths de media).
struct EstadoInterno {
    fsm: DaemonStateMachine,
    config: MambaConfig,
    base_config: MambaConfig,
    db: Database,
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
    push_events: VecDeque<IpcPushEvent>,
}

impl EstadoInterno {
    fn emitir_evento<T: serde::Serialize>(&mut self, event: IpcEventName, payload: &T) {
        if let Ok(val) = serde_json::to_value(payload) {
            if self.push_events.len() >= MAX_RETAINED_PUSH_EVENTS {
                self.push_events.pop_front();
            }
            self.push_events.push_back(IpcPushEvent {
                event,
                payload: val,
            });
        }
    }

    fn emitir_estado(&mut self) {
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
}

/// Contexto compartido de control del daemon.
#[derive(Clone)]
pub struct DaemonContext {
    interno: Arc<Mutex<EstadoInterno>>,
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
        let fsm = DaemonStateMachine::nuevo(config.replay.enabled_on_startup);
        let detected_encoder = detectar_etiqueta_encoder_principal();
        let user_families = data_dir.join("app_families_user.toml");
        let audio = AudioEngine::nuevo(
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

        let replay_ring = if config.replay.enabled_on_startup {
            construir_ring_desde_config(&config, &data_dir).ok()
        } else {
            None
        };

        let base_config = config.clone();

        Self {
            interno: Arc::new(Mutex::new(EstadoInterno {
                fsm,
                config,
                base_config,
                db,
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
                push_events: VecDeque::with_capacity(MAX_RETAINED_PUSH_EVENTS),
            })),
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

    /// Vincula el controlador del System Tray para sincronizar cambios de estado desde IPC.
    pub fn vincular_tray(&self, controller: TrayController) {
        if let Ok(mut guard) = self.interno.lock() {
            let estado_tray = guard.fsm.tray_state();
            controller.actualizar_estado(estado_tray);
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

    /// Devuelve una copia de los eventos push acumulados en el bus acotado (para diagnóstico/tests).
    #[must_use]
    pub fn ultimos_eventos_push(&self) -> Vec<IpcPushEvent> {
        self.interno
            .lock()
            .map(|g| g.push_events.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Drena los eventos push acumulados en el bus acotado.
    #[must_use]
    pub fn drenar_eventos_push(&self) -> Vec<IpcPushEvent> {
        self.interno
            .lock()
            .map(|mut g| g.push_events.drain(..).collect())
            .unwrap_or_default()
    }

    /// Carga los perfiles de juego persistidos en SQLite (asegurando FiveM como perfil prioritario).
    pub fn cargar_reglas_perfiles(&self) -> Result<Vec<GameProfileRule>, MambaError> {
        let guard = self.bloquear()?;
        let repo = ProfileRepository::new(guard.db.conexion());
        repo.asegurar_perfil_fivem_predeterminado()?;
        let rows = repo.listar_todos()?;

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
                privacy_pause_on_alt_tab: guard.config.watcher.privacy_pause_on_alt_tab,
            });
        }
        Ok(rules)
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
        let dir_refs: Vec<&std::path::Path> = scan_dirs.iter().map(PathBuf::as_path).collect();

        let report = recuperar_grabaciones_interrumpidas(&dir_refs, &MuxFmp4Validator)?;
        if report.recovered.is_empty() {
            return Ok(report);
        }

        let mut guard = self.bloquear()?;
        for rec in &report.recovered {
            let path_str = rec.final_mp4_path.to_string_lossy().into_owned();
            let repo = ClipRepository::new(guard.db.conexion());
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
                })?)
            };

            if let Some(id) = clip_id
                && let Some(meta) = ClipRepository::new(guard.db.conexion()).obtener_por_id(id)?
            {
                guard.emitir_evento(IpcEventName::ClipSaved, &ClipSavedEvent { clip_meta: meta });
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

            guard.emitir_evento(
                IpcEventName::Warning,
                &WarningEvent {
                    code: "RECORDING_RECOVERED".to_owned(),
                    message: msg,
                },
            );
            guard.enviar_hud(HudCommand::ShowToast {
                kind: HudToastKind::RecordingRecovered {
                    game_name: rec.game_name.clone(),
                    duration_secs: dur_secs,
                },
                sound: Some(HudSoundCue::ReplaySaved),
            });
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
                            let _ = guard.audio.cambiar_modo_fivem(fivem_mode);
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
                        let _ = guard.audio.cambiar_modo_fivem(fivem_mode);
                        let base_replay_secs = guard.config.replay.duration_secs;
                        if let Some(ring) = &mut guard.replay_ring {
                            let _ = ring.actualizar_duracion_secs(base_replay_secs);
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
        }
    }

    /// Guarda el Instant Replay desde hotkey global (`F8`).
    pub fn guardar_replay_local(&self) {
        if let Err(err) = self.guardar_replay_interno(&SaveReplayParams::default()) {
            warn!(error = %err, "No se pudo guardar Instant Replay desde hotkey F8");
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
            }
        } else {
            let params = StartRecordingParams {
                prepend_replay: prepend_default,
                ..StartRecordingParams::default()
            };
            if let Err(err) = self.iniciar_grabacion_interna(&params) {
                warn!(error = %err, "Error iniciando grabación desde hotkey Alt+F9");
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
                let ram_mb = guard.metrics.ram_mb();
                let cpu_pct = guard.metrics.cpu_pct();
                let disk_free_gb = ProcessMetricsSampler::disco_libre_gb(&self.data_dir);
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

                let status = DaemonStatus {
                    mode: guard.fsm.mode(),
                    tray_state: guard.fsm.tray_state(),
                    active_game,
                    encoder,
                    ram_mb,
                    cpu_pct,
                    gpu_enc_pct: 0.0,
                    dropped_frames,
                    replay_fill_sec,
                    disk_free_gb,
                    daemon_pid: Pid(std::process::id()),
                    pipe_name: self.pipe_name.clone(),
                    vu_shm_name: self.vu_shm_name.clone(),
                    uptime_ms,
                };
                serializar_valor(status)
            }
            IpcMethod::CaptureListTargets => {
                let targets = listar_objetivos_y_encoders()?;
                serializar_valor(targets)
            }
            IpcMethod::CaptureStartRecording => {
                let params: StartRecordingParams = if req.params.is_null() {
                    StartRecordingParams::default()
                } else {
                    serde_json::from_value(req.params.clone()).map_err(|e| {
                        MambaError::Validacion {
                            campo: "params".to_owned(),
                            detalle: format!("parámetros inválidos para start_recording: {e}"),
                        }
                    })?
                };
                let res = self.iniciar_grabacion_interna(&params)?;
                serializar_valor(res)
            }
            IpcMethod::CaptureStopRecording => {
                let res = self.detener_grabacion_interna()?;
                serializar_valor(res)
            }
            IpcMethod::CaptureToggleReplay => {
                let params: ToggleReplayParams = serde_json::from_value(req.params.clone())
                    .map_err(|e| MambaError::Validacion {
                        campo: "params".to_owned(),
                        detalle: format!("parámetros inválidos para toggle_replay: {e}"),
                    })?;
                let res = self.toggle_replay_interno(params.enabled)?;
                serializar_valor(res)
            }
            IpcMethod::CaptureSaveReplay => {
                let params: SaveReplayParams = if req.params.is_null() {
                    SaveReplayParams::default()
                } else {
                    serde_json::from_value(req.params.clone()).map_err(|e| {
                        MambaError::Validacion {
                            campo: "params".to_owned(),
                            detalle: format!("parámetros inválidos para save_replay: {e}"),
                        }
                    })?
                };
                let res = self.guardar_replay_interno(&params)?;
                serializar_valor(res)
            }
            IpcMethod::CaptureAddBookmark => {
                let params: AddBookmarkParams = if req.params.is_null() {
                    AddBookmarkParams::default()
                } else {
                    serde_json::from_value(req.params.clone()).map_err(|e| {
                        MambaError::Validacion {
                            campo: "params".to_owned(),
                            detalle: format!("parámetros inválidos para add_bookmark: {e}"),
                        }
                    })?
                };
                let res = self.agregar_bookmark_interno(&params)?;
                serializar_valor(res)
            }
            IpcMethod::CaptureScreenshot => {
                let params: ScreenshotParams = if req.params.is_null() {
                    ScreenshotParams::default()
                } else {
                    serde_json::from_value(req.params.clone()).map_err(|e| {
                        MambaError::Validacion {
                            campo: "params".to_owned(),
                            detalle: format!("parámetros inválidos para screenshot: {e}"),
                        }
                    })?
                };
                let res = self.capturar_screenshot_interno(&params)?;
                serializar_valor(res)
            }
            IpcMethod::AudioListSessions => {
                let mut guard = self.bloquear()?;
                let res = guard.audio.listar_sesiones()?;
                serializar_valor(res)
            }
            IpcMethod::AudioSetChannel => {
                let params: SetAudioChannelParams = serde_json::from_value(req.params.clone())
                    .map_err(|e| MambaError::Validacion {
                        campo: "params".to_owned(),
                        detalle: format!("parámetros inválidos para audio.set_channel: {e}"),
                    })?;
                let mut guard = self.bloquear()?;
                let res = guard.audio.configurar_canal(&params)?;
                if res.channel.channel_id == "mic" {
                    guard.enviar_hud(HudCommand::SetMicStatus {
                        muted: res.channel.muted,
                        speaking_while_muted: false,
                    });
                }
                serializar_valor(res)
            }
            IpcMethod::AudioSetFivemMode => {
                let params: SetFivemModeParams = serde_json::from_value(req.params.clone())
                    .map_err(|e| MambaError::Validacion {
                        campo: "params".to_owned(),
                        detalle: format!("parámetros inválidos para set_fivem_mode: {e}"),
                    })?;
                let mut guard = self.bloquear()?;
                let res = guard.audio.cambiar_modo_fivem(params.mode);
                guard.config.audio.fivem_mode = params.mode;
                guard.base_config.audio.fivem_mode = params.mode;
                guard.config.guardar_atomico(&self.config_path)?;
                serializar_valor(res)
            }
            IpcMethod::LibraryListClips => {
                let limit = req
                    .params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(50)
                    .min(200);
                let offset = req
                    .params
                    .get("offset")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);

                let guard = self.bloquear()?;
                let repo = ClipRepository::new(guard.db.conexion());
                let (items, total) = repo.listar(limit, offset)?;
                serializar_valor(ListClipsResult { items, total })
            }
            IpcMethod::ConfigUpdate => {
                let mut guard = self.bloquear()?;
                if let Some(patch) = req.params.get("patch") {
                    aplicar_parche_config(&mut guard.config, patch)?;
                    guard.base_config = guard.config.clone();
                }
                guard.config.guardar_atomico(&self.config_path)?;
                let hud_cfg = guard.config.hud.clone();
                guard.enviar_hud(HudCommand::UpdateConfig(hud_cfg));
                Ok(json!({ "applied": true, "restart_pipeline": false }))
            }
            IpcMethod::UpdaterCheck => Ok(json!({
                "update_available": false,
                "release": Value::Null
            })),
            IpcMethod::UpdaterInstall => {
                let guard = self.bloquear()?;
                let puede_ahora = guard.fsm.puede_aplicar_actualizacion();
                Ok(json!({ "scheduled": true, "can_apply_immediately": puede_ahora }))
            }
            IpcMethod::StudioExportClip => Err(MambaError::Validacion {
                campo: req.method.as_str().to_owned(),
                detalle:
                    "comando reservado para la Fase M4 (Studio Trimmer); contrato IPC activo desde M0"
                        .to_owned(),
            }),
        }
    }

    fn toggle_replay_interno(&self, enabled: bool) -> Result<ToggleReplayResult, MambaError> {
        let mut guard = self.bloquear()?;
        let mode = guard.fsm.toggle_replay(enabled)?;
        let tray_state = guard.fsm.tray_state();

        if enabled {
            if guard.replay_ring.is_none() {
                let ring = construir_ring_desde_config(&guard.config, &self.data_dir)?;
                guard.replay_ring = Some(ring);
            }
        } else {
            if let Some(mut ring) = guard.replay_ring.take() {
                let _ = ring.clear();
            }
        }

        if let Some(tray) = &guard.tray {
            tray.actualizar_estado(tray_state);
        }
        let privacy = self.privacy_paused.load(Ordering::Acquire);
        guard.sincronizar_hud_estado(privacy);
        guard.emitir_estado();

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

        let (snapshot, config_snap, audio_tracks, game_name, profile_id) = {
            let mut guard = self.bloquear()?;
            guard.fsm.comenzar_guardado_replay()?;
            let privacy = self.privacy_paused.load(Ordering::Acquire);
            guard.sincronizar_hud_estado(privacy);

            let snap_res = match &guard.replay_ring {
                Some(ring) => ring.snapshot_for_dump(params.duration_sec),
                None => Err(MambaError::Replay {
                    detalle: "el motor de Instant Replay no está armado".to_owned(),
                }),
            };

            let snapshot = match snap_res {
                Ok(s) => s,
                Err(err) => {
                    let _ = guard.fsm.completar_guardado_replay();
                    guard.sincronizar_hud_estado(privacy);
                    return Err(err);
                }
            };

            let audio_tracks = guard.audio.pistas_para_muxer(
                guard.config.audio.codec,
                guard.config.audio.track_bitrate_kbps,
                guard.config.audio.active_tracks,
            )?;

            let game_name = params
                .game_name
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| guard.active_game.clone())
                .unwrap_or_else(|| "InstantReplay".to_owned());

            (
                snapshot,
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

        // Volcado directo sin recodificar fuera del mutex de control (< 100 ms)
        let mux_res =
            volcar_replay_snapshot_a_fmp4(&file_path, &config_snap, audio_tracks, &snapshot);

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
                let privacy = self.privacy_paused.load(Ordering::Acquire);
                guard.sincronizar_hud_estado(privacy);
                return Err(err);
            }
        };

        let file_bytes = std::fs::metadata(&file_path)
            .map(|m| m.len())
            .unwrap_or(mux_stats.bytes_written);
        let file_path_str = file_path.to_string_lossy().into_owned();

        let clip_id = ClipRepository::new(guard.db.conexion()).insertar(&NuevoClip {
            profile_id,
            game_name: &game_name,
            file_path: &file_path_str,
            capture_kind: "replay",
            duration_ms: mux_stats.duration_ms,
            size_bytes: file_bytes,
        })?;

        let mut bookmarks_attached = 0u32;
        for bm in &snapshot.bookmarks {
            let _ = BookmarkRepository::new(guard.db.conexion()).agregar(
                clip_id,
                bm.timestamp_ms,
                &bm.label,
            )?;
            bookmarks_attached = bookmarks_attached.saturating_add(1);
        }

        if let Some(meta) = ClipRepository::new(guard.db.conexion()).obtener_por_id(clip_id)? {
            guard.emitir_evento(IpcEventName::ClipSaved, &ClipSavedEvent { clip_meta: meta });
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
            let guard = self.bloquear()?;
            if !guard.fsm.puede_iniciar_grabacion() || guard.recording.is_some() {
                return Err(MambaError::TransicionEstadoInvalida {
                    desde: format!("{:?}", guard.fsm.mode()),
                    hacia: "Recording".to_owned(),
                });
            }
            let tracks = guard.audio.pistas_para_muxer(
                guard.config.audio.codec,
                guard.config.audio.track_bitrate_kbps,
                guard.config.audio.active_tracks,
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
            let _ = session.detener();
            return Err(err);
        }
        let tray_state = guard.fsm.tray_state();
        if let Some(tray) = &guard.tray {
            tray.actualizar_estado(tray_state);
        }
        guard.last_dropped_frames = 0;
        guard.active_recording_bookmarks = prepended_bookmarks;
        guard.recording = Some(session);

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

        let finished = stop_res?;
        guard.last_dropped_frames = finished.stats.dropped_frames;

        let file_path_str = finished.info.file_path.to_string_lossy().into_owned();
        let clip_id = ClipRepository::new(guard.db.conexion()).insertar(&NuevoClip {
            profile_id: finished.info.profile_id,
            game_name: &finished.info.game_name,
            file_path: &file_path_str,
            capture_kind: "recording",
            duration_ms: finished.stats.duration_ms,
            size_bytes: finished.stats.bytes_written,
        })?;

        for bm in &pending_bookmarks {
            let _ = BookmarkRepository::new(guard.db.conexion()).agregar(
                clip_id,
                bm.timestamp_ms,
                &bm.label,
            )?;
        }

        if let Some(meta) = ClipRepository::new(guard.db.conexion()).obtener_por_id(clip_id)? {
            guard.emitir_evento(IpcEventName::ClipSaved, &ClipSavedEvent { clip_meta: meta });
        }

        let privacy = self.privacy_paused.load(Ordering::Acquire);
        guard.sincronizar_hud_estado(privacy);
        guard.enviar_hud(HudCommand::PlaySound(HudSoundCue::RecordingStopped));
        guard.emitir_estado();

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

    fn bloquear(&self) -> Result<std::sync::MutexGuard<'_, EstadoInterno>, MambaError> {
        self.interno.lock().map_err(|_| MambaError::Ipc {
            detalle: "error interno al acceder al estado del daemon".to_owned(),
        })
    }
}

fn construir_ring_desde_config(
    config: &MambaConfig,
    data_dir: &std::path::Path,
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

fn aplicar_parche_config(cfg: &mut MambaConfig, patch: &Value) -> Result<(), MambaError> {
    if let Some(replay) = patch.get("replay") {
        if let Some(dur) = replay.get("duration_secs").and_then(Value::as_u64) {
            cfg.replay.duration_secs = u32::try_from(dur).unwrap_or(120);
        }
        if let Some(prepend) = replay.get("prepend_on_record").and_then(Value::as_bool) {
            cfg.replay.prepend_on_record = prepend;
        }
        if let Some(mode) = replay.get("storage_mode").and_then(Value::as_str) {
            cfg.replay.storage_mode = match mode {
                "disk" => ReplayStorageMode::Disk,
                _ => ReplayStorageMode::Ram,
            };
        }
    }
    if let Some(hud) = patch.get("hud") {
        if let Some(enabled) = hud.get("enabled").and_then(Value::as_bool) {
            cfg.hud.enabled = enabled;
        }
        if let Some(op) = hud.get("opacity_pct").and_then(Value::as_u64) {
            cfg.hud.opacity_pct = u8::try_from(op).unwrap_or(85);
        }
        if let Some(snd) = hud.get("sound_feedback").and_then(Value::as_bool) {
            cfg.hud.sound_feedback = snd;
        }
        if let Some(vol) = hud.get("sound_volume_pct").and_then(Value::as_u64) {
            cfg.hud.sound_volume_pct = u8::try_from(vol).unwrap_or(60);
        }
        if let Some(hide) = hud.get("auto_hide_when_armed").and_then(Value::as_bool) {
            cfg.hud.auto_hide_when_armed = hide;
        }
    }
    if let Some(watcher) = patch.get("watcher") {
        if let Some(priv_alt) = watcher
            .get("privacy_pause_on_alt_tab")
            .and_then(Value::as_bool)
        {
            cfg.watcher.privacy_pause_on_alt_tab = priv_alt;
        }
        if let Some(auto_prof) = watcher.get("auto_switch_profiles").and_then(Value::as_bool) {
            cfg.watcher.auto_switch_profiles = auto_prof;
        }
    }
    cfg.validar()
}

fn serializar_valor<T: serde::Serialize>(valor: T) -> Result<Value, MambaError> {
    serde_json::to_value(valor).map_err(|e| MambaError::Serializacion {
        detalle: format!("error serializando respuesta IPC: {e}"),
    })
}
