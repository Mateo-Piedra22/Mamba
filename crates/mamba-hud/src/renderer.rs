//! Controlador asíncrono del HUD sobre canal acotado (`SyncSender`) y puerto [`HudRenderer`].
//!
//! El hilo principal del daemon envía comandos ligeros ([`HudCommand`]) mediante `try_send`
//! sin bloquear nunca el pipeline de captura ni el servidor IPC.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mamba_common::config::HudConfig;
use mamba_common::error::MambaError;
use tracing::{debug, warn};

use crate::model::{
    HUD_TOAST_DURATION_MS, HudPillState, HudRenderPlan, HudToast, HudToastKind, HudVisualSnapshot,
};
use crate::sound::{HudSoundCue, SoundFeedbackPlayer};

/// Capacidad fija del canal acotado de comandos hacia el hilo del HUD.
pub const HUD_COMMAND_CHANNEL_CAPACITY: usize = 32;

/// Puerto hexagonal para renderizar la cápsula HUD (DirectComposition real o Fake en CI).
///
/// Se instancia dentro del hilo dedicado del HUD para respetar la afinidad STA de DirectComposition.
pub trait HudRenderer {
    /// Aplica el plan visual más reciente a la superficie de composición.
    fn apply_plan(&mut self, plan: &HudRenderPlan) -> Result<(), MambaError>;

    /// Indica si `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` está aplicado y activo.
    fn exclude_from_capture_applied(&self) -> bool;

    /// Cierra limpiamente la ventana y recursos GPU/COM del HUD.
    fn close(&mut self);
}

/// Comandos discretos despachados al [`HudController`] por canal acotado.
#[derive(Debug, Clone)]
pub enum HudCommand {
    /// Actualiza la configuración del HUD (`enabled`, esquina, opacidad, sonido, auto-hide).
    UpdateConfig(HudConfig),
    /// Actualiza el estado principal (`Idle`, `ReplayArmed`, `Recording`, `Saving`).
    SetState(HudPillState),
    /// Actualiza estado de micrófono muteado y la alerta `"Mic silenciado mientras hablás"`.
    SetMicStatus {
        /// Indica si el micrófono está silenciado.
        muted: bool,
        /// Indica si se detectó señal vocal mientras está silenciado.
        speaking_while_muted: bool,
    },
    /// Muestra un toast temporal (`2.5 s`) y opcionalmente dispara un cue sonoro.
    ShowToast {
        /// Tipo de toast a renderizar.
        kind: HudToastKind,
        /// Señal sonora opcional asociada.
        sound: Option<HudSoundCue>,
    },
    /// Reproduce únicamente una señal sonora (auto-excluida de la grabación).
    PlaySound(HudSoundCue),
    /// Finaliza el hilo del HUD.
    Shutdown,
}

/// Adaptador *Fake* del renderizador HUD para verificación determinista en CI.
#[derive(Debug, Clone)]
pub struct FakeHudRenderer {
    exclude_from_capture: bool,
    plans: Arc<Mutex<Vec<HudRenderPlan>>>,
}

impl Default for FakeHudRenderer {
    fn default() -> Self {
        Self::nuevo()
    }
}

impl FakeHudRenderer {
    /// Crea un renderizador simulado con `WDA_EXCLUDEFROMCAPTURE = true`.
    #[must_use]
    pub fn nuevo() -> Self {
        Self {
            exclude_from_capture: true,
            plans: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Devuelve todos los planes visuales renderizados en orden cronológico.
    #[must_use]
    pub fn historial(&self) -> Vec<HudRenderPlan> {
        self.plans.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl HudRenderer for FakeHudRenderer {
    fn apply_plan(&mut self, plan: &HudRenderPlan) -> Result<(), MambaError> {
        if let Ok(mut guard) = self.plans.lock() {
            guard.push(plan.clone());
        }
        Ok(())
    }

    fn exclude_from_capture_applied(&self) -> bool {
        self.exclude_from_capture
    }

    fn close(&mut self) {}
}

/// Controlador thread-safe de la cápsula HUD y su feedback sonoro.
pub struct HudController {
    tx: SyncSender<HudCommand>,
    exclude_from_capture: bool,
    worker: Option<JoinHandle<()>>,
}

impl HudController {
    /// Inicia el hilo dedicado del HUD usando una fábrica de renderizador (construido en el hilo
    /// propio para respetar el modelo de afinidad de ventanas Win32 / DirectComposition).
    pub fn iniciar<F>(
        initial_config: HudConfig,
        renderer_factory: F,
        sound_player: Box<dyn SoundFeedbackPlayer>,
    ) -> Result<Self, MambaError>
    where
        F: FnOnce() -> Result<Box<dyn HudRenderer>, MambaError> + Send + 'static,
    {
        let (tx, rx): (SyncSender<HudCommand>, Receiver<HudCommand>) =
            mpsc::sync_channel(HUD_COMMAND_CHANNEL_CAPACITY);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<bool, MambaError>>(1);

        let worker = thread::Builder::new()
            .name("mamba-hud-dcomp".to_owned())
            .spawn(move || {
                let mut renderer = match renderer_factory() {
                    Ok(r) => r,
                    Err(err) => {
                        if let Err(send_err) = init_tx.send(Err(err)) {
                            warn!(error = %send_err, "No se pudo notificar el fallo de creación del HUD");
                        }
                        return;
                    }
                };
                let excluded = renderer.exclude_from_capture_applied();
                if !excluded {
                    if let Err(send_err) = init_tx.send(Err(MambaError::Hud {
                        detalle: "WDA_EXCLUDEFROMCAPTURE no se pudo verificar; HUD abortado por seguridad".to_owned(),
                    })) {
                        warn!(error = %send_err, "No se pudo notificar el aborto de seguridad del HUD");
                    }
                    renderer.close();
                    return;
                }
                if let Err(send_err) = init_tx.send(Ok(true)) {
                    warn!(error = %send_err, "No se pudo confirmar la inicialización del HUD");
                }

                bucle_hud(initial_config, renderer, sound_player, rx);
            })
            .map_err(|source| MambaError::Io {
                contexto: "lanzar hilo HUD DirectComposition".to_owned(),
                source,
            })?;

        let exclude_from_capture = match init_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(flag)) => flag,
            Ok(Err(err)) => {
                if let Err(panic) = worker.join() {
                    warn!(error = ?panic, "El hilo HUD terminó con pánico al informar error de init");
                }
                return Err(err);
            }
            Err(_) => {
                if let Err(err) = tx.try_send(HudCommand::Shutdown) {
                    debug!(error = %err, "No se pudo encolar Shutdown durante timeout de init del HUD");
                }
                if let Err(panic) = worker.join() {
                    warn!(error = ?panic, "El hilo HUD terminó con pánico durante timeout de init");
                }
                return Err(MambaError::Hud {
                    detalle: "tiempo de espera agotado al inicializar el HUD".to_owned(),
                });
            }
        };

        Ok(Self {
            tx,
            exclude_from_capture,
            worker: Some(worker),
        })
    }

    /// Confirma que el HUD tiene `WDA_EXCLUDEFROMCAPTURE` activo.
    #[must_use]
    pub const fn exclude_from_capture_applied(&self) -> bool {
        self.exclude_from_capture
    }

    /// Envía un comando no bloqueante al hilo HUD (descarta con aviso si la cola acotada se satura).
    pub fn enviar(&self, cmd: HudCommand) {
        match self.tx.try_send(cmd) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                debug!("Cola acotada del HUD llena; actualización descartada");
            }
            Err(TrySendError::Disconnected(_)) => {
                debug!("Hilo HUD desconectado");
            }
        }
    }

    /// Detiene limpiamente el hilo HUD y destruye su ventana DirectComposition.
    pub fn detener(&mut self) {
        if let Err(err) = self.tx.send(HudCommand::Shutdown) {
            debug!(error = %err, "Hilo HUD ya desconectado al solicitar detención");
        }
        if let Some(handle) = self.worker.take()
            && let Err(panic) = handle.join()
        {
            warn!(error = ?panic, "El hilo HUD terminó con pánico durante detener()");
        }
    }
}

impl Drop for HudController {
    fn drop(&mut self) {
        self.detener();
    }
}

fn bucle_hud(
    initial_config: HudConfig,
    mut renderer: Box<dyn HudRenderer>,
    mut sound_player: Box<dyn SoundFeedbackPlayer>,
    rx: Receiver<HudCommand>,
) {
    let mut snapshot = HudVisualSnapshot {
        config: initial_config,
        state: HudPillState::Idle,
        mic_muted: false,
        mic_muted_speaking: false,
        active_toast: None,
    };
    let mut toast_expires_at: Option<Instant> = None;
    let mut ultimo_plan: Option<HudRenderPlan> = None;

    let plan_inicial = snapshot.calcular_plan();
    if let Err(err) = renderer.apply_plan(&plan_inicial) {
        warn!(error = %err, "Error renderizando estado inicial del HUD");
    } else {
        ultimo_plan = Some(plan_inicial);
    }

    loop {
        // Sin toast activo el hilo queda bloqueado en `recv()` (cero wakeups a 250 ms en idle).
        let comando = match toast_expires_at {
            Some(exp) => {
                let wait = exp.saturating_duration_since(Instant::now());
                match rx.recv_timeout(wait) {
                    Ok(cmd) => Some(cmd),
                    Err(RecvTimeoutError::Timeout) => {
                        if Instant::now() >= exp {
                            toast_expires_at = None;
                            snapshot.active_toast = None;
                            aplicar_plan_seguro(renderer.as_mut(), &snapshot, &mut ultimo_plan);
                        }
                        None
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            None => match rx.recv() {
                Ok(cmd) => Some(cmd),
                Err(_) => break,
            },
        };

        let Some(cmd) = comando else {
            continue;
        };
        match cmd {
            HudCommand::Shutdown => break,
            HudCommand::UpdateConfig(cfg) => {
                snapshot.config = cfg;
                aplicar_plan_seguro(renderer.as_mut(), &snapshot, &mut ultimo_plan);
            }
            HudCommand::SetState(state) => {
                snapshot.state = state;
                aplicar_plan_seguro(renderer.as_mut(), &snapshot, &mut ultimo_plan);
            }
            HudCommand::SetMicStatus {
                muted,
                speaking_while_muted,
            } => {
                let nueva_alerta = muted && speaking_while_muted && !snapshot.mic_muted_speaking;
                snapshot.mic_muted = muted;
                snapshot.mic_muted_speaking = speaking_while_muted;
                aplicar_plan_seguro(renderer.as_mut(), &snapshot, &mut ultimo_plan);
                if nueva_alerta
                    && snapshot.config.sound_feedback
                    && let Err(err) = sound_player.play(
                        HudSoundCue::MicMutedWarning,
                        snapshot.config.sound_volume_pct,
                    )
                {
                    warn!(error = %err, "No se pudo reproducir la alerta sonora de mic silenciado");
                }
            }
            HudCommand::ShowToast { kind, sound } => {
                snapshot.active_toast = Some(HudToast::desde_tipo(kind));
                toast_expires_at =
                    Some(Instant::now() + Duration::from_millis(HUD_TOAST_DURATION_MS));
                aplicar_plan_seguro(renderer.as_mut(), &snapshot, &mut ultimo_plan);
                if let Some(cue) = sound
                    && snapshot.config.sound_feedback
                    && let Err(err) = sound_player.play(cue, snapshot.config.sound_volume_pct)
                {
                    warn!(error = %err, "No se pudo reproducir la señal sonora del toast HUD");
                }
            }
            HudCommand::PlaySound(cue) => {
                if snapshot.config.sound_feedback
                    && let Err(err) = sound_player.play(cue, snapshot.config.sound_volume_pct)
                {
                    warn!(error = %err, "No se pudo reproducir la señal sonora del HUD");
                }
            }
        }
    }

    renderer.close();
}

fn aplicar_plan_seguro(
    renderer: &mut dyn HudRenderer,
    snapshot: &HudVisualSnapshot,
    ultimo_plan: &mut Option<HudRenderPlan>,
) {
    let plan = snapshot.calcular_plan();
    if ultimo_plan.as_ref() == Some(&plan) {
        return;
    }
    match renderer.apply_plan(&plan) {
        Ok(()) => *ultimo_plan = Some(plan),
        Err(err) => warn!(error = %err, "Error actualizando cápsula HUD DirectComposition"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sound::FakeSoundPlayer;
    use mamba_common::types::Milliseconds;

    #[test]
    fn controlador_hud_renderiza_estados_toasts_y_cues_sonoros() -> Result<(), MambaError> {
        let fake_renderer = FakeHudRenderer::nuevo();
        let renderer_probe = fake_renderer.clone();
        let fake_sound = FakeSoundPlayer::nuevo();
        let sound_probe = fake_sound.clone();

        let mut ctrl = HudController::iniciar(
            HudConfig::default(),
            move || Ok(Box::new(fake_renderer)),
            Box::new(fake_sound),
        )?;
        assert!(ctrl.exclude_from_capture_applied());

        ctrl.enviar(HudCommand::SetState(HudPillState::ReplayArmed {
            duration_secs: 120,
            fill_secs: 60,
        }));
        ctrl.enviar(HudCommand::ShowToast {
            kind: HudToastKind::ClipSaved {
                duration_secs: 120,
                game_name: "FiveM".to_owned(),
            },
            sound: Some(HudSoundCue::ReplaySaved),
        });
        ctrl.enviar(HudCommand::SetMicStatus {
            muted: true,
            speaking_while_muted: true,
        });

        // Esperamos procesamiento del hilo HUD y cerramos limpiamente
        thread::sleep(Duration::from_millis(80));
        ctrl.detener();

        let plans = renderer_probe.historial();
        assert!(plans.iter().any(|p| p.primary_text.contains("REPLAY")));
        assert!(
            plans
                .iter()
                .any(|p| p.primary_text.contains("Clip guardado"))
        );
        assert!(
            plans
                .iter()
                .any(|p| p.primary_text == "Mic silenciado mientras hablás")
        );

        let sounds = sound_probe.historial();
        assert!(sounds.iter().any(|(c, _)| *c == HudSoundCue::ReplaySaved));
        assert!(
            sounds
                .iter()
                .any(|(c, _)| *c == HudSoundCue::MicMutedWarning)
        );
        Ok(())
    }

    #[test]
    fn plan_hud_solo_se_renderiza_cuando_cambia() -> Result<(), MambaError> {
        let fake_renderer = FakeHudRenderer::nuevo();
        let renderer_probe = fake_renderer.clone();
        let mut ctrl = HudController::iniciar(
            HudConfig::default(),
            move || Ok(Box::new(fake_renderer)),
            Box::new(FakeSoundPlayer::nuevo()),
        )?;
        let estado_1 = HudPillState::Recording {
            elapsed_ms: Milliseconds(1_000),
            privacy_paused: false,
        };
        ctrl.enviar(HudCommand::SetState(estado_1.clone()));
        ctrl.enviar(HudCommand::SetState(estado_1));
        thread::sleep(Duration::from_millis(60));
        ctrl.detener();
        let planes = renderer_probe.historial();
        let rec_1s = planes
            .iter()
            .filter(|p| p.primary_text.contains("REC 00:01"))
            .count();
        assert_eq!(rec_1s, 1, "un plan idéntico no debe re-renderizarse");
        Ok(())
    }
}
