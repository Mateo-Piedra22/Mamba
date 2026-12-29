//! System Tray nativo de Windows (`Shell_NotifyIconW`) con 3 estados SVG→HICON.
//!
//! Corre en el hilo principal con un bucle de mensajes Win32 pasivo (`GetMessageW`),
//! consumiendo ~0.0 % de CPU mientras está en reposo.

use core::ffi::c_void;
use std::sync::Arc;

use mamba_common::error::MambaError;
use mamba_common::ipc::TrayState;
use mamba_watcher::hotkeys::{HotkeyAction, HotkeyBindings};
use mamba_watcher::sys::raw_input::{WindowsHotkeysAndRawInputGuard, decodificar_wm_input};
use tracing::{info, warn};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, HBITMAP, HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetCursorPos, GetMessageW,
    GetWindowLongPtrW, HICON, HMENU, ICONINFO, MF_SEPARATOR, MF_STRING, MSG, PostMessageW,
    PostQuitMessage, RegisterClassW, SetForegroundWindow, SetWindowLongPtrW, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TrackPopupMenu, TranslateMessage, WM_APP, WM_COMMAND, WM_DESTROY, WM_HOTKEY,
    WM_INPUT, WM_LBUTTONDBLCLK, WM_RBUTTONUP, WNDCLASSW,
};
use windows::core::PCWSTR;

use crate::sys::to_wide_null;

const TRAY_ICON_SIZE: i32 = 32;
const WM_MAMBA_TRAY: u32 = WM_APP + 1;
const WM_MAMBA_UPDATE_STATE: u32 = WM_APP + 2;

const CMD_OPEN_STUDIO: usize = 1001;
const CMD_TOGGLE_REPLAY: usize = 1002;
const CMD_EXIT: usize = 1003;

const TRAY_IDLE_BGRA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/tray_idle_bgra.bin"));
const TRAY_REPLAY_BGRA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/tray_replay_bgra.bin"));
const TRAY_RECORDING_BGRA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/tray_recording_bgra.bin"));

/// Acciones emitidas por el System Tray o hotkeys globales hacia el orquestador del daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    /// Abrir la interfaz `mamba-ui.exe`.
    AbrirStudio,
    /// Alternar el estado de Instant Replay.
    AlternarReplay,
    /// Atajo global recibido (teclado `RegisterHotKey` o mouse/PTT `Raw Input`).
    Hotkey(HotkeyAction),
    /// Cerrar completamente `mamba-daemon`.
    Salir,
}

/// Controlador thread-safe para actualizar el ícono del Tray o pedir su cierre desde otros hilos.
#[derive(Clone)]
pub struct TrayController {
    hwnd_raw: usize,
}

impl TrayController {
    /// Crea un controlador a partir de un `HWND` válido.
    #[must_use]
    fn desde_hwnd(hwnd: HWND) -> Self {
        Self {
            hwnd_raw: hwnd.0 as usize,
        }
    }

    /// Solicita actualizar el ícono y tooltip del System Tray al nuevo [`TrayState`].
    pub fn actualizar_estado(&self, state: TrayState) {
        if self.hwnd_raw == 0 {
            return;
        }
        let code: usize = match state {
            TrayState::Idle => 0,
            TrayState::Replay => 1,
            TrayState::Recording => 2,
        };
        let hwnd = HWND(self.hwnd_raw as *mut c_void);
        // SAFETY: `PostMessageW` es thread-safe para publicar mensajes personalizados al hilo UI.
        if let Err(err) =
            unsafe { PostMessageW(Some(hwnd), WM_MAMBA_UPDATE_STATE, WPARAM(code), LPARAM(0)) }
        {
            warn!(error = %err, "No se pudo publicar actualización de estado al System Tray");
        }
    }

    /// Solicita finalizar el bucle de mensajes del System Tray.
    pub fn solicitar_salida(&self) {
        if self.hwnd_raw == 0 {
            return;
        }
        let hwnd = HWND(self.hwnd_raw as *mut c_void);
        // SAFETY: `PostMessageW(WM_COMMAND, CMD_EXIT)` despierta limpiamente el bucle principal.
        if let Err(err) =
            unsafe { PostMessageW(Some(hwnd), WM_COMMAND, WPARAM(CMD_EXIT), LPARAM(0)) }
        {
            warn!(error = %err, "No se pudo enviar señal de salida al System Tray");
        }
    }
}

/// Guarda RAII para un `HICON` creado dinámicamente.
struct IconGuard(HICON);

impl Drop for IconGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` es un ícono creado por `CreateIconIndirect` y se libera una sola vez.
            if let Err(err) = unsafe { DestroyIcon(self.0) } {
                warn!(error = %err, "Error destruyendo HICON de bandeja");
            }
        }
    }
}

struct TrayWindowState {
    icon_idle: IconGuard,
    icon_replay: IconGuard,
    icon_recording: IconGuard,
    current_state: TrayState,
    hotkey_bindings: HotkeyBindings,
    on_action: Arc<dyn Fn(TrayAction) + Send + Sync>,
}

/// Ejecuta el bucle de mensajes Win32 del System Tray y Hotkeys (`RegisterHotKey` + `Raw Input`)
/// hasta que el usuario salga.
pub fn ejecutar_tray_y_hotkeys(
    estado_inicial: TrayState,
    hotkey_bindings: HotkeyBindings,
    al_iniciar: impl FnOnce(TrayController),
    on_action: Arc<dyn Fn(TrayAction) + Send + Sync>,
) -> Result<(), MambaError> {
    let icon_idle = crear_hicon_desde_bgra(TRAY_IDLE_BGRA)?;
    let icon_replay = crear_hicon_desde_bgra(TRAY_REPLAY_BGRA)?;
    let icon_recording = crear_hicon_desde_bgra(TRAY_RECORDING_BGRA)?;

    // SAFETY: `GetModuleHandleW(None)` retorna el `HMODULE` del ejecutable actual.
    let hmodule = unsafe { GetModuleHandleW(None) }.map_err(|e| MambaError::Ipc {
        detalle: format!("fallo obteniendo HINSTANCE del proceso: {e}"),
    })?;
    let hinstance = HINSTANCE(hmodule.0);

    let class_name = to_wide_null("MambaDaemonTrayWindowClass");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(tray_wnd_proc),
        hInstance: hinstance,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..WNDCLASSW::default()
    };

    // SAFETY: `wc` es una estructura válida con puntero de función y nombre de clase UTF-16 válido.
    if unsafe { RegisterClassW(&wc) } == 0 {
        warn!("RegisterClassW devolvió 0 (la clase puede haber sido registrada previamente)");
    }

    let title = to_wide_null("Mamba Daemon");
    // SAFETY: Crea una ventana oculta estándar para recibir mensajes de bandeja y hotkeys.
    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            Default::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )
    }
    .map_err(|e| MambaError::Ipc {
        detalle: format!("no se pudo crear ventana oculta de System Tray: {e}"),
    })?;

    let bindings_for_reg = hotkey_bindings.clone();
    let state = Box::new(TrayWindowState {
        icon_idle,
        icon_replay,
        icon_recording,
        current_state: estado_inicial,
        hotkey_bindings,
        on_action,
    });
    let state_ptr = Box::into_raw(state);

    // SAFETY: `state_ptr` permanece válido hasta después de destruir la ventana al finalizar el bucle.
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
    }

    // SAFETY: `state_ptr` acaba de inicializarse y pertenece al hilo actual.
    let initial_icon = unsafe { seleccionar_icono(&*state_ptr, estado_inicial) };
    agregar_icono_tray(hwnd, initial_icon, estado_inicial);

    let _hotkeys = WindowsHotkeysAndRawInputGuard::registrar(hwnd, &bindings_for_reg);
    al_iniciar(TrayController::desde_hwnd(hwnd));
    info!("System Tray de Mamba inicializado (3 estados SVG activos)");

    let mut msg = MSG::default();
    loop {
        // SAFETY: `GetMessageW` espera pasivamente mensajes Win32 sin consumir CPU.
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 <= 0 {
            break;
        }
        // SAFETY: Despacho estándar de mensajes Win32 en el hilo propietario de `hwnd`.
        unsafe {
            let _traducido = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    eliminar_icono_tray(hwnd);
    // SAFETY: Limpiamos `GWLP_USERDATA` antes de destruir la ventana y recuperar el `Box`.
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        if let Err(err) = DestroyWindow(hwnd) {
            warn!(error = %err, "Error destruyendo ventana oculta de System Tray");
        }
        drop(Box::from_raw(state_ptr));
    }

    Ok(())
}

fn seleccionar_icono(state: &TrayWindowState, tray_state: TrayState) -> HICON {
    match tray_state {
        TrayState::Idle => state.icon_idle.0,
        TrayState::Replay => state.icon_replay.0,
        TrayState::Recording => state.icon_recording.0,
    }
}

fn tooltip_para_estado(state: TrayState) -> &'static str {
    match state {
        TrayState::Idle => "Mamba — En espera",
        TrayState::Replay => "Mamba — Instant Replay armado",
        TrayState::Recording => "Mamba — Grabando sesión",
    }
}

fn construir_notify_data(hwnd: HWND, icon: HICON, state: TrayState) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW {
        cbSize: u32::try_from(core::mem::size_of::<NOTIFYICONDATAW>()).unwrap_or(0),
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_MAMBA_TRAY,
        hIcon: icon,
        ..NOTIFYICONDATAW::default()
    };

    let tip = to_wide_null(tooltip_para_estado(state));
    let max_len = data.szTip.len().saturating_sub(1);
    let copy_len = tip.len().min(max_len);
    data.szTip[..copy_len].copy_from_slice(&tip[..copy_len]);
    data
}

fn agregar_icono_tray(hwnd: HWND, icon: HICON, state: TrayState) {
    let data = construir_notify_data(hwnd, icon, state);
    // SAFETY: `data` tiene `cbSize` correcto y `hwnd`/`hIcon` válidos.
    if !unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool() {
        warn!("Shell_NotifyIconW(NIM_ADD) devolvió falso");
    }
}

fn modificar_icono_tray(hwnd: HWND, icon: HICON, state: TrayState) {
    let data = construir_notify_data(hwnd, icon, state);
    // SAFETY: `data` tiene `cbSize` correcto y modifica el ícono `uID = 1` ya registrado.
    if !unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool() {
        warn!("Shell_NotifyIconW(NIM_MODIFY) devolvió falso");
    }
}

fn eliminar_icono_tray(hwnd: HWND) {
    let data = NOTIFYICONDATAW {
        cbSize: u32::try_from(core::mem::size_of::<NOTIFYICONDATAW>()).unwrap_or(0),
        hWnd: hwnd,
        uID: 1,
        ..NOTIFYICONDATAW::default()
    };
    // SAFETY: Elimina el ícono `uID = 1` asociado a `hwnd`.
    if !unsafe { Shell_NotifyIconW(NIM_DELETE, &data) }.as_bool() {
        warn!("Shell_NotifyIconW(NIM_DELETE) devolvió falso al limpiar el ícono");
    }
}

fn mostrar_menu_contextual(hwnd: HWND, current: TrayState) {
    // SAFETY: `CreatePopupMenu` crea un menú nativo que liberamos explícitamente con `DestroyMenu`.
    let hmenu: HMENU = match unsafe { CreatePopupMenu() } {
        Ok(menu) => menu,
        Err(err) => {
            warn!(error = %err, "No se pudo crear menú contextual de System Tray");
            return;
        }
    };

    let item_abrir = to_wide_null("Abrir Mamba Studio");
    let item_replay = to_wide_null(match current {
        TrayState::Replay => "Desactivar Instant Replay",
        _ => "Activar Instant Replay",
    });
    let item_salir = to_wide_null("Salir de Mamba");

    // SAFETY: Todas las cadenas son UTF-16 terminadas en nulo y `hmenu` es válido.
    unsafe {
        if let Err(err) = AppendMenuW(
            hmenu,
            MF_STRING,
            CMD_OPEN_STUDIO,
            PCWSTR(item_abrir.as_ptr()),
        ) {
            warn!(error = %err, "Error agregando ítem 'Abrir Mamba Studio' al menú Tray");
        }
        if let Err(err) = AppendMenuW(
            hmenu,
            MF_STRING,
            CMD_TOGGLE_REPLAY,
            PCWSTR(item_replay.as_ptr()),
        ) {
            warn!(error = %err, "Error agregando ítem 'Instant Replay' al menú Tray");
        }
        if let Err(err) = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null()) {
            warn!(error = %err, "Error agregando separador al menú Tray");
        }
        if let Err(err) = AppendMenuW(hmenu, MF_STRING, CMD_EXIT, PCWSTR(item_salir.as_ptr())) {
            warn!(error = %err, "Error agregando ítem 'Salir de Mamba' al menú Tray");
        }
    }

    let mut pt = POINT::default();
    // SAFETY: `pt` es una estructura en stack; `SetForegroundWindow` asegura que el menú se cierre al perder foco.
    unsafe {
        if let Err(err) = GetCursorPos(&mut pt) {
            warn!(error = %err, "No se pudo consultar la posición del cursor para el menú Tray");
        }
        let _enfocada = SetForegroundWindow(hwnd);
        let _mostrado = TrackPopupMenu(
            hmenu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            Some(0),
            hwnd,
            None,
        );
        if let Err(err) = DestroyMenu(hmenu) {
            warn!(error = %err, "Error liberando menú contextual de System Tray");
        }
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: `GWLP_USERDATA` almacena 0 o el puntero válido a `TrayWindowState` del hilo actual.
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut TrayWindowState;

    if !ptr.is_null() {
        // SAFETY: `ptr` es exclusivo del hilo de mensajes Win32 mientras exista la ventana.
        let state = unsafe { &mut *ptr };

        match msg {
            WM_MAMBA_TRAY => {
                let mouse_msg = u32::try_from(lparam.0 & 0xFFFF).unwrap_or(0);
                if mouse_msg == WM_LBUTTONDBLCLK {
                    (state.on_action)(TrayAction::AbrirStudio);
                    return LRESULT(0);
                }
                if mouse_msg == WM_RBUTTONUP {
                    mostrar_menu_contextual(hwnd, state.current_state);
                    return LRESULT(0);
                }
            }
            WM_MAMBA_UPDATE_STATE => {
                let nuevo = match wparam.0 {
                    1 => TrayState::Replay,
                    2 => TrayState::Recording,
                    _ => TrayState::Idle,
                };
                state.current_state = nuevo;
                let icon = seleccionar_icono(state, nuevo);
                modificar_icono_tray(hwnd, icon, nuevo);
                return LRESULT(0);
            }
            WM_COMMAND => {
                let cmd = wparam.0 & 0xFFFF;
                match cmd {
                    CMD_OPEN_STUDIO => (state.on_action)(TrayAction::AbrirStudio),
                    CMD_TOGGLE_REPLAY => (state.on_action)(TrayAction::AlternarReplay),
                    CMD_EXIT => {
                        (state.on_action)(TrayAction::Salir);
                        // SAFETY: Finaliza el bucle `GetMessageW` del hilo actual.
                        unsafe { PostQuitMessage(0) };
                    }
                    _ => {}
                }
                return LRESULT(0);
            }
            WM_HOTKEY => {
                if let Ok(raw_id) = i32::try_from(wparam.0)
                    && let Some(accion) = state.hotkey_bindings.accion_por_register_id(raw_id)
                {
                    (state.on_action)(TrayAction::Hotkey(accion));
                }
                return LRESULT(0);
            }
            WM_INPUT => {
                if let Some(accion) = decodificar_wm_input(lparam.0, &state.hotkey_bindings) {
                    (state.on_action)(TrayAction::Hotkey(accion));
                }
                return LRESULT(0);
            }
            WM_DESTROY => {
                // SAFETY: Notifica al bucle principal que debe finalizar.
                unsafe { PostQuitMessage(0) };
                return LRESULT(0);
            }
            _ => {}
        }
    }

    // SAFETY: Delegación estándar al procedimiento de ventana de Windows.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn crear_hicon_desde_bgra(bgra: &[u8]) -> Result<IconGuard, MambaError> {
    let esperado = (TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4) as usize;
    if bgra.len() != esperado {
        return Err(MambaError::Validacion {
            campo: "tray_icon_bgra".to_owned(),
            detalle: format!(
                "tamaño de ícono inesperado: {} bytes (esperados {esperado})",
                bgra.len()
            ),
        });
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: u32::try_from(core::mem::size_of::<BITMAPINFOHEADER>()).unwrap_or(0),
            biWidth: TRAY_ICON_SIZE,
            // Altura negativa indica DIB top-down (coincide con orden de filas de tiny-skia).
            biHeight: -TRAY_ICON_SIZE,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..BITMAPINFOHEADER::default()
        },
        ..BITMAPINFO::default()
    };

    let mut bits_ptr: *mut c_void = core::ptr::null_mut();
    // SAFETY: `bmi` es válido; `CreateDIBSection` asigna un buffer BGRA de 32×32×4 bytes.
    let color_bmp: HBITMAP =
        unsafe { CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) }.map_err(
            |e| MambaError::Ipc {
                detalle: format!("error creando DIB de ícono de bandeja: {e}"),
            },
        )?;

    if bits_ptr.is_null() {
        // SAFETY: Liberamos el bitmap recién creado ante puntero nulo.
        if !unsafe { DeleteObject(HGDIOBJ(color_bmp.0)) }.as_bool() {
            warn!("DeleteObject falló al liberar DIB temporal");
        }
        return Err(MambaError::Ipc {
            detalle: "CreateDIBSection devolvió puntero nulo".to_owned(),
        });
    }

    // SAFETY: `bits_ptr` tiene exactamente `esperado` bytes asignados por GDI y no solapa con `bgra`.
    unsafe {
        core::ptr::copy_nonoverlapping(bgra.as_ptr(), bits_ptr.cast::<u8>(), esperado);
    }

    // SAFETY: Crea una máscara monocromática de 32×32 requerida por `CreateIconIndirect`.
    let mask_bmp: HBITMAP = unsafe { CreateBitmap(TRAY_ICON_SIZE, TRAY_ICON_SIZE, 1, 1, None) };
    let icon_info = ICONINFO {
        fIcon: true.into(),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };

    // SAFETY: `icon_info` contiene bitmaps GDI válidos; `CreateIconIndirect` duplica los datos.
    let icon_res = unsafe { CreateIconIndirect(&icon_info) };

    // SAFETY: Liberamos ambos bitmaps temporales GDI independientemente del resultado.
    unsafe {
        if !DeleteObject(HGDIOBJ(color_bmp.0)).as_bool() {
            warn!("DeleteObject falló al liberar color_bmp de HICON");
        }
        if !mask_bmp.is_invalid() && !DeleteObject(HGDIOBJ(mask_bmp.0)).as_bool() {
            warn!("DeleteObject falló al liberar mask_bmp de HICON");
        }
    }

    let hicon = icon_res.map_err(|e| MambaError::Ipc {
        detalle: format!("error creando HICON desde mapa BGRA: {e}"),
    })?;
    Ok(IconGuard(hicon))
}
