import { useMemo, useState, type MutableRefObject } from "react";
import { IconBookmark, IconCamera, IconCapture, IconReplay, IconVolume } from "../components/Icons";
import { ActionButton, Badge, Kbd, Panel, StatusDot, ToggleSwitch } from "../components/Primitives";
import { VuMeterCanvas } from "../components/VuMeterCanvas";
import { dbAPorcentaje, formatearBytes, formatearDuracionMs, porcentajeADb } from "../lib/format";
import type {
  AudioChannelConfig,
  DaemonStatus,
  ListCaptureTargetsResult,
  MambaConfig,
  SetAudioChannelParams,
  StartRecordingParams,
  StartRecordingResult,
  StopRecordingResult,
  VuMeterSample,
} from "../lib/ipc";

interface CaptureViewProps {
  connected: boolean;
  isBusy: boolean;
  status: DaemonStatus | null;
  config: MambaConfig | null;
  targets: ListCaptureTargetsResult | null;
  activeRecording: StartRecordingResult | null;
  lastClip: StopRecordingResult | null;
  channels: AudioChannelConfig[];
  vuFramesRef: MutableRefObject<Map<string, VuMeterSample>>;
  onRefreshTargets: () => Promise<void>;
  onStartRecording: (params: StartRecordingParams) => Promise<void>;
  onStopRecording: () => Promise<void>;
  onToggleReplay: () => Promise<void>;
  onSaveReplay: () => Promise<void>;
  onAddBookmark: () => Promise<void>;
  onTakeScreenshot: () => Promise<void>;
  onUpdateConfig: (patch: Record<string, unknown>, msg?: string) => Promise<boolean>;
  onUpdateChannel: (params: SetAudioChannelParams) => Promise<void>;
  onOpenAudioView: () => void;
  onOpenClipInTrimmer: (clipId: number) => void;
}

/**
 * Vista 1 — Panel de Control Rápido (`Captura`).
 *
 * Concentra a 1 click: fuente de video con auto-detección FiveM, toggles GPU Zero-Copy,
 * acciones rápidas con indicador circular del Replay Buffer y mini-mixer en vivo.
 */
export function CaptureView({
  connected,
  isBusy,
  status,
  config,
  targets,
  activeRecording,
  lastClip,
  channels,
  vuFramesRef,
  onRefreshTargets,
  onStartRecording,
  onStopRecording,
  onToggleReplay,
  onSaveReplay,
  onAddBookmark,
  onTakeScreenshot,
  onUpdateConfig,
  onUpdateChannel,
  onOpenAudioView,
  onOpenClipInTrimmer,
}: CaptureViewProps) {
  const [selectedTargetId, setSelectedTargetId] = useState<string>("auto");

  const grabando = status?.mode === "recording";
  const replayArmado = status?.tray_state === "replay";
  const replayMaxSecs = config?.replay.duration_secs ?? 120;
  const replayFillSecs = status?.replay_fill_sec ?? 0;
  const fillRatio = Math.max(0, Math.min(1, replayFillSecs / Math.max(1, replayMaxSecs)));
  const ringRadius = 22;
  const ringCirc = 2 * Math.PI * ringRadius;
  const ringOffset = ringCirc * (1 - fillRatio);

  const selectedTarget = useMemo(() => {
    if (!targets || selectedTargetId === "auto") {
      return null;
    }
    return (
      targets.windows.find((w) => w.id === selectedTargetId) ??
      targets.monitors.find((m) => m.id === selectedTargetId) ??
      null
    );
  }, [selectedTargetId, targets]);

  const stretch43 = config?.video.stretch_4_3_to_16_9 ?? false;
  const hdrToSdr = config?.video.hdr_to_sdr ?? true;
  const captureCursor = config?.video.capture_cursor ?? true;
  const prependReplay = config?.replay.prepend_on_record ?? true;

  const dispararGrabacion = async () => {
    if (grabando) {
      await onStopRecording();
      return;
    }
    await onStartRecording({
      target_id: selectedTarget?.id,
      game_name: selectedTarget?.exe_name ?? selectedTarget?.title ?? status?.active_game ?? undefined,
      prepend_replay: prependReplay,
      stretch_4_3_to_16_9: stretch43,
      hdr_to_sdr: hdrToSdr,
      capture_cursor: captureCursor,
      codec: config?.video.codec ?? "h264",
      fps: config?.video.fps ?? 60,
    });
  };

  const miniChannels = useMemo(() => channels.slice(0, 8), [channels]);

  return (
    <div className="mx-auto max-w-6xl space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="font-display text-xl font-bold text-text-primary">
            Control Rápido y Captura Zero-Copy
          </h1>
          <p className="text-xs text-text-secondary">
            {config
              ? `${config.video.width}×${config.video.height} · ${config.video.fps} FPS · ${config.video.codec.toUpperCase()} CQP ${config.video.cqp_level}`
              : "1920×1080 · 60 FPS · H264 CQP 20"}
          </p>
        </div>

        <div className="flex items-center gap-2">
          <Badge tone={status?.active_game ? "fivem" : "neutral"}>
            <StatusDot
              tone={status?.active_game ? "fivem" : "neutral"}
              label="Estado de detección de juego"
            />
            {status?.active_game ? `Detectado: ${status.active_game}` : "Auto-detección activa"}
          </Badge>
          <ActionButton
            size="sm"
            variant="secondary"
            disabled={isBusy || !connected}
            onClick={() => {
              void onRefreshTargets();
            }}
          >
            Actualizar fuentes
          </ActionButton>
        </div>
      </div>

      {/* Fila superior: Fuente de Video + Acciones Rápidas */}
      <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
        <Panel
          title="Fuente de Video"
          subtitle="WGC / DXGI Zero-Copy en VRAM — 100 % Anti-Cheat Safe"
          badge={
            <Badge tone={grabando ? "rec" : "venom"}>
              {status?.encoder ?? "Hardware GPU"}
            </Badge>
          }
        >
          <div className="space-y-4">
            <div>
              <label htmlFor="captura-fuente" className="mb-1 block text-xs font-medium text-text-secondary">
                Fuente activa (Juego / Ventana / Monitor)
              </label>
              <select
                id="captura-fuente"
                value={selectedTargetId}
                disabled={grabando}
                onChange={(e) => setSelectedTargetId(e.target.value)}
                className="mamba-border-strong w-full rounded-lg border bg-interactive px-3 py-2 text-sm text-text-primary disabled:opacity-60"
              >
                <option value="auto">
                  Auto-detección inteligente ({status?.active_game ?? "FiveM prioritario / Monitor principal"})
                </option>
                {targets && targets.windows.length > 0 ? (
                  <optgroup label="Ventanas / Juegos abiertos">
                    {targets.windows.map((w) => (
                      <option key={w.id} value={w.id}>
                        {w.exe_name ? `${w.exe_name} — ` : ""}
                        {w.title} ({w.width}×{w.height})
                      </option>
                    ))}
                  </optgroup>
                ) : null}
                {targets && targets.monitors.length > 0 ? (
                  <optgroup label="Monitores físicos">
                    {targets.monitors.map((m) => (
                      <option key={m.id} value={m.id}>
                        {m.title} ({m.width}×{m.height})
                      </option>
                    ))}
                  </optgroup>
                ) : null}
              </select>
            </div>

            <div className="mamba-border-subtle grid grid-cols-1 gap-3 rounded-lg border bg-elevated p-3 sm:grid-cols-2">
              <ToggleSwitch
                label="Stretched 4:3 → 16:9"
                description="Estira PvP FiveM en GPU sin recorte"
                checked={stretch43}
                disabled={grabando}
                onChange={(val) => {
                  void onUpdateConfig({ video: { stretch_4_3_to_16_9: val } });
                }}
              />
              <ToggleSwitch
                label="HDR → SDR automático"
                description="Tone-mapping ACES Filmic en shader"
                checked={hdrToSdr}
                disabled={grabando}
                onChange={(val) => {
                  void onUpdateConfig({ video: { hdr_to_sdr: val } });
                }}
              />
              <ToggleSwitch
                label="Capturar Cursor"
                description="Incluye el puntero en la grabación"
                checked={captureCursor}
                disabled={grabando}
                onChange={(val) => {
                  void onUpdateConfig({ video: { capture_cursor: val } });
                }}
              />
              <ToggleSwitch
                label="Prepend Replay al grabar"
                description="Antepone el buffer al iniciar sesión"
                checked={prependReplay}
                onChange={(val) => {
                  void onUpdateConfig({ replay: { prepend_on_record: val } });
                }}
              />
            </div>
          </div>
        </Panel>

        <Panel
          title="Acciones Rápidas"
          subtitle="Controles instantáneos sincronizados con tus atajos globales"
          badge={
            <Badge tone={grabando ? "rec" : replayArmado ? "venom" : "neutral"}>
              {grabando ? "REC EN VIVO" : replayArmado ? "REPLAY ARMADO" : "EN ESPERA"}
            </Badge>
          }
        >
          <div className="space-y-3">
            {/* Botón principal de grabación + Indicador circular Replay */}
            <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
              <button
                type="button"
                disabled={isBusy || !connected}
                onClick={() => {
                  void dispararGrabacion();
                }}
                className={`mamba-transition flex min-h-20 cursor-pointer flex-col justify-between rounded-xl border p-3.5 text-left disabled:cursor-not-allowed disabled:opacity-50 ${
                  grabando
                    ? "mamba-border-rec mamba-rec-glow bg-rec text-text-primary hover:bg-rec-hover"
                    : "mamba-border-strong bg-elevated text-text-primary hover:border-rec hover:bg-interactive"
                }`}
              >
                <div className="flex w-full items-center justify-between">
                  <span className="flex items-center gap-2 font-display text-sm font-bold">
                    <IconCapture />
                    {grabando ? "Detener Grabación" : "Grabar Sesión"}
                  </span>
                  <Kbd>{config?.hotkeys.toggle_recording ?? "Alt+F9"}</Kbd>
                </div>
                <span className="text-xs opacity-85">
                  {grabando
                    ? "Cierra fragmentos fMP4 crash-safe e indexa"
                    : "fMP4 multi-pista con flush cada ≤ 2 s"}
                </span>
              </button>

              <div className="mamba-border-default flex items-center justify-between gap-3 rounded-xl border bg-elevated p-3">
                <div className="relative flex h-14 w-14 shrink-0 items-center justify-center">
                  <svg viewBox="0 0 56 56" className="h-14 w-14 -rotate-90" aria-hidden="true">
                    <circle
                      cx="28"
                      cy="28"
                      r={ringRadius}
                      fill="none"
                      stroke="var(--mamba-vu-track)"
                      strokeWidth="4"
                    />
                    <circle
                      cx="28"
                      cy="28"
                      r={ringRadius}
                      fill="none"
                      stroke={replayArmado ? "var(--mamba-venom)" : "var(--mamba-text-muted)"}
                      strokeWidth="4"
                      strokeLinecap="round"
                      strokeDasharray={ringCirc}
                      strokeDashoffset={ringOffset}
                    />
                  </svg>
                  <span className="mamba-tabular absolute text-[11px] font-bold text-text-primary">
                    {replayFillSecs}s
                  </span>
                </div>

                <div className="min-w-0 flex-1 space-y-1.5">
                  <div className="flex items-center justify-between gap-1">
                    <span className="text-xs font-semibold text-text-primary">
                      Replay ({Math.round(replayMaxSecs / 60)}m)
                    </span>
                    <Kbd>{config?.hotkeys.save_replay ?? "F8"}</Kbd>
                  </div>
                  <div className="flex flex-wrap gap-1.5">
                    <ActionButton
                      size="sm"
                      variant={replayArmado ? "primary" : "secondary"}
                      disabled={isBusy || !connected || grabando}
                      onClick={() => {
                        void onToggleReplay();
                      }}
                    >
                      {replayArmado ? "Desarmar" : "Armar"}
                    </ActionButton>
                    <ActionButton
                      size="sm"
                      variant="secondary"
                      disabled={isBusy || !connected || !replayArmado}
                      onClick={() => {
                        void onSaveReplay();
                      }}
                    >
                      <IconReplay className="h-3.5 w-3.5" />
                      Guardar
                    </ActionButton>
                  </div>
                </div>
              </div>
            </div>

            {/* Bookmark + Captura de pantalla */}
            <div className="grid grid-cols-2 gap-2.5">
              <ActionButton
                variant="secondary"
                disabled={isBusy || !connected || (!grabando && !replayArmado)}
                onClick={() => {
                  void onAddBookmark();
                }}
                className="justify-between"
              >
                <span className="flex items-center gap-2">
                  <IconBookmark />
                  Marcar Momento
                </span>
                <Kbd>{config?.hotkeys.add_bookmark ?? "F7"}</Kbd>
              </ActionButton>

              <ActionButton
                variant="secondary"
                disabled={isBusy || !connected}
                onClick={() => {
                  void onTakeScreenshot();
                }}
                className="justify-between"
              >
                <span className="flex items-center gap-2">
                  <IconCamera />
                  Captura PNG
                </span>
                <Kbd>{config?.hotkeys.screenshot ?? "F11"}</Kbd>
              </ActionButton>
            </div>

            {activeRecording ? (
              <div className="mamba-border-rec rounded-lg border bg-rec-soft px-3 py-2 text-xs text-rec">
                <p className="font-semibold">
                  Grabando {activeRecording.width}×{activeRecording.height} @ {activeRecording.fps} FPS
                </p>
                <p className="mamba-tabular mt-0.5 truncate opacity-90">{activeRecording.file_path}</p>
              </div>
            ) : null}

            {lastClip ? (
              <div className="mamba-border-venom flex flex-wrap items-center justify-between gap-2 rounded-lg border bg-venom-soft px-3 py-2 text-xs text-text-primary">
                <div>
                  <p className="font-semibold text-venom">
                    Último clip indexado (#{lastClip.clip_id})
                  </p>
                  <p className="mamba-tabular text-text-secondary">
                    {formatearDuracionMs(lastClip.duration_ms)} · {formatearBytes(lastClip.bytes)} ·{" "}
                    {lastClip.fragments_written} fragmentos fMP4
                  </p>
                </div>
                <ActionButton
                  size="sm"
                  variant="primary"
                  onClick={() => onOpenClipInTrimmer(lastClip.clip_id)}
                >
                  Abrir en Trimmer
                </ActionButton>
              </div>
            ) : null}
          </div>
        </Panel>
      </div>

      {/* Mini-Mixer integrado */}
      <Panel
        title="Mini-Mixer en Vivo"
        subtitle="Volúmenes rápidos con medidores VU estéreo a 60 FPS en <canvas>"
        badge={
          <ActionButton size="sm" variant="ghost" onClick={onOpenAudioView}>
            Abrir Mixer Completo →
          </ActionButton>
        }
      >
        {miniChannels.length === 0 ? (
          <p className="text-xs text-text-muted">
            Conectando canales de audio con el motor WASAPI de mamba-daemon...
          </p>
        ) : (
          <div className="grid grid-cols-1 gap-3 md:grid-cols-2">
            {miniChannels.map((ch) => {
              const pct = dbAPorcentaje(ch.volume_db);
              return (
                <div
                  key={ch.channel_id}
                  className="mamba-border-subtle flex flex-col gap-2 rounded-lg border bg-elevated p-3"
                >
                  <div className="flex items-center justify-between gap-2">
                    <span className="truncate text-xs font-semibold text-text-primary">
                      {ch.display_name}
                    </span>
                    <div className="flex items-center gap-2">
                      <span className="mamba-tabular text-[11px] text-text-secondary">
                        {ch.muted ? "MUTE" : `${pct}%`}
                      </span>
                      <button
                        type="button"
                        aria-label={ch.muted ? `Desmutear ${ch.display_name}` : `Mutear ${ch.display_name}`}
                        aria-pressed={ch.muted}
                        onClick={() => {
                          void onUpdateChannel({
                            channel_id: ch.channel_id,
                            display_name: ch.display_name,
                            volume_db: ch.volume_db,
                            muted: !ch.muted,
                            tracks: ch.tracks,
                            mode: ch.mode,
                            dsp: ch.dsp,
                          });
                        }}
                        className={`mamba-transition inline-flex h-7 w-7 cursor-pointer items-center justify-center rounded-md border ${
                          ch.muted
                            ? "mamba-border-rec bg-rec-soft text-rec"
                            : "mamba-border-default bg-interactive text-text-primary hover:border-venom"
                        }`}
                      >
                        <IconVolume muted={ch.muted} className="h-3.5 w-3.5" />
                      </button>
                    </div>
                  </div>

                  <VuMeterCanvas
                    channelId={ch.channel_id}
                    vuFramesRef={vuFramesRef}
                    muted={ch.muted}
                    height={14}
                    label={ch.display_name}
                  />

                  <input
                    type="range"
                    aria-label={`Volumen de ${ch.display_name}`}
                    min={0}
                    max={150}
                    value={Math.min(150, pct)}
                    onChange={(e) => {
                      const nextDb = porcentajeADb(Number(e.target.value));
                      void onUpdateChannel({
                        channel_id: ch.channel_id,
                        display_name: ch.display_name,
                        volume_db: nextDb,
                        muted: nextDb <= -90,
                        tracks: ch.tracks,
                        mode: ch.mode,
                        dsp: ch.dsp,
                      });
                    }}
                    className="mamba-slider w-full"
                  />
                </div>
              );
            })}
          </div>
        )}
      </Panel>
    </div>
  );
}
