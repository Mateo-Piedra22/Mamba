//! Enumerador nativo Win32 de monitores físicos y ventanas capturables (incluyendo FiveM).
//!
//! Filtra ventanas ocultas, minimizadas, cloaked (`DWMWA_CLOAKED`) o sin tamaño real.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::Path;
use std::sync::Once;

use mamba_common::error::MambaError;
use mamba_common::media::{CaptureTarget, CaptureTargetKind};
use tracing::{debug, warn};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput6};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW,
    MonitorFromWindow,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetClassNameW, GetWindowLongW, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, MONITORINFOF_PRIMARY,
    WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, Interface, PWSTR};

static DPI_AWARENESS: Once = Once::new();

/// Activa DPI awareness por monitor v2 una sola vez por proceso (necesario para que
/// coordenadas Win32 coincidan con píxeles físicos de WGC/DXGI).
pub fn activar_dpi_awareness() {
    DPI_AWARENESS.call_once(|| {
        // SAFETY: `SetProcessDpiAwarenessContext` sólo debe llamarse una vez y antes de UI.
        match unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) } {
            Ok(()) => debug!("DPI awareness activado (PER_MONITOR_AWARE_V2)"),
            Err(err) => debug!(error = %err, "DPI awareness ya configurado por el proceso"),
        }
    });
}

use crate::TargetEnumerator;

/// Guarda RAII para handles de proceso Win32 (`CloseHandle` determinista en `Drop`).
struct ProcessHandleGuard(HANDLE);

impl Drop for ProcessHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: el handle fue abierto por `OpenProcess` y pertenece en exclusiva a esta guarda.
            if let Err(err) = unsafe { CloseHandle(self.0) } {
                warn!(error = %err, "No se pudo cerrar handle de proceso Win32");
            }
        }
    }
}

/// Determina si el `HMONITOR` indicado está en un espacio de color HDR (no SDR Rec.709 gamma 2.2)
/// consultando `IDXGIOutput6::GetDesc1`. Ante cualquier error se asume SDR (degradación segura).
pub fn monitor_es_hdr(hmonitor: HMONITOR) -> bool {
    if hmonitor.is_invalid() {
        return false;
    }
    // SAFETY: `CreateDXGIFactory1` crea una fábrica DXGI válida sin efectos sobre el sistema.
    let Ok(factory): Result<IDXGIFactory1, _> = (unsafe { CreateDXGIFactory1() }) else {
        return false;
    };
    for adapter_idx in 0..64u32 {
        // SAFETY: enumera adaptadores hasta `DXGI_ERROR_NOT_FOUND`.
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(adapter_idx) }) else {
            break;
        };
        let mut out_idx = 0u32;
        loop {
            // SAFETY: enumera salidas del adaptador hasta `DXGI_ERROR_NOT_FOUND`.
            let Ok(output) = (unsafe { adapter.EnumOutputs(out_idx) }) else {
                break;
            };
            out_idx = out_idx.saturating_add(1);
            // SAFETY: lectura de metadatos de la salida DXGI.
            let Ok(desc) = (unsafe { output.GetDesc() }) else {
                continue;
            };
            if desc.Monitor != hmonitor {
                continue;
            }
            if let Ok(output6) = output.cast::<IDXGIOutput6>() {
                // SAFETY: `GetDesc1` devuelve el `ColorSpace` real del monitor en DXGI 1.6.
                if let Ok(desc1) = unsafe { output6.GetDesc1() } {
                    return desc1.ColorSpace != DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
                }
            }
            return false;
        }
    }
    false
}

/// Indica si el objetivo de captura (monitor o ventana) corresponde a un monitor HDR real.
pub fn objetivo_es_hdr(target: &CaptureTarget) -> bool {
    match target.kind {
        CaptureTargetKind::Monitor => monitor_es_hdr(HMONITOR(
            target.handle_raw as usize as *mut core::ffi::c_void,
        )),
        CaptureTargetKind::Window => {
            let hwnd = HWND(target.handle_raw as usize as *mut core::ffi::c_void);
            // SAFETY: obtiene el `HMONITOR` más cercano para un `HWND` válido o nulo.
            let hm = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
            monitor_es_hdr(hm)
        }
    }
}

/// Enumerador real de Windows que implementa [`TargetEnumerator`].
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsTargetEnumerator;

impl TargetEnumerator for WindowsTargetEnumerator {
    fn listar_objetivos(&self) -> Result<(Vec<CaptureTarget>, Vec<CaptureTarget>), MambaError> {
        activar_dpi_awareness();
        let monitors = listar_monitores_win32()?;
        let windows = listar_ventanas_win32()?;
        Ok((monitors, windows))
    }
}

/// Enumera los monitores físicos activos en Windows.
pub fn listar_monitores_win32() -> Result<Vec<CaptureTarget>, MambaError> {
    activar_dpi_awareness();
    let mut monitors: Vec<CaptureTarget> = Vec::new();
    let ptr = &mut monitors as *mut Vec<CaptureTarget>;

    // SAFETY: `EnumDisplayMonitors` invoca el callback de forma síncrona en este mismo hilo
    // antes de retornar, por lo que `ptr` permanece válido durante toda la enumeración.
    let ok =
        unsafe { EnumDisplayMonitors(None, None, Some(monitor_enum_cb), LPARAM(ptr as isize)) };
    if !ok.as_bool() {
        return Err(MambaError::Captura {
            detalle: "no se pudieron enumerar los monitores con EnumDisplayMonitors".to_owned(),
        });
    }

    // Ordenamos el monitor principal primero para UX clara
    monitors.sort_by_key(|m| !m.is_primary);
    for (idx, m) in monitors.iter_mut().enumerate() {
        m.id = format!("monitor:{idx}");
    }
    Ok(monitors)
}

unsafe extern "system" fn monitor_enum_cb(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _lprect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let list_ptr = lparam.0 as *mut Vec<CaptureTarget>;
    if list_ptr.is_null() {
        return BOOL(0);
    }

    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = u32::try_from(std::mem::size_of::<MONITORINFOEXW>()).unwrap_or(0);

    // SAFETY: `info` está inicializado con su tamaño exacto `cbSize` requerido por Win32.
    let ok = unsafe {
        GetMonitorInfoW(
            hmonitor,
            &mut info.monitorInfo as *mut windows::Win32::Graphics::Gdi::MONITORINFO,
        )
    };
    if !ok.as_bool() {
        return BOOL(1);
    }

    let rc = info.monitorInfo.rcMonitor;
    let width = u32::try_from(rc.right.saturating_sub(rc.left)).unwrap_or(0);
    let height = u32::try_from(rc.bottom.saturating_sub(rc.top)).unwrap_or(0);
    if width == 0 || height == 0 {
        return BOOL(1);
    }

    let is_primary = (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;
    let device_len = info
        .szDevice
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.szDevice.len());
    let device_name = OsString::from_wide(&info.szDevice[..device_len])
        .to_string_lossy()
        .into_owned();

    // SAFETY: `list_ptr` proviene de `listar_monitores_win32` en este mismo hilo.
    let list = unsafe { &mut *list_ptr };
    let idx = list.len();
    let etiqueta_principal = if is_primary { " · Principal" } else { "" };
    list.push(CaptureTarget {
        id: format!("monitor:{idx}"),
        kind: CaptureTargetKind::Monitor,
        title: format!(
            "Monitor {} ({width}x{height}{etiqueta_principal}) [{}]",
            idx + 1,
            device_name.trim_start_matches(r"\\.\")
        ),
        exe_name: None,
        width,
        height,
        is_primary,
        handle_raw: hmonitor.0 as usize as u64,
    });

    BOOL(1)
}

/// Enumera ventanas visibles de escritorio aptas para captura con WGC.
pub fn listar_ventanas_win32() -> Result<Vec<CaptureTarget>, MambaError> {
    activar_dpi_awareness();
    let mut windows: Vec<CaptureTarget> = Vec::new();
    let ptr = &mut windows as *mut Vec<CaptureTarget>;

    // SAFETY: `EnumWindows` es síncrono en el hilo llamador; `ptr` vive hasta su retorno.
    let res = unsafe { EnumWindows(Some(window_enum_cb), LPARAM(ptr as isize)) };
    if let Err(err) = res {
        return Err(MambaError::Captura {
            detalle: format!("no se pudieron enumerar las ventanas con EnumWindows: {err}"),
        });
    }
    Ok(windows)
}

unsafe extern "system" fn window_enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let list_ptr = lparam.0 as *mut Vec<CaptureTarget>;
    if list_ptr.is_null() {
        return BOOL(0);
    }

    // SAFETY: consultas de solo lectura sobre un `HWND` válido entregado por `EnumWindows`.
    let visible = unsafe { IsWindowVisible(hwnd).as_bool() };
    if !visible {
        return BOOL(1);
    }
    // SAFETY: consulta de estado minimizado sobre `HWND` válido.
    if unsafe { IsIconic(hwnd).as_bool() } {
        return BOOL(1);
    }

    // Excluir ventanas del propio proceso (mamba-daemon / mamba-ui).
    let mut pid = 0u32;
    // SAFETY: obtiene PID dueño de la ventana válida.
    if unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) } != 0 && pid == std::process::id() {
        return BOOL(1);
    }

    // Excluir clases shell/escritorio que nunca son objetivo de grabación.
    let mut class_buf = [0u16; 64];
    // SAFETY: `class_buf` es un buffer mutable válido para `GetClassNameW`.
    let class_len = unsafe { GetClassNameW(hwnd, &mut class_buf) };
    if class_len > 0 {
        let class_name = OsString::from_wide(&class_buf[..(class_len as usize)])
            .to_string_lossy()
            .into_owned();
        if matches!(
            class_name.as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
        ) {
            return BOOL(1);
        }
    }

    // Excluir ventanas de herramienta flotantes y ventanas ocultas por DWM (cloaked)
    // SAFETY: lectura de estilo extendido de ventana válida.
    let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
        return BOOL(1);
    }

    let mut cloaked = 0u32;
    // SAFETY: `cloaked` tiene el tamaño exacto `u32` esperado por `DWMWA_CLOAKED`.
    let dwm_ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            u32::try_from(std::mem::size_of::<u32>()).unwrap_or(4),
        )
    }
    .is_ok();
    if dwm_ok && cloaked != 0 {
        return BOOL(1);
    }

    let mut title = String::new();
    for _ in 0..3 {
        // SAFETY: consulta longitud del título de ventana válida.
        let title_len = unsafe { GetWindowTextLengthW(hwnd) };
        if title_len <= 0 {
            return BOOL(1);
        }
        let mut title_buf = vec![0u16; (title_len as usize) + 1];
        // SAFETY: `title_buf` tiene capacidad suficiente para el título + terminador nulo.
        let copied = unsafe { GetWindowTextW(hwnd, &mut title_buf) };
        if copied <= 0 {
            return BOOL(1);
        }
        title = OsString::from_wide(&title_buf[..(copied as usize)])
            .to_string_lossy()
            .trim()
            .to_owned();
        // Si el título cambió de longitud durante la lectura, reintentar una vez más.
        if copied < title_len {
            continue;
        }
        break;
    }
    if title.is_empty() {
        return BOOL(1);
    }

    let mut rect = RECT::default();
    // Preferir `DWMWA_EXTENDED_FRAME_BOUNDS` (excluye bordes invisibles DWM).
    // SAFETY: `rect` es un `RECT` apilado válido para `hwnd`.
    let dwm_bounds = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            u32::try_from(std::mem::size_of::<RECT>()).unwrap_or(16),
        )
    }
    .is_ok();
    if !dwm_bounds {
        // SAFETY: puntero válido en pila para recibir coordenadas de ventana.
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return BOOL(1);
        }
    }
    let width = u32::try_from(rect.right.saturating_sub(rect.left)).unwrap_or(0);
    let height = u32::try_from(rect.bottom.saturating_sub(rect.top)).unwrap_or(0);
    if width < 64 || height < 64 {
        return BOOL(1);
    }

    let exe_name = obtener_nombre_exe(pid);

    let handle_raw = hwnd.0 as usize as u64;
    // SAFETY: `list_ptr` fue provisto por `listar_ventanas_win32` en este mismo hilo.
    let list = unsafe { &mut *list_ptr };
    list.push(CaptureTarget {
        id: format!("window:{handle_raw:016x}"),
        kind: CaptureTargetKind::Window,
        title,
        exe_name,
        width,
        height,
        is_primary: false,
        handle_raw,
    });

    BOOL(1)
}

fn obtener_nombre_exe(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    // SAFETY: `PROCESS_QUERY_LIMITED_INFORMATION` es de solo lectura y seguro con anti-cheats.
    let handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => h,
        Err(err) => {
            debug!(pid, error = %err, "No se pudo abrir proceso para leer exe_name");
            return None;
        }
    };
    let guard = ProcessHandleGuard(handle);

    let mut buf = [0u16; 512];
    let mut len = u32::try_from(buf.len()).unwrap_or(512);
    // SAFETY: `buf` y `len` apuntan a memoria válida en la pila para el handle abierto.
    if let Err(err) = unsafe {
        QueryFullProcessImageNameW(
            guard.0,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    } {
        debug!(pid, error = %err, "No se pudo consultar la ruta del proceso");
        return None;
    }

    let full_path = OsString::from_wide(&buf[..(len as usize)])
        .to_string_lossy()
        .into_owned();
    Path::new(&full_path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumera_al_menos_un_monitor_real_en_windows() -> Result<(), MambaError> {
        let enumerator = WindowsTargetEnumerator;
        let (monitors, _windows) = enumerator.listar_objetivos()?;
        assert!(!monitors.is_empty());
        assert!(monitors[0].width > 0);
        assert!(monitors[0].height > 0);
        Ok(())
    }
}
