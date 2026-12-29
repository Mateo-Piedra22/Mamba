/**
 * Domain Hook para el Estudio Trimmer Multi-Pista, Remix Post-Grabación y Compresor Discord 1-Click.
 *
 * El playhead a 60 FPS se actualiza exclusivamente mediante `requestAnimationFrame` + refs DOM
 * (`playheadBarRef` / `timecodeRef`), garantizando **0 re-renders de React por frame**.
 */

import { useCallback, useEffect, useRef, useState, useSyncExternalStore, type MutableRefObject } from "react";
import {
  invocarDaemon,
  type ExportClipResult,
  type ExportMode,
  type GetClipDetailResult,
  type TrackRemixGain,
  type UpdateClipResult,
} from "../lib/ipc";
import { formatearTiempoPrecisoMs } from "../lib/format";
import { daemonStore } from "../store/daemonStore";

export interface UseTrimmerStudioResult {
  detail: GetClipDetailResult | null;
  lastExport: ExportClipResult | null;
  isExporting: boolean;
  inMs: number;
  outMs: number;
  isPlaying: boolean;
  playbackRate: number;
  trackGains: Record<number, TrackRemixGain>;
  playheadMsRef: MutableRefObject<number>;
  playheadLineRef: MutableRefObject<HTMLDivElement | null>;
  timecodeDisplayRef: MutableRefObject<HTMLSpanElement | null>;
  cargarDetalleClip: (clipId: number) => Promise<void>;
  buscarA: (ms: number) => void;
  togglePlay: () => void;
  ajustarVelocidad: (rate: number) => void;
  marcarInicio: (ms?: number) => void;
  marcarFin: (ms?: number) => void;
  saltarSiguienteBookmark: () => void;
  agregarBookmarkEnPlayhead: (label?: string) => Promise<void>;
  actualizarRemixPista: (trackIndex: number, patch: Partial<TrackRemixGain>) => void;
  exportarClip: (opts: {
    mode: ExportMode;
    targetMb?: number;
    copyClipboard: boolean;
  }) => Promise<ExportClipResult | null>;
}

/** Gestiona el ciclo completo del Trimmer multi-pista sin re-renders a 60 Hz. */
export function useTrimmerStudio(clipId: number | null): UseTrimmerStudioResult {
  const snapshot = useSyncExternalStore(daemonStore.subscribe, daemonStore.getSnapshot);
  const detail = snapshot.activeClipDetail;

  const [inMs, setInMs] = useState(0);
  const [outMs, setOutMs] = useState(10_000);
  const [isPlaying, setIsPlaying] = useState(false);
  const [playbackRate, setPlaybackRate] = useState(1);
  const [trackGains, setTrackGains] = useState<Record<number, TrackRemixGain>>({});

  // Refs mutables para 60 Hz (ZERO React.useState por frame)
  const playheadMsRef = useRef<number>(0);
  const playheadLineRef = useRef<HTMLDivElement | null>(null);
  const timecodeDisplayRef = useRef<HTMLSpanElement | null>(null);
  const durationRef = useRef<number>(10_000);
  const inMsRef = useRef<number>(0);
  const outMsRef = useRef<number>(10_000);
  const rateRef = useRef<number>(1);

  inMsRef.current = inMs;
  outMsRef.current = outMs;
  rateRef.current = playbackRate;

  const pintarPlayheadDom = useCallback((ms: number) => {
    const dur = Math.max(1, durationRef.current);
    const clamped = Math.max(0, Math.min(dur, ms));
    playheadMsRef.current = clamped;
    const pct = (clamped / dur) * 100;
    if (playheadLineRef.current) {
      playheadLineRef.current.style.left = `${pct.toFixed(3)}%`;
    }
    if (timecodeDisplayRef.current) {
      timecodeDisplayRef.current.textContent = formatearTiempoPrecisoMs(clamped);
    }
  }, []);

  const cargarDetalleClip = useCallback(
    async (id: number) => {
      try {
        const res = await invocarDaemon<GetClipDetailResult>("library.get_clip_detail", {
          clip_id: id,
          waveform_bins: 96,
        });
        daemonStore.applyClipDetail(res);
        const dur = Math.max(1_000, res.clip.duration_ms);
        durationRef.current = dur;
        setInMs(0);
        setOutMs(dur);
        setIsPlaying(false);
        setPlaybackRate(1);
        pintarPlayheadDom(0);

        const initialGains: Record<number, TrackRemixGain> = {};
        for (const t of res.audio_tracks) {
          initialGains[t.track_index] = {
            track_index: t.track_index,
            gain_db: 0,
            muted: !t.enabled && !t.is_master,
          };
        }
        setTrackGains(initialGains);
      } catch (err) {
        const mensaje =
          err instanceof Error ? err.message : "No se pudo cargar el detalle del clip en el Trimmer";
        daemonStore.applyActionError(mensaje);
      }
    },
    [pintarPlayheadDom],
  );

  useEffect(() => {
    if (clipId !== null) {
      void cargarDetalleClip(clipId);
    }
  }, [clipId, cargarDetalleClip]);

  // Loop 60 FPS exclusivo con refs (cero setState durante reproducción)
  useEffect(() => {
    if (!isPlaying) {
      return undefined;
    }
    let rafId = 0;
    let lastTs = performance.now();

    const step = (now: number) => {
      const deltaMs = (now - lastTs) * rateRef.current;
      lastTs = now;
      let next = playheadMsRef.current + deltaMs;
      if (next >= outMsRef.current) {
        next = inMsRef.current;
      } else if (next < inMsRef.current) {
        next = outMsRef.current;
      }
      pintarPlayheadDom(next);
      rafId = window.requestAnimationFrame(step);
    };

    rafId = window.requestAnimationFrame(step);
    return () => {
      window.cancelAnimationFrame(rafId);
    };
  }, [isPlaying, pintarPlayheadDom]);

  const buscarA = useCallback(
    (ms: number) => {
      pintarPlayheadDom(ms);
    },
    [pintarPlayheadDom],
  );

  const togglePlay = useCallback(() => {
    setIsPlaying((prev) => !prev);
  }, []);

  const ajustarVelocidad = useCallback((rate: number) => {
    setPlaybackRate(rate);
    setIsPlaying(rate !== 0);
  }, []);

  const marcarInicio = useCallback(
    (ms?: number) => {
      const target = Math.round(ms ?? playheadMsRef.current);
      const bounded = Math.max(0, Math.min(target, outMsRef.current - 250));
      setInMs(bounded);
    },
    [],
  );

  const marcarFin = useCallback(
    (ms?: number) => {
      const target = Math.round(ms ?? playheadMsRef.current);
      const bounded = Math.min(durationRef.current, Math.max(target, inMsRef.current + 250));
      setOutMs(bounded);
    },
    [],
  );

  const saltarSiguienteBookmark = useCallback(() => {
    const bms = detail?.bookmarks ?? [];
    if (bms.length === 0) {
      return;
    }
    const cur = playheadMsRef.current;
    const siguiente = bms.find((b) => b.timestamp_ms > cur + 100) ?? bms[0];
    if (siguiente) {
      pintarPlayheadDom(siguiente.timestamp_ms);
      daemonStore.showToast(
        "info",
        `Saltaste al marcador '${siguiente.label}' (${formatearTiempoPrecisoMs(siguiente.timestamp_ms)})`,
      );
    }
  }, [detail, pintarPlayheadDom]);

  const agregarBookmarkEnPlayhead = useCallback(
    async (label?: string) => {
      if (!detail) {
        return;
      }
      const ts = Math.round(playheadMsRef.current);
      try {
        await invocarDaemon<UpdateClipResult>("library.update_clip", {
          clip_id: detail.clip.id,
          action: "add_bookmark",
          timestamp_ms: ts,
          label: label ?? `Marcador ${formatearTiempoPrecisoMs(ts)}`,
        });
        await cargarDetalleClip(detail.clip.id);
        daemonStore.showToast("venom", "Marcador guardado en la línea de tiempo");
      } catch (err) {
        const mensaje =
          err instanceof Error ? err.message : "No se pudo agregar el marcador al clip";
        daemonStore.applyActionError(mensaje);
      }
    },
    [cargarDetalleClip, detail],
  );

  const actualizarRemixPista = useCallback(
    (trackIndex: number, patch: Partial<TrackRemixGain>) => {
      setTrackGains((prev) => {
        const current = prev[trackIndex] ?? {
          track_index: trackIndex,
          gain_db: 0,
          muted: false,
        };
        return {
          ...prev,
          [trackIndex]: { ...current, ...patch },
        };
      });
    },
    [],
  );

  const exportarClip = useCallback(
    async (opts: {
      mode: ExportMode;
      targetMb?: number;
      copyClipboard: boolean;
    }): Promise<ExportClipResult | null> => {
      if (!detail) {
        return null;
      }
      daemonStore.setExporting(true);
      try {
        const gainsList = Object.values(trackGains);
        const res = await invocarDaemon<ExportClipResult>("studio.export_clip", {
          clip_id: detail.clip.id,
          in_ms: Math.round(inMsRef.current),
          out_ms: Math.round(outMsRef.current),
          mode: opts.mode,
          target_mb: opts.targetMb,
          track_gains: gainsList,
          copy_clipboard: opts.copyClipboard,
        });
        daemonStore.applyExportResult(res);
        const detalleCopia = res.copied_to_clipboard ? " · Copiado para Ctrl+V" : "";
        daemonStore.showToast(
          "venom",
          `Exportación lista en ${res.elapsed_ms} ms (${(res.size_bytes / 1_000_000).toFixed(2)} MB)${detalleCopia}`,
        );
        return res;
      } catch (err) {
        daemonStore.setExporting(false);
        const mensaje =
          err instanceof Error ? err.message : "No se pudo exportar el clip";
        daemonStore.applyActionError(mensaje);
        return null;
      }
    },
    [detail, trackGains],
  );

  return {
    detail,
    lastExport: snapshot.lastExport,
    isExporting: snapshot.isExporting,
    inMs,
    outMs,
    isPlaying,
    playbackRate,
    trackGains,
    playheadMsRef,
    playheadLineRef,
    timecodeDisplayRef,
    cargarDetalleClip,
    buscarA,
    togglePlay,
    ajustarVelocidad,
    marcarInicio,
    marcarFin,
    saltarSiguienteBookmark,
    agregarBookmarkEnPlayhead,
    actualizarRemixPista,
    exportarClip,
  };
}
