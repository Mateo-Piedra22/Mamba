//! Bus de eventos push del daemon con backlog acotado y entrega real por marco IPC.
//!
//! Los eventos se retienen hasta que un cliente conectado los consume; el servidor
//! Named Pipe los escribe como [`mamba_common::ipc::ServerFrame::Event`] antes de la
//! respuesta de la siguiente solicitud, garantizando que la UI no pierda avisos
//! generados antes de conectarse (recuperación, actualización, estado, etc.).

use std::collections::VecDeque;
use std::sync::Mutex;

use mamba_common::ipc::IpcPushEvent;

/// Tope del backlog para evitar crecimiento ilimitado si nadie consume eventos.
const MAX_EVENTOS_RETENIDOS: usize = 256;

/// Bus thread-safe de eventos push con secuencia monótona.
#[derive(Default)]
pub struct EventBus {
    estado: Mutex<EstadoBus>,
}

#[derive(Default)]
struct EstadoBus {
    secuencia: u64,
    pendientes: VecDeque<(u64, IpcPushEvent)>,
}

impl EventBus {
    /// Crea un bus vacío.
    #[must_use]
    pub fn nuevo() -> Self {
        Self::default()
    }

    /// Encola un evento para su entrega al próximo cliente que consulte el daemon.
    pub fn emitir(&self, evento: IpcPushEvent) {
        let mut guard = self
            .estado
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.secuencia = guard.secuencia.saturating_add(1);
        let seq = guard.secuencia;
        if guard.pendientes.len() >= MAX_EVENTOS_RETENIDOS {
            guard.pendientes.pop_front();
        }
        guard.pendientes.push_back((seq, evento));
    }

    /// Devuelve una copia de los eventos pendientes sin removerlos (para escritura segura).
    #[must_use]
    pub fn pendientes(&self) -> Vec<(u64, IpcPushEvent)> {
        let guard = self
            .estado
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.pendientes.iter().cloned().collect()
    }

    /// Confirma la entrega de todos los eventos con secuencia menor o igual a `secuencia`.
    pub fn confirmar_hasta(&self, secuencia: u64) {
        let mut guard = self
            .estado
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while guard
            .pendientes
            .front()
            .is_some_and(|(seq, _)| *seq <= secuencia)
        {
            guard.pendientes.pop_front();
        }
    }

    /// Devuelve una copia de todos los eventos pendientes (diagnóstico/tests).
    #[must_use]
    pub fn ultimos(&self) -> Vec<IpcPushEvent> {
        self.pendientes().into_iter().map(|(_, ev)| ev).collect()
    }

    /// Drena todos los eventos pendientes (tests y apagado).
    #[must_use]
    pub fn drenar(&self) -> Vec<IpcPushEvent> {
        let mut guard = self
            .estado
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.pendientes.drain(..).map(|(_, ev)| ev).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mamba_common::ipc::IpcEventName;
    use serde_json::json;

    #[test]
    fn retiene_y_confirma_eventos_por_secuencia() {
        let bus = EventBus::nuevo();
        bus.emitir(IpcPushEvent {
            event: IpcEventName::StateChanged,
            payload: json!({"n": 1}),
        });
        bus.emitir(IpcPushEvent {
            event: IpcEventName::Warning,
            payload: json!({"n": 2}),
        });
        let pendientes = bus.pendientes();
        assert_eq!(pendientes.len(), 2);
        bus.confirmar_hasta(pendientes[0].0);
        assert_eq!(bus.ultimos().len(), 1);
    }
}
