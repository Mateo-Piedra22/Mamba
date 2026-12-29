//! Máquina de Estados Finita (FSM) del ciclo de vida de captura y Replay de `mamba-daemon`.
//!
//! Es la única fuente de verdad del estado operativo y garantiza en tiempo de ejecución
//! que no ocurran transiciones ilegales (por ejemplo, aplicar una actualización mientras graba).

use mamba_common::error::MambaError;
use mamba_common::ipc::{DaemonMode, TrayState};

/// Máquina de estados determinista del daemon.
#[derive(Debug, Clone)]
pub struct DaemonStateMachine {
    mode: DaemonMode,
    replay_was_armed: bool,
}

impl Default for DaemonStateMachine {
    fn default() -> Self {
        Self::nuevo(false)
    }
}

impl DaemonStateMachine {
    /// Crea la FSM iniciando en `Idle` o directamente en `ReplayArmed`.
    #[must_use]
    pub const fn nuevo(replay_activo: bool) -> Self {
        Self {
            mode: if replay_activo {
                DaemonMode::ReplayArmed
            } else {
                DaemonMode::Idle
            },
            replay_was_armed: replay_activo,
        }
    }

    /// Devuelve el estado actual de la FSM.
    #[must_use]
    pub const fn mode(&self) -> DaemonMode {
        self.mode
    }

    /// Proyecta el estado actual al ícono de System Tray correspondiente.
    #[must_use]
    pub const fn tray_state(&self) -> TrayState {
        match self.mode {
            DaemonMode::Idle => TrayState::Idle,
            DaemonMode::ReplayArmed | DaemonMode::Saving => TrayState::Replay,
            DaemonMode::Recording | DaemonMode::Finalizing => TrayState::Recording,
        }
    }

    /// Indica si el actualizador puede reiniciar el daemon de forma segura.
    #[must_use]
    pub const fn puede_aplicar_actualizacion(&self) -> bool {
        matches!(self.mode, DaemonMode::Idle | DaemonMode::ReplayArmed)
    }

    /// Indica si es válido iniciar una nueva sesión de grabación desde el estado actual.
    #[must_use]
    pub const fn puede_iniciar_grabacion(&self) -> bool {
        matches!(self.mode, DaemonMode::Idle | DaemonMode::ReplayArmed)
    }

    /// Activa o desactiva el modo Instant Replay armado.
    pub fn toggle_replay(&mut self, enabled: bool) -> Result<DaemonMode, MambaError> {
        match (self.mode, enabled) {
            (DaemonMode::Idle, true) => {
                self.mode = DaemonMode::ReplayArmed;
                self.replay_was_armed = true;
                Ok(self.mode)
            }
            (DaemonMode::ReplayArmed, false) => {
                self.mode = DaemonMode::Idle;
                self.replay_was_armed = false;
                Ok(self.mode)
            }
            (DaemonMode::Idle, false) | (DaemonMode::ReplayArmed, true) => Ok(self.mode),
            (actual, _) => Err(MambaError::TransicionEstadoInvalida {
                desde: format!("{actual:?}"),
                hacia: if enabled {
                    "ReplayArmed".to_owned()
                } else {
                    "Idle".to_owned()
                },
            }),
        }
    }

    /// Inicia una grabación de sesión completa.
    pub fn iniciar_grabacion(&mut self) -> Result<DaemonMode, MambaError> {
        match self.mode {
            DaemonMode::Idle => {
                self.replay_was_armed = false;
                self.mode = DaemonMode::Recording;
                Ok(self.mode)
            }
            DaemonMode::ReplayArmed => {
                self.replay_was_armed = true;
                self.mode = DaemonMode::Recording;
                Ok(self.mode)
            }
            actual => Err(MambaError::TransicionEstadoInvalida {
                desde: format!("{actual:?}"),
                hacia: "Recording".to_owned(),
            }),
        }
    }

    /// Pasa la grabación activa a fase de cierre seguro (`Finalizing`).
    pub fn comenzar_finalizacion(&mut self) -> Result<DaemonMode, MambaError> {
        match self.mode {
            DaemonMode::Recording => {
                self.mode = DaemonMode::Finalizing;
                Ok(self.mode)
            }
            actual => Err(MambaError::TransicionEstadoInvalida {
                desde: format!("{actual:?}"),
                hacia: "Finalizing".to_owned(),
            }),
        }
    }

    /// Completa el cierre de la grabación retornando a `ReplayArmed` o `Idle`.
    pub fn completar_finalizacion(&mut self) -> Result<DaemonMode, MambaError> {
        match self.mode {
            DaemonMode::Finalizing => {
                self.mode = if self.replay_was_armed {
                    DaemonMode::ReplayArmed
                } else {
                    DaemonMode::Idle
                };
                Ok(self.mode)
            }
            actual => Err(MambaError::TransicionEstadoInvalida {
                desde: format!("{actual:?}"),
                hacia: "Idle/ReplayArmed".to_owned(),
            }),
        }
    }

    /// Inicia el volcado de un clip de Instant Replay.
    pub fn comenzar_guardado_replay(&mut self) -> Result<DaemonMode, MambaError> {
        match self.mode {
            DaemonMode::ReplayArmed => {
                self.mode = DaemonMode::Saving;
                Ok(self.mode)
            }
            actual => Err(MambaError::TransicionEstadoInvalida {
                desde: format!("{actual:?}"),
                hacia: "Saving".to_owned(),
            }),
        }
    }

    /// Finaliza el volcado del clip y vuelve a `ReplayArmed`.
    pub fn completar_guardado_replay(&mut self) -> Result<DaemonMode, MambaError> {
        match self.mode {
            DaemonMode::Saving => {
                self.mode = DaemonMode::ReplayArmed;
                Ok(self.mode)
            }
            actual => Err(MambaError::TransicionEstadoInvalida {
                desde: format!("{actual:?}"),
                hacia: "ReplayArmed".to_owned(),
            }),
        }
    }

    /// Recupera la FSM tras un fallo de grabación, finalización o volcado de Replay.
    ///
    /// Restaura `ReplayArmed` si el Instant Replay estaba armado antes de iniciar, o `Idle`
    /// en caso contrario, sin cambiar el contrato IPC [`DaemonMode`].
    pub fn fallar_grabacion(&mut self) -> Result<DaemonMode, MambaError> {
        match self.mode {
            DaemonMode::Recording | DaemonMode::Finalizing | DaemonMode::Saving => {
                self.mode = if self.replay_was_armed {
                    DaemonMode::ReplayArmed
                } else {
                    DaemonMode::Idle
                };
                Ok(self.mode)
            }
            actual => Err(MambaError::TransicionEstadoInvalida {
                desde: format!("{actual:?}"),
                hacia: "Idle/ReplayArmed".to_owned(),
            }),
        }
    }

    /// Aborta la sesión activa y devuelve la FSM a un estado seguro para reintentar.
    pub fn abortar_sesion(&mut self) -> Result<DaemonMode, MambaError> {
        self.fallar_grabacion()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ciclo_completo_fsm_y_bloqueo_de_actualizacion_durante_grabacion() {
        let mut fsm = DaemonStateMachine::nuevo(false);
        assert_eq!(fsm.mode(), DaemonMode::Idle);
        assert_eq!(fsm.tray_state(), TrayState::Idle);
        assert!(fsm.puede_aplicar_actualizacion());

        assert_eq!(fsm.toggle_replay(true).ok(), Some(DaemonMode::ReplayArmed));
        assert_eq!(fsm.tray_state(), TrayState::Replay);

        assert_eq!(fsm.iniciar_grabacion().ok(), Some(DaemonMode::Recording));
        assert_eq!(fsm.tray_state(), TrayState::Recording);
        assert!(!fsm.puede_aplicar_actualizacion());

        // No se puede desactivar Replay mientras está grabando
        assert!(fsm.toggle_replay(false).is_err());

        assert_eq!(
            fsm.comenzar_finalizacion().ok(),
            Some(DaemonMode::Finalizing)
        );
        assert!(!fsm.puede_aplicar_actualizacion());

        // Al terminar vuelve automáticamente a ReplayArmed porque estaba armado antes
        assert_eq!(
            fsm.completar_finalizacion().ok(),
            Some(DaemonMode::ReplayArmed)
        );
        assert!(fsm.puede_aplicar_actualizacion());
    }

    #[test]
    fn guardar_replay_requiere_estar_armado() {
        let mut fsm = DaemonStateMachine::nuevo(false);
        assert!(fsm.comenzar_guardado_replay().is_err());
        assert!(fsm.toggle_replay(true).is_ok());
        assert_eq!(
            fsm.comenzar_guardado_replay().ok(),
            Some(DaemonMode::Saving)
        );
        assert_eq!(
            fsm.completar_guardado_replay().ok(),
            Some(DaemonMode::ReplayArmed)
        );
    }

    #[test]
    fn transiciones_ilegales_son_rechazadas() {
        let mut fsm = DaemonStateMachine::nuevo(false);

        // Comenzar finalización sin haber iniciado grabación
        assert!(fsm.comenzar_finalizacion().is_err());
        // Completar finalización desde Recording
        assert_eq!(fsm.iniciar_grabacion().ok(), Some(DaemonMode::Recording));
        assert!(fsm.completar_finalizacion().is_err());
        // Doble inicio de grabación
        assert!(fsm.iniciar_grabacion().is_err());
        // toggle_replay durante grabación (en ambos sentidos)
        assert!(fsm.toggle_replay(true).is_err());
        assert!(fsm.toggle_replay(false).is_err());
        // Guardar Replay requiere estar armado, no grabando
        assert!(fsm.comenzar_guardado_replay().is_err());
    }

    #[test]
    fn fallar_grabacion_recupera_estado_segun_replay_armado() {
        let mut fsm = DaemonStateMachine::nuevo(false);
        assert!(fsm.fallar_grabacion().is_err());
        assert_eq!(fsm.iniciar_grabacion().ok(), Some(DaemonMode::Recording));
        assert_eq!(fsm.fallar_grabacion().ok(), Some(DaemonMode::Idle));
        assert!(fsm.puede_aplicar_actualizacion());
        assert_eq!(fsm.iniciar_grabacion().ok(), Some(DaemonMode::Recording));
        assert_eq!(
            fsm.comenzar_finalizacion().ok(),
            Some(DaemonMode::Finalizing)
        );
        assert_eq!(fsm.fallar_grabacion().ok(), Some(DaemonMode::Idle));

        // Con Replay armado recupera ReplayArmed también desde Saving
        assert_eq!(fsm.toggle_replay(true).ok(), Some(DaemonMode::ReplayArmed));
        assert_eq!(fsm.iniciar_grabacion().ok(), Some(DaemonMode::Recording));
        assert_eq!(fsm.fallar_grabacion().ok(), Some(DaemonMode::ReplayArmed));
        assert_eq!(
            fsm.comenzar_guardado_replay().ok(),
            Some(DaemonMode::Saving)
        );
        assert_eq!(fsm.fallar_grabacion().ok(), Some(DaemonMode::ReplayArmed));
    }

    #[test]
    fn abortar_sesion_deja_fsm_lista_para_reintentar() {
        let mut fsm = DaemonStateMachine::nuevo(false);
        assert!(fsm.abortar_sesion().is_err());
        assert_eq!(fsm.iniciar_grabacion().ok(), Some(DaemonMode::Recording));
        assert_eq!(fsm.abortar_sesion().ok(), Some(DaemonMode::Idle));
        assert_eq!(fsm.iniciar_grabacion().ok(), Some(DaemonMode::Recording));
    }
}
