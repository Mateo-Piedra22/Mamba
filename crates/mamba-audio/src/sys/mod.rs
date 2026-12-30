//! Adaptadores nativos Windows Win32/COM/WASAPI/MMCSS/Media Foundation (único ámbito `unsafe`).
//!
//! Cada bloque `unsafe` en estos submódulos documenta explícitamente sus invariantes con `// SAFETY:`
//! y encapsula los recursos nativos en guardas RAII deterministas.

pub mod aac_mft;
pub mod clock;
pub mod devices;
pub mod guards;
pub mod icons;
pub mod loopback;
pub mod sessions;

use windows::Win32::System::SystemInformation::{GetVersionExW, OSVERSIONINFOW};

/// Build mínimo de Windows 10 que soporta `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`.
pub const MIN_PROCESS_LOOPBACK_BUILD: u32 = 20_348;

/// Convierte una cadena Rust a UTF-16 terminada en nulo para llamadas Win32 `*W`.
#[must_use]
pub fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(core::iter::once(0)).collect()
}

/// Detecta si el sistema operativo Windows actual soporta WASAPI Process Loopback por PID
/// (Windows 10 Build 20348+ / Windows 11).
#[must_use]
pub fn soporta_process_loopback() -> bool {
    obtener_build_windows() >= MIN_PROCESS_LOOPBACK_BUILD
}

/// Devuelve el número de build de Windows actual leyendo el registro/API del sistema.
#[must_use]
pub fn obtener_build_windows() -> u32 {
    // Leemos `CurrentBuildNumber` vía `RtlGetVersion` o `GetVersionExW` con fallback seguro.
    // `GetVersionExW` puede reportar 9200 sin manifest; si es < 20348 probamos `ntdll!RtlGetVersion`.
    if let Some(build) = obtener_build_rtl() {
        return build;
    }

    let mut info = OSVERSIONINFOW {
        dwOSVersionInfoSize: u32::try_from(core::mem::size_of::<OSVERSIONINFOW>()).unwrap_or(0),
        ..Default::default()
    };
    // SAFETY: `info.dwOSVersionInfoSize` está inicializado correctamente.
    if unsafe { GetVersionExW(&mut info) }.is_ok() {
        return info.dwBuildNumber;
    }
    0
}

fn obtener_build_rtl() -> Option<u32> {
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::core::{s, w};

    type RtlGetVersionFn = unsafe extern "system" fn(*mut OSVERSIONINFOW) -> i32;

    // SAFETY: `ntdll.dll` siempre está cargada en todo proceso Win32 y `RtlGetVersion`
    // recibe un puntero válido a `OSVERSIONINFOW` inicializado.
    unsafe {
        let ntdll = GetModuleHandleW(w!("ntdll.dll")).ok()?;
        let proc = GetProcAddress(ntdll, s!("RtlGetVersion"))?;
        let func: RtlGetVersionFn = core::mem::transmute(proc);
        let mut info = OSVERSIONINFOW {
            dwOSVersionInfoSize: u32::try_from(core::mem::size_of::<OSVERSIONINFOW>()).ok()?,
            ..Default::default()
        };
        if func(&mut info) == 0 {
            return Some(info.dwBuildNumber);
        }
    }
    None
}
