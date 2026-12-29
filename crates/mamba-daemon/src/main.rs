//! Punto de entrada (Composition Root) de `mamba-daemon.exe`.
//!
//! Daemon nativo residente en Rust puro sin WebView2:
//! - Instancia única vía Win32 Named Mutex + `mamba.lock`.
//! - Resolución de rutas fuera de OneDrive (`%LOCALAPPDATA%\Mamba`, `MAMBA_DATA_DIR` o portable).
//! - Logging rotativo diario con `tracing`.
//! - Configuración `config.toml` versionada y base SQLite WAL con migraciones.
//! - Recuperación automática al arrancar de grabaciones interrumpidas (`*.mamba.part`).
//! - Bloque Shared Memory VU lock-free (`VuSharedBlock`).
//! - Servidor IPC Named Pipe (`\\.\pipe\mamba-control-v1-<SID_HASH>`).
//! - Game Watcher automático (FiveM prioritario + perfiles + privacidad Alt-Tab).
//! - Cápsula HUD DirectComposition (`WDA_EXCLUDEFROMCAPTURE`) + feedback sonoro auto-excluido.
//! - System Tray nativo (3 estados SVG) y hotkeys globales (`RegisterHotKey` + `Raw Input`).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![warn(missing_docs)]

use std::sync::Arc;
use std::thread;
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
use mamba_daemon::sys::named_pipe::{IpcHandler, NamedPipeServer};
use mamba_daemon::sys::sid::obtener_sid_hash_actual;
use mamba_daemon::sys::single_instance::{LockFileGuard, SingleInstanceMutexGuard};
use mamba_daemon::sys::tray::{TrayAction, ejecutar_tray_y_hotkeys};
use mamba_daemon::sys::vu_shm::VuShmGuard;
use mamba_daemon::ui_launcher;
use mamba_hud::HudController;
use mamba_hud::sys::{DirectCompositionHudRenderer, WasapiSoundFeedbackPlayer};
use mamba_watcher::hotkeys::{HotkeyAction, HotkeyBindings};
use mamba_watcher::sys::WindowsProcessInspector;
use mamba_watcher::watcher::{GameWatcherConfig, GameWatcherService};
use tracing::{debug, error, info, warn};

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

    let hotkey_bindings = HotkeyBindings::desde_config(&config.hotkeys).unwrap_or_else(|err| {
        warn!(error = %err, "Configuración de hotkeys inválida; usando valores predeterminados");
        HotkeyBindings::desde_config(&mamba_common::config::HotkeysConfig::default())
            .unwrap_or_default()
    });
    let hud_cfg = config.hud.clone();
    let watcher_cfg = GameWatcherConfig {
        poll_interval_ms: config.watcher.poll_interval_ms,
        auto_switch_profiles: config.watcher.auto_switch_profiles,
        privacy_pause_on_alt_tab: config.watcher.privacy_pause_on_alt_tab,
    };

    // 7. Contexto de control y recuperación automática de grabaciones interrumpidas (*.mamba.part)
    let ctx = DaemonContext::nuevo_con_vu(
        config,
        paths.config_path(),
        paths.data_dir().to_path_buf(),
        db,
        pipe_name.clone(),
        vu_shm_name,
        Some(vu_shm),
    );

    // 8. Inicializar cápsula HUD DirectComposition + WDA_EXCLUDEFROMCAPTURE (si no es headless)
    if !modo_headless && hud_cfg.enabled {
        match HudController::iniciar(
            hud_cfg,
            || Ok(Box::new(DirectCompositionHudRenderer::crear()?)),
            Box::new(WasapiSoundFeedbackPlayer::nuevo()),
        ) {
            Ok(hud) => ctx.vincular_hud(hud),
            Err(err) => {
                warn!(error = %err, "No se pudo inicializar HUD DirectComposition; continuando sin overlay");
            }
        }
    }

    // 9. Escanear y recuperar grabaciones interrumpidas (*.mamba.part) al iniciar
    match ctx.ejecutar_recuperacion_inicio() {
        Ok(report) if !report.recovered.is_empty() => {
            info!(
                recuperadas = report.recovered.len(),
                "Grabaciones interrumpidas reparadas e indexadas en SQLite"
            );
        }
        Ok(_) => {}
        Err(err) => {
            warn!(error = %err, "Error ejecutando escaneo de recuperación al iniciar");
        }
    }

    // 10. Game Watcher en segundo plano sobre canal acotado
    let mut watcher_service = match ctx.cargar_reglas_perfiles() {
        Ok(rules) => {
            match GameWatcherService::iniciar(Arc::new(WindowsProcessInspector), rules, watcher_cfg)
            {
                Ok((service, rx)) => {
                    let ctx_watcher = ctx.clone();
                    let _ = thread::Builder::new()
                        .name("mamba-watcher-dispatch".to_owned())
                        .spawn(move || {
                            while let Ok(ev) = rx.recv() {
                                ctx_watcher.procesar_evento_watcher(ev);
                            }
                        });
                    Some(service)
                }
                Err(err) => {
                    warn!(error = %err, "No se pudo iniciar Game Watcher");
                    None
                }
            }
        }
        Err(err) => {
            warn!(error = %err, "No se pudieron cargar perfiles de juego desde SQLite");
            None
        }
    };

    // 11. Servidor IPC Named Pipe
    let ctx_ipc = ctx.clone();
    let ipc_handler: IpcHandler = Arc::new(move |req| ctx_ipc.manejar_solicitud(req));
    let mut pipe_server = NamedPipeServer::iniciar(pipe_name, ipc_handler)
        .context("No se pudo iniciar el servidor IPC Named Pipe")?;

    // 12. Bucle principal: modo System Tray (normal) o headless (verificación automatizada)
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
            hotkey_bindings,
            move |controller| {
                ctx_tray_init.vincular_tray(controller);
                mamba_daemon::sys::metrics::compactar_working_set_inicial();
            },
            on_action,
        ) {
            error!(error = %err, "Error ejecutando System Tray de Mamba");
            if let Some(mut w) = watcher_service.take() {
                w.detener();
            }
            pipe_server.detener();
            return Err(err.into());
        }
    }

    if let Some(mut w) = watcher_service.take() {
        w.detener();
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
            HotkeyAction::OpenStudio => {
                if let Err(err) = ui_launcher::abrir_interfaz_ui() {
                    warn!(error = %err, "No se pudo abrir mamba-ui.exe desde hotkey Alt+M");
                }
            }
            HotkeyAction::SaveReplay => {
                ctx.guardar_replay_local();
            }
            HotkeyAction::ToggleRecording => {
                ctx.alternar_grabacion_local();
            }
            HotkeyAction::AddBookmark => {
                ctx.agregar_bookmark_local();
            }
            HotkeyAction::Screenshot => {
                ctx.tomar_screenshot_local();
            }
            HotkeyAction::PushToTalk { pressed } => {
                debug!(pressed, "Evento Push-to-Talk recibido vía Raw Input");
            }
        },
        TrayAction::Salir => {
            info!("Salida solicitada desde System Tray");
        }
    }
}
