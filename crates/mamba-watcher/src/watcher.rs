//! Servicio de vigilancia de juegos en segundo plano con canal acotado (`SyncSender`).
//!
//! Emite transiciones limpias cuando:
//! - Se detecta un juego (FiveM prioritario) o cambia su perfil asociado.
//! - El juego detectado se cierra (para restaurar el perfil base).
//! - El usuario hace Alt-Tab fuera/dentro del juego (protección de privacidad).

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use mamba_common::error::MambaError;
use mamba_common::ipc::GameDetectedEvent;
use mamba_common::types::Pid;
use tracing::{debug, info, warn};

use crate::process_cache::{CachingProcessInspector, ProcessCacheConfig};
use crate::profiles::{
    GameDetectionOutcome, GameProfileMatcher, GameProfileRule, ProcessInspector,
};

/// Capacidad fija del canal acotado de eventos del watcher (prohibido `unbounded`).
pub const WATCHER_EVENT_CHANNEL_CAPACITY: usize = 64;

/// Configuración operativa del [`GameWatcherService`].
#[derive(Debug, Clone)]
pub struct GameWatcherConfig {
    /// Intervalo de sondeo pasivo en milisegundos (por defecto `500 ms`, `< 0.05 %` CPU).
    pub poll_interval_ms: u32,
    /// Habilita cambio automático de perfiles por juego.
    pub auto_switch_profiles: bool,
    /// Habilita pausa de privacidad al perder foco del juego en Alt-Tab.
    pub privacy_pause_on_alt_tab: bool,
}

impl Default for GameWatcherConfig {
    fn default() -> Self {
        Self {
            poll_interval_ms: 500,
            auto_switch_profiles: true,
            privacy_pause_on_alt_tab: true,
        }
    }
}

/// Eventos discretos emitidos por el watcher hacia el daemon (Composition Root).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatcherEvent {
    /// Se detectó un juego activo o cambiaron los PIDs de la familia FiveM.
    GameDetected(GameDetectedEvent),
    /// El juego que estaba activo finalizó su ejecución.
    GameExited {
        /// Nombre del juego que se cerró.
        previous_game: String,
    },
    /// Se debe aplicar o restaurar un perfil automático por juego.
    ProfileSwitched {
        /// Perfil coincidente (`None` significa restaurar configuración base).
        profile: Option<GameProfileRule>,
    },
    /// Cambió el estado de protección de privacidad en Alt-Tab.
    PrivacyPauseChanged {
        /// `true` si la captura debe pausarse/congelarse; `false` para reanudar.
        paused: bool,
        /// Ejecutable actualmente en primer plano (si se conoce).
        foreground_exe: Option<String>,
    },
}

/// Controlador clonable para recargar reglas de perfil en caliente en un watcher activo.
#[derive(Clone)]
pub struct WatcherControl {
    tx_reglas: Sender<Vec<GameProfileRule>>,
}

impl WatcherControl {
    /// Envía nuevas reglas al hilo del watcher; devuelve `Err` si el servicio ya se detuvo.
    pub fn actualizar_reglas(&self, reglas: Vec<GameProfileRule>) -> Result<(), MambaError> {
        self.tx_reglas
            .send(reglas)
            .map_err(|_| MambaError::Watcher {
                detalle: "el Game Watcher no está activo para recargar perfiles".to_owned(),
            })
    }
}

/// Estado incremental del evaluador del watcher (permite pruebas síncronas y ejecución en hilo).
pub struct GameWatcherEvaluator {
    matcher: GameProfileMatcher,
    auto_switch_profiles: bool,
    last_game_exe: Option<String>,
    last_game_title: Option<String>,
    last_profile_name: Option<String>,
    last_fivem_nui_count: usize,
    last_game_pids: Vec<Pid>,
    last_privacy_paused: bool,
}

impl GameWatcherEvaluator {
    /// Inicializa un evaluador con las reglas de perfil y la bandera de privacidad.
    pub fn nuevo(
        rules: Vec<GameProfileRule>,
        auto_switch_profiles: bool,
        privacy_pause_on_alt_tab: bool,
    ) -> Result<Self, MambaError> {
        let matcher = GameProfileMatcher::nuevo(rules, privacy_pause_on_alt_tab)?;
        Ok(Self {
            matcher,
            auto_switch_profiles,
            last_game_exe: None,
            last_game_title: None,
            last_profile_name: None,
            last_fivem_nui_count: 0,
            last_game_pids: Vec::new(),
            last_privacy_paused: false,
        })
    }

    /// Reemplaza las reglas de perfiles activas sin recrear el evaluador.
    pub fn actualizar_reglas(&mut self, rules: Vec<GameProfileRule>) -> Result<(), MambaError> {
        self.matcher.actualizar_perfiles(rules)
    }

    /// Restablece el estado de privacidad tras una caída del watcher (fail-open seguro).
    pub fn restablecer_privacidad(&mut self) {
        self.last_privacy_paused = false;
    }

    /// Ejecuta un ciclo de evaluación y devuelve únicamente los eventos que representan cambios.
    pub fn evaluar_ciclo(
        &mut self,
        inspector: &dyn ProcessInspector,
    ) -> Result<(GameDetectionOutcome, Vec<WatcherEvent>), MambaError> {
        let processes = inspector.list_processes()?;
        let foreground = inspector.foreground_window()?;
        let outcome = self.matcher.evaluar(&processes, foreground.as_ref());
        let mut events = Vec::new();

        let new_game_exe = outcome.active_game_exe.clone();
        let new_profile_name = outcome.matched_profile.as_ref().map(|p| p.name.clone());
        let new_nui_count = outcome.fivem_pids.nui_pids.len();
        let new_game_pids = outcome.game_pids.clone();

        // 1. Transición de entrada / cambio / salida de juego
        match (&self.last_game_exe, &new_game_exe) {
            (Some(prev_exe), None) => {
                let prev_title = self
                    .last_game_title
                    .take()
                    .unwrap_or_else(|| prev_exe.clone());
                events.push(WatcherEvent::GameExited {
                    previous_game: prev_title,
                });
                if self.auto_switch_profiles && self.last_profile_name.is_some() {
                    events.push(WatcherEvent::ProfileSwitched { profile: None });
                }
                self.last_profile_name = None;
                self.last_fivem_nui_count = 0;
                self.last_game_pids.clear();
            }
            (_, Some(cur_exe)) => {
                let changed_game = self.last_game_exe.as_deref() != Some(cur_exe.as_str());
                let changed_profile = self.last_profile_name != new_profile_name;
                let changed_nui = self.last_fivem_nui_count != new_nui_count;
                let changed_pids = self.last_game_pids != new_game_pids;

                if changed_game || changed_profile || changed_nui || changed_pids {
                    let title = outcome
                        .active_game_title
                        .clone()
                        .unwrap_or_else(|| cur_exe.clone());
                    events.push(WatcherEvent::GameDetected(GameDetectedEvent {
                        exe: cur_exe.clone(),
                        title: title.clone(),
                        matched_profile: new_profile_name.clone(),
                        fivem_pids: outcome.fivem_pids.clone(),
                        privacy_paused: outcome.privacy_paused,
                    }));
                    self.last_game_title = Some(title);
                    self.last_fivem_nui_count = new_nui_count;
                    self.last_game_pids = new_game_pids;
                }

                // El nombre de perfil visto se actualiza SIEMPRE para no reemitir eventos en
                // cada ciclo cuando `auto_switch_profiles` está desactivado (BUG-A7-019).
                if self.auto_switch_profiles && changed_profile {
                    events.push(WatcherEvent::ProfileSwitched {
                        profile: outcome.matched_profile.clone(),
                    });
                }
                self.last_profile_name = new_profile_name;
            }
            (None, None) => {
                self.last_game_pids.clear();
            }
        }

        // 2. Transición de privacidad Alt-Tab
        if outcome.privacy_paused != self.last_privacy_paused {
            events.push(WatcherEvent::PrivacyPauseChanged {
                paused: outcome.privacy_paused,
                foreground_exe: outcome.foreground_exe.clone(),
            });
            self.last_privacy_paused = outcome.privacy_paused;
        }

        self.last_game_exe = new_game_exe;
        Ok((outcome, events))
    }
}

/// Servicio en hilo dedicado del Game Watcher con parada limpia RAII y canal acotado.
pub struct GameWatcherService {
    stop_flag: Arc<AtomicBool>,
    privacy_paused: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    control: WatcherControl,
}

impl GameWatcherService {
    /// Inicia el hilo del watcher y devuelve el servicio junto al receptor acotado de eventos.
    ///
    /// El inspector se envuelve en un [`CachingProcessInspector`] con la política derivada del
    /// intervalo de sondeo pasivo (`1,5x` el intervalo, refresco por ciclo con juego activo): así
    /// los snapshots de Toolhelp y las asignaciones de nombres se reducen a la mitad en reposo
    /// (PRB-A7-018). Para inyectar otra política usar [`Self::iniciar_con_cache`].
    pub fn iniciar(
        inspector: Arc<dyn ProcessInspector>,
        rules: Vec<GameProfileRule>,
        config: GameWatcherConfig,
    ) -> Result<(Self, Receiver<WatcherEvent>), MambaError> {
        let intervalo_pasivo =
            Duration::from_millis(u64::from(config.poll_interval_ms.clamp(100, 5_000)));
        Self::iniciar_con_cache(
            inspector,
            rules,
            config,
            ProcessCacheConfig::para_poll_pasivo(intervalo_pasivo),
        )
    }

    /// Inicia el hilo del watcher con una política explícita de caché de enumeración de procesos.
    ///
    /// El worker marca la caché como «juego activo» antes de cada ciclo de evaluación, de modo que
    /// con FiveM en ejecución la lista se refresca en cada sondeo de ~150 ms y en reposo se
    /// reutiliza la instantánea durante `cache_config.ttl_pasivo`.
    pub fn iniciar_con_cache(
        inspector: Arc<dyn ProcessInspector>,
        rules: Vec<GameProfileRule>,
        config: GameWatcherConfig,
        cache_config: ProcessCacheConfig,
    ) -> Result<(Self, Receiver<WatcherEvent>), MambaError> {
        let mut evaluator = GameWatcherEvaluator::nuevo(
            rules,
            config.auto_switch_profiles,
            config.privacy_pause_on_alt_tab,
        )?;
        let (tx, rx): (SyncSender<WatcherEvent>, Receiver<WatcherEvent>) =
            mpsc::sync_channel(WATCHER_EVENT_CHANNEL_CAPACITY);
        let (tx_reglas, rx_reglas) = mpsc::channel::<Vec<GameProfileRule>>();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let privacy_paused = Arc::new(AtomicBool::new(false));

        let stop_worker = Arc::clone(&stop_flag);
        let privacy_worker = Arc::clone(&privacy_paused);
        let cache_worker = Arc::new(CachingProcessInspector::nuevo(inspector, cache_config));
        let poll_base_ms = u64::from(config.poll_interval_ms.clamp(100, 5_000));

        let worker = thread::Builder::new()
            .name("mamba-game-watcher".to_owned())
            .spawn(move || {
                info!(poll_ms = poll_base_ms, "Game Watcher iniciado");
                let mut pendientes: VecDeque<WatcherEvent> = VecDeque::new();
                let mut errores_consecutivos: u32 = 0;
                let mut ultimo_activo = false;

                while !stop_worker.load(Ordering::Acquire) {
                    if !drenar_pendientes(&tx, &mut pendientes) {
                        break;
                    }
                    while let Ok(reglas) = rx_reglas.try_recv() {
                        match evaluator.actualizar_reglas(reglas) {
                            Ok(()) => info!("Reglas de perfiles del Game Watcher recargadas en caliente"),
                            Err(err) => warn!(error = %err, "No se pudieron aplicar las nuevas reglas de perfiles"),
                        }
                    }
                    // PRB-A7-018: con juego activo se refresca la lista en cada sondeo (~150 ms);
                    // en reposo se reutiliza la instantánea cacheada durante el TTL pasivo.
                    cache_worker.establecer_juego_activo(ultimo_activo);
                    match evaluator.evaluar_ciclo(cache_worker.as_ref()) {
                        Ok((outcome, events)) => {
                            errores_consecutivos = 0;
                            privacy_worker.store(outcome.privacy_paused, Ordering::Release);
                            ultimo_activo = outcome.active_game_exe.is_some();
                            for ev in events {
                                pendientes.push_back(ev);
                                if pendientes.len() > 256
                                    && let Some(_descartado) = pendientes.pop_front()
                                {
                                    warn!(
                                        "Cola de eventos del Game Watcher excedió el tope; se descartó el evento más antiguo"
                                    );
                                }
                            }
                            if !drenar_pendientes(&tx, &mut pendientes) {
                                break;
                            }
                        }
                        Err(err) => {
                            errores_consecutivos = errores_consecutivos.saturating_add(1);
                            warn!(
                                error = %err,
                                errores = errores_consecutivos,
                                "Error en ciclo de sondeo de Game Watcher"
                            );
                            if errores_consecutivos >= 5 {
                                // Fail-open seguro (PRB-A7-021): si el inspector falla de forma
                                // persistente, no dejamos la captura congelada indefinidamente.
                                privacy_worker.store(false, Ordering::Release);
                                evaluator.restablecer_privacidad();
                                warn!(
                                    "Game Watcher falló 5 ciclos consecutivos; pausa de privacidad restablecida"
                                );
                            }
                        }
                    }

                    // Polling adaptativo (PRB-A7-019): 150 ms con juego activo, intervalo base en reposo.
                    let poll = if ultimo_activo {
                        Duration::from_millis(poll_base_ms.clamp(100, 150))
                    } else {
                        Duration::from_millis(poll_base_ms)
                    };
                    // Espera cooperativa en pasos cortos para responder rápido a `detener()`
                    let mut restante = poll;
                    while !restante.is_zero() && !stop_worker.load(Ordering::Acquire) {
                        let paso = restante.min(Duration::from_millis(50));
                        thread::sleep(paso);
                        restante = restante.saturating_sub(paso);
                    }
                }
                privacy_worker.store(false, Ordering::Release);
                info!("Game Watcher detenido limpiamente");
            })
            .map_err(|source| MambaError::Io {
                contexto: "lanzar hilo de Game Watcher".to_owned(),
                source,
            })?;

        Ok((
            Self {
                stop_flag,
                privacy_paused,
                worker: Some(worker),
                control: WatcherControl { tx_reglas },
            },
            rx,
        ))
    }

    /// Devuelve un controlador clonable para recargar perfiles en caliente.
    #[must_use]
    pub fn controlador(&self) -> WatcherControl {
        self.control.clone()
    }

    /// Bandera atómica lock-free consultable por el hilo de captura para congelar en Alt-Tab.
    #[must_use]
    pub fn privacy_paused_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.privacy_paused)
    }

    /// Indica si la protección de privacidad en Alt-Tab está activa en este instante.
    #[must_use]
    pub fn is_privacy_paused(&self) -> bool {
        self.privacy_paused.load(Ordering::Acquire)
    }

    /// Detiene el hilo del watcher de forma determinista y restablece la pausa de privacidad.
    pub fn detener(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.privacy_paused.store(false, Ordering::Release);
        if let Some(handle) = self.worker.take()
            && let Err(panic) = handle.join()
        {
            warn!(
                error = ?panic,
                "El hilo del Game Watcher terminó con pánico"
            );
        }
        self.privacy_paused.store(false, Ordering::Release);
    }
}

/// Vacía la cola local de eventos pendientes hacia el canal acotado. Devuelve `false` si el
/// receptor se desconectó (el hilo debe detenerse).
fn drenar_pendientes(
    tx: &SyncSender<WatcherEvent>,
    pendientes: &mut VecDeque<WatcherEvent>,
) -> bool {
    loop {
        let Some(ev) = pendientes.front().cloned() else {
            return true;
        };
        match tx.try_send(ev) {
            Ok(()) => {
                pendientes.pop_front();
            }
            Err(TrySendError::Full(_)) => {
                debug!(
                    pendientes = pendientes.len(),
                    "Canal acotado de Game Watcher lleno; eventos quedan en cola para reintento"
                );
                return true;
            }
            Err(TrySendError::Disconnected(_)) => {
                debug!("Receptor de Game Watcher desconectado; deteniendo hilo");
                return false;
            }
        }
    }
}

impl Drop for GameWatcherService {
    fn drop(&mut self) {
        self.detener();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::{FakeProcessInspector, ForegroundWindowInfo, ProcessSnapshot};
    use mamba_common::types::Pid;

    #[test]
    fn watcher_emite_deteccion_cambio_perfil_privacidad_y_salida() -> Result<(), MambaError> {
        let inspector = FakeProcessInspector::nuevo();
        let mut eval =
            GameWatcherEvaluator::nuevo(vec![GameProfileRule::fivem_predeterminado()], true, true)?;

        // 1. Sin juegos
        let (_out0, ev0) = eval.evaluar_ciclo(&inspector)?;
        assert!(ev0.is_empty());

        // 2. Arranca FiveM con foco
        inspector.set_processes(vec![
            ProcessSnapshot {
                pid: Pid(100),
                parent_pid: None,
                exe_name: "FiveM_b3258_GTAProcess.exe".to_owned(),
                exe_path: Some("C:\\FiveM\\FiveM_b3258_GTAProcess.exe".to_owned()),
                window_title: Some("FiveM".to_owned()),
            },
            ProcessSnapshot {
                pid: Pid(101),
                parent_pid: Some(Pid(100)),
                exe_name: "FiveM_b3258_ChromeBrowser.exe".to_owned(),
                exe_path: Some("C:\\FiveM\\FiveM_b3258_ChromeBrowser.exe".to_owned()),
                window_title: None,
            },
        ]);
        inspector.set_foreground(Some(ForegroundWindowInfo {
            pid: Pid(100),
            title: "FiveM".to_owned(),
            exe_name: Some("FiveM_b3258_GTAProcess.exe".to_owned()),
        }));
        let (_out1, ev1) = eval.evaluar_ciclo(&inspector)?;
        assert!(
            ev1.iter()
                .any(|e| matches!(e, WatcherEvent::GameDetected(_)))
        );
        assert!(
            ev1.iter()
                .any(|e| matches!(e, WatcherEvent::ProfileSwitched { profile: Some(_) }))
        );

        // 3. Alt-Tab a Discord
        inspector.set_foreground(Some(ForegroundWindowInfo {
            pid: Pid(500),
            title: "Discord".to_owned(),
            exe_name: Some("Discord.exe".to_owned()),
        }));
        let (_out2, ev2) = eval.evaluar_ciclo(&inspector)?;
        assert!(
            ev2.iter()
                .any(|e| matches!(e, WatcherEvent::PrivacyPauseChanged { paused: true, .. }))
        );

        // 4. Cierra FiveM → restaura perfil base y quita pausa
        inspector.set_processes(Vec::new());
        let (_out3, ev3) = eval.evaluar_ciclo(&inspector)?;
        assert!(
            ev3.iter()
                .any(|e| matches!(e, WatcherEvent::GameExited { .. }))
        );
        assert!(
            ev3.iter()
                .any(|e| matches!(e, WatcherEvent::ProfileSwitched { profile: None }))
        );
        assert!(
            ev3.iter()
                .any(|e| matches!(e, WatcherEvent::PrivacyPauseChanged { paused: false, .. }))
        );
        Ok(())
    }

    #[test]
    fn auto_switch_desactivado_no_reemite_y_detecta_cambio_de_pid() -> Result<(), MambaError> {
        let inspector = FakeProcessInspector::nuevo();
        let mut eval = GameWatcherEvaluator::nuevo(
            vec![GameProfileRule::fivem_predeterminado()],
            false,
            true,
        )?;
        inspector.set_processes(vec![ProcessSnapshot {
            pid: Pid(100),
            parent_pid: None,
            exe_name: "FiveM_b3258_GTAProcess.exe".to_owned(),
            exe_path: Some("C:\\FiveM\\FiveM_b3258_GTAProcess.exe".to_owned()),
            window_title: Some("FiveM".to_owned()),
        }]);
        let (_out1, ev1) = eval.evaluar_ciclo(&inspector)?;
        assert!(
            ev1.iter()
                .any(|e| matches!(e, WatcherEvent::GameDetected(_)))
        );
        assert!(
            !ev1.iter()
                .any(|e| matches!(e, WatcherEvent::ProfileSwitched { .. }))
        );

        // Segundo ciclo sin cambios: no debe reemitir nada (BUG-A7-019).
        let (_out2, ev2) = eval.evaluar_ciclo(&inspector)?;
        assert!(ev2.is_empty());

        // Mismo ejecutable pero PID distinto (reinicio del proceso): emite GameDetected.
        inspector.set_processes(vec![ProcessSnapshot {
            pid: Pid(102),
            parent_pid: None,
            exe_name: "FiveM_b3258_GTAProcess.exe".to_owned(),
            exe_path: Some("C:\\FiveM\\FiveM_b3258_GTAProcess.exe".to_owned()),
            window_title: Some("FiveM".to_owned()),
        }]);
        let (_out3, ev3) = eval.evaluar_ciclo(&inspector)?;
        assert!(
            ev3.iter()
                .any(|e| matches!(e, WatcherEvent::GameDetected(_)))
        );
        Ok(())
    }

    #[test]
    fn detener_limpia_pausa_privacidad() -> Result<(), MambaError> {
        let fake = Arc::new(FakeProcessInspector::nuevo());
        fake.set_processes(vec![ProcessSnapshot {
            pid: Pid(200),
            parent_pid: None,
            exe_name: "FiveM_b3258_GTAProcess.exe".to_owned(),
            exe_path: Some("C:\\FiveM\\FiveM_b3258_GTAProcess.exe".to_owned()),
            window_title: Some("FiveM".to_owned()),
        }]);
        fake.set_foreground(Some(ForegroundWindowInfo {
            pid: Pid(999),
            title: "Discord".to_owned(),
            exe_name: Some("Discord.exe".to_owned()),
        }));
        let inspector: Arc<dyn ProcessInspector> = fake.clone();
        let (mut servicio, _rx) = GameWatcherService::iniciar(
            inspector,
            vec![GameProfileRule::fivem_predeterminado()],
            GameWatcherConfig {
                poll_interval_ms: 100,
                auto_switch_profiles: true,
                privacy_pause_on_alt_tab: true,
            },
        )?;
        let flag = servicio.privacy_paused_flag();
        for _ in 0..40 {
            if flag.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(servicio.is_privacy_paused());
        servicio.detener();
        assert!(!servicio.is_privacy_paused());
        Ok(())
    }

    /// Inspector de prueba que cuenta enumeraciones reales y devuelve una lista fija.
    struct InspectorContador {
        procesos: Vec<ProcessSnapshot>,
        enumeraciones: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl ProcessInspector for InspectorContador {
        fn list_processes(&self) -> Result<Vec<ProcessSnapshot>, MambaError> {
            self.enumeraciones.fetch_add(1, Ordering::SeqCst);
            Ok(self.procesos.clone())
        }

        fn foreground_window(&self) -> Result<Option<ForegroundWindowInfo>, MambaError> {
            Ok(None)
        }
    }

    #[test]
    fn servicio_con_cache_pasivo_no_enumera_en_cada_ciclo() -> Result<(), MambaError> {
        let enumeraciones = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let inspector: Arc<dyn ProcessInspector> = Arc::new(InspectorContador {
            procesos: Vec::new(),
            enumeraciones: Arc::clone(&enumeraciones),
        });
        let (mut servicio, _rx) = GameWatcherService::iniciar_con_cache(
            inspector,
            vec![GameProfileRule::fivem_predeterminado()],
            GameWatcherConfig {
                poll_interval_ms: 100,
                auto_switch_profiles: true,
                privacy_pause_on_alt_tab: true,
            },
            ProcessCacheConfig {
                ttl_pasivo: Duration::from_secs(5),
                ttl_activo: Duration::ZERO,
            },
        )?;

        // Varios ciclos de sondeo dentro del TTL pasivo => una única enumeración real (PRB-A7-018).
        thread::sleep(Duration::from_millis(350));
        servicio.detener();
        assert_eq!(enumeraciones.load(Ordering::SeqCst), 1);
        Ok(())
    }
}
