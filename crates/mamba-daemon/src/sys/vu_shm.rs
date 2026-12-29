//! Bloque de memoria compartida Win32 (`CreateFileMappingW` + `MapViewOfFile`) para VU Meters 60 Hz.

use mamba_common::constants::{VU_SHM_MAGIC, VU_SHM_VERSION};
use mamba_common::error::MambaError;
use mamba_common::vu::VuSharedBlock;
use tracing::{info, warn};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows::core::PCWSTR;

use crate::sys::{crear_security_attributes_usuario, liberar_security_descriptor, to_wide_null};

// Garantías de layout del bloque compartido entre procesos (x64).
const _: () = assert!(core::mem::size_of::<VuSharedBlock>() < 2048);
const _: () = assert!(core::mem::align_of::<VuSharedBlock>() == 8);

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
    ///
    /// Rechaza mappings preexistentes (`ERROR_ALREADY_EXISTS`) para evitar squatting de nombre,
    /// y aplica una DACL restringida al SID del usuario actual.
    pub fn crear(name: &str) -> Result<Self, MambaError> {
        let size = core::mem::size_of::<VuSharedBlock>();
        let size_u32 = u32::try_from(size).map_err(|_| MambaError::Ipc {
            detalle: "tamaño de VuSharedBlock fuera de rango u32".to_owned(),
        })?;

        let sid = crate::sys::sid::obtener_sid_string_actual().ok();
        let mut descriptor_ptr: *mut core::ffi::c_void = core::ptr::null_mut();
        let mut attrs = None;
        if let Some(sid) = sid.as_deref() {
            match crear_security_attributes_usuario(sid) {
                Ok((sa, ptr)) => {
                    descriptor_ptr = ptr;
                    attrs = Some(sa);
                }
                Err(err) => {
                    warn!(error = %err, "No se pudo construir DACL del usuario para Shared Memory VU");
                }
            }
        }
        let attrs_ptr = attrs
            .as_ref()
            .map_or(core::ptr::null(), |sa| (&raw const *sa).cast());

        let wide = to_wide_null(name);
        // SAFETY: `INVALID_HANDLE_VALUE` solicita memoria respaldada por el archivo de paginación.
        // `wide` es una cadena UTF-16 válida terminada en nulo y `attrs_ptr` es válido o nulo.
        let handle_res = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                Some(attrs_ptr),
                PAGE_READWRITE,
                0,
                size_u32,
                PCWSTR(wide.as_ptr()),
            )
        };
        liberar_security_descriptor(descriptor_ptr);
        let handle = handle_res.map_err(|e| MambaError::Ipc {
            detalle: format!("no se pudo crear Shared Memory VU '{name}': {e}"),
        })?;

        // SAFETY: `GetLastError` se consulta inmediatamente tras `CreateFileMappingW`.
        let ultimo_error = unsafe { GetLastError() };
        if ultimo_error == ERROR_ALREADY_EXISTS {
            // SAFETY: Cerramos el handle abierto sobre el mapping ajeno antes de rechazarlo.
            let _ = unsafe { CloseHandle(handle) };
            return Err(MambaError::Ipc {
                detalle: format!(
                    "ya existe un bloque Shared Memory VU '{name}' (posible squatting); cerrando por seguridad"
                ),
            });
        }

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

        // Inicialización atómica: primero ceros, luego campos y finalmente magic/versión.
        // SAFETY: `view.Value` apunta a una región mapeada válida de `size` bytes alineada a página.
        unsafe {
            let ptr = view.Value.cast::<VuSharedBlock>();
            ptr.write(VuSharedBlock::nuevo_vacio());
            core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
            let bloque = &*ptr;
            core::ptr::write_volatile((&raw const bloque.magic).cast_mut(), VU_SHM_MAGIC);
            core::ptr::write_volatile((&raw const bloque.version).cast_mut(), VU_SHM_VERSION);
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

            // Un segundo intento sobre el mismo nombre debe rechazarse (anti-squatting).
            let segundo = VuShmGuard::crear(&name);
            assert!(segundo.is_err());
        }
    }
}
