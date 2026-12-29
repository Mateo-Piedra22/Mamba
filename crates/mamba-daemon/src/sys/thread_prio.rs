//! Utilidades Win32 de prioridad de hilo de captura/encoding y marca temporal local.

use std::sync::atomic::{AtomicU32, Ordering};

use tracing::warn;
use windows::Win32::Foundation::SYSTEMTIME;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};

static SECUENCIA_MARCA: AtomicU32 = AtomicU32::new(0);

/// Eleva la prioridad del hilo actual de captura/codificación a `THREAD_PRIORITY_ABOVE_NORMAL`
/// tal como especifica `docs/05-PROTOCOLS-AND-STANDARDS.md`.
pub fn elevar_hilo_captura() {
    // SAFETY: `GetCurrentThread` devuelve el pseudo-handle siempre válido del hilo actual
    // y `SetThreadPriority` es seguro sobre dicho handle.
    if let Err(err) = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) }
    {
        warn!(error = %err, "No se pudo elevar la prioridad del hilo de captura");
    }
}

/// Devuelve la fecha y hora local actual con milisegundos y secuencia:
/// `YYYYMMDD_HHMMSS_mmm_NNN` para evitar colisiones de nombres en el mismo segundo.
#[must_use]
pub fn marca_temporal_local_compacta() -> String {
    // SAFETY: `GetLocalTime` devuelve un struct `SYSTEMTIME` por valor sin efectos secundarios.
    let st: SYSTEMTIME = unsafe { GetLocalTime() };
    let seq = SECUENCIA_MARCA.fetch_add(1, Ordering::Relaxed) % 1_000;
    format!(
        "{:04}{:02}{:02}_{:02}{:02}{:02}_{:03}_{seq:03}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marcas_temporales_consecutivas_no_colisionan() {
        let a = marca_temporal_local_compacta();
        let b = marca_temporal_local_compacta();
        assert_ne!(a, b);
    }
}
