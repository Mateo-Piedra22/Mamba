//! System Tray nativo de Windows (`Shell_NotifyIconW`) con 3 estados SVG→HICON.
//!
//! Corre en el hilo principal con un bucle de mensajes Win32 pasivo (`GetMessageW`),
//! consumiendo ~0.0 % de CPU mientras está en reposo. El alta del ícono es resiliente:
//! reintenta con timer si el shell no está listo, reacciona a `TaskbarCreated` tras un
//! reinicio de Explorer y expone su salud (`tray_ok`) al resto del daemon.

use core::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mamba_common::error::MambaError;
use mamba_common::ipc::TrayState;
use mamba_watcher::hotkeys::{HotkeyAction, HotkeyBindings};
use mamba_watcher::sys::raw_input::{WindowsHotkeysAndRawInputGuard, decodificar_wm_input};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, HBITMAP, HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NOTIFYICON_VERSION_4, NOTIFYICONDATAW, NOTIFYICONDATAW_0, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetCursorPos, GetMessageW,
    GetWindowLongPtrW, HICON, HMENU, ICONINFO, KillTimer, MF_SEPARATOR, MF_STRING, MSG,
    PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow,
    SetTimer, SetWindowLongPtrW, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TrackPopupMenu, TranslateMessage,
    WM_APP, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY, WM_ENDSESSION, WM_HOTKEY, WM_INPUT,
    WM_LBUTTONDBLCLK, WM_NULL, WM_QUERYENDSESSION, WM_RBUTTONUP, WM_TIMER, WNDCLASSW,
};
use windows::core::PCWSTR;

use crate::sys::to_wide_null;

const TRAY_ICON_SIZE: i32 = 32;
const WM_MAMBA_TRAY: u32 = WM_APP + 1;
const WM_MAMBA_UPDATE_STATE: u32 = WM_APP + 2;
const WM_MAMBA_QUIT: u32 = WM_APP + 3;

const TIMER_TRAY_RETRY: usize = 1;
const TRAY_RETRY_INTERVAL_MS: u32 = 2_000;
const TRAY_MAX_REINTENTOS: u8 = 30;

const CMD_OPEN_STUDIO: usize = 1001;
const CMD_TOGGLE_REPLAY: usize = 1002;
const CMD_EXIT: usize = 1003;
const CMD_TOGGLE_RECORDING: usize = 1004;
const CMD_SAVE_REPLAY: usize = 1005;
const CMD_SCREENSHOT: usize = 1006;

/// Eventos de notificación v4 de `Shell_NotifyIconW` (LOWORD de lParam).
const NIN_SELECT_U32: u32 = 0x0400;
const NIN_KEYSELECT_U32: u32 = 0x0401;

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
    /// Iniciar o detener una grabación completa.
    AlternarGrabacion,
    /// Guardar el Instant Replay actual en disco.
    GuardarReplay,
    /// Tomar una captura de pantalla instantánea.
    Captura,
    /// Atajo global recibido (teclado `RegisterHotKey` o mouse/PTT `Raw Input`).
    Hotkey(HotkeyAction),
    /// Cerrar completamente `mamba-daemon`.
    Salir,
}

/// Controlador thread-safe para actualizar el ícono del Tray o pedir su cierre desde otros hilos.
#[derive(Clone)]
pub struct TrayController {
    hwnd_raw: usize,
    tray_ok: Arc<AtomicBool>,
}

impl TrayController {
    /// Crea un controlador a partir de un `HWND` válido y la bandera de salud compartida.
    #[must_use]
    fn desde_hwnd(hwnd: HWND, tray_ok: Arc<AtomicBool>) -> Self {
        Self {
            hwnd_raw: hwnd.0 as usize,
            tray_ok,
        }
    }

    /// Indica si el ícono quedó registrado correctamente en el shell.
    #[must_use]
    pub fn tray_ok(&self) -> bool {
        self.tray_ok.load(Ordering::Acquire)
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

    /// Solicita finalizar el bucle de mensajes del System Tray (tras finalizar la grabación).
    pub fn solicitar_salida(&self) {
        if self.hwnd_raw == 0 {
            return;
        }
        let hwnd = HWND(self.hwnd_raw as *mut c_void);
        // SAFETY: `PostMessageW(WM_MAMBA_QUIT)` despierta limpiamente el bucle principal.
        if let Err(err) = unsafe { PostMessageW(Some(hwnd), WM_MAMBA_QUIT, WPARAM(0), LPARAM(0)) } {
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
    on_sesion_termina: Arc<dyn Fn() + Send + Sync>,
    tray_ready: bool,
    retry_count: u8,
    taskbar_created: u32,
    tray_ok: Arc<AtomicBool>,
}

/// Ejecuta el bucle de mensajes Win32 del System Tray y Hotkeys (`RegisterHotKey` + `Raw Input`)
/// hasta que el usuario salga o Windows cierre la sesión.
pub fn ejecutar_tray_y_hotkeys(
    estado_inicial: TrayState,
    hotkey_bindings: HotkeyBindings,
    tray_ok: Arc<AtomicBool>,
    al_iniciar: impl FnOnce(TrayController),
    on_action: Arc<dyn Fn(TrayAction) + Send + Sync>,
    on_sesion_termina: Arc<dyn Fn() + Send + Sync>,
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
        debug!("RegisterClassW devolvió 0 (la clase puede haber sido registrada previamente)");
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

    // SAFETY: Registra el mensaje broadcast que Windows envía cuando Explorer recrea la taskbar.
    let taskbar_created =
        unsafe { RegisterWindowMessageW(PCWSTR(to_wide_null("TaskbarCreated").as_ptr())) };

    let bindings_for_reg = hotkey_bindings.clone();
    let state = Box::new(TrayWindowState {
        icon_idle,
        icon_replay,
        icon_recording,
        current_state: estado_inicial,
        hotkey_bindings,
        on_action,
        on_sesion_termina,
        tray_ready: false,
        retry_count: 0,
        taskbar_created,
        tray_ok: Arc::clone(&tray_ok),
    });
    let state_ptr = Box::into_raw(state);

    // SAFETY: `state_ptr` permanece válido hasta después de destruir la ventana al finalizar el bucle.
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
    }

    // SAFETY: `state_ptr` acaba de inicializarse y pertenece al hilo actual.
    let (initial_icon, initial_state) = unsafe {
        (
            seleccionar_icono(&*state_ptr, estado_inicial),
            estado_inicial,
        )
    };
    let agregado = agregar_icono_tray(hwnd, initial_icon, initial_state);
    // SAFETY: `state_ptr` es exclusivo de este hilo.
    unsafe {
        (*state_ptr).tray_ready = agregado;
    }
    tray_ok.store(agregado, Ordering::Release);
    if agregado {
        info!("System Tray de Mamba inicializado (3 estados SVG activos)");
    } else {
        warn!(
            "System Tray NO pudo registrar el ícono al iniciar; reintentando cada {TRAY_RETRY_INTERVAL_MS} ms"
        );
        // SAFETY: `hwnd` es la ventana oculta válida del hilo actual.
        unsafe {
            SetTimer(Some(hwnd), TIMER_TRAY_RETRY, TRAY_RETRY_INTERVAL_MS, None);
        }
    }

    let (_hotkeys_guard, reporte_hotkeys) =
        WindowsHotkeysAndRawInputGuard::registrar(hwnd, &bindings_for_reg);
    if !reporte_hotkeys.failed.is_empty() || reporte_hotkeys.raw_input_error.is_some() {
        warn!(
            fallidos = reporte_hotkeys.failed.len(),
            raw_mouse = reporte_hotkeys.raw_mouse_registered,
            raw_teclado = reporte_hotkeys.raw_keyboard_registered,
            error_raw = ?reporte_hotkeys.raw_input_error,
            "Registro parcial de hotkeys/Raw Input; se continúa con los atajos disponibles"
        );
    }
    al_iniciar(TrayController::desde_hwnd(hwnd, Arc::clone(&tray_ok)));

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

    // Desregistramos hotkeys ANTES de destruir la ventana (UnregisterHotKey requiere HWND vivo).
    drop(_hotkeys_guard);
    // SAFETY: `hwnd` es válido; cancelamos el timer de reintento si quedó activo.
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_TRAY_RETRY);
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
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP,
        uCallbackMessage: WM_MAMBA_TRAY,
        hIcon: icon,
        ..NOTIFYICONDATAW::default()
    };

    let tip = to_wide_null(tooltip_para_estado(state));
    let max_len = data.szTip.len().saturating_sub(1);
    let copy_len = tip.len().min(max_len);
    data.szTip[..copy_len].copy_from_slice(&tip[..copy_len]);
    data.szTip[copy_len] = 0;
    data
}

fn shell_presente() -> bool {
    let clase = to_wide_null("Shell_TrayWnd");
    // SAFETY: `clase` es UTF-16 terminado en nulo; `FindWindowW` no retiene el puntero.
    unsafe { windows::Win32::UI::WindowsAndMessaging::FindWindowW(PCWSTR(clase.as_ptr()), None) }
        .is_ok()
}

/// Intenta registrar el ícono; devuelve `true` si `NIM_ADD` tuvo éxito y aplica `NIM_SETVERSION` v4.
fn agregar_icono_tray(hwnd: HWND, icon: HICON, state: TrayState) -> bool {
    let data = construir_notify_data(hwnd, icon, state);
    // SAFETY: `data` tiene `cbSize` correcto y `hwnd`/`hIcon` válidos.
    let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool();
    if !ok {
        // SAFETY: `GetLastError` se consulta inmediatamente tras `Shell_NotifyIconW`.
        let err = unsafe { GetLastError() };
        warn!(
            codigo = err.0,
            shell_presente = shell_presente(),
            cb_size = data.cbSize,
            "Shell_NotifyIconW(NIM_ADD) falló"
        );
        return false;
    }

    // Semántica moderna de callbacks (NIN_SELECT / WM_CONTEXTMENU / tooltip).
    let data_v4 = NOTIFYICONDATAW {
        Anonymous: NOTIFYICONDATAW_0 {
            uVersion: NOTIFYICON_VERSION_4,
        },
        ..construir_notify_data(hwnd, icon, state)
    };
    // SAFETY: `data_v4` referencia el mismo `hwnd`/`uID` ya registrado.
    if !unsafe { Shell_NotifyIconW(NIM_SETVERSION, &data_v4) }.as_bool() {
        // SAFETY: `GetLastError` se consulta inmediatamente tras `Shell_NotifyIconW`.
        let err = unsafe { GetLastError() };
        warn!(
            codigo = err.0,
            "Shell_NotifyIconW(NIM_SETVERSION v4) devolvió falso; continuando con semántica compatible"
        );
    }
    true
}

fn modificar_icono_tray(hwnd: HWND, icon: HICON, state: TrayState, tray_ready: &mut bool) {
    let data = construir_notify_data(hwnd, icon, state);
    if !*tray_ready {
        // Si el ícono nunca se agregó, intentamos NIM_ADD antes de NIM_MODIFY.
        if agregar_icono_tray(hwnd, icon, state) {
            *tray_ready = true;
            return;
        }
        return;
    }
    // SAFETY: `data` tiene `cbSize` correcto y modifica el ícono `uID = 1` ya registrado.
    if !unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool() {
        // SAFETY: `GetLastError` se consulta inmediatamente tras `Shell_NotifyIconW`.
        let err = unsafe { GetLastError() };
        warn!(
            codigo = err.0,
            "Shell_NotifyIconW(NIM_MODIFY) falló; reintentando NIM_ADD"
        );
        *tray_ready = false;
        if agregar_icono_tray(hwnd, icon, state) {
            *tray_ready = true;
        } else {
            // SAFETY: Reprograma el reintento en el hilo de mensajes.
            unsafe {
                SetTimer(Some(hwnd), TIMER_TRAY_RETRY, TRAY_RETRY_INTERVAL_MS, None);
            }
        }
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
        debug!("Shell_NotifyIconW(NIM_DELETE) devolvió falso al limpiar el ícono");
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
    let item_grabar = to_wide_null(match current {
        TrayState::Recording => "Detener grabación",
        _ => "Iniciar grabación",
    });
    let item_guardar = to_wide_null("Guardar Instant Replay (F8)");
    let item_captura = to_wide_null("Tomar captura (F11)");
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
        if let Err(err) = AppendMenuW(
            hmenu,
            MF_STRING,
            CMD_TOGGLE_RECORDING,
            PCWSTR(item_grabar.as_ptr()),
        ) {
            warn!(error = %err, "Error agregando ítem 'Grabación' al menú Tray");
        }
        if let Err(err) = AppendMenuW(
            hmenu,
            MF_STRING,
            CMD_SAVE_REPLAY,
            PCWSTR(item_guardar.as_ptr()),
        ) {
            warn!(error = %err, "Error agregando ítem 'Guardar Replay' al menú Tray");
        }
        if let Err(err) = AppendMenuW(
            hmenu,
            MF_STRING,
            CMD_SCREENSHOT,
            PCWSTR(item_captura.as_ptr()),
        ) {
            warn!(error = %err, "Error agregando ítem 'Captura' al menú Tray");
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
            if let Err(err) = DestroyMenu(hmenu) {
                warn!(error = %err, "Error liberando menú contextual de System Tray");
            }
            return;
        }
        if !SetForegroundWindow(hwnd).as_bool() {
            debug!("SetForegroundWindow devolvió falso antes del menú Tray");
        }
        if !TrackPopupMenu(
            hmenu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            Some(0),
            hwnd,
            None,
        )
        .as_bool()
        {
            warn!("TrackPopupMenu devolvió falso en menú Tray");
        }
        // Patrón obligatorio de bandeja: cerrar el menú al hacer clic fuera.
        if let Err(err) = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0)) {
            debug!(error = %err, "No se pudo publicar WM_NULL tras el menú Tray");
        }
        if let Err(err) = DestroyMenu(hmenu) {
            warn!(error = %err, "Error liberando menú contextual de System Tray");
        }
    }
}

fn intentar_reintento_tray(hwnd: HWND, state: &mut TrayWindowState) {
    if state.tray_ready {
        // SAFETY: `hwnd` válido; cancelamos el timer de reintento.
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_TRAY_RETRY);
        }
        return;
    }
    if state.retry_count >= TRAY_MAX_REINTENTOS {
        // SAFETY: `hwnd` válido; dejamos de insistir con el timer.
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_TRAY_RETRY);
        }
        warn!(
            intentos = state.retry_count,
            "No se pudo registrar el ícono de bandeja tras agotar reintentos; abriendo Studio como alternativa visible"
        );
        (state.on_action)(TrayAction::AbrirStudio);
        return;
    }
    state.retry_count = state.retry_count.saturating_add(1);
    let icon = seleccionar_icono(state, state.current_state);
    if agregar_icono_tray(hwnd, icon, state.current_state) {
        state.tray_ready = true;
        state.tray_ok.store(true, Ordering::Release);
        // SAFETY: `hwnd` válido; cancelamos el timer tras éxito.
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_TRAY_RETRY);
        }
        info!(
            intento = state.retry_count,
            "System Tray de Mamba inicializado tras reintento"
        );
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

        // TaskbarCreated: Explorer reinició; re-registramos el ícono con el estado actual.
        if state.taskbar_created != 0 && msg == state.taskbar_created {
            state.tray_ready = false;
            state.retry_count = 0;
            let icon = seleccionar_icono(state, state.current_state);
            if agregar_icono_tray(hwnd, icon, state.current_state) {
                state.tray_ready = true;
                state.tray_ok.store(true, Ordering::Release);
            } else {
                state.tray_ok.store(false, Ordering::Release);
                // SAFETY: `hwnd` válido; reintentamos con timer.
                unsafe {
                    SetTimer(Some(hwnd), TIMER_TRAY_RETRY, TRAY_RETRY_INTERVAL_MS, None);
                }
            }
            return LRESULT(0);
        }

        match msg {
            WM_MAMBA_TRAY => {
                // Semántica v4: LOWORD(lParam) es el evento (NIN_SELECT, WM_CONTEXTMENU, etc.).
                let evento = u32::try_from(lparam.0 & 0xFFFF).unwrap_or(0);
                if evento == NIN_SELECT_U32
                    || evento == NIN_KEYSELECT_U32
                    || evento == WM_LBUTTONDBLCLK
                {
                    (state.on_action)(TrayAction::AbrirStudio);
                    return LRESULT(0);
                }
                if evento == WM_CONTEXTMENU || evento == WM_RBUTTONUP {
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
                if nuevo == state.current_state && state.tray_ready {
                    return LRESULT(0);
                }
                state.current_state = nuevo;
                let icon = seleccionar_icono(state, nuevo);
                let mut listo = state.tray_ready;
                modificar_icono_tray(hwnd, icon, nuevo, &mut listo);
                state.tray_ready = listo;
                state.tray_ok.store(listo, Ordering::Release);
                return LRESULT(0);
            }
            WM_TIMER if wparam.0 == TIMER_TRAY_RETRY => {
                intentar_reintento_tray(hwnd, state);
                return LRESULT(0);
            }
            WM_COMMAND => {
                let cmd = wparam.0 & 0xFFFF;
                match cmd {
                    CMD_OPEN_STUDIO => (state.on_action)(TrayAction::AbrirStudio),
                    CMD_TOGGLE_REPLAY => (state.on_action)(TrayAction::AlternarReplay),
                    CMD_TOGGLE_RECORDING => (state.on_action)(TrayAction::AlternarGrabacion),
                    CMD_SAVE_REPLAY => (state.on_action)(TrayAction::GuardarReplay),
                    CMD_SCREENSHOT => (state.on_action)(TrayAction::Captura),
                    CMD_EXIT => {
                        // El hilo coordinador finaliza la grabación y luego publica WM_MAMBA_QUIT.
                        (state.on_action)(TrayAction::Salir);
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
            WM_MAMBA_QUIT => {
                // SAFETY: Finaliza el bucle `GetMessageW` del hilo actual tras el cierre ordenado.
                unsafe { PostQuitMessage(0) };
                return LRESULT(0);
            }
            WM_QUERYENDSESSION => {
                // Cierre ordenado antes de que Windows termine la sesión (logoff/apagado).
                (state.on_sesion_termina)();
                // SAFETY: Finaliza el bucle de mensajes tras finalizar la grabación activa.
                unsafe { PostQuitMessage(0) };
                return LRESULT(1);
            }
            WM_ENDSESSION => {
                // SAFETY: Finaliza el bucle de mensajes si Windows confirma el cierre de sesión.
                unsafe { PostQuitMessage(0) };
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

    // Máscara monocromática explícitamente inicializada en ceros.
    let mask_bytes = vec![0u8; ((TRAY_ICON_SIZE * TRAY_ICON_SIZE) / 8) as usize];
    // SAFETY: Crea una máscara monocromática de 32×32 inicializada en ceros.
    let mask_bmp: HBITMAP = unsafe {
        CreateBitmap(
            TRAY_ICON_SIZE,
            TRAY_ICON_SIZE,
            1,
            1,
            Some(mask_bytes.as_ptr().cast::<c_void>()),
        )
    };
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
