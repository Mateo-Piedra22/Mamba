//! Despachador de comandos IPC (`mamba-ui` → `mamba-daemon`).
//!
//! Centraliza el estado operativo compartido detrás de un único `DaemonContext`
//! que administra la FSM, la configuración `config.toml`, la base SQLite WAL,
//! la sesión de grabación GPU Zero-Copy y la telemetría real del proceso.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use mamba_audio::{AudioEngine, VuSharedSink};
use mamba_common::config::MambaConfig;
use mamba_common::constants::IPC_PROTOCOL_VERSION;
use mamba_common::error::MambaError;
use mamba_common::ipc::{
    DaemonMode, DaemonStatus, IpcMethod, IpcRequest, IpcResponse, ListClipsResult, PingResult,
    SetAudioChannelParams, SetFivemModeParams, StartRecordingParams, StartRecordingResult,
    StopRecordingResult, ToggleReplayParams, ToggleReplayResult, TrayState,
};
use mamba_common::types::{Milliseconds, Pid};
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::db::Database;
use crate::db::repositories::{ClipRepository, NuevoClip};
use crate::pipeline::{
    ActiveRecordingSession, AudioRecordingPlan, detectar_etiqueta_encoder_principal,
    listar_objetivos_y_encoders,
};
use crate::state::DaemonStateMachine;
use crate::sys::metrics::ProcessMetricsSampler;
use crate::sys::tray::TrayController;
use crate::sys::vu_shm::VuShmGuard;

/// Estado mutable interno protegido por mutex de control (nunca usado en hot paths de media).
struct EstadoInterno {
    fsm: DaemonStateMachine,
    config: MambaConfig,
    db: Database,
    audio: AudioEngine,
    metrics: ProcessMetricsSampler,
    tray: Option<TrayController>,
    recording: Option<ActiveRecordingSession>,
    detected_encoder: String,
    last_dropped_frames: u64,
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

        Self {
            interno: Arc::new(Mutex::new(EstadoInterno {
                fsm,
                config,
                db,
                audio,
                metrics: ProcessMetricsSampler::nuevo(),
                tray: None,
                recording: None,
                detected_encoder,
                last_dropped_frames: 0,
            })),
            started_at: Instant::now(),
            config_path,
            data_dir,
            pipe_name,
            vu_shm_name,
            vu_shm,
        }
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
        if let Ok(mut guard) = self.interno.lock() {
            let habilitar = guard.fsm.tray_state() != TrayState::Replay;
            match guard.fsm.toggle_replay(habilitar) {
                Ok(nuevo) => {
                    let tray_state = guard.fsm.tray_state();
                    if let Some(tray) = &guard.tray {
                        tray.actualizar_estado(tray_state);
                    }
                    info!(?nuevo, "Estado de Instant Replay alternado localmente");
                }
                Err(err) => {
                    warn!(error = %err, "No se pudo alternar Instant Replay");
                }
            }
        }
    }

    /// Inicia o detiene una grabación completa desde el hotkey global `Alt+F9`.
    pub fn alternar_grabacion_local(&self) {
        let grabando = self
            .interno
            .lock()
            .map(|g| g.fsm.mode() == DaemonMode::Recording)
            .unwrap_or(false);

        if grabando {
            if let Err(err) = self.detener_grabacion_interna() {
                warn!(error = %err, "Error deteniendo grabación desde hotkey Alt+F9");
            }
        } else if let Err(err) = self.iniciar_grabacion_interna(&StartRecordingParams::default()) {
            warn!(error = %err, "Error iniciando grabación desde hotkey Alt+F9");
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
                let active_game = guard.recording.as_ref().map(|r| r.info().game_name.clone());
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

                let status = DaemonStatus {
                    mode: guard.fsm.mode(),
                    tray_state: guard.fsm.tray_state(),
                    active_game,
                    encoder,
                    ram_mb,
                    cpu_pct,
                    gpu_enc_pct: 0.0,
                    dropped_frames,
                    replay_fill_sec: 0,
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

                let mut guard = self.bloquear()?;
                let mode = guard.fsm.toggle_replay(params.enabled)?;
                let tray_state = guard.fsm.tray_state();
                if let Some(tray) = &guard.tray {
                    tray.actualizar_estado(tray_state);
                }

                let res = ToggleReplayResult {
                    enabled: tray_state == TrayState::Replay,
                    mode,
                    tray_state,
                };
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
                let guard = self.bloquear()?;
                guard.config.guardar_atomico(&self.config_path)?;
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
            IpcMethod::CaptureSaveReplay
            | IpcMethod::CaptureAddBookmark
            | IpcMethod::CaptureScreenshot
            | IpcMethod::StudioExportClip => Err(MambaError::Validacion {
                campo: req.method.as_str().to_owned(),
                detalle:
                    "comando reservado para fases posteriores (M3–M4); contrato IPC activo desde M0"
                        .to_owned(),
            }),
        }
    }

    fn iniciar_grabacion_interna(
        &self,
        params: &StartRecordingParams,
    ) -> Result<StartRecordingResult, MambaError> {
        let (config_snapshot, audio_plan) = {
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
            (guard.config.clone(), plan)
        };

        // Inicializamos GPU/WGC/Encoder + Audio MMCSS fuera del mutex de control
        let session = ActiveRecordingSession::iniciar_con_audio(
            &config_snapshot,
            &self.data_dir,
            params,
            Some(audio_plan),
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
        guard.recording = Some(session);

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
        let session = {
            let mut guard = self.bloquear()?;
            guard.fsm.comenzar_finalizacion()?;
            guard.recording.take().ok_or_else(|| MambaError::Captura {
                detalle: "no hay una sesión de grabación activa para detener".to_owned(),
            })?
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
        let repo = ClipRepository::new(guard.db.conexion());
        let clip_id = repo.insertar(&NuevoClip {
            profile_id: finished.info.profile_id,
            game_name: &finished.info.game_name,
            file_path: &file_path_str,
            capture_kind: "recording",
            duration_ms: finished.stats.duration_ms,
            size_bytes: finished.stats.bytes_written,
        })?;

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

fn serializar_valor<T: serde::Serialize>(valor: T) -> Result<Value, MambaError> {
    serde_json::to_value(valor).map_err(|e| MambaError::Serializacion {
        detalle: format!("error serializando respuesta IPC: {e}"),
    })
}
