//! Despachador de comandos IPC (`mamba-ui` → `mamba-daemon`).
//!
//! Centraliza el estado operativo compartido detrás de un único `DaemonContext`
//! que administra la FSM, la configuración `config.toml`, la base SQLite WAL
//! y la telemetría real del proceso.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use mamba_common::config::MambaConfig;
use mamba_common::constants::IPC_PROTOCOL_VERSION;
use mamba_common::error::MambaError;
use mamba_common::ipc::{
    DaemonStatus, IpcMethod, IpcRequest, IpcResponse, ListClipsResult, PingResult,
    SetFivemModeParams, ToggleReplayParams, ToggleReplayResult, TrayState,
};
use mamba_common::types::{Milliseconds, Pid};
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::db::Database;
use crate::db::repositories::ClipRepository;
use crate::state::DaemonStateMachine;
use crate::sys::metrics::ProcessMetricsSampler;
use crate::sys::tray::TrayController;

/// Estado mutable interno protegido por mutex de control (nunca usado en hot paths de media).
struct EstadoInterno {
    fsm: DaemonStateMachine,
    config: MambaConfig,
    db: Database,
    metrics: ProcessMetricsSampler,
    tray: Option<TrayController>,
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
}

impl DaemonContext {
    /// Construye el contexto con la FSM, configuración y base SQLite WAL ya inicializadas.
    #[must_use]
    pub fn nuevo(
        config: MambaConfig,
        config_path: PathBuf,
        data_dir: PathBuf,
        db: Database,
        pipe_name: String,
        vu_shm_name: String,
    ) -> Self {
        let fsm = DaemonStateMachine::nuevo(config.replay.enabled_on_startup);
        Self {
            interno: Arc::new(Mutex::new(EstadoInterno {
                fsm,
                config,
                db,
                metrics: ProcessMetricsSampler::nuevo(),
                tray: None,
            })),
            started_at: Instant::now(),
            config_path,
            data_dir,
            pipe_name,
            vu_shm_name,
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
                let status = DaemonStatus {
                    mode: guard.fsm.mode(),
                    tray_state: guard.fsm.tray_state(),
                    active_game: None,
                    encoder: "Pendiente detección GPU (Fase M1)".to_owned(),
                    ram_mb,
                    cpu_pct,
                    gpu_enc_pct: 0.0,
                    dropped_frames: 0,
                    replay_fill_sec: 0,
                    disk_free_gb,
                    daemon_pid: Pid(std::process::id()),
                    pipe_name: self.pipe_name.clone(),
                    vu_shm_name: self.vu_shm_name.clone(),
                    uptime_ms,
                };
                serializar_valor(status)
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
            IpcMethod::AudioSetFivemMode => {
                let params: SetFivemModeParams = serde_json::from_value(req.params.clone())
                    .map_err(|e| MambaError::Validacion {
                        campo: "params".to_owned(),
                        detalle: format!("parámetros inválidos para set_fivem_mode: {e}"),
                    })?;
                let mut guard = self.bloquear()?;
                guard.config.audio.fivem_mode = params.mode;
                guard.config.guardar_atomico(&self.config_path)?;
                Ok(json!({ "ok": true }))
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
            IpcMethod::AudioListSessions => Ok(json!({ "sessions": [] })),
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
            IpcMethod::CaptureStartRecording
            | IpcMethod::CaptureStopRecording
            | IpcMethod::CaptureSaveReplay
            | IpcMethod::CaptureAddBookmark
            | IpcMethod::CaptureScreenshot
            | IpcMethod::AudioSetChannel
            | IpcMethod::StudioExportClip => Err(MambaError::Validacion {
                campo: req.method.as_str().to_owned(),
                detalle:
                    "comando reservado para fases posteriores (M1–M4); contrato IPC activo desde M0"
                        .to_owned(),
            }),
        }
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
