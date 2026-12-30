//! Caché reutilizable de la enumeración de procesos del watcher (PRB-A7-018).
//!
//! `CreateToolhelp32Snapshot` + `Process32FirstW/NextW` enumeran y asignan un `String` por cada
//! proceso en cada ciclo de sondeo. Este módulo envuelve cualquier [`ProcessInspector`] y reutiliza
//! la última instantánea durante un TTL configurable, reduciendo snapshots de Toolhelp y
//! asignaciones de strings en los ciclos pasivos.
//!
//! **Trade-off documentado:**
//! - En reposo (`juego_activo == false`) la lista puede quedar obsoleta hasta `ttl_pasivo`. Con el
//!   valor derivado del sondeo pasivo (1,5x el intervalo; p. ej. 750 ms sobre 500 ms), las
//!   enumeraciones se reducen ~50 % y el arranque de un juego desde reposo puede tardar hasta
//!   ~`ttl_pasivo` ms en detectarse (el sondeo pasivo ya tenía latencia de hasta 500 ms).
//! - Con juego activo se usa `ttl_activo` (por defecto `Duration::ZERO`): cada ciclo de ~150 ms
//!   refresca la lista, por lo que los cambios de PID y el cierre de FiveM se detectan dentro del
//!   presupuesto de 150 ms.
//! - `foreground_window()` **nunca** se cachea: el foco y la privacidad Alt-Tab se leen frescos en
//!   cada ciclo para no demorar la pausa de captura.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mamba_common::error::MambaError;
use tracing::warn;

use crate::profiles::{ForegroundWindowInfo, ProcessInspector, ProcessSnapshot};

/// Política de vencimiento (TTL) de la caché de procesos.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessCacheConfig {
    /// TTL de la instantánea mientras no hay un juego activo (`Duration::ZERO` desactiva la caché).
    pub ttl_pasivo: Duration,
    /// TTL de la instantánea mientras hay un juego activo (`Duration::ZERO` refresca en cada ciclo).
    pub ttl_activo: Duration,
}

impl ProcessCacheConfig {
    /// Política derivada de un intervalo de sondeo pasivo: TTL pasivo = 1,5x el intervalo y
    /// refresco forzado (`ttl_activo = 0`) cuando hay un juego activo.
    #[must_use]
    pub fn para_poll_pasivo(intervalo_pasivo: Duration) -> Self {
        Self {
            ttl_pasivo: intervalo_pasivo.saturating_mul(3) / 2,
            ttl_activo: Duration::ZERO,
        }
    }
}

impl Default for ProcessCacheConfig {
    fn default() -> Self {
        Self::para_poll_pasivo(Duration::from_millis(500))
    }
}

#[derive(Debug)]
struct CacheEntry {
    capturada_en: Instant,
    procesos: Vec<ProcessSnapshot>,
}

/// Envoltorio de [`ProcessInspector`] que reutiliza la última enumeración de procesos bajo un TTL.
///
/// La caché sólo aplica a `list_processes`; `foreground_window` se delega sin cachear.
pub struct CachingProcessInspector {
    inner: Arc<dyn ProcessInspector>,
    config: ProcessCacheConfig,
    juego_activo: AtomicBool,
    cache: Mutex<Option<CacheEntry>>,
    enumeraciones: AtomicU64,
    aciertos: AtomicU64,
}

impl CachingProcessInspector {
    /// Crea el envoltorio sobre `inner` con la política de TTL `config`.
    #[must_use]
    pub fn nuevo(inner: Arc<dyn ProcessInspector>, config: ProcessCacheConfig) -> Self {
        Self {
            inner,
            config,
            juego_activo: AtomicBool::new(false),
            cache: Mutex::new(None),
            enumeraciones: AtomicU64::new(0),
            aciertos: AtomicU64::new(0),
        }
    }

    /// Marca si hay un juego activo; con `true` se aplica `ttl_activo` (por defecto refresco por ciclo).
    pub fn establecer_juego_activo(&self, activo: bool) {
        self.juego_activo.store(activo, Ordering::Release);
    }

    /// Indica si el último ciclo reportó un juego activo.
    #[must_use]
    pub fn juego_activo(&self) -> bool {
        self.juego_activo.load(Ordering::Acquire)
    }

    /// Cantidad de enumeraciones reales delegadas al inspector subyacente.
    #[must_use]
    pub fn enumeraciones(&self) -> u64 {
        self.enumeraciones.load(Ordering::Relaxed)
    }

    /// Cantidad de ciclos resueltos desde la caché sin enumerar procesos.
    #[must_use]
    pub fn aciertos(&self) -> u64 {
        self.aciertos.load(Ordering::Relaxed)
    }

    /// Descarta la instantánea cacheada; el próximo `list_processes` enumera de nuevo.
    pub fn invalidar(&self) {
        match self.cache.lock() {
            Ok(mut guard) => *guard = None,
            Err(_) => warn!("Mutex de caché de procesos envenenado; no se pudo invalidar"),
        }
    }

    fn ttl_vigente(&self) -> Duration {
        if self.juego_activo.load(Ordering::Acquire) {
            self.config.ttl_activo
        } else {
            self.config.ttl_pasivo
        }
    }
}

impl ProcessInspector for CachingProcessInspector {
    fn list_processes(&self) -> Result<Vec<ProcessSnapshot>, MambaError> {
        let ttl = self.ttl_vigente();
        if !ttl.is_zero() {
            let vigente = match self.cache.lock() {
                Ok(guard) => guard
                    .as_ref()
                    .filter(|entry| entry.capturada_en.elapsed() < ttl)
                    .map(|entry| entry.procesos.clone()),
                Err(_) => {
                    warn!("Mutex de caché de procesos envenenado; se enumera sin caché");
                    None
                }
            };
            if let Some(procesos) = vigente {
                self.aciertos.fetch_add(1, Ordering::Relaxed);
                return Ok(procesos);
            }
        }

        let procesos = self.inner.list_processes()?;
        self.enumeraciones.fetch_add(1, Ordering::Relaxed);
        match self.cache.lock() {
            Ok(mut guard) => {
                // Con TTL cero (juego activo) no guardamos una instantánea que luego pueda
                // devolverse obsoleta al volver al modo pasivo: limpiamos la caché.
                if ttl.is_zero() {
                    *guard = None;
                } else {
                    *guard = Some(CacheEntry {
                        capturada_en: Instant::now(),
                        procesos: procesos.clone(),
                    });
                }
            }
            Err(_) => warn!("Mutex de caché de procesos envenenado; instantánea no almacenada"),
        }
        Ok(procesos)
    }

    fn foreground_window(&self) -> Result<Option<ForegroundWindowInfo>, MambaError> {
        // Sin caché: la privacidad Alt-Tab necesita el foco real de este ciclo.
        self.inner.foreground_window()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::thread;

    use mamba_common::types::Pid;

    use crate::profiles::ProcessSnapshot;

    /// Inspector simulado que cuenta invocaciones reales y permite mutar la lista de procesos.
    struct InspectorContador {
        procesos: Mutex<Vec<ProcessSnapshot>>,
        llamadas_list: AtomicUsize,
        llamadas_foreground: AtomicUsize,
    }

    impl InspectorContador {
        fn nuevo(procesos: Vec<ProcessSnapshot>) -> Self {
            Self {
                procesos: Mutex::new(procesos),
                llamadas_list: AtomicUsize::new(0),
                llamadas_foreground: AtomicUsize::new(0),
            }
        }

        fn reemplazar(&self, procesos: Vec<ProcessSnapshot>) -> Result<(), MambaError> {
            let mut guard = self.procesos.lock().map_err(|_| MambaError::Watcher {
                detalle: "estado del inspector contador envenenado".to_owned(),
            })?;
            *guard = procesos;
            Ok(())
        }

        fn llamadas_list(&self) -> usize {
            self.llamadas_list.load(Ordering::SeqCst)
        }

        fn llamadas_foreground(&self) -> usize {
            self.llamadas_foreground.load(Ordering::SeqCst)
        }
    }

    impl ProcessInspector for InspectorContador {
        fn list_processes(&self) -> Result<Vec<ProcessSnapshot>, MambaError> {
            self.llamadas_list.fetch_add(1, Ordering::SeqCst);
            let guard = self.procesos.lock().map_err(|_| MambaError::Watcher {
                detalle: "estado del inspector contador envenenado".to_owned(),
            })?;
            Ok(guard.clone())
        }

        fn foreground_window(&self) -> Result<Option<ForegroundWindowInfo>, MambaError> {
            self.llamadas_foreground.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }
    }

    fn proceso(pid: u32, exe: &str) -> ProcessSnapshot {
        ProcessSnapshot {
            pid: Pid(pid),
            parent_pid: None,
            exe_name: exe.to_owned(),
            exe_path: Some(format!("C:\\FiveM\\{exe}")),
            window_title: None,
        }
    }

    #[test]
    fn ciclos_pasivos_reutilizan_la_instantanea_sin_enumerar() -> Result<(), MambaError> {
        let contador = Arc::new(InspectorContador::nuevo(vec![proceso(
            100,
            "FiveM_b3258_GTAProcess.exe",
        )]));
        let inner: Arc<dyn ProcessInspector> = contador.clone();
        let cache = CachingProcessInspector::nuevo(
            inner,
            ProcessCacheConfig {
                ttl_pasivo: Duration::from_secs(3600),
                ttl_activo: Duration::ZERO,
            },
        );

        const CICLOS: usize = 50;
        for _ in 0..CICLOS {
            let procesos = cache.list_processes()?;
            assert_eq!(procesos.len(), 1);
        }

        // 50 ciclos pasivos dentro del TTL => una sola enumeración real (99 % menos).
        assert_eq!(contador.llamadas_list(), 1);
        assert_eq!(cache.enumeraciones(), 1);
        assert_eq!(cache.aciertos(), (CICLOS - 1) as u64);

        // La ventana en foco no se cachea: se consulta siempre para privacidad Alt-Tab.
        for _ in 0..CICLOS {
            let _ = cache.foreground_window()?;
        }
        assert_eq!(contador.llamadas_foreground(), CICLOS);
        Ok(())
    }

    #[test]
    fn cambios_de_procesos_se_reflejan_al_expirar_el_ttl() -> Result<(), MambaError> {
        let contador = Arc::new(InspectorContador::nuevo(vec![proceso(
            100,
            "FiveM_b3258_GTAProcess.exe",
        )]));
        let inner: Arc<dyn ProcessInspector> = contador.clone();
        let cache = CachingProcessInspector::nuevo(
            inner,
            ProcessCacheConfig {
                ttl_pasivo: Duration::from_millis(120),
                ttl_activo: Duration::ZERO,
            },
        );

        let primera = cache.list_processes()?;
        assert_eq!(primera.first().map(|p| p.pid), Some(Pid(100)));
        assert_eq!(contador.llamadas_list(), 1);

        // Reinicio de FiveM: mismo exe, PID nuevo; dentro del TTL se sirve la caché (trade-off).
        contador.reemplazar(vec![proceso(200, "FiveM_b3258_GTAProcess.exe")])?;
        let cacheada = cache.list_processes()?;
        assert_eq!(contador.llamadas_list(), 1);
        assert_eq!(cacheada.first().map(|p| p.pid), Some(Pid(100)));

        // Pasado el TTL la siguiente consulta enumera y ve el PID nuevo (sin perder el cambio).
        thread::sleep(Duration::from_millis(200));
        let refrescada = cache.list_processes()?;
        assert_eq!(contador.llamadas_list(), 2);
        assert_eq!(refrescada.first().map(|p| p.pid), Some(Pid(200)));
        Ok(())
    }

    #[test]
    fn juego_activo_fuerza_refresco_inmediato_sin_esperar_ttl() -> Result<(), MambaError> {
        let contador = Arc::new(InspectorContador::nuevo(vec![proceso(
            100,
            "FiveM_b3258_GTAProcess.exe",
        )]));
        let inner: Arc<dyn ProcessInspector> = contador.clone();
        let cache = CachingProcessInspector::nuevo(
            inner,
            ProcessCacheConfig {
                ttl_pasivo: Duration::from_secs(3600),
                ttl_activo: Duration::ZERO,
            },
        );

        let primera = cache.list_processes()?;
        assert_eq!(primera.first().map(|p| p.pid), Some(Pid(100)));

        // Con juego activo (TTL 0) el cambio de PID se ve en el ciclo siguiente (<150 ms).
        contador.reemplazar(vec![proceso(300, "FiveM_b3258_GTAProcess.exe")])?;
        cache.establecer_juego_activo(true);
        let activa = cache.list_processes()?;
        assert_eq!(contador.llamadas_list(), 2);
        assert_eq!(activa.first().map(|p| p.pid), Some(Pid(300)));

        // Cierre: la lista vacía también se refleja de inmediato en modo activo.
        contador.reemplazar(Vec::new())?;
        let cerrada = cache.list_processes()?;
        assert_eq!(contador.llamadas_list(), 3);
        assert!(cerrada.is_empty());

        // Al volver a reposo no debe quedar una instantánea obsoleta cacheada del modo activo.
        cache.establecer_juego_activo(false);
        let pasiva = cache.list_processes()?;
        assert!(pasiva.is_empty());
        assert_eq!(contador.llamadas_list(), 4);
        Ok(())
    }

    #[test]
    fn politica_por_defecto_deriva_ttl_del_poll_pasivo() {
        let cfg = ProcessCacheConfig::para_poll_pasivo(Duration::from_millis(500));
        assert_eq!(cfg.ttl_pasivo, Duration::from_millis(750));
        assert_eq!(cfg.ttl_activo, Duration::ZERO);
        assert_eq!(ProcessCacheConfig::default(), cfg);
    }
}
