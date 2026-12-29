//! Cálculos geométricos puros (Stretched 4:3 → 16:9, aspect-fit) y conversión exacta QPC → HNS.

use mamba_common::constants::HNS_PER_SECOND;
use mamba_common::types::Hns;

/// Rectángulo entero en coordenadas de píxeles compatible con `RECT` de Win32/D3D11.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RectI32 {
    /// Coordenada izquierda (inclusive).
    pub left: i32,
    /// Coordenada superior (inclusive).
    pub top: i32,
    /// Coordenada derecha (exclusiva).
    pub right: i32,
    /// Coordenada inferior (exclusiva).
    pub bottom: i32,
}

impl RectI32 {
    /// Crea un rectángulo desde origen `(0, 0)` con ancho y alto dados.
    #[must_use]
    pub fn desde_tamano(width: u32, height: u32) -> Self {
        Self {
            left: 0,
            top: 0,
            right: i32::try_from(width).unwrap_or(i32::MAX),
            bottom: i32::try_from(height).unwrap_or(i32::MAX),
        }
    }

    /// Ancho del rectángulo en píxeles.
    #[must_use]
    pub const fn width(self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    /// Alto del rectángulo en píxeles.
    #[must_use]
    pub const fn height(self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }
}

/// Calcula el rectángulo destino en la superficie de salida de `ID3D11VideoProcessor`.
///
/// - Si `stretch_4_3_to_16_9` está activo (FiveM PvP en `1440x1080`, `1280x960`, `1024x768`, etc.),
///   estira el cuadro completo a `(0, 0, dst_w, dst_h)` eliminando por completo las barras negras.
/// - En caso contrario, conserva la relación de aspecto centrando la imagen sin deformarla.
#[must_use]
pub fn calcular_rect_destino(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    stretch_4_3_to_16_9: bool,
) -> RectI32 {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return RectI32::desde_tamano(dst_w, dst_h);
    }
    if stretch_4_3_to_16_9 {
        return RectI32::desde_tamano(dst_w, dst_h);
    }

    let lhs = u64::from(src_w) * u64::from(dst_h);
    let rhs = u64::from(dst_w) * u64::from(src_h);
    if lhs == rhs {
        return RectI32::desde_tamano(dst_w, dst_h);
    }

    if lhs > rhs {
        // Origen más ancho que el destino: ajustar ancho completo y centrar verticalmente
        let scaled_h = (u64::from(dst_w) * u64::from(src_h) / u64::from(src_w)).max(2) as u32;
        let top = (dst_h.saturating_sub(scaled_h)) / 2;
        RectI32 {
            left: 0,
            top: i32::try_from(top).unwrap_or(0),
            right: i32::try_from(dst_w).unwrap_or(i32::MAX),
            bottom: i32::try_from(top.saturating_add(scaled_h)).unwrap_or(i32::MAX),
        }
    } else {
        // Origen más angosto (ej. 4:3 sin stretch): ajustar alto completo y centrar horizontalmente
        let scaled_w = (u64::from(dst_h) * u64::from(src_w) / u64::from(src_h)).max(2) as u32;
        let left = (dst_w.saturating_sub(scaled_w)) / 2;
        RectI32 {
            left: i32::try_from(left).unwrap_or(0),
            top: 0,
            right: i32::try_from(left.saturating_add(scaled_w)).unwrap_or(i32::MAX),
            bottom: i32::try_from(dst_h).unwrap_or(i32::MAX),
        }
    }
}

/// Convierte un delta entero de `QueryPerformanceCounter` (QPC) a [`Hns`] (`100 ns`)
/// usando aritmética exacta de 128 bits sin punto flotante (cero drift).
#[must_use]
pub fn qpc_delta_a_hns(delta_ticks: i64, qpc_frequency: i64) -> Hns {
    if delta_ticks <= 0 || qpc_frequency <= 0 {
        return Hns::ZERO;
    }
    let num = i128::from(delta_ticks) * i128::from(HNS_PER_SECOND);
    let hns = num / i128::from(qpc_frequency);
    Hns(i64::try_from(hns).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stretch_4_3_llena_16_9_sin_barras_negras() {
        let rect = calcular_rect_destino(1440, 1080, 1920, 1080, true);
        assert_eq!(
            rect,
            RectI32 {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }
        );
    }

    #[test]
    fn modo_sin_stretch_preserva_aspecto_4_3_centrado() {
        let rect = calcular_rect_destino(1440, 1080, 1920, 1080, false);
        assert_eq!(rect.width(), 1440);
        assert_eq!(rect.height(), 1080);
        assert_eq!(rect.left, 240);
        assert_eq!(rect.right, 1680);
    }

    #[test]
    fn conversion_qpc_a_hns_sin_drift_en_sesiones_largas() {
        // Frecuencia estándar moderna Windows: 10 MHz (10_000_000 ticks/s)
        // Sesión de 4 horas = 14_400 segundos
        let freq = 10_000_000_i64;
        let cuatro_horas_ticks = 14_400_i64 * freq;
        assert_eq!(
            qpc_delta_a_hns(cuatro_horas_ticks, freq),
            Hns(14_400 * HNS_PER_SECOND)
        );

        // Frecuencia alternativa (ej. 3_579_545 Hz) sin overflow
        let alt_freq = 3_579_545_i64;
        let diez_seg = alt_freq * 10;
        assert_eq!(
            qpc_delta_a_hns(diez_seg, alt_freq),
            Hns(10 * HNS_PER_SECOND)
        );
    }
}
