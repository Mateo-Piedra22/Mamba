//! Reloj monotónico de alta resolución basado en `QueryPerformanceCounter` (QPC).
//!
//! Produce marcas temporales exactas en [`Hns`] (`100 ns`) relativas al inicio de sesión,
//! garantizando sincronización sin drift en sesiones de varias horas.

use mamba_common::error::MambaError;
use mamba_common::types::Hns;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

use crate::geometry::qpc_delta_a_hns;

/// Reloj monotónico QPC de sesión.
#[derive(Debug, Clone, Copy)]
pub struct QpcClock {
    frequency: i64,
    start_ticks: i64,
    last_hns: i64,
}

impl QpcClock {
    /// Captura la frecuencia del contador del sistema y el instante base `t = 0`.
    pub fn iniciar() -> Result<Self, MambaError> {
        let mut freq = 0i64;
        let mut start = 0i64;
        // SAFETY: `QueryPerformanceFrequency` y `QueryPerformanceCounter` escriben
        // en punteros locales válidos en la pila y siempre están disponibles desde Windows XP.
        unsafe {
            QueryPerformanceFrequency(&mut freq).map_err(|e| MambaError::Captura {
                detalle: format!("no se pudo leer QueryPerformanceFrequency: {e}"),
            })?;
            QueryPerformanceCounter(&mut start).map_err(|e| MambaError::Captura {
                detalle: format!("no se pudo leer QueryPerformanceCounter: {e}"),
            })?;
        }
        if freq <= 0 {
            return Err(MambaError::Captura {
                detalle: "frecuencia QPC inválida devuelta por Windows".to_owned(),
            });
        }
        Ok(Self {
            frequency: freq,
            start_ticks: start,
            last_hns: 0,
        })
    }

    /// Devuelve el tiempo transcurrido desde [`QpcClock::iniciar`] en unidades [`Hns`].
    ///
    /// Propaga errores de `QueryPerformanceCounter` y clampa a monotónico creciente para que
    /// los PTS nunca retrocedan. No aloca memoria ni toma locks.
    pub fn ahora_hns(&mut self) -> Result<Hns, MambaError> {
        let mut now = 0i64;
        // SAFETY: puntero válido en pila para leer el contador monotónico del hardware.
        unsafe { QueryPerformanceCounter(&mut now) }.map_err(|e| MambaError::Captura {
            detalle: format!("no se pudo leer QueryPerformanceCounter: {e}"),
        })?;
        let delta = now.saturating_sub(self.start_ticks);
        let calculado = qpc_delta_a_hns(delta, self.frequency).raw();
        let monotono = calculado.max(self.last_hns);
        self.last_hns = monotono;
        Ok(Hns(monotono))
    }

    /// Frecuencia QPC del hardware en ticks por segundo.
    #[must_use]
    pub const fn frequency(&self) -> i64 {
        self.frequency
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reloj_qpc_es_monotonico_y_exacto() -> Result<(), MambaError> {
        let mut clock = QpcClock::iniciar()?;
        assert!(clock.frequency() > 0);
        let t0 = clock.ahora_hns()?;
        std::thread::sleep(std::time::Duration::from_millis(10));
        let t1 = clock.ahora_hns()?;
        assert!(t1 >= t0);
        assert!(t1.raw() >= 50_000); // >= 5 ms en HNS
        Ok(())
    }
}
