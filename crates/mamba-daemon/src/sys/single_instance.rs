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

/// Guarda RAII para el Win32 Named Mutex de instancia única.
pub struct SingleInstanceMutexGuard {
    handle: HANDLE,
}

impl SingleInstanceMutexGuard {
    /// Adquiere el mutex de instancia única con ámbito global y sufijo de SID de usuario,
    /// de modo que dos sesiones Windows del mismo usuario no ejecuten dos daemons.
    pub fn adquirir() -> Result<Self, MambaError> {
        let hash_sid = crate::sys::sid::obtener_sid_hash_actual().unwrap_or_else(|err| {
            warn!(error = %err, "No se pudo obtener el hash de SID; usando sufijo genérico");
            "default".to_owned()
        });
        let base = SINGLE_INSTANCE_MUTEX_NAME
            .rsplit('\\')
            .next()
            .unwrap_or(SINGLE_INSTANCE_MUTEX_NAME);
        let nombre = format!("Global\\{base}-{hash_sid}");
        Self::adquirir_con_nombre(&nombre)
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
    contenido: String,
}

impl LockFileGuard {
    /// Escribe la información de sesión en `mamba.lock` de forma atómica y la elimina
    /// al cerrarse el daemon sólo si el archivo sigue siendo el propio.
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

        let tmp = path.with_extension("lock.tmp");
        std::fs::write(&tmp, &json).map_err(|source| MambaError::Io {
            contexto: format!("escribir archivo temporal lock {}", tmp.display()),
            source,
        })?;
        if let Err(source) = std::fs::rename(&tmp, path) {
            // Reintento con reemplazo explícito si el destino existía (Windows).
            if path.exists() {
                let _ = std::fs::remove_file(path);
            }
            std::fs::rename(&tmp, path).map_err(|source2| MambaError::Io {
                contexto: format!(
                    "mover mamba.lock atómico a {} (error previo: {source})",
                    path.display()
                ),
                source: source2,
            })?;
        }

        Ok(Self {
            path: path.to_path_buf(),
            contenido: json,
        })
    }
}

impl Drop for LockFileGuard {
    fn drop(&mut self) {
        let actual = std::fs::read_to_string(&self.path);
        match actual {
            Ok(contenido) if contenido == self.contenido => {
                if let Err(err) = std::fs::remove_file(&self.path) {
                    warn!(ruta = %self.path.display(), error = %err, "No se pudo eliminar mamba.lock al salir");
                }
            }
            Ok(_) => {
                info!(
                    ruta = %self.path.display(),
                    "mamba.lock fue reemplazado por otro proceso; no se elimina al salir"
                );
            }
            Err(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mamba_common::constants::IPC_PROTOCOL_VERSION;
    use mamba_common::types::Pid;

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

    #[test]
    fn lock_huerfano_se_reemplaza_y_no_se_borra_ajeno() {
        let base = std::env::temp_dir().join(format!("mamba_lock_test_{}", std::process::id()));
        let path = base.join("mamba.lock");
        let _ = std::fs::remove_dir_all(&base);
        let sesion = DaemonSessionInfo {
            pid: Pid(std::process::id()),
            protocol_version: IPC_PROTOCOL_VERSION,
            pipe_name: r"\\.\pipe\mamba-control-v1-test".to_owned(),
            vu_shm_name: r"Local\MambaVuShmV1-test".to_owned(),
        };
        // Lock huérfano de un daemon anterior
        assert!(std::fs::create_dir_all(&base).is_ok());
        assert!(std::fs::write(&path, "{\"pid\":999999}").is_ok());

        let guard = LockFileGuard::crear(&path, &sesion);
        assert!(guard.is_ok());
        if let Ok(guard) = guard {
            let actual = std::fs::read_to_string(&path);
            assert!(actual.is_ok());
            // Otro proceso reemplaza el lock: al soltar el guard NO debe borrarlo.
            assert!(std::fs::write(&path, "{\"pid\":123}").is_ok());
            drop(guard);
            assert!(path.exists());
        }

        // Caso normal: se elimina el lock propio
        if let Ok(guard) = LockFileGuard::crear(&path, &sesion) {
            drop(guard);
            assert!(!path.exists());
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
