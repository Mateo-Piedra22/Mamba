/**
 * Domain Hook para sincronizar el estado vivo del daemon y despachar acciones IPC.
 */

import { useCallback, useEffect, useSyncExternalStore } from "react";
import {
  invocarDaemon,
  type DaemonStatus,
  type ListCaptureTargetsResult,
  type PingResult,
  type StartRecordingParams,
  type StartRecordingResult,
  type StopRecordingResult,
  type ToggleReplayResult,
} from "../lib/ipc";
import { daemonStore, type DaemonMirrorSnapshot } from "../store/daemonStore";

const POLL_INTERVAL_MS = 2_000;

/** Interfaz devuelta por `useDaemonState` para componentes presentacionales. */
export interface UseDaemonStateResult extends DaemonMirrorSnapshot {
  refrescarEstado: () => Promise<void>;
  probarPing: () => Promise<void>;
  alternarReplay: () => Promise<void>;
  cargarObjetivos: () => Promise<void>;
  iniciarGrabacion: (params: StartRecordingParams) => Promise<void>;
  detenerGrabacion: () => Promise<void>;
}

/**
 * Conecta el componente con el store unidireccional de `mamba-daemon` y sincroniza
 * telemetría periódica de bajo impacto (cada 2 s).
 */
export function useDaemonState(autoPoll = true): UseDaemonStateResult {
  const snapshot = useSyncExternalStore(daemonStore.subscribe, daemonStore.getSnapshot);

  const refrescarEstado = useCallback(async () => {
    try {
      const status = await invocarDaemon<DaemonStatus>("daemon.status");
      daemonStore.applyStatus(status);
    } catch (err) {
      const mensaje =
        err instanceof Error ? err.message : "No se pudo conectar con mamba-daemon";
      daemonStore.applyError(mensaje);
    }
  }, []);

  const cargarObjetivos = useCallback(async () => {
    daemonStore.setBusy(true);
    try {
      const targets = await invocarDaemon<ListCaptureTargetsResult>("capture.list_targets");
      daemonStore.applyTargets(targets);
    } catch (err) {
      const mensaje =
        err instanceof Error ? err.message : "No se pudieron listar monitores ni ventanas";
      daemonStore.applyActionError(mensaje);
    } finally {
      daemonStore.setBusy(false);
    }
  }, []);

  const probarPing = useCallback(async () => {
    daemonStore.setBusy(true);
    const inicio = performance.now();
    try {
      const result = await invocarDaemon<PingResult>("daemon.ping");
      const rttMs = Math.round((performance.now() - inicio) * 100) / 100;
      daemonStore.applyPing({
        result,
        rttMs,
        checkedAtIso: new Date().toISOString(),
      });
      await refrescarEstado();
    } catch (err) {
      const mensaje = err instanceof Error ? err.message : "Fallo al ejecutar ping al daemon";
      daemonStore.applyError(mensaje);
    } finally {
      daemonStore.setBusy(false);
    }
  }, [refrescarEstado]);

  const alternarReplay = useCallback(async () => {
    const actual = daemonStore.getSnapshot().status;
    const habilitar = actual?.tray_state !== "replay";
    daemonStore.setBusy(true);
    try {
      await invocarDaemon<ToggleReplayResult>("capture.toggle_replay", {
        enabled: habilitar,
      });
      await refrescarEstado();
    } catch (err) {
      const mensaje =
        err instanceof Error ? err.message : "No se pudo alternar el estado de Instant Replay";
      daemonStore.applyActionError(mensaje);
    } finally {
      daemonStore.setBusy(false);
    }
  }, [refrescarEstado]);

  const iniciarGrabacion = useCallback(
    async (params: StartRecordingParams) => {
      daemonStore.setBusy(true);
      try {
        const started = await invocarDaemon<StartRecordingResult>(
          "capture.start_recording",
          params as Record<string, unknown>,
        );
        daemonStore.applyRecordingStarted(started);
        await refrescarEstado();
      } catch (err) {
        const mensaje =
          err instanceof Error ? err.message : "No se pudo iniciar la grabación GPU";
        daemonStore.applyActionError(mensaje);
      } finally {
        daemonStore.setBusy(false);
      }
    },
    [refrescarEstado],
  );

  const detenerGrabacion = useCallback(async () => {
    daemonStore.setBusy(true);
    try {
      const clip = await invocarDaemon<StopRecordingResult>("capture.stop_recording");
      daemonStore.applyRecordingStopped(clip);
      await refrescarEstado();
    } catch (err) {
      const mensaje =
        err instanceof Error ? err.message : "No se pudo detener y finalizar la grabación fMP4";
      daemonStore.applyActionError(mensaje);
    } finally {
      daemonStore.setBusy(false);
    }
  }, [refrescarEstado]);

  useEffect(() => {
    if (!autoPoll) {
      return undefined;
    }
    void refrescarEstado();
    void cargarObjetivos();
    const timer = window.setInterval(() => {
      void refrescarEstado();
    }, POLL_INTERVAL_MS);

    return () => {
      window.clearInterval(timer);
    };
  }, [autoPoll, cargarObjetivos, refrescarEstado]);

  return {
    ...snapshot,
    refrescarEstado,
    probarPing,
    alternarReplay,
    cargarObjetivos,
    iniciarGrabacion,
    detenerGrabacion,
  };
}
