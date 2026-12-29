//! Guardas RAII Win32/COM/MMCSS/Media Foundation para el motor de audio.
//!
//! Garantizan liberación determinista de recursos nativos (`CoUninitialize`,
//! `AvRevertMmThreadCharacteristics`, `CloseHandle`, `MFShutdown`, `CoTaskMemFree`)
//! incluso ante retornos tempranos con `?`.

use std::sync::OnceLock;

use mamba_common::error::MambaError;
use windows::Win32::Foundation::{CloseHandle, HANDLE, RPC_E_CHANGED_MODE};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaBuffer, MF_VERSION, MFSTARTUP_NOSOCKET, MFStartup,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
};
use windows::core::w;

/// Guarda RAII para inicialización COM en modo multihilo (`COINIT_MULTITHREADED`).
pub struct AudioComGuard {
    debe_desinicializar: bool,
}

impl AudioComGuard {
    /// Inicializa COM MTA en el hilo actual; rechaza hilos ya inicializados en STA.
    pub fn inicializar() -> Result<Self, MambaError> {
        // SAFETY: `CoInitializeEx` en modo MTA es seguro por hilo y balanceado en `Drop`.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                debe_desinicializar: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Err(MambaError::Audio {
                detalle: "CoInitializeEx RPC_E_CHANGED_MODE: el hilo de audio ya está inicializado en STA; se requiere apartamento MTA".to_owned(),
            })
        } else {
            Err(MambaError::Audio {
                detalle: format!("CoInitializeEx falló en el hilo de audio: {hr:?}"),
            })
        }
    }
}

impl Drop for AudioComGuard {
    fn drop(&mut self) {
        if self.debe_desinicializar {
            // SAFETY: balancea exactamente la llamada previa exitosa a `CoInitializeEx`.
            unsafe { CoUninitialize() };
        }
    }
}

/// Guarda RAII que eleva el hilo actual a prioridad MMCSS `"Pro Audio"` (baja latencia, sin cortes).
pub struct MmcssGuard {
    handle: HANDLE,
}

impl MmcssGuard {
    /// Registra el hilo actual en el Multimedia Class Scheduler Service bajo `"Pro Audio"`.
    pub fn entrar_pro_audio() -> Result<Self, MambaError> {
        let mut task_index = 0u32;
        // SAFETY: `w!("Pro Audio")` es un literal UTF-16 válido terminado en nulo y `task_index` es válido en pila.
        let handle = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index) }
            .map_err(|e| MambaError::Audio {
                detalle: format!("AvSetMmThreadCharacteristicsW('Pro Audio') falló: {e}"),
            })?;
        Ok(Self { handle })
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            // SAFETY: `self.handle` fue retornado por `AvSetMmThreadCharacteristicsW` y se revierte una única vez.
            let _ = unsafe { AvRevertMmThreadCharacteristics(self.handle) };
        }
    }
}

/// Guarda RAII para cualquier [`HANDLE`] Win32 (eventos, snapshots de procesos, procesos abiertos).
pub struct Win32HandleGuard(pub HANDLE);

impl Win32HandleGuard {
    /// Devuelve el handle interno sin transferir propiedad.
    #[must_use]
    pub const fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for Win32HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` es un handle Win32 válido propiedad exclusiva de este guard.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// Resultado único de `MFStartup` para todo el proceso (evita `MFShutdown` por encoder).
static MF_INICIALIZADO: OnceLock<Result<(), String>> = OnceLock::new();

/// Guarda RAII para sesión de Media Foundation compartida por todos los codificadores AAC-LC.
pub struct MfAudioGuard;

impl MfAudioGuard {
    /// Inicia Media Foundation sin Winsock (`MFSTARTUP_NOSOCKET`) una única vez por proceso.
    pub fn iniciar() -> Result<Self, MambaError> {
        let resultado = MF_INICIALIZADO.get_or_init(|| {
            // SAFETY: `MFStartup` se invoca una sola vez y permanece activo durante todo el proceso.
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
                .map_err(|e| format!("MFStartup falló al inicializar codificador de audio: {e}"))
        });
        resultado.as_ref().map_err(|detalle| MambaError::Audio {
            detalle: detalle.clone(),
        })?;
        Ok(Self)
    }
}

impl Drop for MfAudioGuard {
    fn drop(&mut self) {
        // La sesión Media Foundation es global del proceso: no se hace `MFShutdown` por pista.
    }
}

/// Guarda RAII para bloquear un [`IMFMediaBuffer`] de Media Foundation durante lectura/escritura.
pub struct MfAudioBufferLock<'a> {
    buffer: &'a IMFMediaBuffer,
    ptr: *mut u8,
    max_len: usize,
    current_len: usize,
}

impl<'a> MfAudioBufferLock<'a> {
    /// Bloquea el buffer COM y garantiza su `Unlock()` al salir de ámbito.
    pub fn bloquear(buffer: &'a IMFMediaBuffer) -> Result<Self, MambaError> {
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut max_len = 0u32;
        let mut current_len = 0u32;
        // SAFETY: `buffer` es una interfaz COM válida y los punteros locales viven en pila.
        unsafe { buffer.Lock(&mut ptr, Some(&mut max_len), Some(&mut current_len)) }.map_err(
            |e| MambaError::Audio {
                detalle: format!("IMFMediaBuffer::Lock falló en codificador AAC: {e}"),
            },
        )?;
        Ok(Self {
            buffer,
            ptr,
            max_len: max_len as usize,
            current_len: current_len as usize,
        })
    }

    /// Vista de solo lectura de los bytes actualmente válidos.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        if self.ptr.is_null() || self.current_len == 0 {
            return &[];
        }
        // SAFETY: `self.ptr` está bloqueado durante el lifetime de `self` con longitud `current_len`.
        unsafe { std::slice::from_raw_parts(self.ptr, self.current_len) }
    }

    /// Vista mutable de toda la capacidad del buffer para escribir PCM16.
    pub fn as_mut_capacity_slice(&mut self) -> Result<&mut [u8], MambaError> {
        if self.ptr.is_null() || self.max_len == 0 {
            return Err(MambaError::Audio {
                detalle: "IMFMediaBuffer::Lock devolvió puntero nulo o capacidad 0".to_owned(),
            });
        }
        // SAFETY: `self.ptr` está bloqueado de forma exclusiva con capacidad `max_len`.
        Ok(unsafe { std::slice::from_raw_parts_mut(self.ptr, self.max_len) })
    }
}

impl Drop for MfAudioBufferLock<'_> {
    fn drop(&mut self) {
        // SAFETY: balancea exactamente el `Lock` de `bloquear`.
        let _ = unsafe { self.buffer.Unlock() };
    }
}

/// Guarda RAII que libera un arreglo de [`IMFActivate`] asignado por `MFTEnumEx`.
pub struct AudioActivateArrayGuard {
    ptr: *mut Option<IMFActivate>,
    count: usize,
}

impl AudioActivateArrayGuard {
    /// Adquiere propiedad del arreglo devuelto por `MFTEnumEx`.
    #[must_use]
    pub const fn desde_raw(ptr: *mut Option<IMFActivate>, count: usize) -> Self {
        Self { ptr, count }
    }

    /// Clona todas las interfaces COM válidas del arreglo.
    #[must_use]
    pub fn clonar_activadores(&self) -> Vec<IMFActivate> {
        if self.ptr.is_null() || self.count == 0 {
            return Vec::new();
        }
        // SAFETY: `self.ptr` apunta a `self.count` entradas válidas entregadas por `MFTEnumEx`.
        let slice = unsafe { std::slice::from_raw_parts(self.ptr, self.count) };
        slice.iter().flatten().cloned().collect()
    }
}

impl Drop for AudioActivateArrayGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: liberamos cada interfaz COM y luego el bloque COM con `CoTaskMemFree`.
            unsafe {
                let slice = std::slice::from_raw_parts_mut(self.ptr, self.count);
                for slot in slice {
                    let _ = slot.take();
                }
                CoTaskMemFree(Some(self.ptr.cast()));
            }
        }
    }
}
