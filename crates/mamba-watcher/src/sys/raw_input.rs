//! Registro RAII de hotkeys globales (`RegisterHotKey`) y **Raw Input** (`WM_INPUT`)
//! para soportar botones de mouse (`Mouse4`/`Mouse5`/`MouseMiddle`) y Push-to-Talk sin conflictos
//! ni hooks intrusivos sobre juegos.

use core::ffi::c_void;

use tracing::{info, warn};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
    RegisterHotKey, UnregisterHotKey, VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{
    RI_KEY_BREAK, RI_MOUSE_BUTTON_4_DOWN, RI_MOUSE_BUTTON_4_UP, RI_MOUSE_BUTTON_5_DOWN,
    RI_MOUSE_BUTTON_5_UP, RI_MOUSE_MIDDLE_BUTTON_DOWN, RI_MOUSE_MIDDLE_BUTTON_UP,
};

use crate::hotkeys::{
    HotkeyAction, HotkeyBindings, HotkeyModifiers, HotkeyTrigger, MouseHotkeyButton,
};

const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
const HID_USAGE_GENERIC_MOUSE: u16 = 0x02;
const HID_USAGE_GENERIC_KEYBOARD: u16 = 0x06;

/// Resultado detallado del intento de registro de hotkeys y Raw Input (para UI/diagnóstico).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HotkeyRegistrationReport {
    /// IDs de hotkeys globales registrados efectivamente con `RegisterHotKey`.
    pub registered_ids: Vec<i32>,
    /// Hotkeys que no pudieron registrarse junto con el mensaje de error Win32.
    pub failed: Vec<(i32, String)>,
    /// Indica si Raw Input de mouse quedó registrado.
    pub raw_mouse_registered: bool,
    /// Indica si Raw Input de teclado quedó registrado.
    pub raw_keyboard_registered: bool,
    /// Error de `RegisterRawInputDevices` si el registro falló.
    pub raw_input_error: Option<String>,
}

/// Guarda RAII que registra los atajos globales (`RegisterHotKey` + `Raw Input`) sobre `hwnd`
/// y los desregistra limpiamente al destruirse.
pub struct WindowsHotkeysAndRawInputGuard {
    hwnd: HWND,
    registered_ids: Vec<i32>,
    raw_mouse_registered: bool,
    raw_keyboard_registered: bool,
}

impl WindowsHotkeysAndRawInputGuard {
    /// Registra las combinaciones de teclado con `RegisterHotKey` y habilita `Raw Input`
    /// (`RIDEV_INPUTSINK`) para botones de mouse y Push-to-Talk sin interferir con el juego.
    ///
    /// Devuelve el guard RAII junto con un [`HotkeyRegistrationReport`] con el detalle de cada
    /// registro fallido, para que el daemon pueda exponerlo/diagnosticarlo.
    pub fn registrar(hwnd: HWND, bindings: &HotkeyBindings) -> (Self, HotkeyRegistrationReport) {
        let mut registered_ids = Vec::new();
        let mut report = HotkeyRegistrationReport::default();
        for entry in &bindings.actions {
            if let HotkeyTrigger::Keyboard { modifiers, vk } = entry.trigger {
                let mods = convertir_modificadores(modifiers) | MOD_NOREPEAT;
                // SAFETY: `hwnd` es la ventana de mensajes oculta activa del hilo propietario.
                match unsafe { RegisterHotKey(Some(hwnd), entry.register_id, mods, vk) } {
                    Ok(()) => {
                        registered_ids.push(entry.register_id);
                        report.registered_ids.push(entry.register_id);
                        info!(atajo = %entry.label, "Hotkey global registrado (RegisterHotKey)");
                    }
                    Err(err) => {
                        warn!(
                            atajo = %entry.label,
                            error = %err,
                            "No se pudo registrar hotkey global (posiblemente ocupado por otra app)"
                        );
                        report.failed.push((entry.register_id, err.to_string()));
                    }
                }
            }
        }

        // Registramos Raw Input sólo para los dispositivos realmente necesarios.
        let necesita_raw_mouse = bindings.requiere_raw_mouse();
        let necesita_raw_kb = bindings.requiere_raw_teclado();

        let mut devices = Vec::with_capacity(2);
        if necesita_raw_mouse {
            devices.push(RAWINPUTDEVICE {
                usUsagePage: HID_USAGE_PAGE_GENERIC,
                usUsage: HID_USAGE_GENERIC_MOUSE,
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: hwnd,
            });
        }
        if necesita_raw_kb {
            devices.push(RAWINPUTDEVICE {
                usUsagePage: HID_USAGE_PAGE_GENERIC,
                usUsage: HID_USAGE_GENERIC_KEYBOARD,
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: hwnd,
            });
        }

        let mut raw_mouse_registered = false;
        let mut raw_keyboard_registered = false;
        if !devices.is_empty() {
            let elem_size = u32::try_from(core::mem::size_of::<RAWINPUTDEVICE>()).unwrap_or(0);
            // SAFETY: `devices` apunta a estructuras `RAWINPUTDEVICE` válidas y `hwnd` pertenece a este hilo.
            match unsafe { RegisterRawInputDevices(&devices, elem_size) } {
                Ok(()) => {
                    raw_mouse_registered = necesita_raw_mouse;
                    raw_keyboard_registered = necesita_raw_kb;
                    info!(
                        mouse = necesita_raw_mouse,
                        teclado_ptt = necesita_raw_kb,
                        "Raw Input (RIDEV_INPUTSINK) habilitado sin hooks intrusivos"
                    );
                }
                Err(err) => {
                    warn!(error = %err, "No se pudo registrar Raw Input; los hotkeys de teclado seguirán activos");
                    report.raw_input_error = Some(err.to_string());
                }
            }
        }
        report.raw_mouse_registered = raw_mouse_registered;
        report.raw_keyboard_registered = raw_keyboard_registered;

        (
            Self {
                hwnd,
                registered_ids,
                raw_mouse_registered,
                raw_keyboard_registered,
            },
            report,
        )
    }
}

impl Drop for WindowsHotkeysAndRawInputGuard {
    fn drop(&mut self) {
        for &id in &self.registered_ids {
            // SAFETY: `self.hwnd` e `id` fueron registrados en este mismo hilo.
            if let Err(err) = unsafe { UnregisterHotKey(Some(self.hwnd), id) } {
                warn!(id, error = %err, "Error desregistrando hotkey global");
            }
        }
        // Desregistramos únicamente los dispositivos que efectivamente registramos.
        if self.raw_mouse_registered || self.raw_keyboard_registered {
            let mut remove_devices = Vec::with_capacity(2);
            if self.raw_mouse_registered {
                remove_devices.push(RAWINPUTDEVICE {
                    usUsagePage: HID_USAGE_PAGE_GENERIC,
                    usUsage: HID_USAGE_GENERIC_MOUSE,
                    dwFlags: RIDEV_REMOVE,
                    hwndTarget: HWND::default(),
                });
            }
            if self.raw_keyboard_registered {
                remove_devices.push(RAWINPUTDEVICE {
                    usUsagePage: HID_USAGE_PAGE_GENERIC,
                    usUsage: HID_USAGE_GENERIC_KEYBOARD,
                    dwFlags: RIDEV_REMOVE,
                    hwndTarget: HWND::default(),
                });
            }
            let elem_size = u32::try_from(core::mem::size_of::<RAWINPUTDEVICE>()).unwrap_or(0);
            // SAFETY: `RIDEV_REMOVE` con `hwndTarget = NULL` desregistra limpiamente Raw Input.
            if let Err(err) = unsafe { RegisterRawInputDevices(&remove_devices, elem_size) } {
                warn!(error = %err, "Error desregistrando Raw Input en Drop");
            }
        }
    }
}

/// Decodifica un mensaje `WM_INPUT` (`lparam`) usando un buffer fijo en pila (cero alocaciones)
/// y retorna la acción disparada si coincide con `bindings`.
#[must_use]
pub fn decodificar_wm_input(lparam_raw: isize, bindings: &HotkeyBindings) -> Option<HotkeyAction> {
    // Filtro temprano: si no hay Mouse ni PTT de teclado configurados no pedimos Raw Input al SO.
    if !bindings.requiere_raw_mouse() && !bindings.requiere_raw_teclado() {
        return None;
    }
    let hraw = HRAWINPUT(lparam_raw as *mut c_void);
    let mut raw = RAWINPUT::default();
    let mut size = u32::try_from(core::mem::size_of::<RAWINPUT>()).unwrap_or(0);
    let header_size = u32::try_from(core::mem::size_of::<RAWINPUTHEADER>()).unwrap_or(0);

    // SAFETY: `raw` vive en pila con tamaño suficiente para `RAWINPUT` (teclado/mouse estándar).
    let read_bytes = unsafe {
        GetRawInputData(
            hraw,
            RID_INPUT,
            Some((&mut raw as *mut RAWINPUT).cast::<c_void>()),
            &mut size,
            header_size,
        )
    };
    if read_bytes == u32::MAX || read_bytes == 0 {
        return None;
    }

    let kind = raw.header.dwType;
    if kind == RIM_TYPEMOUSE.0 {
        if !bindings.requiere_raw_mouse() {
            return None;
        }
        // SAFETY: `dwType == RIM_TYPEMOUSE` garantiza que el campo `mouse` de la unión está activo.
        let flags = unsafe { u32::from(raw.data.mouse.Anonymous.Anonymous.usButtonFlags) };
        if (flags & RI_MOUSE_BUTTON_4_DOWN) != 0 {
            return bindings.evaluar_mouse_raw(MouseHotkeyButton::Mouse4, true);
        }
        if (flags & RI_MOUSE_BUTTON_4_UP) != 0 {
            return bindings.evaluar_mouse_raw(MouseHotkeyButton::Mouse4, false);
        }
        if (flags & RI_MOUSE_BUTTON_5_DOWN) != 0 {
            return bindings.evaluar_mouse_raw(MouseHotkeyButton::Mouse5, true);
        }
        if (flags & RI_MOUSE_BUTTON_5_UP) != 0 {
            return bindings.evaluar_mouse_raw(MouseHotkeyButton::Mouse5, false);
        }
        if (flags & RI_MOUSE_MIDDLE_BUTTON_DOWN) != 0 {
            return bindings.evaluar_mouse_raw(MouseHotkeyButton::MouseMiddle, true);
        }
        if (flags & RI_MOUSE_MIDDLE_BUTTON_UP) != 0 {
            return bindings.evaluar_mouse_raw(MouseHotkeyButton::MouseMiddle, false);
        }
    } else if kind == RIM_TYPEKEYBOARD.0 {
        if !bindings.requiere_raw_teclado() {
            return None;
        }
        // SAFETY: `dwType == RIM_TYPEKEYBOARD` garantiza que el campo `keyboard` de la unión está activo.
        let (vk, flags) = unsafe {
            (
                u32::from(raw.data.keyboard.VKey),
                u32::from(raw.data.keyboard.Flags),
            )
        };
        let pressed = (flags & RI_KEY_BREAK) == 0;
        let mods_ok = match bindings.push_to_talk {
            Some(HotkeyTrigger::Keyboard { modifiers, .. }) => modificadores_activos() == modifiers,
            _ => false,
        };
        return bindings.evaluar_tecla_ptt_raw_con_modificadores(vk, pressed, mods_ok);
    }

    None
}

fn modificadores_activos() -> HotkeyModifiers {
    let activa = |vk: VIRTUAL_KEY| -> bool {
        // SAFETY: `GetAsyncKeyState` consulta pública del estado del teclado sin efectos colaterales.
        let estado = unsafe { GetAsyncKeyState(i32::from(vk.0)) };
        (estado as u16 & 0x8000) != 0
    };
    HotkeyModifiers {
        alt: activa(VK_MENU),
        ctrl: activa(VK_CONTROL),
        shift: activa(VK_SHIFT),
        win: activa(VK_LWIN) || activa(VK_RWIN),
    }
}

fn convertir_modificadores(mods: HotkeyModifiers) -> HOT_KEY_MODIFIERS {
    let mut out = HOT_KEY_MODIFIERS(0);
    if mods.alt {
        out |= MOD_ALT;
    }
    if mods.ctrl {
        out |= MOD_CONTROL;
    }
    if mods.shift {
        out |= MOD_SHIFT;
    }
    if mods.win {
        out |= MOD_WIN;
    }
    out
}
