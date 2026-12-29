/**
 * Store unidireccional espejo del estado vivo de `mamba-daemon` (Unidirectional Daemon Mirror Store).
 *
 * La interfaz jamás inventa ni duplica estados de grabación locales: únicamente proyecta
 * las respuestas oficiales recibidas por IPC desde `mamba-daemon`.
 */

import type { DaemonStatus, PingResult } from "../lib/ipc";

/** Estado de conexión entre `mamba-ui` y `mamba-daemon`. */
export type ConnectionStatus = "connecting" | "connected" | "disconnected";

/** Resultado de la última prueba manual de latencia `daemon.ping`. */
export interface PingDiagnostic {
  result: PingResult;
  rttMs: number;
  checkedAtIso: string;
}

/** Fotografía inmutable del store del daemon. */
export interface DaemonMirrorSnapshot {
  connection: ConnectionStatus;
  status: DaemonStatus | null;
  lastPing: PingDiagnostic | null;
  lastError: string | null;
  isBusy: boolean;
}

const INITIAL_SNAPSHOT: DaemonMirrorSnapshot = {
  connection: "connecting",
  status: null,
  lastPing: null,
  lastError: null,
  isBusy: false,
};

type Listener = () => void;

class DaemonMirrorStore {
  private snapshot: DaemonMirrorSnapshot = INITIAL_SNAPSHOT;
  private readonly listeners = new Set<Listener>();

  getSnapshot = (): DaemonMirrorSnapshot => this.snapshot;

  subscribe = (listener: Listener): (() => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };

  setBusy(isBusy: boolean): void {
    this.update({ isBusy });
  }

  applyStatus(status: DaemonStatus): void {
    this.update({
      connection: "connected",
      status,
      lastError: null,
    });
  }

  applyPing(ping: PingDiagnostic): void {
    this.update({
      connection: "connected",
      lastPing: ping,
      lastError: null,
    });
  }

  applyError(mensaje: string): void {
    this.update({
      connection: "disconnected",
      lastError: mensaje,
    });
  }

  reset(): void {
    this.snapshot = INITIAL_SNAPSHOT;
    this.emit();
  }

  private update(patch: Partial<DaemonMirrorSnapshot>): void {
    this.snapshot = { ...this.snapshot, ...patch };
    this.emit();
  }

  private emit(): void {
    for (const listener of this.listeners) {
      listener();
    }
  }
}

/** Instancia única del store espejo para toda la sesión de `mamba-ui`. */
export const daemonStore = new DaemonMirrorStore();
