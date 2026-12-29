/**
 * Domain Hook principal para sincronizar el estado vivo del daemon, configuración SSOT,
 * perfiles por juego y acciones de captura/replay.
 */

import { useCallback, useEffect, useSyncExternalStore } from "react";
import {
  invocarDaemon,
  type AddBookmarkParams,
  type AddBookmarkResult,
  type DaemonStatus,
  type GetConfigResult,
  type ListCaptureTargetsResult,
  type PingResult,
  type SaveProfileParams,
  type SaveProfileResult,
  type SaveReplayParams,
  type SaveReplayResult,
  type ScreenshotFormat,
  type ScreenshotResult,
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
  cargarConfiguracion: () => Promise<void>;
  actualizarConfig: (patch: Record<string, unknown>, mensajeOk?: string) => Promise<boolean>;
  guardarPerfil: (params: SaveProfileParams) => Promise<boolean>;
  probarPing: () => Promise<void>;
  alternarReplay: () => Promise<void>;
  guardarReplay: (params?: SaveReplayParams) => Promise<SaveReplayResult | null>;
  agregarBookmark: (params?: AddBookmarkParams) => Promise<AddBookmarkResult | null>;
  tomarScreenshot: (format?: ScreenshotFormat) => Promise<ScreenshotResult | null>;
  cargarObjetivos: () => Promise<void>;
  iniciarGrabacion: (params: StartRecordingParams) => Promise<void>;
  detenerGrabacion: () => Promise<void>;
  descartarError: () => void;
  limpiarToast: () => void;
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

  const cargarConfiguracion = useCallback(async () => {
    try {
      const cfg = await invocarDaemon<GetConfigResult>("config.get");
      daemonStore.applyConfig(cfg);
    } catch (err) {
      const mensaje =
        err instanceof Error ? err.message : "No se pudo leer config.toml desde mamba-daemon";
      daemonStore.applyActionError(mensaje);
    }
  }, []);

  const actualizarConfig = useCallback(
    async (patch: Record<string, unknown>, mensajeOk?: string): Promise<boolean> => {
      daemonStore.setBusy(true);
      try {
        await invocarDaemon<{ applied: boolean; restart_pipeline: boolean }>("config.update", {
          patch,
        });
        await cargarConfiguracion();
        if (mensajeOk) {
          daemonStore.showToast("venom", mensajeOk);
        }
        return true;
      } catch (err) {
        const mensaje =
          err instanceof Error ? err.message : "No se pudo guardar la configuración en config.toml";
        daemonStore.applyActionError(mensaje);
        return false;
      } finally {
        daemonStore.setBusy(false);
      }
    },
    [cargarConfiguracion],
  );

  const guardarPerfil = useCallback(async (params: SaveProfileParams): Promise<boolean> => {
    daemonStore.setBusy(true);
    try {
      const res = await invocarDaemon<SaveProfileResult>(
        "profiles.save",
        params as unknown as Record<string, unknown>,
      );
      daemonStore.applyProfiles(res.profiles);
      daemonStore.showToast(
        "venom",
        params.action === "delete" ? "Perfil eliminado" : "Perfil de juego guardado",
      );
      return true;
    } catch (err) {
      const mensaje = err instanceof Error ? err.message : "No se pudo guardar el perfil de juego";
      daemonStore.applyActionError(mensaje);
      return false;
    } finally {
      daemonStore.setBusy(false);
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
      daemonStore.showToast("venom", `Ping IPC respondido en ${rttMs.toFixed(2)} ms`);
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
      daemonStore.showToast(
        habilitar ? "venom" : "info",
        habilitar ? "Instant Replay armado y escuchando" : "Instant Replay desarmado",
      );
    } catch (err) {
      const mensaje =
        err instanceof Error ? err.message : "No se pudo alternar el estado de Instant Replay";
      daemonStore.applyActionError(mensaje);
    } finally {
      daemonStore.setBusy(false);
    }
  }, [refrescarEstado]);

  const guardarReplay = useCallback(
    async (params: SaveReplayParams = {}): Promise<SaveReplayResult | null> => {
      daemonStore.setBusy(true);
      try {
        const res = await invocarDaemon<SaveReplayResult>(
          "capture.save_replay",
          params as Record<string, unknown>,
        );
        daemonStore.showToast(
          "venom",
          `Instant Replay guardado en ${res.dump_elapsed_ms} ms (Clip #${res.clip_id})`,
        );
        await refrescarEstado();
        return res;
      } catch (err) {
        const mensaje =
          err instanceof Error ? err.message : "No se pudo guardar el Instant Replay";
        daemonStore.applyActionError(mensaje);
        return null;
      } finally {
        daemonStore.setBusy(false);
      }
    },
    [refrescarEstado],
  );

  const agregarBookmark = useCallback(
    async (params: AddBookmarkParams = {}): Promise<AddBookmarkResult | null> => {
      try {
        const res = await invocarDaemon<AddBookmarkResult>(
          "capture.add_bookmark",
          params as Record<string, unknown>,
        );
        daemonStore.showToast("venom", `Marcador '${res.label}' insertado`);
        return res;
      } catch (err) {
        const mensaje = err instanceof Error ? err.message : "No se pudo insertar el marcador";
        daemonStore.applyActionError(mensaje);
        return null;
      }
    },
    [],
  );

  const tomarScreenshot = useCallback(
    async (format: ScreenshotFormat = "png"): Promise<ScreenshotResult | null> => {
      daemonStore.setBusy(true);
      try {
        const res = await invocarDaemon<ScreenshotResult>("capture.screenshot", { format });
        daemonStore.showToast(
          "venom",
          `Captura ${format.toUpperCase()} guardada (${res.width}×${res.height})`,
        );
        return res;
      } catch (err) {
        const mensaje =
          err instanceof Error ? err.message : "No se pudo tomar la captura de pantalla";
        daemonStore.applyActionError(mensaje);
        return null;
      } finally {
        daemonStore.setBusy(false);
      }
    },
    [],
  );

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
        daemonStore.showToast("rec", `Grabando ${started.width}×${started.height} a ${started.fps} FPS`);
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
      daemonStore.showToast("venom", `Grabación finalizada e indexada (Clip #${clip.clip_id})`);
    } catch (err) {
      const mensaje =
        err instanceof Error ? err.message : "No se pudo detener y finalizar la grabación fMP4";
      daemonStore.applyActionError(mensaje);
    } finally {
      daemonStore.setBusy(false);
    }
  }, [refrescarEstado]);

  const descartarError = useCallback(() => {
    daemonStore.clearError();
  }, []);

  const limpiarToast = useCallback(() => {
    daemonStore.clearToast();
  }, []);

  useEffect(() => {
    if (!autoPoll) {
      return undefined;
    }
    void refrescarEstado();
    void cargarConfiguracion();
    void cargarObjetivos();
    const timer = window.setInterval(() => {
      void refrescarEstado();
    }, POLL_INTERVAL_MS);

    return () => {
      window.clearInterval(timer);
    };
  }, [autoPoll, cargarConfiguracion, cargarObjetivos, refrescarEstado]);

  return {
    ...snapshot,
    refrescarEstado,
    cargarConfiguracion,
    actualizarConfig,
    guardarPerfil,
    probarPing,
    alternarReplay,
    guardarReplay,
    agregarBookmark,
    tomarScreenshot,
    cargarObjetivos,
    iniciarGrabacion,
    detenerGrabacion,
    descartarError,
    limpiarToast,
  };
}
