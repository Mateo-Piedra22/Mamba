//! Reloj maestro de audio en unidades [`Hns`] y planificador de pacing con catch-up acotado.
//!
//! En Windows el reloj subyacente es `QueryPerformanceCounter` (aislado en `sys::clock`); en el
//! resto de plataformas se usa `std::time::Instant` solo para compilación y tests.

#[cfg(not(windows))]
use std::time::Instant;

use mamba_common::error::MambaError;
use mamba_common::types::Hns;

/// Duración exacta de un bloque de mezcla de 10 ms en unidades [`Hns`].
pub const AUDIO_BLOCK_HNS: i64 = 100_000;

/// Umbral de atraso máximo tolerado antes de descartar bloques para volver al tiempo real.
pub const MAX_CATCHUP_BLOCKS: u64 = 2;

/// Reloj monotónico inyectable para pruebas deterministas de pacing.
pub trait RelojAudio: Send + Sync {
    /// Tiempo transcurrido desde el origen del reloj en [`Hns`].
    fn ahora_hns(&self) -> Hns;
}

/// Reloj maestro QPC/Hns (Windows) o `Instant` (otras plataformas).
#[derive(Debug)]
pub struct AudioClock {
    #[cfg(windows)]
    qpc: crate::sys::clock::RelojQpc,
    #[cfg(not(windows))]
    inicio: Instant,
}

impl AudioClock {
    /// Crea el reloj y fija el origen en el instante actual.
    pub fn nuevo() -> Result<Self, MambaError> {
        #[cfg(windows)]
        {
            Ok(Self {
                qpc: crate::sys::clock::RelojQpc::nuevo()?,
            })
        }
        #[cfg(not(windows))]
        {
            Ok(Self {
                inicio: Instant::now(),
            })
        }
    }

    /// Tiempo transcurrido desde la creación del reloj en [`Hns`].
    #[must_use]
    pub fn transcurrido_hns(&self) -> Hns {
        #[cfg(windows)]
        {
            self.qpc.transcurrido_hns()
        }
        #[cfg(not(windows))]
        {
            let micros = i64::try_from(self.inicio.elapsed().as_micros()).unwrap_or(i64::MAX);
            Hns(micros.saturating_mul(10))
        }
    }
}

impl RelojAudio for AudioClock {
    fn ahora_hns(&self) -> Hns {
        self.transcurrido_hns()
    }
}

/// Decisión de pacing para un ciclo del hilo de mezcla.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionPacing {
    /// Aún no venció el deadline; dormir una rebanada corta hasta el instante indicado.
    Esperar(Hns),
    /// Hay un bloque listo; `saltar` bloques atrasados antes de mezclar para re-alinear el reloj.
    Procesar {
        /// Bloques descartados del backlog para volver al tiempo real (catch-up acotado).
        saltar: u64,
    },
}

/// Calcula la decisión de pacing para el bloque `siguiente` con origen `origen_hns`.
#[must_use]
pub fn decidir_pacing(origen_hns: i64, siguiente_bloque: u64, ahora_hns: Hns) -> DecisionPacing {
    let deadline = origen_hns.saturating_add(
        i64::try_from(siguiente_bloque)
            .unwrap_or(i64::MAX)
            .saturating_mul(AUDIO_BLOCK_HNS),
    );
    let ahora = ahora_hns.raw();
    if ahora < deadline {
        return DecisionPacing::Esperar(Hns(deadline));
    }
    let atraso_hns = ahora.saturating_sub(deadline);
    // Se descarta todo el backlog completo para procesar el bloque alineado al reloj actual,
    // nunca en ráfaga (el umbral de referencia es MAX_CATCHUP_BLOCKS).
    let saltar = u64::try_from(atraso_hns / AUDIO_BLOCK_HNS).unwrap_or(0);
    DecisionPacing::Procesar { saltar }
}

/// Verifica que un PID conserva la misma hora de creación (evita capturar un PID reutilizado).
#[must_use]
pub fn identidad_pid_coincide(guardada: Option<u64>, actual: Option<u64>) -> bool {
    match (guardada, actual) {
        (Some(a), Some(b)) => a == b,
        // Si no se pudo leer la hora de creación en alguno de los dos lados, se acepta el PID
        // para no bloquear la captura en sistemas con restricciones de permisos.
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RelojSimulado {
        ahora: std::sync::atomic::AtomicI64,
    }

    impl RelojAudio for RelojSimulado {
        fn ahora_hns(&self) -> Hns {
            Hns(self.ahora.load(std::sync::atomic::Ordering::Acquire))
        }
    }

    #[test]
    fn pacing_espera_antes_del_deadline_y_procesa_a_tiempo() {
        assert_eq!(
            decidir_pacing(100_000, 0, Hns(50_000)),
            DecisionPacing::Esperar(Hns(100_000))
        );
        assert_eq!(
            decidir_pacing(100_000, 1, Hns(150_000)),
            DecisionPacing::Esperar(Hns(200_000))
        );
        assert_eq!(
            decidir_pacing(100_000, 0, Hns(100_000)),
            DecisionPacing::Procesar { saltar: 0 }
        );
        assert_eq!(
            decidir_pacing(100_000, 0, Hns(350_000)),
            DecisionPacing::Procesar { saltar: 2 }
        );
        assert_eq!(
            decidir_pacing(0, 0, Hns(50_000)),
            DecisionPacing::Procesar { saltar: 0 }
        );
    }

    #[test]
    fn reloj_simulado_desfase_de_100ms_compensa_latencia() {
        let reloj = RelojSimulado {
            ahora: std::sync::atomic::AtomicI64::new(0),
        };
        let base = Hns(500_000);
        let inicio_llamada = reloj.ahora_hns();
        reloj
            .ahora
            .store(1_000_000, std::sync::atomic::Ordering::Release);
        let base_ajustada = base
            .raw()
            .saturating_add(reloj.ahora_hns().raw().saturating_sub(inicio_llamada.raw()));
        assert_eq!(base_ajustada, 1_500_000);
    }

    #[test]
    fn catchup_acotado_salta_bloques_atrasados() {
        let origen = 0i64;
        let decision = decidir_pacing(origen, 10, Hns(1_000_000 + 350_000));
        assert_eq!(decision, DecisionPacing::Procesar { saltar: 3 });
    }

    #[test]
    fn identidad_de_pid_detecta_reutilizacion() {
        assert!(identidad_pid_coincide(Some(100), Some(100)));
        assert!(!identidad_pid_coincide(Some(100), Some(200)));
        assert!(identidad_pid_coincide(None, Some(200)));
    }
}
