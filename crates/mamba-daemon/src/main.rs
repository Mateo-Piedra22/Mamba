//! Punto de entrada (Composition Root) de `mamba-daemon.exe`.
//!
//! Daemon nativo residente en Rust puro sin WebView2:
//! - Instancia única vía Win32 Named Mutex + `mamba.lock`.
//! - Resolución de rutas fuera de OneDrive (`%LOCALAPPDATA%\Mamba`, `MAMBA_DATA_DIR` o portable).
//! - Logging rotativo diario con `tracing`.
//! - Configuración `config.toml` versionada y base SQLite WAL con migraciones.
//! - Bloque Shared Memory VU lock-free (`VuSharedBlock`).
//! - Servidor IPC Named Pipe (`\\.\pipe\mamba-control-v1-<SID_HASH>`).
//! - System Tray nativo (3 estados SVG) y hotkeys globales base.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![warn(missing_docs)]

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use mamba_common::config::MambaConfig;
use mamba_common::constants::IPC_PROTOCOL_VERSION;
use mamba_common::ipc::{DaemonSessionInfo, pipe_name_para_sid_hash, vu_shm_name_para_sid_hash};
use mamba_common::paths::MambaPaths;
use mamba_common::types::Pid;
use mamba_daemon::db::Database;
use mamba_daemon::ipc_server::DaemonContext;
use mamba_daemon::logging;
use mamba_daemon::sys::hotkeys::HotkeyId;
use mamba_daemon::sys::named_pipe::{IpcHandler, NamedPipeServer};
use mamba_daemon::sys::sid::obtener_sid_hash_actual;
use mamba_daemon::sys::single_instance::{LockFileGuard, SingleInstanceMutexGuard};
use mamba_daemon::sys::tray::{TrayAction, ejecutar_tray_y_hotkeys};
use mamba_daemon::sys::vu_shm::VuShmGuard;
use mamba_daemon::ui_launcher;
use tracing::{error, info, warn};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let modo_headless = args.iter().any(|a| a == "--headless");
    let duracion_headless_ms = args
        .windows(2)
        .find(|w| w[0] == "--headless-ms")
        .and_then(|w| w[1].parse::<u64>().ok());

    // 1. Instancia única vía Win32 Named Mutex (RAII)
    let _mutex_guard = SingleInstanceMutexGuard::adquirir()
        .context("No se pudo asegurar instancia única de mamba-daemon")?;

    // 2. Resolución de rutas de datos (bloquea OneDrive)
    let paths = MambaPaths::resolver_sistema()
        .context("No se pudieron resolver las rutas locales de Mamba")?;
    paths
        .asegurar_directorios()
        .context("No se pudieron crear las carpetas operativas de Mamba")?;

    // 3. Logging rotativo diario en %LOCALAPPDATA%\Mamba\logs\mamba-daemon.log
    let _log_guard = logging::inicializar_logging(&paths.logs_dir())
        .context("No se pudo inicializar el sistema de logs rotativos")?;

    info!(
        version = env!("CARGO_PKG_VERSION"),
        data_dir = %paths.data_dir().display(),
        portable = paths.es_portable(),
        "Iniciando mamba-daemon"
    );

    // 4. Configuración versionada config.toml + Base SQLite WAL
    let config = MambaConfig::cargar_o_crear(&paths.config_path())
        .context("No se pudo cargar o crear config.toml")?;
    let db = Database::abrir(&paths.db_path())
        .context("No se pudo abrir la base de datos SQLite WAL")?;

    // 5. Derivación de nombres IPC y Shared Memory VU por SID de usuario
    let sid_hash = obtener_sid_hash_actual();
    let pipe_name = pipe_name_para_sid_hash(&sid_hash);
    let vu_shm_name = vu_shm_name_para_sid_hash(&sid_hash);

    // 6. Bloque Shared Memory VU (RAII) + archivo de sesión mamba.lock (RAII)
    let vu_shm = Arc::new(
        VuShmGuard::crear(&vu_shm_name)
            .context("No se pudo inicializar el bloque Shared Memory VU")?,
    );

    let session_info = DaemonSessionInfo {
        pid: Pid(std::process::id()),
        protocol_version: IPC_PROTOCOL_VERSION,
        pipe_name: pipe_name.clone(),
        vu_shm_name: vu_shm_name.clone(),
    };
    let _lock_guard = LockFileGuard::crear(&paths.lock_file_path(), &session_info)
        .context("No se pudo escribir mamba.lock")?;

    // 7. Contexto de control y servidor IPC Named Pipe
    let ctx = DaemonContext::nuevo_con_vu(
        config,
        paths.config_path(),
        paths.data_dir().to_path_buf(),
        db,
        pipe_name.clone(),
        vu_shm_name,
        Some(vu_shm),
    );

    let ctx_ipc = ctx.clone();
    let ipc_handler: IpcHandler = Arc::new(move |req| ctx_ipc.manejar_solicitud(req));
    let mut pipe_server = NamedPipeServer::iniciar(pipe_name, ipc_handler)
        .context("No se pudo iniciar el servidor IPC Named Pipe")?;

    // 8. Bucle principal: modo System Tray (normal) o headless (verificación automatizada)
    if modo_headless {
        let espera_ms = duracion_headless_ms.unwrap_or(5_000);
        info!(
            espera_ms,
            "mamba-daemon corriendo en modo headless de prueba"
        );
        std::thread::sleep(Duration::from_millis(espera_ms));
    } else {
        let estado_tray = ctx.tray_state_actual();
        let ctx_acciones = ctx.clone();
        let on_action: Arc<dyn Fn(TrayAction) + Send + Sync> = Arc::new(move |accion| {
            manejar_accion_tray(&ctx_acciones, accion);
        });

        let ctx_tray_init = ctx.clone();
        if let Err(err) = ejecutar_tray_y_hotkeys(
            estado_tray,
            move |controller| {
                ctx_tray_init.vincular_tray(controller);
                mamba_daemon::sys::metrics::compactar_working_set_inicial();
            },
            on_action,
        ) {
            error!(error = %err, "Error ejecutando System Tray de Mamba");
            pipe_server.detener();
            return Err(err.into());
        }
    }

    pipe_server.detener();
    info!("mamba-daemon finalizado limpiamente");
    Ok(())
}

fn manejar_accion_tray(ctx: &DaemonContext, accion: TrayAction) {
    match accion {
        TrayAction::AbrirStudio => {
            if let Err(err) = ui_launcher::abrir_interfaz_ui() {
                warn!(error = %err, "No se pudo abrir mamba-ui.exe");
            }
        }
        TrayAction::AlternarReplay => {
            ctx.alternar_replay_local();
        }
        TrayAction::Hotkey(hotkey) => match hotkey {
            HotkeyId::OpenStudio => {
                if let Err(err) = ui_launcher::abrir_interfaz_ui() {
                    warn!(error = %err, "No se pudo abrir mamba-ui.exe desde hotkey Alt+M");
                }
            }
            HotkeyId::SaveReplay => {
                info!("Hotkey F8 recibido (Guardar Instant Replay — motor activo en Fase M3)");
            }
            HotkeyId::ToggleRecording => {
                ctx.alternar_grabacion_local();
            }
            HotkeyId::AddBookmark => {
                info!("Hotkey F7 recibido (Marcador — motor activo en Fase M3)");
            }
            HotkeyId::Screenshot => {
                info!("Hotkey F11 recibido (Captura de pantalla — motor activo en Fase M3)");
            }
        },
        TrayAction::Salir => {
            info!("Salida solicitada desde System Tray");
        }
    }
}
