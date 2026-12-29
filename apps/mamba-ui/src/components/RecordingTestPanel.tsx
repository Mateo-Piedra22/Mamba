import { useMemo, useState } from "react";
import type {
  CaptureBackendKind,
  ListCaptureTargetsResult,
  StartRecordingParams,
  StartRecordingResult,
  StopRecordingResult,
  VideoCodec,
} from "../lib/ipc";
import { ActionButton, Badge, Panel } from "./Primitives";

const FPS_OPTIONS: readonly number[] = [30, 60, 90, 120, 144, 240];

interface RecordingTestPanelProps {
  connected: boolean;
  isRecording: boolean;
  isBusy: boolean;
  detectedEncoder: string | undefined;
  targets: ListCaptureTargetsResult | null;
  activeRecording: StartRecordingResult | null;
  lastClip: StopRecordingResult | null;
  onRefreshTargets: () => Promise<void>;
  onStartRecording: (params: StartRecordingParams) => Promise<void>;
  onStopRecording: () => Promise<void>;
}

function formatearTamanoMb(bytes: number): string {
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
}

function formatearDuracionSeg(durationMs: number): string {
  return `${(durationMs / 1_000).toFixed(2)} s`;
}

/**
 * Panel de prueba M1 para seleccionar monitor/ventana, elegir opciones GPU Zero-Copy
 * (WGC/DXGI, Stretched 4:3 → 16:9, HDR → SDR, Codec HW) y validar grabaciones `fMP4` reales.
 */
export function RecordingTestPanel({
  connected,
  isRecording,
  isBusy,
  detectedEncoder,
  targets,
  activeRecording,
  lastClip,
  onRefreshTargets,
  onStartRecording,
  onStopRecording,
}: RecordingTestPanelProps) {
  const [selectedTargetId, setSelectedTargetId] = useState<string>("");
  const [backend, setBackend] = useState<CaptureBackendKind>("wgc");
  const [codec, setCodec] = useState<VideoCodec>("h264");
  const [fps, setFps] = useState<number>(60);
  const [stretch43, setStretch43] = useState<boolean>(false);
  const [hdrToSdr, setHdrToSdr] = useState<boolean>(true);
  const [captureCursor, setCaptureCursor] = useState<boolean>(true);

  const todasLasFuentes = useMemo(() => {
    if (!targets) {
      return [];
    }
    return [...targets.monitors, ...targets.windows];
  }, [targets]);

  const effectiveTargetId = selectedTargetId || targets?.monitors[0]?.id || "";

  const handleStart = () => {
    const chosen = todasLasFuentes.find((t) => t.id === effectiveTargetId);
    const params: StartRecordingParams = {
      target_id: effectiveTargetId || undefined,
      game_name: chosen?.exe_name ?? chosen?.title,
      backend,
      codec,
      fps,
      stretch_4_3_to_16_9: stretch43,
      hdr_to_sdr: hdrToSdr,
      capture_cursor: captureCursor,
    };
    void onStartRecording(params);
  };

  return (
    <Panel
      title="Pipeline de Video Zero-Copy GPU (Fase M1)"
      subtitle="Captura WGC / DXGI → ID3D11VideoProcessor + HLSL → HW MFT (NVENC/AMF/QSV) → fMP4 Crash-Safe"
      badge={
        isRecording ? (
          <Badge tone="rec">GRABANDO fMP4</Badge>
        ) : (
          <Badge tone="venom">{detectedEncoder ?? "Listo para grabar"}</Badge>
        )
      }
    >
      <div className="space-y-4">
        <div className="grid grid-cols-1 gap-3 md:grid-cols-3">
          <label className="flex flex-col gap-1 text-xs text-text-secondary md:col-span-2">
            <span>Fuente de captura (Monitor o Ventana)</span>
            <select
              aria-label="Fuente de captura"
              disabled={isRecording || isBusy}
              value={effectiveTargetId}
              onChange={(e) => setSelectedTargetId(e.target.value)}
              className="mamba-border-default rounded-lg border bg-elevated px-3 py-2 text-sm text-text-primary"
            >
              {todasLasFuentes.length === 0 ? (
                <option value="">Monitor principal (predeterminado)</option>
              ) : null}
              {targets?.monitors.map((m) => (
                <option key={m.id} value={m.id}>
                  [Monitor] {m.title}
                </option>
              ))}
              {targets?.windows.map((w) => (
                <option key={w.id} value={w.id}>
                  [Ventana] {w.title}
                  {w.exe_name ? ` (${w.exe_name})` : ""} — {w.width}x{w.height}
                </option>
              ))}
            </select>
          </label>

          <div className="flex items-end">
            <ActionButton
              variant="secondary"
              className="w-full"
              disabled={isRecording || isBusy || !connected}
              onClick={() => {
                void onRefreshTargets();
              }}
            >
              Actualizar fuentes
            </ActionButton>
          </div>
        </div>

        <div className="grid grid-cols-1 gap-3 md:grid-cols-3">
          <label className="flex flex-col gap-1 text-xs text-text-secondary">
            <span>Backend de captura</span>
            <select
              aria-label="Backend de captura"
              disabled={isRecording || isBusy}
              value={backend}
              onChange={(e) => setBackend(e.target.value as CaptureBackendKind)}
              className="mamba-border-default rounded-lg border bg-elevated px-3 py-2 text-sm text-text-primary"
            >
              <option value="wgc">WGC (Primario · Sin borde amarillo)</option>
              <option value="dxgi_desktop_duplication">DXGI Desktop Duplication (Fallback)</option>
            </select>
          </label>

          <label className="flex flex-col gap-1 text-xs text-text-secondary">
            <span>Codec hardware</span>
            <select
              aria-label="Codec hardware"
              disabled={isRecording || isBusy}
              value={codec}
              onChange={(e) => setCodec(e.target.value as VideoCodec)}
              className="mamba-border-default rounded-lg border bg-elevated px-3 py-2 text-sm text-text-primary"
            >
              <option value="h264">H.264 / AVC</option>
              <option value="hevc">HEVC / H.265</option>
              <option value="av1">AV1</option>
            </select>
          </label>

          <label className="flex flex-col gap-1 text-xs text-text-secondary">
            <span>Cuadros por segundo (FPS)</span>
            <select
              aria-label="Cuadros por segundo"
              disabled={isRecording || isBusy}
              value={fps}
              onChange={(e) => setFps(Number(e.target.value))}
              className="mamba-border-default mamba-tabular rounded-lg border bg-elevated px-3 py-2 text-sm text-text-primary"
            >
              {FPS_OPTIONS.map((opt) => (
                <option key={opt} value={opt}>
                  {opt} FPS
                </option>
              ))}
            </select>
          </label>
        </div>

        <div className="flex flex-wrap items-center gap-4 text-xs text-text-secondary">
          <label className="flex cursor-pointer items-center gap-2">
            <input
              type="checkbox"
              disabled={isRecording || isBusy}
              checked={stretch43}
              onChange={(e) => setStretch43(e.target.checked)}
            />
            <span>Stretched Fix 4:3 → 16:9 (FiveM PvP)</span>
          </label>

          <label className="flex cursor-pointer items-center gap-2">
            <input
              type="checkbox"
              disabled={isRecording || isBusy}
              checked={hdrToSdr}
              onChange={(e) => setHdrToSdr(e.target.checked)}
            />
            <span>Tone-Mapping HDR → SDR GPU</span>
          </label>

          <label className="flex cursor-pointer items-center gap-2">
            <input
              type="checkbox"
              disabled={isRecording || isBusy}
              checked={captureCursor}
              onChange={(e) => setCaptureCursor(e.target.checked)}
            />
            <span>Capturar cursor</span>
          </label>
        </div>

        {targets && targets.encoders.length > 0 ? (
          <div className="flex flex-wrap items-center gap-2">
            <span className="text-xs text-text-muted">Encoders HW detectados:</span>
            {targets.encoders.map((enc, idx) => (
              <Badge key={`${enc.name}-${enc.codec}-${idx}`} tone="info">
                {enc.codec.toUpperCase()} · {enc.name}
              </Badge>
            ))}
          </div>
        ) : null}

        <div className="flex flex-wrap items-center gap-3 pt-1">
          {isRecording ? (
            <ActionButton
              variant="danger"
              disabled={isBusy}
              onClick={() => {
                void onStopRecording();
              }}
            >
              Detener Grabación fMP4
            </ActionButton>
          ) : (
            <ActionButton
              variant="primary"
              disabled={isBusy || !connected}
              onClick={handleStart}
            >
              Iniciar Grabación de Prueba
            </ActionButton>
          )}
          <span className="text-xs text-text-muted">
            Flushes crash-safe cada 2 s alineados a Keyframe IDR (0 bytes sin comprimir al CPU).
          </span>
        </div>

        {activeRecording ? (
          <div className="mamba-border-rec rounded-lg border bg-rec-soft p-3 text-xs text-rec">
            <p className="font-semibold">
              Grabando en curso ({activeRecording.width}x{activeRecording.height} @{" "}
              {activeRecording.fps} FPS · {activeRecording.backend.toUpperCase()} ·{" "}
              {activeRecording.encoder})
            </p>
            <p className="mamba-tabular mt-1 break-all text-text-primary">
              Archivo: {activeRecording.file_path}
            </p>
          </div>
        ) : null}

        {lastClip ? (
          <div className="mamba-border-venom rounded-lg border bg-venom-soft p-3 text-xs">
            <p className="font-semibold text-venom">
              Último video fMP4 validado e indexado (Clip #{lastClip.clip_id})
            </p>
            <p className="mamba-tabular mt-1 break-all text-text-primary">{lastClip.file_path}</p>
            <p className="mamba-tabular mt-1 text-text-secondary">
              Duración: {formatearDuracionSeg(lastClip.duration_ms)} · Peso:{" "}
              {formatearTamanoMb(lastClip.bytes)} · Cuadros: {lastClip.frames_encoded} · Perdidos:{" "}
              {lastClip.dropped_frames} · Fragmentos fMP4: {lastClip.fragments_written}
            </p>
          </div>
        ) : null}
      </div>
    </Panel>
  );
}
