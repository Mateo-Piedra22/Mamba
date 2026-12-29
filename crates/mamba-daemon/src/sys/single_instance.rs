//! Garantía de instancia única de `mamba-daemon` vía Mutex Win32 + `mamba.lock`.

use std::path::{Path, PathBuf};

use mamba_common::constants::SINGLE_INSTANCE_MUTEX_NAME;
use mamba_common::error::MambaError;
use mamba_common::ipc::DaemonSessionInfo;
use tracing::{info, warn};
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex};
use windows::core::PCWSTR;

use crate::sys::to_wide_null;

/// Guarda RAII para el Win32 Named Mutex (`Local\MambaDaemonSingleInstance`).
pub struct SingleInstanceMutexGuard {
    handle: HANDLE,
}

impl SingleInstanceMutexGuard {
    /// Adquiere el mutex global de sesión de usuario; falla si otro daemon ya está corriendo.
    pub fn adquirir() -> Result<Self, MambaError> {
        Self::adquirir_con_nombre(SINGLE_INSTANCE_MUTEX_NAME)
    }

    /// Adquiere un mutex Win32 con nombre explícito (útil para tests aislados).
    pub fn adquirir_con_nombre(nombre: &str) -> Result<Self, MambaError> {
        let wide = to_wide_null(nombre);
        // SAFETY: `wide` es un buffer UTF-16 válido terminado en nulo que vive durante la llamada.
        // `CreateMutexW` recibe puntero de atributos nulo (seguridad por defecto del usuario).
        let handle = unsafe { CreateMutexW(None, true, PCWSTR(wide.as_ptr())) }.map_err(|e| {
            MambaError::InstanciaDuplicada {
                detalle: format!("no se pudo crear el mutex de instancia única '{nombre}': {e}"),
            }
        })?;

        // SAFETY: `GetLastError` es seguro en el mismo hilo inmediatamente tras `CreateMutexW`.
        let ultimo_error = unsafe { GetLastError() };
        if ultimo_error == ERROR_ALREADY_EXISTS {
            // SAFETY: `handle` es un handle válido retornado por `CreateMutexW` que cerramos aquí.
            if let Err(err) = unsafe { CloseHandle(handle) } {
                warn!(error = %err, "Error cerrando handle duplicado de mutex");
            }
            return Err(MambaError::InstanciaDuplicada {
                detalle: format!("mutex '{nombre}' ya tomado por otra instancia activa"),
            });
        }

        info!(mutex = nombre, "Mutex de instancia única adquirido");
        Ok(Self { handle })
    }
}

impl Drop for SingleInstanceMutexGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            // SAFETY: `self.handle` fue creado con propiedad inicial por este hilo/proceso
            // y se libera exactamente una vez al destruir el guard.
            if let Err(err) = unsafe { ReleaseMutex(self.handle) } {
                warn!(error = %err, "Error liberando mutex de instancia única");
            }
            // SAFETY: `self.handle` es válido y no volverá a utilizarse tras `Drop`.
            if let Err(err) = unsafe { CloseHandle(self.handle) } {
                warn!(error = %err, "Error cerrando handle del mutex de instancia única");
            }
        }
    }
}

/// Guarda RAII para el archivo `mamba.lock` con metadatos de la sesión IPC activa.
pub struct LockFileGuard {
    path: PathBuf,
}

impl LockFileGuard {
    /// Escribe la información de sesión en `mamba.lock` y la elimina al cerrarse el daemon.
    pub fn crear(path: &Path, session: &DaemonSessionInfo) -> Result<Self, MambaError> {
        session.validar()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| MambaError::Io {
                contexto: format!("crear carpeta para {}", path.display()),
                source,
            })?;
        }

        let json =
            serde_json::to_string_pretty(session).map_err(|e| MambaError::Serializacion {
                detalle: format!("no se pudo serializar mamba.lock: {e}"),
            })?;

        std::fs::write(path, json).map_err(|source| MambaError::Io {
            contexto: format!("escribir archivo lock {}", path.display()),
            source,
        })?;

        Ok(Self {
            path: path.to_path_buf(),
        })
    }
}

impl Drop for LockFileGuard {
    fn drop(&mut self) {
        if self.path.exists()
            && let Err(err) = std::fs::remove_file(&self.path)
        {
            warn!(ruta = %self.path.display(), error = %err, "No se pudo eliminar mamba.lock al salir");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segunda_adquisicion_del_mismo_mutex_falla_como_instancia_duplicada() {
        let nombre = format!(r"Local\MambaTestSingleInstance_{}", std::process::id());
        let primero = SingleInstanceMutexGuard::adquirir_con_nombre(&nombre);
        assert!(primero.is_ok());

        let segundo = SingleInstanceMutexGuard::adquirir_con_nombre(&nombre);
        assert!(matches!(
            segundo,
            Err(MambaError::InstanciaDuplicada { .. })
        ));

        drop(primero);

        let tercero = SingleInstanceMutexGuard::adquirir_con_nombre(&nombre);
        assert!(tercero.is_ok());
    }
}
