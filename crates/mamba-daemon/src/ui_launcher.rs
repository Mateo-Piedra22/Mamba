//! Lanzador bajo demanda de `mamba-ui.exe` desde el daemon residente.

use std::path::PathBuf;
use std::process::Command;

use mamba_common::error::MambaError;
use tracing::{debug, info, warn};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
};
use windows::core::PCWSTR;

use crate::sys::to_wide_null;

/// Trae al frente una ventana existente de `Mamba Studio` si ya está abierta.
///
/// Devuelve `true` si encontró y enfocó una instancia previa (evita abrir otra WebView2).
fn enfocar_ventana_ui_existente() -> bool {
    let titulo = to_wide_null("Mamba Studio");
    // SAFETY: `titulo` es UTF-16 terminado en nulo; `FindWindowW` con clase nula busca por título.
    let encontrada = unsafe { FindWindowW(PCWSTR::null(), PCWSTR(titulo.as_ptr())) };
    let Ok(hwnd) = encontrada else {
        return false;
    };
    if hwnd.0.is_null() {
        return false;
    }
    // SAFETY: `hwnd` es una ventana válida de la interfaz; la restauramos y pedimos foco.
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = ShowWindow(hwnd, SW_SHOW);
        if !SetForegroundWindow(hwnd).as_bool() {
            debug!("SetForegroundWindow devolvió falso al enfocar Mamba Studio");
        }
    }
    true
}

/// Busca e inicia `mamba-ui.exe`, o enfoca la ventana existente si ya está abierta.
pub fn abrir_interfaz_ui() -> Result<(), MambaError> {
    if enfocar_ventana_ui_existente() {
        info!("Mamba Studio ya estaba abierta; ventana existente traída al frente");
        return Ok(());
    }

    let ruta_ui = resolver_ruta_ui()?;
    Command::new(&ruta_ui)
        .spawn()
        .map_err(|source| MambaError::Io {
            contexto: format!("iniciar interfaz {}", ruta_ui.display()),
            source,
        })?;

    info!(ruta = %ruta_ui.display(), "Interfaz mamba-ui.exe iniciada bajo demanda");
    Ok(())
}

fn resolver_ruta_ui() -> Result<PathBuf, MambaError> {
    if let Ok(env_path) = std::env::var("MAMBA_UI_PATH") {
        let p = PathBuf::from(env_path);
        if p.is_file() {
            return Ok(p);
        }
    }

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
    if candidato_vecino.is_file() {
        return Ok(candidato_vecino);
    }

    // Fallback de desarrollo: relativo al ejecutable (no al CWD) en target/debug o target/release.
    let mut cursor = Some(carpeta);
    while let Some(dir) = cursor {
        for perfil in ["release", "debug"] {
            let candidato = dir.join("target").join(perfil).join("mamba-ui.exe");
            if candidato.is_file() {
                return Ok(candidato);
            }
        }
        cursor = dir.parent();
    }

    warn!(
        buscado = %candidato_vecino.display(),
        "No se encontró mamba-ui.exe junto al daemon ni en target/release|debug"
    );
    Err(MambaError::RutaInvalida {
        detalle: format!(
            "no se encontró mamba-ui.exe en {} (definí MAMBA_UI_PATH si está en otra carpeta)",
            candidato_vecino.display()
        ),
    })
}

/// Busca la ventana del System Tray del daemon (para `--shutdown` desde el instalador).
#[must_use]
pub fn ventana_tray_daemon() -> Option<HWND> {
    let clase = to_wide_null("MambaDaemonTrayWindowClass");
    let titulo = to_wide_null("Mamba Daemon");
    // SAFETY: Ambas cadenas son UTF-16 terminadas en nulo válidas durante la llamada.
    let res = unsafe { FindWindowW(PCWSTR(clase.as_ptr()), PCWSTR(titulo.as_ptr())) };
    res.ok().filter(|h| !h.0.is_null())
}
