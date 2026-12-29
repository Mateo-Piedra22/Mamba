//! Inicialización de logging rotativo local (`tracing` + `tracing-appender`) con retención acotada.

use std::path::Path;

use mamba_common::error::MambaError;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{Builder as RollingBuilder, Rotation};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Máximo de archivos de log diarios retenidos (5 × 5 MB según `docs/05` §4).
const MAX_ARCHIVOS_LOG: usize = 5;
/// Filtro fijo de producción (no manipulable por `RUST_LOG`).
const FILTRO_PRODUCCION: &str = "info,mamba_daemon=info,mamba_common=info";

/// Guarda RAII del escritor asíncrono de logs rotativos.
///
/// Debe mantenerse viva durante todo el ciclo de vida de `mamba-daemon`; al soltarse
/// vuelca las líneas pendientes del writer no bloqueante.
pub struct LoggingGuard {
    _worker_guard: WorkerGuard,
}

/// Configura rotación diaria en `<logs_dir>/mamba-daemon.log` con retención de 5 archivos.
pub fn inicializar_logging(logs_dir: &Path) -> Result<LoggingGuard, MambaError> {
    std::fs::create_dir_all(logs_dir).map_err(|source| MambaError::Io {
        contexto: format!("crear carpeta de logs {}", logs_dir.display()),
        source,
    })?;

    let file_appender = RollingBuilder::new()
        .rotation(Rotation::DAILY)
        .filename_prefix("mamba-daemon.log")
        .max_log_files(MAX_ARCHIVOS_LOG)
        .build(logs_dir)
        .map_err(|err| MambaError::Io {
            contexto: format!("inicializar rotación de logs en {}", logs_dir.display()),
            source: std::io::Error::other(err.to_string()),
        })?;
    let (non_blocking, worker_guard) = tracing_appender::non_blocking(file_appender);

    // En release se ignora `RUST_LOG` salvo habilitación explícita MAMBA_LOG_DEBUG=1.
    let env_filter =
        if cfg!(debug_assertions) || std::env::var("MAMBA_LOG_DEBUG").is_ok_and(|v| v == "1") {
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(FILTRO_PRODUCCION))
        } else {
            EnvFilter::new(FILTRO_PRODUCCION)
        };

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
