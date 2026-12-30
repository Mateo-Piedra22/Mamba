//! Reloj monotónico QPC (`QueryPerformanceCounter`) convertido a [`Hns`].
//!
//! Aislado en `sys/` para mantener todo `unsafe` fuera del resto del crate.

use mamba_common::error::MambaError;
use mamba_common::types::Hns;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

/// Reloj QPC inmutable compartido por el hilo de mezcla y el supervisor de topología.
#[derive(Debug, Clone, Copy)]
pub struct RelojQpc {
    frecuencia: i64,
    origen: i64,
}

impl RelojQpc {
    /// Captura la frecuencia QPC y el contador actual como origen del reloj.
    pub fn nuevo() -> Result<Self, MambaError> {
        let mut frecuencia = 0i64;
        // SAFETY: ambos punteros locales son válidos y la API no retiene referencias.
        unsafe { QueryPerformanceFrequency(&mut frecuencia) }.map_err(|e| MambaError::Audio {
            detalle: format!("QueryPerformanceFrequency falló: {e}"),
        })?;
        if frecuencia <= 0 {
            return Err(MambaError::Audio {
                detalle: "QueryPerformanceFrequency devolvió una frecuencia inválida".to_owned(),
            });
        }
        let mut contador = 0i64;
        // SAFETY: el puntero local es válido y la API no retiene referencias.
        unsafe { QueryPerformanceCounter(&mut contador) }.map_err(|e| MambaError::Audio {
            detalle: format!("QueryPerformanceCounter falló: {e}"),
        })?;
        Ok(Self {
            frecuencia,
            origen: contador,
        })
    }

    /// Tiempo transcurrido desde la creación del reloj en unidades [`Hns`] exactas.
    #[must_use]
    pub fn transcurrido_hns(&self) -> Hns {
        let mut contador = 0i64;
        // SAFETY: el puntero local es válido y la API no retiene referencias.
        if unsafe { QueryPerformanceCounter(&mut contador) }.is_err() {
            return Hns::ZERO;
        }
        convertir_delta_hns(contador.saturating_sub(self.origen), self.frecuencia)
    }
}

/// Convierte un delta de ticks QPC a [`Hns`] usando aritmética de 128 bits.
#[must_use]
pub fn convertir_delta_hns(delta_ticks: i64, frecuencia: i64) -> Hns {
    if delta_ticks <= 0 || frecuencia <= 0 {
        return Hns::ZERO;
    }
    let num = i128::from(delta_ticks).saturating_mul(10_000_000);
    let hns = num / i128::from(frecuencia);
    Hns(i64::try_from(hns).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversion_qpc_a_hns_es_exacta_y_sin_division_por_cero() {
        assert_eq!(convertir_delta_hns(10_000_000, 10_000_000), Hns(10_000_000));
        assert_eq!(convertir_delta_hns(100, 1_000), Hns(1_000_000));
        assert_eq!(convertir_delta_hns(-5, 1_000), Hns::ZERO);
        assert_eq!(convertir_delta_hns(5, 0), Hns::ZERO);
    }

    #[test]
    fn reloj_qpc_es_monotonico() {
        let Ok(reloj) = RelojQpc::nuevo() else {
            return;
        };
        let a = reloj.transcurrido_hns();
        let b = reloj.transcurrido_hns();
        assert!(b >= a);
    }
}
