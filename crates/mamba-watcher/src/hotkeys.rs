//! Modelo portable y parser de hotkeys globales (teclado + botones de mouse + Push-to-Talk).
//!
//! Diseñado para operar 100 % sin hooks intrusivos sobre juegos:
//! - Combinaciones de teclado globales vía `RegisterHotKey`.
//! - Botones laterales de mouse (`Mouse4`/`Mouse5`/`MouseMiddle`) y Push-to-Talk (KeyDown/KeyUp)
//!   vía Windows Raw Input (`RIDEV_INPUTSINK`) en la ventana de mensajes oculta del daemon.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mamba_common::config::HotkeysConfig;
use mamba_common::error::MambaError;
use tracing::warn;

/// Acciones disparables por hotkeys globales o Raw Input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeyAction {
    /// Guardar los últimos segundos del buffer de Instant Replay (`F8`).
    SaveReplay,
    /// Iniciar o detener una grabación completa (`Alt+F9`).
    ToggleRecording,
    /// Insertar un marcador temporal (`F7`).
    AddBookmark,
    /// Tomar captura de pantalla instantánea (`F11`).
    Screenshot,
    /// Abrir la ventana Mamba Studio (`Alt+M`).
    OpenStudio,
    /// Evento Push-to-Talk (tecla o botón de mouse presionado / soltado).
    PushToTalk {
        /// `true` cuando el usuario presiona la tecla/botón; `false` al soltar.
        pressed: bool,
    },
}

/// Modificadores de teclado combinables (`Alt`, `Ctrl`, `Shift`, `Win`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct HotkeyModifiers {
    /// Tecla `Alt`.
    pub alt: bool,
    /// Tecla `Ctrl`.
    pub ctrl: bool,
    /// Tecla `Shift`.
    pub shift: bool,
    /// Tecla `Win`.
    pub win: bool,
}

impl HotkeyModifiers {
    /// Indica si no hay ningún modificador activo.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        !self.alt && !self.ctrl && !self.shift && !self.win
    }
}

/// Botones de mouse soportados mediante Raw Input sin consumir clics del juego.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseHotkeyButton {
    /// Botón lateral 1 (`XBUTTON1` / Mouse4 / Atrás).
    Mouse4,
    /// Botón lateral 2 (`XBUTTON2` / Mouse5 / Adelante).
    Mouse5,
    /// Botón central / clic de rueda (`MBUTTON`).
    MouseMiddle,
}

/// Disparador parseado de un atajo: teclado (`VK_*` + modificadores) o botón de mouse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeyTrigger {
    /// Combinación de teclado con Virtual-Key code de Windows (`VK_*`).
    Keyboard {
        /// Modificadores exigidos (`Alt`, `Ctrl`, `Shift`, `Win`).
        modifiers: HotkeyModifiers,
        /// Código Virtual-Key de Windows (`0x08..=0xFE`).
        vk: u32,
    },
    /// Botón de mouse monitoreado vía Raw Input (`WM_INPUT`).
    Mouse(MouseHotkeyButton),
}

/// Asociación de una acción de Mamba con su disparador y etiqueta original.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyBindingEntry {
    /// Identificador numérico estable para `RegisterHotKey` (`1..=100`).
    pub register_id: i32,
    /// Acción asociada (en PTT se guarda `PushToTalk { pressed: true }` como marca).
    pub action: HotkeyAction,
    /// Disparador parseado.
    pub trigger: HotkeyTrigger,
    /// Etiqueta original del usuario (ej. `"Alt+F9"` o `"Mouse4"`).
    pub label: String,
}

/// Conjunto validado y libre de conflictos de todos los atajos configurados.
#[derive(Debug, Clone, Default)]
pub struct HotkeyBindings {
    /// Entradas de acciones discretas (SaveReplay, ToggleRecording, Bookmark, Screenshot, OpenStudio).
    pub actions: Vec<HotkeyBindingEntry>,
    /// Disparador opcional de Push-to-Talk (siempre procesado vía Raw Input para KeyDown + KeyUp).
    pub push_to_talk: Option<HotkeyTrigger>,
    /// Estado interno del PTT para ignorar auto-repeticiones del teclado y exigir un KeyUp real.
    ptt_pressed: Arc<AtomicBool>,
}

impl HotkeyBindings {
    /// Construye y valida los atajos a partir de [`HotkeysConfig`], detectando conflictos exactos.
    pub fn desde_config(cfg: &HotkeysConfig) -> Result<Self, MambaError> {
        let defs = [
            (1, HotkeyAction::SaveReplay, cfg.save_replay.as_str()),
            (
                2,
                HotkeyAction::ToggleRecording,
                cfg.toggle_recording.as_str(),
            ),
            (3, HotkeyAction::AddBookmark, cfg.add_bookmark.as_str()),
            (4, HotkeyAction::Screenshot, cfg.screenshot.as_str()),
            (5, HotkeyAction::OpenStudio, cfg.open_studio.as_str()),
        ];

        let mut actions = Vec::with_capacity(defs.len());
        for (id, action, raw) in defs {
            let trigger = parse_hotkey_binding(raw)?;
            if actions
                .iter()
                .any(|e: &HotkeyBindingEntry| e.trigger == trigger)
            {
                return Err(MambaError::Validacion {
                    campo: "hotkeys".to_owned(),
                    detalle: format!("conflicto de atajo global duplicado: '{raw}'"),
                });
            }
            actions.push(HotkeyBindingEntry {
                register_id: id,
                action,
                trigger,
                label: raw.trim().to_owned(),
            });
        }

        let push_to_talk = match &cfg.push_to_talk {
            Some(raw) if !raw.trim().is_empty() => {
                let trigger = parse_hotkey_binding(raw)?;
                if actions.iter().any(|e| e.trigger == trigger) {
                    return Err(MambaError::Validacion {
                        campo: "hotkeys.push_to_talk".to_owned(),
                        detalle: format!(
                            "la tecla de Push-to-Talk '{raw}' entra en conflicto con otro atajo global"
                        ),
                    });
                }
                Some(trigger)
            }
            _ => None,
        };

        Ok(Self {
            actions,
            push_to_talk,
            ptt_pressed: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Indica si hace falta registrar Raw Input de mouse (hotkeys de mouse o PTT de mouse).
    #[must_use]
    pub fn requiere_raw_mouse(&self) -> bool {
        self.actions
            .iter()
            .any(|e| matches!(e.trigger, HotkeyTrigger::Mouse(_)))
            || matches!(self.push_to_talk, Some(HotkeyTrigger::Mouse(_)))
    }

    /// Indica si hace falta registrar Raw Input de teclado (sólo cuando hay PTT de teclado).
    #[must_use]
    pub fn requiere_raw_teclado(&self) -> bool {
        matches!(self.push_to_talk, Some(HotkeyTrigger::Keyboard { .. }))
    }

    /// Busca la acción asociada a un `register_id` recibido en `WM_HOTKEY`.
    #[must_use]
    pub fn accion_por_register_id(&self, id: i32) -> Option<HotkeyAction> {
        self.actions
            .iter()
            .find(|e| e.register_id == id)
            .map(|e| e.action)
    }

    /// Evalúa un evento de botón de mouse de Raw Input y devuelve la acción correspondiente (si aplica).
    #[must_use]
    pub fn evaluar_mouse_raw(
        &self,
        button: MouseHotkeyButton,
        pressed: bool,
    ) -> Option<HotkeyAction> {
        if self.push_to_talk == Some(HotkeyTrigger::Mouse(button)) {
            return Some(HotkeyAction::PushToTalk { pressed });
        }
        if pressed {
            return self
                .actions
                .iter()
                .find(|e| e.trigger == HotkeyTrigger::Mouse(button))
                .map(|e| e.action);
        }
        None
    }

    /// Evalúa una tecla de Raw Input para Push-to-Talk (sin comprobar modificadores).
    ///
    /// Implementa una máquina de estados KeyDown/KeyUp: ignora auto-repeticiones repetidas del
    /// sistema y requiere un KeyUp real antes de volver a disparar.
    #[must_use]
    pub fn evaluar_tecla_ptt_raw(&self, vk: u32, pressed: bool) -> Option<HotkeyAction> {
        self.evaluar_tecla_ptt_raw_con_modificadores(vk, pressed, true)
    }

    /// Evalúa una tecla de Raw Input para PTT verificando que los modificadores activos coincidan
    /// exactamente con los configurados y aplicando la máquina de estados KeyDown/KeyUp.
    #[must_use]
    pub fn evaluar_tecla_ptt_raw_con_modificadores(
        &self,
        vk: u32,
        pressed: bool,
        modificadores_ok: bool,
    ) -> Option<HotkeyAction> {
        match self.push_to_talk {
            Some(HotkeyTrigger::Keyboard { vk: target_vk, .. }) if target_vk == vk => {
                if pressed {
                    if !modificadores_ok {
                        return None;
                    }
                    if self.ptt_pressed.swap(true, Ordering::AcqRel) {
                        // Auto-repetición del teclado mientras la tecla sigue presionada.
                        return None;
                    }
                    Some(HotkeyAction::PushToTalk { pressed: true })
                } else {
                    let estaba_presionada = self.ptt_pressed.swap(false, Ordering::AcqRel);
                    if !estaba_presionada {
                        return None;
                    }
                    Some(HotkeyAction::PushToTalk { pressed: false })
                }
            }
            _ => None,
        }
    }
}

/// Parsea una especificación de atajo legible (ej. `"Alt+F9"`, `"F8"`, `"Mouse4"`, `"CapsLock"`).
pub fn parse_hotkey_binding(raw: &str) -> Result<HotkeyTrigger, MambaError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MambaError::Validacion {
            campo: "hotkey".to_owned(),
            detalle: "el atajo no puede estar vacío".to_owned(),
        });
    }

    let lower_full = trimmed.to_ascii_lowercase();
    match lower_full.as_str() {
        "mouse4" | "xbutton1" | "mb4" => {
            return Ok(HotkeyTrigger::Mouse(MouseHotkeyButton::Mouse4));
        }
        "mouse5" | "xbutton2" | "mb5" => {
            return Ok(HotkeyTrigger::Mouse(MouseHotkeyButton::Mouse5));
        }
        "mousemiddle" | "middle" | "mb3" | "mouse3" => {
            return Ok(HotkeyTrigger::Mouse(MouseHotkeyButton::MouseMiddle));
        }
        _ => {}
    }

    let mut modifiers = HotkeyModifiers::default();
    let mut key_token: Option<&str> = None;

    for part in trimmed.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        match part.to_ascii_lowercase().as_str() {
            "alt" => modifiers.alt = true,
            "ctrl" | "control" => modifiers.ctrl = true,
            "shift" => modifiers.shift = true,
            "win" | "super" | "meta" => modifiers.win = true,
            _ => {
                if key_token.is_some() {
                    return Err(MambaError::Validacion {
                        campo: "hotkey".to_owned(),
                        detalle: format!("atajo con múltiples teclas principales: '{trimmed}'"),
                    });
                }
                key_token = Some(part);
            }
        }
    }

    let token = key_token.ok_or_else(|| MambaError::Validacion {
        campo: "hotkey".to_owned(),
        detalle: format!("falta la tecla principal en el atajo '{trimmed}'"),
    })?;

    let vk = token_a_vk(token).ok_or_else(|| MambaError::Validacion {
        campo: "hotkey".to_owned(),
        detalle: format!("tecla desconocida '{token}' en el atajo '{trimmed}'"),
    })?;

    // Combinaciones reservadas por Windows que cierran el juego o el escritorio: se rechazan
    // con error de validación para no dejar al usuario sin ventana o sin foco del juego.
    let reservada = matches!(
        (modifiers.alt, modifiers.ctrl, modifiers.win, vk),
        (true, _, _, 0x73)      // Alt+F4
            | (true, _, _, 0x09) // Alt+Tab
            | (_, _, true, 0x4C) // Win+L
            | (true, true, _, 0x2E) // Ctrl+Alt+Del
    );
    if reservada {
        return Err(MambaError::Validacion {
            campo: "hotkey".to_owned(),
            detalle: format!(
                "la combinación '{trimmed}' está reservada por Windows y puede cerrar el juego o bloquear el escritorio"
            ),
        });
    }
    if modifiers.is_empty() {
        warn!(
            atajo = %trimmed,
            "Atajo global sin modificadores: puede interferir con teclas usadas por el juego"
        );
    }

    Ok(HotkeyTrigger::Keyboard { modifiers, vk })
}

fn token_a_vk(token: &str) -> Option<u32> {
    let upper = token.to_ascii_uppercase();
    // F1..=F24 (0x70..=0x87)
    if let Some(rest) = upper.strip_prefix('F')
        && let Ok(num) = rest.parse::<u32>()
        && (1..=24).contains(&num)
    {
        return Some(0x70 + (num - 1));
    }

    // Letras A..=Z y dígitos 0..=9
    if upper.len() == 1 {
        let b = upper.as_bytes()[0];
        if b.is_ascii_uppercase() || b.is_ascii_digit() {
            return Some(u32::from(b));
        }
    }

    match upper.as_str() {
        "CAPSLOCK" | "CAPS" => Some(0x14),
        "SPACE" | "ESPACIO" => Some(0x20),
        "TAB" => Some(0x09),
        "ENTER" | "RETURN" => Some(0x0D),
        "ESC" | "ESCAPE" => Some(0x1B),
        "INSERT" | "INS" => Some(0x2D),
        "DELETE" | "DEL" => Some(0x2E),
        "HOME" => Some(0x24),
        "END" => Some(0x23),
        "PAGEUP" | "PGUP" => Some(0x21),
        "PAGEDOWN" | "PGDN" => Some(0x22),
        "PRINTSCREEN" | "PRTSC" => Some(0x2C),
        "PAUSE" => Some(0x13),
        "NUM0" => Some(0x60),
        "NUM1" => Some(0x61),
        "NUM2" => Some(0x62),
        "NUM3" => Some(0x63),
        "NUM4" => Some(0x64),
        "NUM5" => Some(0x65),
        "NUM6" => Some(0x66),
        "NUM7" => Some(0x67),
        "NUM8" => Some(0x68),
        "NUM9" => Some(0x69),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsea_teclas_mouse_y_detecta_conflictos() -> Result<(), MambaError> {
        let mut cfg = HotkeysConfig {
            push_to_talk: Some("Mouse4".to_owned()),
            ..HotkeysConfig::default()
        };
        let bindings = HotkeyBindings::desde_config(&cfg)?;

        assert_eq!(bindings.actions.len(), 5);
        assert_eq!(
            bindings.evaluar_mouse_raw(MouseHotkeyButton::Mouse4, true),
            Some(HotkeyAction::PushToTalk { pressed: true })
        );
        assert_eq!(
            bindings.evaluar_mouse_raw(MouseHotkeyButton::Mouse4, false),
            Some(HotkeyAction::PushToTalk { pressed: false })
        );

        // Conflicto explícito: PTT igual a SaveReplay
        cfg.push_to_talk = Some("F8".to_owned());
        assert!(HotkeyBindings::desde_config(&cfg).is_err());

        // Mouse5 como hotkey directo de Replay
        cfg.save_replay = "Mouse5".to_owned();
        cfg.push_to_talk = Some("N".to_owned());
        let b2 = HotkeyBindings::desde_config(&cfg)?;
        assert_eq!(
            b2.evaluar_mouse_raw(MouseHotkeyButton::Mouse5, true),
            Some(HotkeyAction::SaveReplay)
        );
        assert_eq!(
            b2.evaluar_tecla_ptt_raw(u32::from(b'N'), true),
            Some(HotkeyAction::PushToTalk { pressed: true })
        );
        Ok(())
    }

    #[test]
    fn rechaza_combos_reservadas_y_ptt_ignora_repeticiones_hasta_keyup() -> Result<(), MambaError> {
        assert!(parse_hotkey_binding("Alt+F4").is_err());
        assert!(parse_hotkey_binding("Alt+Tab").is_err());
        assert!(parse_hotkey_binding("Win+L").is_err());
        assert!(parse_hotkey_binding("Ctrl+Alt+Del").is_err());

        let cfg = HotkeysConfig {
            push_to_talk: Some("Ctrl+N".to_owned()),
            ..HotkeysConfig::default()
        };
        let bindings = HotkeyBindings::desde_config(&cfg)?;
        let vk = u32::from(b'N');
        assert_eq!(
            bindings.evaluar_tecla_ptt_raw_con_modificadores(vk, true, false),
            None
        );
        assert_eq!(
            bindings.evaluar_tecla_ptt_raw_con_modificadores(vk, true, true),
            Some(HotkeyAction::PushToTalk { pressed: true })
        );
        // Auto-repetición de keydown mientras sigue presionada se ignora.
        assert_eq!(
            bindings.evaluar_tecla_ptt_raw_con_modificadores(vk, true, true),
            None
        );
        assert_eq!(
            bindings.evaluar_tecla_ptt_raw_con_modificadores(vk, false, false),
            Some(HotkeyAction::PushToTalk { pressed: false })
        );
        assert_eq!(
            bindings.evaluar_tecla_ptt_raw_con_modificadores(vk, false, false),
            None
        );
        // Nuevo press sin modificadores correctos no dispara PTT.
        assert_eq!(
            bindings.evaluar_tecla_ptt_raw_con_modificadores(vk, true, false),
            None
        );
        Ok(())
    }
}
