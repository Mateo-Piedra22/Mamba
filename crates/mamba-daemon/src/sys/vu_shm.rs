//! Bloque de memoria compartida Win32 (`CreateFileMappingW` + `MapViewOfFile`) para VU Meters 60 Hz.

use mamba_common::error::MambaError;
use mamba_common::vu::VuSharedBlock;
use tracing::{info, warn};
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows::core::PCWSTR;

use crate::sys::to_wide_null;

/// Guarda RAII que posee el mapping y la vista en memoria del [`VuSharedBlock`].
pub struct VuShmGuard {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    name: String,
}

// SAFETY: El acceso al `VuSharedBlock` mapeado se realiza exclusivamente mediante operaciones
// atómicas (`AtomicU32`/`AtomicU64`) y el ciclo de vida del mapping está protegido por `VuShmGuard`.
unsafe impl Send for VuShmGuard {}
// SAFETY: Todas las lecturas/escrituras sobre `VuSharedBlock` son atómicas y thread-safe.
unsafe impl Sync for VuShmGuard {}

impl VuShmGuard {
    /// Crea y mapea el bloque de memoria compartida VU inicializado con cabecera válida.
    pub fn crear(name: &str) -> Result<Self, MambaError> {
        let size = core::mem::size_of::<VuSharedBlock>();
        let size_u32 = u32::try_from(size).map_err(|_| MambaError::Ipc {
            detalle: "tamaño de VuSharedBlock fuera de rango u32".to_owned(),
        })?;

        let wide = to_wide_null(name);
        // SAFETY: `INVALID_HANDLE_VALUE` solicita memoria respaldada por el archivo de paginación.
        // `wide` es una cadena UTF-16 válida terminada en nulo.
        let handle = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                size_u32,
                PCWSTR(wide.as_ptr()),
            )
        }
        .map_err(|e| MambaError::Ipc {
            detalle: format!("no se pudo crear Shared Memory VU '{name}': {e}"),
        })?;

        // SAFETY: `handle` es un mapping válido de al menos `size` bytes con permiso lectura/escritura.
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, size) };
        if view.Value.is_null() {
            // SAFETY: Cerramos el handle al abortar por fallo de mapeo.
            if let Err(err) = unsafe { CloseHandle(handle) } {
                warn!(error = %err, "Error cerrando handle de VuShm tras fallo de MapViewOfFile");
            }
            return Err(MambaError::Ipc {
                detalle: format!("no se pudo mapear Shared Memory VU '{name}'"),
            });
        }

        // SAFETY: `view.Value` apunta a una región mapeada válida, alineada a página (4096 B)
        // y de tamaño `size_of::<VuSharedBlock>()`. Escribimos la estructura inicial vacía una sola vez.
        unsafe {
            let ptr = view.Value.cast::<VuSharedBlock>();
            ptr.write(VuSharedBlock::nuevo_vacio());
        }

        info!(
            nombre = name,
            bytes = size,
            "Bloque Shared Memory VU inicializado"
        );
        Ok(Self {
            handle,
            view,
            name: name.to_owned(),
        })
    }

    /// Devuelve referencia inmutable al bloque compartido para operaciones atómicas.
    #[must_use]
    pub fn bloque(&self) -> &VuSharedBlock {
        // SAFETY: `self.view.Value` permanece mapeado e inicializado mientras `self` exista.
        unsafe { &*(self.view.Value.cast::<VuSharedBlock>()) }
    }

    /// Nombre Win32 del bloque compartido.
    #[must_use]
    pub fn nombre(&self) -> &str {
        &self.name
    }
}

impl mamba_audio::VuSharedSink for VuShmGuard {
    fn bloque_vu(&self) -> &VuSharedBlock {
        self.bloque()
    }
}

impl Drop for VuShmGuard {
    fn drop(&mut self) {
        if !self.view.Value.is_null() {
            // SAFETY: `self.view` fue devuelto por `MapViewOfFile` y se desmapea una única vez.
            if let Err(err) = unsafe { UnmapViewOfFile(self.view) } {
                warn!(nombre = %self.name, error = %err, "Error desmapeando Shared Memory VU");
            }
        }
        if !self.handle.is_invalid() {
            // SAFETY: `self.handle` fue creado por `CreateFileMappingW` y se cierra una única vez.
            if let Err(err) = unsafe { CloseHandle(self.handle) } {
                warn!(nombre = %self.name, error = %err, "Error cerrando handle de Shared Memory VU");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crea_y_verifica_cabecera_de_vu_shared_memory() {
        let name = format!(r"Local\MambaVuShmTest_{}", std::process::id());
        let shm = VuShmGuard::crear(&name);
        assert!(shm.is_ok());
        if let Ok(guard) = shm {
            assert!(guard.bloque().cabecera_valida());
            assert_eq!(guard.nombre(), name);
        }
    }
}
