//! Utilidades Win32 de prioridad de hilo de captura/encoding y marca temporal local.

use windows::Win32::Foundation::SYSTEMTIME;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};

/// Eleva la prioridad del hilo actual de captura/codificación a `THREAD_PRIORITY_ABOVE_NORMAL`
/// tal como especifica `docs/05-PROTOCOLS-AND-STANDARDS.md`.
pub fn elevar_hilo_captura() {
    // SAFETY: `GetCurrentThread` devuelve el pseudo-handle siempre válido del hilo actual
    // y `SetThreadPriority` es seguro sobre dicho handle.
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
}

/// Devuelve la fecha y hora local actual formateada como `YYYYMMDD_HHMMSS` para nombres de archivo.
#[must_use]
pub fn marca_temporal_local_compacta() -> String {
    // SAFETY: `GetLocalTime` devuelve un struct `SYSTEMTIME` por valor sin efectos secundarios.
    let st: SYSTEMTIME = unsafe { GetLocalTime() };
    format!(
        "{:04}{:02}{:02}_{:02}{:02}{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    )
}
