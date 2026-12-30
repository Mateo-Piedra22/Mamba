//! Modelo visual puro de la cápsula HUD ("Obsidian & Venom") y lógica de visibilidad/toasts.

use mamba_common::config::{HudConfig, HudCorner, HudScale};
use mamba_common::types::Milliseconds;

/// Duración estándar en milisegundos de un toast temporal en la cápsula HUD (`2.5 s`).
pub const HUD_TOAST_DURATION_MS: u64 = 2_500;

/// Color RGBA normalizado (`0.0..=1.0`) derivado de `styles/tokens.css`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HudColorRgba {
    /// Rojo (`0.0..=1.0`).
    pub r: f32,
    /// Verde (`0.0..=1.0`).
    pub g: f32,
    /// Azul (`0.0..=1.0`).
    pub b: f32,
    /// Alfa (`0.0..=1.0`).
    pub a: f32,
}

impl HudColorRgba {
    /// Construye un color desde componentes `0..=255` y alfa `0.0..=1.0`.
    #[must_use]
    pub const fn desde_rgb(r: u8, g: u8, b: u8, a: f32) -> Self {
        Self {
            r: (r as f32) / 255.0,
            g: (g as f32) / 255.0,
            b: (b as f32) / 255.0,
            a,
        }
    }
}

/// Superficie base `--mamba-bg-surface` (`#0E1217`) con transparencia elegante.
pub const COLOR_SURFACE_OBSIDIAN: HudColorRgba = HudColorRgba::desde_rgb(0x0E, 0x12, 0x17, 0.92);
/// Borde sutil `--mamba-border-subtle` (`rgba(255,255,255,0.06)` exacto de `styles/tokens.css`).
pub const COLOR_BORDER_SUBTLE: HudColorRgba = HudColorRgba::desde_rgb(0xFF, 0xFF, 0xFF, 0.06);
/// Acento primario `--mamba-venom` (`#00E676`).
pub const COLOR_ACCENT_VENOM: HudColorRgba = HudColorRgba::desde_rgb(0x00, 0xE6, 0x76, 1.0);
/// Estado grabando `--mamba-rec` (`#FF3B5C`).
pub const COLOR_STATUS_REC: HudColorRgba = HudColorRgba::desde_rgb(0xFF, 0x3B, 0x5C, 1.0);
/// Advertencia `--mamba-warn` (`#FFB020`).
pub const COLOR_STATUS_WARN: HudColorRgba = HudColorRgba::desde_rgb(0xFF, 0xB0, 0x20, 1.0);
/// Información `--mamba-info` (`#38BDF8`).
pub const COLOR_STATUS_INFO: HudColorRgba = HudColorRgba::desde_rgb(0x38, 0xBD, 0xF8, 1.0);
/// Texto principal `--mamba-text-primary` (`#F1F5F3`).
pub const COLOR_TEXT_PRIMARY: HudColorRgba = HudColorRgba::desde_rgb(0xF1, 0xF5, 0xF3, 1.0);
/// Texto secundario `--mamba-text-secondary` (`#96A59F`).
pub const COLOR_TEXT_SECONDARY: HudColorRgba = HudColorRgba::desde_rgb(0x96, 0xA5, 0x9F, 1.0);

/// Estado operativo principal proyectado en la cápsula HUD.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum HudPillState {
    /// Sin captura activa ni Replay armado.
    #[default]
    Idle,
    /// Instant Replay armado y acumulando GOPs.
    ReplayArmed {
        /// Duración configurada de la ventana en segundos.
        duration_secs: u32,
        /// Segundos actualmente llenos en el buffer.
        fill_secs: u32,
    },
    /// Grabación de sesión completa en vivo.
    Recording {
        /// Tiempo transcurrido de grabación en milisegundos.
        elapsed_ms: Milliseconds,
        /// Indica si la captura está pausada por privacidad en Alt-Tab.
        privacy_paused: bool,
    },
    /// Volcando clip de Instant Replay al disco.
    Saving,
}

/// Tipo de notificación efímera (toast) mostrada por la cápsula HUD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HudToastKind {
    /// Confirmación de Instant Replay o clip guardado (`F8`).
    ClipSaved {
        /// Duración del clip guardado en segundos.
        duration_secs: u32,
        /// Nombre del juego (ej. `"FiveM"`).
        game_name: String,
    },
    /// Confirmación de marcador agregado (`F7`).
    BookmarkAdded {
        /// Número de marcador (`1`, `2`, ...).
        index: u32,
        /// Etiqueta opcional del marcador.
        label: String,
    },
    /// Confirmación de captura de pantalla guardada (`F11`).
    ScreenshotSaved {
        /// Extensión (`"PNG"` o `"WebP"`).
        format_label: String,
    },
    /// Alerta cuando el usuario habla con el micrófono muteado en Mamba.
    MicMutedWhileSpeaking,
    /// Confirmación de grabación interrumpida recuperada al arrancar.
    RecordingRecovered {
        /// Juego inferido de la grabación recuperada.
        game_name: String,
        /// Duración recuperada en segundos.
        duration_secs: u32,
    },
    /// Aviso breve al pausar captura por privacidad en Alt-Tab.
    PrivacyPaused,
}

/// Toast activo con texto ya formateado y color semántico.
#[derive(Debug, Clone, PartialEq)]
pub struct HudToast {
    /// Tipo semántico del toast.
    pub kind: HudToastKind,
    /// Texto visible en español rioplatense (`es-AR`).
    pub text: String,
    /// Color del punto/acento semántico del toast.
    pub accent: HudColorRgba,
}

impl HudToast {
    /// Construye un toast formateado en español (`es-AR`) a partir de su tipo semántico.
    #[must_use]
    pub fn desde_tipo(kind: HudToastKind) -> Self {
        let (text, accent) = match &kind {
            HudToastKind::ClipSaved {
                duration_secs,
                game_name,
            } => (
                format!(
                    "✓ Clip guardado · {} · {}",
                    formatear_cronometro(Milliseconds(u64::from(*duration_secs) * 1_000)),
                    game_name
                ),
                COLOR_ACCENT_VENOM,
            ),
            HudToastKind::BookmarkAdded { index, label } => {
                let txt = if label.is_empty() || label == &format!("Marcador #{index}") {
                    format!("⚑ Marcador #{index}")
                } else {
                    format!("⚑ Marcador #{index} · {label}")
                };
                (txt, COLOR_ACCENT_VENOM)
            }
            HudToastKind::ScreenshotSaved { format_label } => (
                format!("✓ Captura guardada ({format_label})"),
                COLOR_STATUS_INFO,
            ),
            HudToastKind::MicMutedWhileSpeaking => (
                "⚠ Mic silenciado mientras hablás".to_owned(),
                COLOR_STATUS_WARN,
            ),
            HudToastKind::RecordingRecovered {
                game_name,
                duration_secs,
            } => (
                format!(
                    "✓ Grabación recuperada · {} · {}",
                    formatear_cronometro(Milliseconds(u64::from(*duration_secs) * 1_000)),
                    game_name
                ),
                COLOR_STATUS_INFO,
            ),
            HudToastKind::PrivacyPaused => (
                "Privacidad Alt-Tab · Captura pausada".to_owned(),
                COLOR_STATUS_WARN,
            ),
        };
        Self { kind, text, accent }
    }
}

/// Instantánea completa del estado visual que debe renderizar el adaptador DirectComposition.
#[derive(Debug, Clone, PartialEq)]
pub struct HudVisualSnapshot {
    /// Configuración visual vigente (`enabled`, esquina, escala, opacidad, auto-hide).
    pub config: HudConfig,
    /// Estado principal de la cápsula.
    pub state: HudPillState,
    /// Indica si el micrófono está silenciado en el mezclador de Mamba.
    pub mic_muted: bool,
    /// Indica si se detectó voz mientras el micrófono está muteado.
    pub mic_muted_speaking: bool,
    /// Toast temporal actualmente visible (expira a los `2.5 s`).
    pub active_toast: Option<HudToast>,
}

/// Plan geométrico y textual calculado a partir de un [`HudVisualSnapshot`].
#[derive(Debug, Clone, PartialEq)]
pub struct HudRenderPlan {
    /// Si es `false`, la ventana HUD se oculta sin consumir recursos de composición.
    pub visible: bool,
    /// Texto principal de la cápsula (ej. `"REC 01:42"` o `"✓ Clip guardado · 02:00 · FiveM"`).
    pub primary_text: String,
    /// Etiqueta secundaria opcional (ej. `"MIC MUTE"` o `"Privacidad"`).
    pub secondary_badge: Option<String>,
    /// Color del indicador circular luminoso.
    pub dot_color: HudColorRgba,
    /// Color del borde o acento si hay alerta activa.
    pub border_color: HudColorRgba,
    /// Opacidad efectiva (`0.20..=1.0`).
    pub opacity: f32,
    /// Ancho sugerido de la cápsula en píxeles lógicos.
    pub width_px: i32,
    /// Alto sugerido de la cápsula en píxeles lógicos.
    pub height_px: i32,
    /// Esquina configurada.
    pub corner: HudCorner,
    /// Offset X desde el borde en píxeles.
    pub offset_x: i32,
    /// Offset Y desde el borde en píxeles.
    pub offset_y: i32,
}

impl HudVisualSnapshot {
    /// Calcula el plan visual y geométrico determinista para el renderizador.
    #[must_use]
    pub fn calcular_plan(&self) -> HudRenderPlan {
        let scale_factor = match self.config.scale {
            HudScale::Small => 0.85_f32,
            HudScale::Medium => 1.0_f32,
            HudScale::Large => 1.2_f32,
        };
        let opacity = (f32::from(self.config.opacity_pct.clamp(20, 100))) / 100.0;

        if !self.config.enabled {
            return HudRenderPlan {
                visible: false,
                primary_text: String::new(),
                secondary_badge: None,
                dot_color: COLOR_TEXT_SECONDARY,
                border_color: COLOR_BORDER_SUBTLE,
                opacity,
                width_px: 260,
                height_px: 40,
                corner: self.config.corner,
                offset_x: self.config.offset_x,
                offset_y: self.config.offset_y,
            };
        }

        // Prioridad 1: alerta activa "Mic silenciado mientras hablás"
        if self.mic_muted && self.mic_muted_speaking {
            let text = "Mic silenciado mientras hablás".to_owned();
            return HudRenderPlan {
                visible: true,
                width_px: calcular_ancho_capsula(&text, None, scale_factor),
                height_px: (42.0 * scale_factor) as i32,
                primary_text: text,
                secondary_badge: Some("MIC".to_owned()),
                dot_color: COLOR_STATUS_WARN,
                border_color: COLOR_STATUS_WARN,
                opacity,
                corner: self.config.corner,
                offset_x: self.config.offset_x,
                offset_y: self.config.offset_y,
            };
        }

        // Prioridad 2: toast efímero activo ("Clip guardado", "Marcador #N", etc.)
        if let Some(toast) = &self.active_toast {
            let secondary = if self.mic_muted {
                Some("MIC MUTE".to_owned())
            } else {
                None
            };
            return HudRenderPlan {
                visible: true,
                width_px: calcular_ancho_capsula(&toast.text, secondary.as_deref(), scale_factor),
                height_px: (42.0 * scale_factor) as i32,
                primary_text: toast.text.clone(),
                secondary_badge: secondary,
                dot_color: toast.accent,
                border_color: COLOR_BORDER_SUBTLE,
                opacity,
                corner: self.config.corner,
                offset_x: self.config.offset_x,
                offset_y: self.config.offset_y,
            };
        }

        // Prioridad 3: estado permanente (Recording / Saving / ReplayArmed / Idle)
        let secondary = if self.mic_muted {
            Some("MIC MUTE".to_owned())
        } else {
            None
        };

        match &self.state {
            HudPillState::Idle => HudRenderPlan {
                visible: false,
                primary_text: String::new(),
                secondary_badge: None,
                dot_color: COLOR_TEXT_SECONDARY,
                border_color: COLOR_BORDER_SUBTLE,
                opacity,
                width_px: 200,
                height_px: (38.0 * scale_factor) as i32,
                corner: self.config.corner,
                offset_x: self.config.offset_x,
                offset_y: self.config.offset_y,
            },
            HudPillState::ReplayArmed {
                duration_secs,
                fill_secs,
            } => {
                if self.config.auto_hide_when_armed {
                    return HudRenderPlan {
                        visible: false,
                        primary_text: String::new(),
                        secondary_badge: None,
                        dot_color: COLOR_ACCENT_VENOM,
                        border_color: COLOR_BORDER_SUBTLE,
                        opacity,
                        width_px: 220,
                        height_px: (38.0 * scale_factor) as i32,
                        corner: self.config.corner,
                        offset_x: self.config.offset_x,
                        offset_y: self.config.offset_y,
                    };
                }
                let shown = (*fill_secs).min(*duration_secs);
                let text = format!(
                    "REPLAY · {} / {}",
                    formatear_cronometro(Milliseconds(u64::from(shown) * 1_000)),
                    formatear_cronometro(Milliseconds(u64::from(*duration_secs) * 1_000))
                );
                HudRenderPlan {
                    visible: true,
                    width_px: calcular_ancho_capsula(&text, secondary.as_deref(), scale_factor),
                    height_px: (38.0 * scale_factor) as i32,
                    primary_text: text,
                    secondary_badge: secondary,
                    dot_color: COLOR_ACCENT_VENOM,
                    border_color: COLOR_BORDER_SUBTLE,
                    opacity,
                    corner: self.config.corner,
                    offset_x: self.config.offset_x,
                    offset_y: self.config.offset_y,
                }
            }
            HudPillState::Recording {
                elapsed_ms,
                privacy_paused,
            } => {
                let text = if *privacy_paused {
                    format!("PAUSA PRIVACIDAD · {}", formatear_cronometro(*elapsed_ms))
                } else {
                    format!("REC {}", formatear_cronometro(*elapsed_ms))
                };
                let dot = if *privacy_paused {
                    COLOR_STATUS_WARN
                } else {
                    COLOR_STATUS_REC
                };
                HudRenderPlan {
                    visible: true,
                    width_px: calcular_ancho_capsula(&text, secondary.as_deref(), scale_factor),
                    height_px: (40.0 * scale_factor) as i32,
                    primary_text: text,
                    secondary_badge: secondary,
                    dot_color: dot,
                    border_color: if *privacy_paused {
                        COLOR_STATUS_WARN
                    } else {
                        COLOR_BORDER_SUBTLE
                    },
                    opacity,
                    corner: self.config.corner,
                    offset_x: self.config.offset_x,
                    offset_y: self.config.offset_y,
                }
            }
            HudPillState::Saving => {
                let text = "Guardando clip...".to_owned();
                HudRenderPlan {
                    visible: true,
                    width_px: calcular_ancho_capsula(&text, secondary.as_deref(), scale_factor),
                    height_px: (40.0 * scale_factor) as i32,
                    primary_text: text,
                    secondary_badge: secondary,
                    dot_color: COLOR_ACCENT_VENOM,
                    border_color: COLOR_BORDER_SUBTLE,
                    opacity,
                    corner: self.config.corner,
                    offset_x: self.config.offset_x,
                    offset_y: self.config.offset_y,
                }
            }
        }
    }
}

/// Formatea milisegundos en cronómetro tabular `MM:SS` o `HH:MM:SS`.
#[must_use]
pub fn formatear_cronometro(ms: Milliseconds) -> String {
    let total_secs = ms.raw() / 1_000;
    let hours = total_secs / 3_600;
    let mins = (total_secs % 3_600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours:02}:{mins:02}:{secs:02}")
    } else {
        format!("{mins:02}:{secs:02}")
    }
}

fn calcular_ancho_capsula(primary: &str, secondary: Option<&str>, scale: f32) -> i32 {
    let chars_main = primary.chars().count();
    let chars_sec = secondary.map_or(0, |s| s.chars().count() + 4);
    let base = 56.0 + ((chars_main + chars_sec) as f32) * 8.2;
    ((base * scale).clamp(160.0, 520.0)) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cronometro_y_prioridad_de_estados_hud() {
        assert_eq!(formatear_cronometro(Milliseconds(0)), "00:00");
        assert_eq!(formatear_cronometro(Milliseconds(125_000)), "02:05");
        assert_eq!(formatear_cronometro(Milliseconds(3_723_000)), "01:02:03");

        let mut snap = HudVisualSnapshot {
            config: HudConfig {
                auto_hide_when_armed: true,
                ..HudConfig::default()
            },
            state: HudPillState::ReplayArmed {
                duration_secs: 120,
                fill_secs: 45,
            },
            mic_muted: false,
            mic_muted_speaking: false,
            active_toast: None,
        };
        // Auto-hide oculta cuando Replay está armado y no hay toast
        assert!(!snap.calcular_plan().visible);

        // Toast "Clip guardado" lo vuelve visible
        snap.active_toast = Some(HudToast::desde_tipo(HudToastKind::ClipSaved {
            duration_secs: 120,
            game_name: "FiveM".to_owned(),
        }));
        let plan_toast = snap.calcular_plan();
        assert!(plan_toast.visible);
        assert!(plan_toast.primary_text.contains("Clip guardado"));
        assert!(plan_toast.primary_text.contains("FiveM"));

        // Alerta "Mic silenciado mientras hablás" tiene máxima prioridad
        snap.mic_muted = true;
        snap.mic_muted_speaking = true;
        let plan_mic = snap.calcular_plan();
        assert!(plan_mic.visible);
        assert_eq!(plan_mic.primary_text, "Mic silenciado mientras hablás");
    }

    #[test]
    fn tokens_hud_coinciden_con_styles_tokens_css() {
        let css = include_str!("../../../styles/tokens.css");
        let esperados = [
            ("--mamba-bg-surface: #0e1217", (0x0E, 0x12, 0x17)),
            ("--mamba-venom: #00e676", (0x00, 0xE6, 0x76)),
            ("--mamba-rec: #ff3b5c", (0xFF, 0x3B, 0x5C)),
            ("--mamba-warn: #ffb020", (0xFF, 0xB0, 0x20)),
            ("--mamba-info: #38bdf8", (0x38, 0xBD, 0xF8)),
            ("--mamba-text-primary: #f1f5f3", (0xF1, 0xF5, 0xF3)),
            ("--mamba-text-secondary: #96a59f", (0x96, 0xA5, 0x9F)),
        ];
        for (token, _) in esperados {
            assert!(css.contains(token), "falta token en tokens.css: {token}");
        }
        assert!(
            css.contains("--mamba-border-subtle: rgba(255, 255, 255, 0.06)"),
            "tokens.css cambió --mamba-border-subtle; actualizar COLOR_BORDER_SUBTLE"
        );

        let rgb = |c: HudColorRgba| -> (u8, u8, u8) {
            (
                (c.r * 255.0).round() as u8,
                (c.g * 255.0).round() as u8,
                (c.b * 255.0).round() as u8,
            )
        };
        assert_eq!(rgb(COLOR_SURFACE_OBSIDIAN), (0x0E, 0x12, 0x17));
        assert_eq!(rgb(COLOR_ACCENT_VENOM), (0x00, 0xE6, 0x76));
        assert_eq!(rgb(COLOR_STATUS_REC), (0xFF, 0x3B, 0x5C));
        assert_eq!(rgb(COLOR_STATUS_WARN), (0xFF, 0xB0, 0x20));
        assert_eq!(rgb(COLOR_STATUS_INFO), (0x38, 0xBD, 0xF8));
        assert_eq!(rgb(COLOR_TEXT_PRIMARY), (0xF1, 0xF5, 0xF3));
        assert_eq!(rgb(COLOR_TEXT_SECONDARY), (0x96, 0xA5, 0x9F));
        assert!((COLOR_BORDER_SUBTLE.a - 0.06).abs() < 1e-6);
    }
}
