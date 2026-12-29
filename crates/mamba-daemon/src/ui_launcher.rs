//! Lanzador bajo demanda de `mamba-ui.exe` desde el daemon residente.

use std::path::PathBuf;
use std::process::Command;

use mamba_common::error::MambaError;
use tracing::{info, warn};

/// Busca e inicia el binario `mamba-ui.exe` ubicado junto a `mamba-daemon.exe`.
pub fn abrir_interfaz_ui() -> Result<(), MambaError> {
    let exe_actual = std::env::current_exe().map_err(|source| MambaError::Io {
        contexto: "obtener ruta del ejecutable actual".to_owned(),
        source,
    })?;

    let carpeta = exe_actual
        .parent()
        .ok_or_else(|| MambaError::RutaInvalida {
            detalle: "no se encontró la carpeta contenedora de mamba-daemon.exe".to_owned(),
        })?;

    let candidato_vecino = carpeta.join("mamba-ui.exe");
    let ruta_ui = if candidato_vecino.is_file() {
        candidato_vecino
    } else {
        // Fallback útil durante desarrollo en target/debug o target/release
        let candidato_dev = PathBuf::from("apps")
            .join("mamba-ui")
            .join("src-tauri")
            .join("target")
            .join("debug")
            .join("mamba-ui.exe");
        if candidato_dev.is_file() {
            candidato_dev
        } else {
            warn!(
                buscado = %candidato_vecino.display(),
                "No se encontró mamba-ui.exe junto al daemon"
            );
            return Err(MambaError::RutaInvalida {
                detalle: format!(
                    "no se encontró mamba-ui.exe en {}",
                    candidato_vecino.display()
                ),
            });
        }
    };

    Command::new(&ruta_ui)
        .spawn()
        .map_err(|source| MambaError::Io {
            contexto: format!("iniciar interfaz {}", ruta_ui.display()),
            source,
        })?;

    info!(ruta = %ruta_ui.display(), "Interfaz mamba-ui.exe iniciada bajo demanda");
    Ok(())
}
