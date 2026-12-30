//! Punto de entrada (Composition Root) de `mamba-daemon.exe`.
//!
//! Daemon nativo residente en Rust puro sin WebView2:
//! - Instancia única vía Win32 Named Mutex global + `mamba.lock` (publicado tras el Named Pipe).
//! - Resolución de rutas fuera de OneDrive (`%LOCALAPPDATA%\Mamba`, `MAMBA_DATA_DIR` o portable).
//! - Logging rotativo diario con retención acotada (`tracing`).
//! - Configuración `config.toml` versionada y base SQLite WAL con migraciones.
//! - Recuperación en segundo plano de grabaciones interrumpidas (`*.mamba.part`).
//! - Bloque Shared Memory VU lock-free (`VuSharedBlock`).
//! - Servidor IPC Named Pipe concurrente con eventos push reales.
//! - Game Watcher automático recargable en caliente.
//! - System Tray resistente (reintentos, `TaskbarCreated`, `NOTIFYICON_VERSION_4`) y hotkeys.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![warn(missing_docs)]

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use mamba_common::config::MambaConfig;
use mamba_common::constants::IPC_PROTOCOL_VERSION;
use mamba_common::ipc::{
    DaemonSessionInfo, WarningEvent, pipe_name_para_sid_hash, vu_shm_name_para_sid_hash,
};
use mamba_common::paths::MambaPaths;
use mamba_common::types::Pid;
use mamba_daemon::db::Database;
use mamba_daemon::ipc_server::DaemonContext;
use mamba_daemon::logging;
use mamba_daemon::sys::named_pipe::{IpcHandler, NamedPipeServer};
use mamba_daemon::sys::sid::obtener_sid_hash_actual;
use mamba_daemon::sys::single_instance::{LockFileGuard, SingleInstanceMutexGuard};
use mamba_daemon::sys::tray::{TrayAction, TrayController, ejecutar_tray_y_hotkeys};
use mamba_daemon::sys::vu_shm::VuShmGuard;
use mamba_daemon::ui_launcher;
use mamba_watcher::hotkeys::{HotkeyAction, HotkeyBindings};
use mamba_watcher::sys::WindowsProcessInspector;
use mamba_watcher::watcher::{GameWatcherConfig, GameWatcherService};
use tracing::{debug, error, info, warn};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_COMMAND};

/// Código de comando del menú Tray para solicitar salida ordenada (compartido con `--shutdown`).
const CMD_EXIT: usize = 1003;

/// Opciones de línea de comandos validadas.
struct Cli {
    headless: bool,
    headless_ms: u64,
    open_ui: bool,
    shutdown: bool,
    mostrar_version: bool,
    mostrar_ayuda: bool,
}

fn parsear_cli(args: &[String]) -> Result<Cli, String> {
    let mut cli = Cli {
        headless: false,
        headless_ms: 5_000,
        open_ui: false,
        shutdown: false,
        mostrar_version: false,
        mostrar_ayuda: false,
    };
    let mut i = 1; // args[0] es la ruta del ejecutable
    while i < args.len() {
        match args[i].as_str() {
            "--headless" => cli.headless = true,
            "--headless-ms" => {
                let Some(valor) = args.get(i + 1) else {
                    return Err("falta el valor numérico de --headless-ms".to_owned());
                };
                cli.headless_ms = valor
                    .parse::<u64>()
                    .map_err(|_| format!("valor inválido para --headless-ms: '{valor}'"))?;
                if cli.headless_ms > 600_000 {
                    return Err("--headless-ms no puede superar 600000 ms".to_owned());
                }
                i += 1;
            }
            "--open-ui" => cli.open_ui = true,
            "--shutdown" => cli.shutdown = true,
            "--version" | "-V" => cli.mostrar_version = true,
            "--help" | "-h" => cli.mostrar_ayuda = true,
            otro => return Err(format!("argumento desconocido: '{otro}'")),
        }
        i += 1;
    }
    Ok(cli)
}

fn main() {
    // DPI awareness per-monitor v2 para capturas GDI correctas en escalado 125/150/200 %.
    #[cfg(windows)]
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }

    instalar_panic_hook();

    if let Err(err) = run() {
        error!(error = %err, "mamba-daemon finalizó con error fatal");
        reportar_error_fatal(&format!("Mamba no pudo iniciarse:\n\n{err}"));
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let cli = parsear_cli(&args).map_err(|msg| anyhow::anyhow!(msg))?;

    if cli.mostrar_version {
        println!("mamba-daemon {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if cli.mostrar_ayuda {
        println!(
            "Uso: mamba-daemon.exe [--headless [--headless-ms N]] [--open-ui] [--shutdown] [--version] [--help]"
        );
        return Ok(());
    }

    if cli.shutdown {
        return solicitar_apagado_instancia_existente();
    }

    // 1. Instancia única vía Win32 Named Mutex global con sufijo de SID (RAII)
    let _mutex_guard = match SingleInstanceMutexGuard::adquirir() {
        Ok(guard) => guard,
        Err(err @ mamba_common::error::MambaError::InstanciaDuplicada { .. }) => {
            if cli.headless {
                return Err(anyhow::anyhow!("{err}"));
            }
            // Segundo lanzamiento: sólo abrir/enfocar Studio si se pidió explícitamente
            // (accesos directos usan --open-ui). Evita cascadas cuando la UI autoinicia el daemon.
            if cli.open_ui
                && let Err(ui_err) = ui_launcher::abrir_interfaz_ui()
            {
                reportar_error_fatal(&format!(
                    "Mamba ya está en ejecución, pero no se pudo abrir Mamba Studio: {ui_err}"
                ));
            }
            return Ok(());
        }
        Err(err) => return Err(err).context("No se pudo asegurar instancia única de mamba-daemon"),
    };

    // 2. Resolución de rutas de datos (en headless se aísla en un directorio temporal)
    let (paths, temp_headless) = if cli.headless && std::env::var("MAMBA_DATA_DIR").is_err() {
        let base = std::env::temp_dir().join(format!("mamba-headless-{}", std::process::id()));
        std::fs::create_dir_all(&base).ok();
        let cfg_path = base.join(mamba_common::constants::CONFIG_FILE_NAME);
        let db_path = base.join(mamba_common::constants::DB_FILE_NAME);
        let logs_dir = base.join("logs");
        let lock_path = base.join(mamba_common::constants::LOCK_FILE_NAME);
        (
            RutasHeadless {
                base: base.clone(),
                cfg_path,
                db_path,
                logs_dir,
                lock_path,
            },
            Some(base),
        )
    } else {
        let paths = MambaPaths::resolver_sistema()
            .context("No se pudieron resolver las rutas locales de Mamba")?;
        paths
            .asegurar_directorios()
            .context("No se pudieron crear las carpetas operativas de Mamba")?;
        (
            RutasHeadless {
                base: paths.data_dir().to_path_buf(),
                cfg_path: paths.config_path(),
                db_path: paths.db_path(),
                logs_dir: paths.logs_dir(),
                lock_path: paths.lock_file_path(),
            },
            None,
        )
    };

    // 3. Logging rotativo diario
    let _log_guard = logging::inicializar_logging(&paths.logs_dir)
        .context("No se pudo inicializar el sistema de logs rotativos")?;

    info!(
        version = env!("CARGO_PKG_VERSION"),
        data_dir = %paths.base.display(),
        headless = cli.headless,
        "Iniciando mamba-daemon"
    );

    // 4. Configuración versionada config.toml + Base SQLite WAL
    let config = MambaConfig::cargar_o_crear(&paths.cfg_path)
        .context("No se pudo cargar o crear config.toml")?;
    let db =
        Database::abrir(&paths.db_path).context("No se pudo abrir la base de datos SQLite WAL")?;

    // 5. Derivación de nombres IPC y Shared Memory VU por SID de usuario
    let sid_hash = obtener_sid_hash_actual()
        .context("No se pudo determinar el SID del usuario para aislar el IPC")?;
    let pipe_name = pipe_name_para_sid_hash(&sid_hash);
    let vu_shm_name = vu_shm_name_para_sid_hash(&sid_hash);
    let pipe_name_publicado = pipe_name.clone();
    let vu_shm_name_publicado = vu_shm_name.clone();

    // 6. Bloque Shared Memory VU (RAII)
    let vu_shm = Arc::new(
        VuShmGuard::crear(&vu_shm_name)
            .context("No se pudo inicializar el bloque Shared Memory VU")?,
    );

    let hotkey_bindings = HotkeyBindings::desde_config(&config.hotkeys).unwrap_or_else(|err| {
        warn!(error = %err, "Configuración de hotkeys inválida; usando valores predeterminados");
        HotkeyBindings::desde_config(&mamba_common::config::HotkeysConfig::default())
            .unwrap_or_default()
    });
    let watcher_cfg = GameWatcherConfig {
        poll_interval_ms: config.watcher.poll_interval_ms,
        auto_switch_profiles: config.watcher.auto_switch_profiles,
        privacy_pause_on_alt_tab: config.watcher.privacy_pause_on_alt_tab,
    };

    // 7. Contexto de control (HUD perezoso: no se inicializa en reposo para cumplir <= 15 MB)
    let ctx = DaemonContext::nuevo_con_vu(
        config,
        paths.cfg_path.clone(),
        paths.base.clone(),
        db,
        pipe_name.clone(),
        vu_shm_name,
        Some(vu_shm),
    );

    // 8. Servidor IPC Named Pipe (antes de publicar mamba.lock: sin ventana ENOENT)
    let ctx_ipc = ctx.clone();
    let ipc_handler: IpcHandler = Arc::new(move |req| ctx_ipc.manejar_solicitud(req));
    let mut pipe_server = NamedPipeServer::iniciar_con_bus(pipe_name, ipc_handler, ctx.event_bus())
        .context("No se pudo iniciar el servidor IPC Named Pipe")?;

    // 9. Publicar mamba.lock recién cuando el Named Pipe ya está escuchando
    let session_info = DaemonSessionInfo {
        pid: Pid(std::process::id()),
        protocol_version: IPC_PROTOCOL_VERSION,
        pipe_name: pipe_name_publicado,
        vu_shm_name: vu_shm_name_publicado,
    };
    let _lock_guard = LockFileGuard::crear(&paths.lock_path, &session_info)
        .context("No se pudo escribir mamba.lock")?;

    // 10. Game Watcher en segundo plano (con recarga en caliente de perfiles)
    let mut watcher_service: Option<GameWatcherService> = None;
    let mut watcher_join: Option<thread::JoinHandle<()>> = None;
    if let Some((service, rx)) = iniciar_watcher(&ctx, watcher_cfg) {
        watcher_service = Some(service);
        let ctx_watcher = ctx.clone();
        let handle = thread::Builder::new()
            .name("mamba-watcher-dispatch".to_owned())
            .spawn(move || {
                while let Ok(ev) = rx.recv() {
                    ctx_watcher.procesar_evento_watcher(ev);
                }
            });
        match handle {
            Ok(h) => watcher_join = Some(h),
            Err(err) => {
                error!(error = %err, "No se pudo lanzar hilo despachador del Game Watcher");
                ctx.marcar_watcher_ok(false);
            }
        }
    }

    // 11. Recuperación de grabaciones interrumpidas en segundo plano (no bloquea tray/IPC)
    if !cli.headless {
        let ctx_rec = ctx.clone();
        if let Err(err) = thread::Builder::new()
            .name("mamba-recovery".to_owned())
            .spawn(move || {
                match ctx_rec.ejecutar_recuperacion_inicio() {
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
                mamba_daemon::sys::metrics::compactar_working_set_inicial();
            })
        {
            warn!(error = %err, "No se pudo lanzar hilo de recuperación en segundo plano");
        }
    }

    // 12. Bucle principal: modo headless (verificación automatizada) o System Tray
    if cli.headless {
        let espera_ms = cli.headless_ms;
        info!(
            espera_ms,
            "mamba-daemon corriendo en modo headless de prueba"
        );
        // En modo de verificación recortamos el Working Set en cada paso para reflejar
        // el reposo real (el hilo del watcher puede tocar páginas durante el arranque).
        let mut restante = espera_ms;
        while restante > 0 {
            let paso = restante.min(500);
            thread::sleep(Duration::from_millis(paso));
            restante = restante.saturating_sub(paso);
            mamba_daemon::sys::metrics::compactar_working_set_inicial();
        }
    } else {
        // Canal acotado hacia el hilo coordinador de acciones: el wnd_proc nunca hace I/O.
        let (tx_acciones, rx_acciones) = std::sync::mpsc::sync_channel::<TrayAction>(32);
        let tray_ctrl: Arc<Mutex<Option<TrayController>>> = Arc::new(Mutex::new(None));
        let tray_ctrl_acciones = Arc::clone(&tray_ctrl);
        let ctx_acciones = ctx.clone();
        let hilo_acciones = thread::Builder::new()
            .name("mamba-actions".to_owned())
            .spawn(move || {
                while let Ok(accion) = rx_acciones.recv() {
                    manejar_accion_tray(&ctx_acciones, &tray_ctrl_acciones, accion);
                }
            })
            .context("No se pudo lanzar el hilo coordinador de acciones del Tray")?;

        let on_action: Arc<dyn Fn(TrayAction) + Send + Sync> = Arc::new(move |accion| {
            if let Err(err) = tx_acciones.try_send(accion) {
                warn!(error = %err, "Cola de acciones del Tray llena o cerrada; acción descartada");
            }
        });

        let ctx_sesion = ctx.clone();
        let on_sesion_termina: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            ctx_sesion.apagar_ordenadamente();
        });

        let estado_tray = ctx.tray_state_actual();
        let ctx_tray_init = ctx.clone();
        let tray_ctrl_init = Arc::clone(&tray_ctrl);
        if let Err(err) = ejecutar_tray_y_hotkeys(
            estado_tray,
            hotkey_bindings,
            ctx.tray_ok_flag(),
            move |controller| {
                if let Ok(mut guard) = tray_ctrl_init.lock() {
                    *guard = Some(controller.clone());
                }
                ctx_tray_init.vincular_tray(controller);
                mamba_daemon::sys::metrics::compactar_working_set_inicial();
            },
            on_action,
            on_sesion_termina,
        ) {
            error!(error = %err, "Error ejecutando System Tray de Mamba");
            if let Some(mut w) = watcher_service.take() {
                w.detener();
            }
            pipe_server.detener();
            return Err(err.into());
        }
        if let Err(err) = hilo_acciones.join() {
            debug!(?err, "Hilo coordinador de acciones finalizó con error");
        }

        // Si el usuario pidió Salir durante una grabación, el coordinador ya la finalizó.
        ctx.apagar_ordenadamente();
    }

    // 13. Apagado ordenado: watcher, despachador, pipe y HUD
    if let Some(mut w) = watcher_service.take() {
        w.detener();
    }
    if let Some(handle) = watcher_join
        && let Err(err) = handle.join()
    {
        debug!(?err, "Hilo despachador del watcher finalizó con error");
    }
    pipe_server.detener();
    ctx.marcar_ipc_ok(false);
    ctx.cerrar_base_de_datos();
    info!("mamba-daemon finalizado limpiamente");

    if let Some(temp) = temp_headless {
        let _ = std::fs::remove_dir_all(temp);
    }
    Ok(())
}

/// Rutas operativas resueltas (sistema real o directorio temporal aislado en headless).
struct RutasHeadless {
    base: std::path::PathBuf,
    cfg_path: std::path::PathBuf,
    db_path: std::path::PathBuf,
    logs_dir: std::path::PathBuf,
    lock_path: std::path::PathBuf,
}

fn iniciar_watcher(
    ctx: &DaemonContext,
    watcher_cfg: GameWatcherConfig,
) -> Option<(
    GameWatcherService,
    std::sync::mpsc::Receiver<mamba_watcher::watcher::WatcherEvent>,
)> {
    let rules = match ctx.cargar_reglas_perfiles() {
        Ok(rules) => rules,
        Err(err) => {
            warn!(error = %err, "No se pudieron cargar perfiles de juego desde SQLite; usando defaults");
            ctx.salud().registrar_error(err.to_string());
            emitir_advertencia(
                ctx,
                "WATCHER_PROFILES_FAILED",
                format!("No se pudieron cargar los perfiles de juego: {err}"),
            );
            vec![mamba_watcher::profiles::GameProfileRule::fivem_predeterminado()]
        }
    };
    match GameWatcherService::iniciar(Arc::new(WindowsProcessInspector), rules, watcher_cfg) {
        Ok((service, rx)) => {
            ctx.vincular_watcher(service.controlador());
            ctx.marcar_watcher_ok(true);
            Some((service, rx))
        }
        Err(err) => {
            warn!(error = %err, "No se pudo iniciar Game Watcher");
            ctx.marcar_watcher_ok(false);
            ctx.salud().registrar_error(err.to_string());
            emitir_advertencia(
                ctx,
                "WATCHER_START_FAILED",
                format!("El Game Watcher no pudo iniciarse: {err}"),
            );
            None
        }
    }
}

fn emitir_advertencia(ctx: &DaemonContext, code: &str, message: String) {
    let ev = WarningEvent {
        code: code.to_owned(),
        message,
    };
    if let Ok(payload) = serde_json::to_value(ev) {
        ctx.event_bus().emitir(mamba_common::ipc::IpcPushEvent {
            event: mamba_common::ipc::IpcEventName::Warning,
            payload,
        });
    }
}

fn manejar_accion_tray(
    ctx: &DaemonContext,
    tray_ctrl: &Arc<Mutex<Option<TrayController>>>,
    accion: TrayAction,
) {
    match accion {
        TrayAction::AbrirStudio => {
            if let Err(err) = ui_launcher::abrir_interfaz_ui() {
                warn!(error = %err, "No se pudo abrir mamba-ui.exe");
            }
        }
        TrayAction::AlternarReplay => ctx.alternar_replay_local(),
        TrayAction::AlternarGrabacion => ctx.alternar_grabacion_local(),
        TrayAction::GuardarReplay => ctx.guardar_replay_local(),
        TrayAction::Captura => ctx.tomar_screenshot_local(),
        TrayAction::Hotkey(hotkey) => match hotkey {
            HotkeyAction::OpenStudio => {
                if let Err(err) = ui_launcher::abrir_interfaz_ui() {
                    warn!(error = %err, "No se pudo abrir mamba-ui.exe desde hotkey Alt+M");
                }
            }
            HotkeyAction::SaveReplay => ctx.guardar_replay_local(),
            HotkeyAction::ToggleRecording => ctx.alternar_grabacion_local(),
            HotkeyAction::AddBookmark => ctx.agregar_bookmark_local(),
            HotkeyAction::Screenshot => ctx.tomar_screenshot_local(),
            HotkeyAction::PushToTalk { pressed } => {
                let aplicado = ctx.set_ptt_pressed(pressed);
                debug!(
                    pressed,
                    aplicado, "Evento Push-to-Talk aplicado a la sesión de audio"
                );
            }
        },
        TrayAction::Salir => {
            info!("Salida solicitada desde System Tray; finalizando grabación si existe");
            ctx.apagar_ordenadamente();
            let ctrl = tray_ctrl.lock().ok().and_then(|g| g.clone());
            if let Some(ctrl) = ctrl {
                ctrl.solicitar_salida();
            }
        }
    }
}

/// Señaliza a la instancia activa que cierre ordenadamente y espera hasta 12 s.
fn solicitar_apagado_instancia_existente() -> Result<()> {
    let Some(hwnd) = ui_launcher::ventana_tray_daemon() else {
        println!("mamba-daemon no está en ejecución");
        return Ok(());
    };
    // SAFETY: `hwnd` es la ventana del System Tray de la instancia activa; `WM_COMMAND` con
    // `CMD_EXIT` dispara el cierre ordenado (finaliza grabación y elimina mamba.lock).
    unsafe {
        PostMessageW(Some(hwnd), WM_COMMAND, WPARAM(CMD_EXIT), LPARAM(0))
            .context("No se pudo enviar la señal de cierre a mamba-daemon")?;
    }
    let paths = MambaPaths::resolver_sistema().ok();
    for _ in 0..120 {
        if let Some(p) = &paths
            && !p.lock_file_path().exists()
        {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// Instala un panic hook que escribe `crash-YYYYMMDD-HHMMSS.log` y muestra un aviso visible.
fn instalar_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let msg = format!("mamba-daemon entró en pánico: {info}");
        let _ = escribir_crash_log(&msg);
        reportar_error_fatal(&msg);
    }));
}

fn escribir_crash_log(mensaje: &str) -> std::io::Result<()> {
    use std::io::Write;
    let base = MambaPaths::resolver_sistema()
        .map(|p| p.logs_dir())
        .unwrap_or_else(|_| std::env::temp_dir());
    let _ = std::fs::create_dir_all(&base);
    let stamp = mamba_daemon::sys::thread_prio::marca_temporal_local_compacta();
    let path = base.join(format!("crash-{stamp}.log"));
    let mut archivo = std::fs::File::create(&path)?;
    writeln!(
        archivo,
        "Mamba v{}\nPID: {}\n{mensaje}",
        env!("CARGO_PKG_VERSION"),
        std::process::id()
    )?;
    Ok(())
}

/// Muestra un diálogo nativo de error en release (en debug además imprime por stderr).
fn reportar_error_fatal(mensaje: &str) {
    #[cfg(debug_assertions)]
    eprintln!("{mensaje}");
    #[cfg(not(debug_assertions))]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
        use windows::core::PCWSTR;
        let texto = mamba_daemon::sys::to_wide_null(mensaje);
        let titulo = mamba_daemon::sys::to_wide_null("Mamba — Error");
        // SAFETY: Ambas cadenas son UTF-16 terminadas en nulo válidas durante la llamada.
        unsafe {
            let _ = MessageBoxW(
                Some(HWND::default()),
                PCWSTR(texto.as_ptr()),
                PCWSTR(titulo.as_ptr()),
                MB_OK | MB_ICONERROR,
            );
        }
    }
    // En release el mensaje no debe perderse si falla el logger: escribir a %TEMP%.
    let _ = std::fs::write(
        std::env::temp_dir().join("mamba-error-fatal.log"),
        format!("{mensaje}\n"),
    );
}
