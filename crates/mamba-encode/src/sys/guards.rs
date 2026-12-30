//! Guardas RAII para recursos COM y Media Foundation (`ComGuard`, `MfGuard`, `MfBufferLockGuard`).

use mamba_common::error::MambaError;
use tracing::warn;
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaBuffer, MF_VERSION, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};

/// Guarda RAII para inicialización COM en modo multihilo (`COINIT_MULTITHREADED`).
pub struct ComGuard {
    debe_desinicializar: bool,
}

impl ComGuard {
    /// Inicializa COM en el hilo actual aceptando `RPC_E_CHANGED_MODE` si ya estaba activo.
    pub fn inicializar() -> Result<Self, MambaError> {
        // SAFETY: `CoInitializeEx` en modo MTA es seguro y balanceado por `Drop`.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                debe_desinicializar: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                debe_desinicializar: false,
            })
        } else {
            Err(MambaError::Encoder {
                detalle: format!("CoInitializeEx falló en el hilo del codificador: {hr:?}"),
            })
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.debe_desinicializar {
            // SAFETY: balancea una llamada previa exitosa a `CoInitializeEx`.
            unsafe { CoUninitialize() };
        }
    }
}

/// Guarda RAII para la sesión de Media Foundation (`MFStartup` / `MFShutdown`).
pub struct MfGuard;

impl MfGuard {
    /// Inicializa Media Foundation sin inicializar Winsock (`MFSTARTUP_NOSOCKET`).
    pub fn iniciar() -> Result<Self, MambaError> {
        // SAFETY: `MFStartup` es thread-safe y lleva contador de referencias interno balanceado por `MFShutdown`.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.map_err(|e| MambaError::Encoder {
            detalle: format!("MFStartup falló al iniciar Media Foundation: {e}"),
        })?;
        Ok(Self)
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        // SAFETY: balancea exactamente la llamada previa a `MFStartup`.
        if let Err(err) = unsafe { MFShutdown() } {
            warn!(error = %err, "MFShutdown falló al liberar Media Foundation");
        }
    }
}

/// Guarda RAII que bloquea un [`IMFMediaBuffer`] y garantiza su `Unlock()` al salir del ámbito.
pub struct MfBufferLockGuard<'a> {
    buffer: &'a IMFMediaBuffer,
    ptr: *mut u8,
    max_len: usize,
    current_len: usize,
}

impl<'a> MfBufferLockGuard<'a> {
    /// Bloquea el buffer de Media Foundation para leer/escribir sus bytes.
    pub fn bloquear(buffer: &'a IMFMediaBuffer) -> Result<Self, MambaError> {
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut max_len = 0u32;
        let mut current_len = 0u32;
        // SAFETY: `buffer` es una interfaz COM válida y los punteros locales son válidos en pila.
        unsafe { buffer.Lock(&mut ptr, Some(&mut max_len), Some(&mut current_len)) }.map_err(
            |e| MambaError::Encoder {
                detalle: format!("error bloqueando IMFMediaBuffer de salida: {e}"),
            },
        )?;
        Ok(Self {
            buffer,
            ptr,
            max_len: max_len as usize,
            current_len: current_len as usize,
        })
    }

    /// Vista de solo lectura de los bytes válidos del paquete codificado.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        if self.ptr.is_null() || self.current_len == 0 {
            return &[];
        }
        // SAFETY: el buffer está bloqueado mientras viva `self` y `current_len` fue entregado por MF.
        unsafe { std::slice::from_raw_parts(self.ptr, self.current_len) }
    }

    /// Vista mutable de toda la capacidad reservada del buffer (para escribir PCM de entrada).
    pub fn as_mut_slice(&mut self) -> Result<&mut [u8], MambaError> {
        if self.ptr.is_null() || self.max_len == 0 {
            return Err(MambaError::Encoder {
                detalle: "IMFMediaBuffer::Lock devolvió puntero nulo o capacidad 0".to_owned(),
            });
        }
        // SAFETY: el buffer está bloqueado en exclusiva con capacidad `max_len` mientras viva `self`.
        Ok(unsafe { std::slice::from_raw_parts_mut(self.ptr, self.max_len) })
    }
}

impl Drop for MfBufferLockGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: balancea exactamente el `Lock` ejecutado en `bloquear`.
        if let Err(err) = unsafe { self.buffer.Unlock() } {
            warn!(error = %err, "IMFMediaBuffer::Unlock falló al liberar buffer de salida");
        }
    }
}

/// Guarda RAII para liberar el arreglo de [`IMFActivate`] asignado por `MFTEnumEx` con `CoTaskMemFree`.
pub struct ActivateArrayGuard {
    ptr: *mut Option<IMFActivate>,
    count: usize,
}

impl ActivateArrayGuard {
    /// Toma propiedad del puntero devuelto por `MFTEnumEx`.
    #[must_use]
    pub const fn desde_raw(ptr: *mut Option<IMFActivate>, count: usize) -> Self {
        Self { ptr, count }
    }

    /// Extrae todos los activadores válidos en un `Vec<IMFActivate>` clonando sus referencias COM.
    #[must_use]
    pub fn clonar_activadores(&self) -> Vec<IMFActivate> {
        if self.ptr.is_null() || self.count == 0 {
            return Vec::new();
        }
        // SAFETY: `self.ptr` apunta a `self.count` entradas inicializadas por `MFTEnumEx`.
        let slice = unsafe { std::slice::from_raw_parts(self.ptr, self.count) };
        slice.iter().flatten().cloned().collect()
    }
}

impl Drop for ActivateArrayGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: primero soltamos cada interfaz COM del arreglo y luego liberamos la memoria COM.
            unsafe {
                let slice = std::slice::from_raw_parts_mut(self.ptr, self.count);
                for slot in slice {
                    drop(slot.take());
                }
                CoTaskMemFree(Some(self.ptr.cast()));
            }
        }
    }
}
