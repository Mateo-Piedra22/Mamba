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
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };
                let excluded = renderer.exclude_from_capture_applied();
                if !excluded {
                    let _ = init_tx.send(Err(MambaError::Hud {
                        detalle: "WDA_EXCLUDEFROMCAPTURE no se pudo verificar; HUD abortado por seguridad".to_owned(),
                    }));
                    renderer.close();
                    return;
                }
                let _ = init_tx.send(Ok(true));

                bucle_hud(initial_config, renderer, sound_player, rx);
            })
            .map_err(|source| MambaError::Io {
                contexto: "lanzar hilo HUD DirectComposition".to_owned(),
                source,
            })?;

        let exclude_from_capture = match init_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(flag)) => flag,
            Ok(Err(err)) => {
                let _ = worker.join();
                return Err(err);
            }
            Err(_) => {
                let _ = tx.try_send(HudCommand::Shutdown);
                let _ = worker.join();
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
        let _ = self.tx.send(HudCommand::Shutdown);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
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

    let plan_inicial = snapshot.calcular_plan();
    if let Err(err) = renderer.apply_plan(&plan_inicial) {
        warn!(error = %err, "Error renderizando estado inicial del HUD");
    }

    loop {
        let wait = match toast_expires_at {
            Some(exp) => exp.saturating_duration_since(Instant::now()),
            None => Duration::from_millis(250),
        };

        match rx.recv_timeout(wait) {
            Ok(HudCommand::Shutdown) => break,
            Ok(HudCommand::UpdateConfig(cfg)) => {
                snapshot.config = cfg;
                aplicar_plan_seguro(renderer.as_mut(), &snapshot);
            }
            Ok(HudCommand::SetState(state)) => {
                snapshot.state = state;
                aplicar_plan_seguro(renderer.as_mut(), &snapshot);
            }
            Ok(HudCommand::SetMicStatus {
                muted,
                speaking_while_muted,
            }) => {
                let nueva_alerta = muted && speaking_while_muted && !snapshot.mic_muted_speaking;
                snapshot.mic_muted = muted;
                snapshot.mic_muted_speaking = speaking_while_muted;
                aplicar_plan_seguro(renderer.as_mut(), &snapshot);
                if nueva_alerta && snapshot.config.sound_feedback {
                    let _ = sound_player.play(
                        HudSoundCue::MicMutedWarning,
                        snapshot.config.sound_volume_pct,
                    );
                }
            }
            Ok(HudCommand::ShowToast { kind, sound }) => {
                snapshot.active_toast = Some(HudToast::desde_tipo(kind));
                toast_expires_at =
                    Some(Instant::now() + Duration::from_millis(HUD_TOAST_DURATION_MS));
                aplicar_plan_seguro(renderer.as_mut(), &snapshot);
                if let Some(cue) = sound
                    && snapshot.config.sound_feedback
                {
                    let _ = sound_player.play(cue, snapshot.config.sound_volume_pct);
                }
            }
            Ok(HudCommand::PlaySound(cue)) => {
                if snapshot.config.sound_feedback {
                    let _ = sound_player.play(cue, snapshot.config.sound_volume_pct);
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some(exp) = toast_expires_at
                    && Instant::now() >= exp
                {
                    toast_expires_at = None;
                    snapshot.active_toast = None;
                    aplicar_plan_seguro(renderer.as_mut(), &snapshot);
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    renderer.close();
}

fn aplicar_plan_seguro(renderer: &mut dyn HudRenderer, snapshot: &HudVisualSnapshot) {
    let plan = snapshot.calcular_plan();
    if let Err(err) = renderer.apply_plan(&plan) {
        warn!(error = %err, "Error actualizando cápsula HUD DirectComposition");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sound::FakeSoundPlayer;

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
}
