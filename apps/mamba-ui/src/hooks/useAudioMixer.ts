/**
 * Domain Hook para el Mixer de Audio Multi-Proceso, FiveM Smart Group, DSP de Micrófono
 * y lector Shared Memory VU lock-free (`vuFramesRef`, cero `useState` a 60 Hz).
 */

import { useCallback, useEffect, useRef, useState, useSyncExternalStore, type MutableRefObject } from "react";
import {
  invocarDaemon,
  type FivemAudioMode,
  type ListAudioSessionsResult,
  type SetAudioChannelParams,
  type SetAudioChannelResult,
  type SetFivemModeResult,
  type TestMonitorResult,
  type VuMeterSample,
  type VuSnapshotResult,
} from "../lib/ipc";
import { daemonStore } from "../store/daemonStore";

const VU_SAMPLE_INTERVAL_MS = 50; // 20 Hz lectura IPC lock-free → interpolado a 60 FPS en `<canvas>`

export interface UseAudioMixerResult {
  audioState: ListAudioSessionsResult | null;
  vuFramesRef: MutableRefObject<Map<string, VuMeterSample>>;
  monitorStatus: TestMonitorResult | null;
  refrescarSesiones: () => Promise<void>;
  actualizarCanal: (params: SetAudioChannelParams) => Promise<void>;
  cambiarModoFivem: (mode: FivemAudioMode) => Promise<void>;
  alternarMonitorMic: (enabled: boolean) => Promise<void>;
}

/**
 * Conecta las vistas de Captura, Audio y Onboarding con el motor WASAPI de `mamba-daemon`.
 *
 * Los niveles VU se escriben exclusivamente dentro de `vuFramesRef.current` sin provocar
 * re-renders de React en loops de 60 Hz.
 */
export function useAudioMixer(active = true, pollVu = true): UseAudioMixerResult {
  const snapshot = useSyncExternalStore(daemonStore.subscribe, daemonStore.getSnapshot);
  const vuFramesRef = useRef<Map<string, VuMeterSample>>(new Map());
  const [monitorStatus, setMonitorStatus] = useState<TestMonitorResult | null>(null);

  const refrescarSesiones = useCallback(async () => {
    try {
      const res = await invocarDaemon<ListAudioSessionsResult>("audio.list_sessions");
      daemonStore.applyAudioState(res);
    } catch (err) {
      const mensaje =
        err instanceof Error ? err.message : "No se pudieron listar las sesiones de audio WASAPI";
      daemonStore.applyActionError(mensaje);
    }
  }, []);

  const actualizarCanal = useCallback(
    async (params: SetAudioChannelParams) => {
      try {
        await invocarDaemon<SetAudioChannelResult>(
          "audio.set_channel",
          params as unknown as Record<string, unknown>,
        );
        await refrescarSesiones();
      } catch (err) {
        const mensaje =
          err instanceof Error ? err.message : "No se pudo actualizar el canal de audio";
        daemonStore.applyActionError(mensaje);
      }
    },
    [refrescarSesiones],
  );

  const cambiarModoFivem = useCallback(
    async (mode: FivemAudioMode) => {
      try {
        await invocarDaemon<SetFivemModeResult>("audio.set_fivem_mode", { mode });
        await refrescarSesiones();
        daemonStore.showToast(
          "venom",
          mode === "pro_split"
            ? "FiveM en modo Pro-Split (Juego + Voz RP separado de NUI / Radios)"
            : "FiveM en modo Unificado (fader único)",
        );
      } catch (err) {
        const mensaje =
          err instanceof Error ? err.message : "No se pudo cambiar el modo de FiveM Smart Group";
        daemonStore.applyActionError(mensaje);
      }
    },
    [refrescarSesiones],
  );

  const alternarMonitorMic = useCallback(async (enabled: boolean) => {
    try {
      const res = await invocarDaemon<TestMonitorResult>("audio.test_monitor", {
        enabled,
        duration_secs: 5,
      });
      setMonitorStatus(res);
      daemonStore.clearError();
      if (res.active) {
        daemonStore.showToast("info", `Escuchando monitor de micrófono (${res.remaining_secs} s)`);
      }
    } catch (err) {
      const mensaje =
        err instanceof Error ? err.message : "No se pudo iniciar el monitor de micrófono";
      daemonStore.applyActionError(mensaje);
    }
  }, []);

  useEffect(() => {
    if (!active) {
      return undefined;
    }
    void refrescarSesiones();
    const timer = window.setInterval(() => {
      void refrescarSesiones();
    }, 1_500);
    return () => {
      window.clearInterval(timer);
    };
  }, [active, refrescarSesiones]);

  // Ref-driven Shared Memory VU sampler (NUNCA llama a setState)
  useEffect(() => {
    if (!active || !pollVu) {
      return undefined;
    }
    let cancelled = false;
    let inFlight = false;

    const sampleVu = async () => {
      if (cancelled || inFlight) {
        return;
      }
      inFlight = true;
      try {
        const snap = await invocarDaemon<VuSnapshotResult>("audio.vu_snapshot");
        const nextMap = vuFramesRef.current;
        for (const ch of snap.channels) {
          nextMap.set(ch.channel_id, ch);
        }
      } catch {
        // Degradación silenciosa cuando aún no hay conexión IPC o en pruebas aisladas
      } finally {
        inFlight = false;
      }
    };

    void sampleVu();
    const interval = window.setInterval(() => {
      void sampleVu();
    }, VU_SAMPLE_INTERVAL_MS);

    return () => {
      cancelled = true;
      window.clearInterval(interval);
    };
  }, [active, pollVu]);

  // Temporizador de 5 s para apagar automáticamente la vista previa de monitor de micrófono
  useEffect(() => {
    if (!monitorStatus?.active) {
      return undefined;
    }
    const timer = window.setTimeout(() => {
      setMonitorStatus({ active: false, remaining_secs: 0, gain_reduction_db: 0 });
    }, Math.max(1, monitorStatus.remaining_secs) * 1_000);
    return () => {
      window.clearTimeout(timer);
    };
  }, [monitorStatus]);

  return {
    audioState: snapshot.audioState,
    vuFramesRef,
    monitorStatus,
    refrescarSesiones,
    actualizarCanal,
    cambiarModoFivem,
    alternarMonitorMic,
  };
}
