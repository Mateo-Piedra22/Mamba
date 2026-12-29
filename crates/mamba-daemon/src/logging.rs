//! Inicialización de logging rotativo local (`tracing` + `tracing-appender`).

use std::path::Path;

use mamba_common::error::MambaError;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Guarda RAII del escritor asíncrono de logs rotativos.
///
/// Debe mantenerse viva durante todo el ciclo de vida de `mamba-daemon`.
pub struct LoggingGuard {
    _worker_guard: WorkerGuard,
}

/// Configura rotación diaria en `<logs_dir>/mamba-daemon.log` con nivel `INFO` por defecto.
pub fn inicializar_logging(logs_dir: &Path) -> Result<LoggingGuard, MambaError> {
    std::fs::create_dir_all(logs_dir).map_err(|source| MambaError::Io {
        contexto: format!("crear carpeta de logs {}", logs_dir.display()),
        source,
    })?;

    let file_appender = tracing_appender::rolling::daily(logs_dir, "mamba-daemon.log");
    let (non_blocking, worker_guard) = tracing_appender::non_blocking(file_appender);

    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,mamba_daemon=info,mamba_common=info"));

    let file_layer = fmt::layer()
        .with_writer(non_blocking)
        .with_ansi(false)
        .with_target(true);

    let registry = tracing_subscriber::registry()
        .with(env_filter)
        .with(file_layer);

    #[cfg(debug_assertions)]
    let init_res = registry.with(fmt::layer().with_target(true)).try_init();

    #[cfg(not(debug_assertions))]
    let init_res = registry.try_init();

    if let Err(err) = init_res {
        // Si ya fue inicializado previamente (ej. en tests), no fallamos fatalmente.
        eprintln!("Aviso: suscriptor tracing ya inicializado ({err})");
    }

    Ok(LoggingGuard {
        _worker_guard: worker_guard,
    })
}
