//! Registro RAII de atajos de teclado globales en Windows (`RegisterHotKey`).
//!
//! Cero inyección de DLLs ni hooks intrusivos sobre procesos de juego (100 % Anti-Cheat Safe).

use tracing::{info, warn};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey, VK_F7, VK_F8,
    VK_F9, VK_F11, VK_M,
};

/// Identificadores estables de atajos globales recibidos en `WM_HOTKEY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum HotkeyId {
    /// `F8` — Guardar Instant Replay.
    SaveReplay = 1,
    /// `Alt+F9` — Iniciar / detener grabación completa.
    ToggleRecording = 2,
    /// `F7` — Insertar Bookmark.
    AddBookmark = 3,
    /// `F11` — Captura de pantalla.
    Screenshot = 4,
    /// `Alt+M` — Abrir Mamba Studio UI.
    OpenStudio = 5,
}

impl HotkeyId {
    /// Convierte el `wparam` de `WM_HOTKEY` a un [`HotkeyId`] conocido.
    #[must_use]
    pub const fn desde_raw(id: i32) -> Option<Self> {
        match id {
            1 => Some(Self::SaveReplay),
            2 => Some(Self::ToggleRecording),
            3 => Some(Self::AddBookmark),
            4 => Some(Self::Screenshot),
            5 => Some(Self::OpenStudio),
            _ => None,
        }
    }
}

/// Guarda RAII que desregistra automáticamente todos los hotkeys al destruirse.
pub struct HotkeysGuard {
    hwnd: HWND,
    registrados: Vec<i32>,
}

impl HotkeysGuard {
    /// Registra los atajos globales base sobre la ventana de mensajes oculta del daemon.
    ///
    /// Si algún atajo está ocupado por otra app, registra advertencia sin abortar el daemon.
    #[must_use]
    pub fn registrar_predeterminados(hwnd: HWND) -> Self {
        let definiciones: &[(HotkeyId, HOT_KEY_MODIFIERS, u32, &str)] = &[
            (HotkeyId::SaveReplay, MOD_NOREPEAT, u32::from(VK_F8.0), "F8"),
            (
                HotkeyId::ToggleRecording,
                MOD_ALT | MOD_NOREPEAT,
                u32::from(VK_F9.0),
                "Alt+F9",
            ),
            (
                HotkeyId::AddBookmark,
                MOD_NOREPEAT,
                u32::from(VK_F7.0),
                "F7",
            ),
            (
                HotkeyId::Screenshot,
                MOD_NOREPEAT,
                u32::from(VK_F11.0),
                "F11",
            ),
            (
                HotkeyId::OpenStudio,
                MOD_ALT | MOD_NOREPEAT,
                u32::from(VK_M.0),
                "Alt+M",
            ),
        ];

        let mut registrados = Vec::new();
        for &(id, mods, vk, etiqueta) in definiciones {
            // SAFETY: `hwnd` es la ventana de mensajes activa del hilo actual.
            match unsafe { RegisterHotKey(Some(hwnd), id as i32, mods, vk) } {
                Ok(()) => {
                    registrados.push(id as i32);
                    info!(atajo = etiqueta, "Hotkey global registrado");
                }
                Err(err) => {
                    warn!(
                        atajo = etiqueta,
                        error = %err,
                        "No se pudo registrar hotkey global (posiblemente ocupado por otra aplicación)"
                    );
                }
            }
        }

        Self { hwnd, registrados }
    }
}

impl Drop for HotkeysGuard {
    fn drop(&mut self) {
        for &id in &self.registrados {
            // SAFETY: `self.hwnd` e `id` corresponden a un hotkey registrado en este mismo hilo.
            if let Err(err) = unsafe { UnregisterHotKey(Some(self.hwnd), id) } {
                warn!(id, error = %err, "Error desregistrando hotkey global");
            }
        }
    }
}
