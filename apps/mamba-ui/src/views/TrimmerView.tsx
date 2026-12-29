import { useEffect, useMemo, useRef, useState, type MutableRefObject } from "react";
import { IconBookmark, IconScissors, IconVolume } from "../components/Icons";
import { ActionButton, Badge, Kbd, ModalDialog, Panel } from "../components/Primitives";
import { calcularBitrateDiscord } from "../lib/costos";
import {
  dbAPorcentaje,
  formatearBytes,
  formatearDuracionMs,
  formatearTiempoPrecisoMs,
  nombreArchivoBase,
  porcentajeADb,
} from "../lib/format";
import type {
  ClipAction,
  ExportClipResult,
  ExportMode,
  GetClipDetailResult,
  TrackRemixGain,
  TrackWaveform,
} from "../lib/ipc";

interface TrimmerViewProps {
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
  onSeek: (ms: number) => void;
  onTogglePlay: () => void;
  onSetPlaybackRate: (rate: number) => void;
  onMarkIn: (ms?: number) => void;
  onMarkOut: (ms?: number) => void;
  onJumpBookmark: () => void;
  onAddBookmark: () => Promise<void>;
  onUpdateTrackRemix: (trackIndex: number, patch: Partial<TrackRemixGain>) => void;
  onExport: (opts: {
    mode: ExportMode;
    targetMb?: number;
    copyClipboard: boolean;
  }) => Promise<ExportClipResult | null>;
  onClipAction: (clipId: number, action: ClipAction) => Promise<void>;
  onBackToClips: () => void;
}

const DISCORD_TARGETS_MB = [8, 10, 25, 50, 100] as const;

interface WaveformCanvasProps {
  waveform: TrackWaveform;
  muted: boolean;
  isMaster: boolean;
}

/** Dibuja la forma de onda normalizada de una pista en `<canvas>` usando solo CSS tokens. */
function WaveformCanvas({ waveform, muted, isMaster }: WaveformCanvasProps) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) {
      return;
    }
    const ctx = canvas.getContext("2d");
    if (!ctx) {
      return;
    }
    const styles = getComputedStyle(document.documentElement);
    const activeColor = isMaster
      ? styles.getPropertyValue("--mamba-venom").trim() || "Highlight"
      : waveform.track_index === 2 || waveform.track_index === 3
        ? styles.getPropertyValue("--mamba-fivem").trim() || "Highlight"
        : styles.getPropertyValue("--mamba-info").trim() || "Highlight";
    const mutedColor = styles.getPropertyValue("--mamba-text-muted").trim() || "GrayText";

    const w = canvas.width;
    const h = canvas.height;
    ctx.clearRect(0, 0, w, h);

    const peaks = waveform.peaks;
    if (peaks.length === 0) {
      return;
    }
    const step = w / peaks.length;
    ctx.fillStyle = muted ? mutedColor : activeColor;
    ctx.globalAlpha = muted ? 0.28 : 0.85;

    for (let i = 0; i < peaks.length; i += 1) {
      const p = Math.max(0.08, Math.min(1, peaks[i] ?? 0.1));
      const barH = Math.max(3, Math.round(p * (h - 4)));
      const x = Math.floor(i * step);
      const y = Math.floor((h - barH) / 2);
      ctx.fillRect(x, y, Math.max(2, Math.floor(step - 1)), barH);
    }
    ctx.globalAlpha = 1;
  }, [isMaster, muted, waveform]);

  return (
    <canvas
      ref={canvasRef}
      width={640}
      height={34}
      role="img"
      aria-label={`Forma de onda de ${waveform.label}`}
      className="block h-8 w-full rounded bg-canvas"
    />
  );
}

/**
 * Vista 4 — Estudio de Recorte, Waveforms Multi-Pista, Remix de Audio y Compresor Discord (`Trimmer`).
 *
 * Atajos pro: `Espacio` Play/Pause, `J/K/L` velocidad, `I`/`O` marcar In/Out,
 * `←`/`→` frame exacto, `B` saltar entre Bookmarks.
 */
export function TrimmerView({
  detail,
  lastExport,
  isExporting,
  inMs,
  outMs,
  isPlaying,
  playbackRate,
  trackGains,
  playheadMsRef,
  playheadLineRef,
  timecodeDisplayRef,
  onSeek,
  onTogglePlay,
  onSetPlaybackRate,
  onMarkIn,
  onMarkOut,
  onJumpBookmark,
  onAddBookmark,
  onUpdateTrackRemix,
  onExport,
  onClipAction,
  onBackToClips,
}: TrimmerViewProps) {
  const [discordMb, setDiscordMb] = useState<number>(10);
  const [confirmDeleteOpen, setConfirmDeleteOpen] = useState(false);

  const durationMs = Math.max(1_000, detail?.clip.duration_ms ?? 10_000);
  const frameStepMs = Math.max(16, Math.round(1_000 / Math.max(1, detail?.clip.fps ?? 60)));
  const selectedDurationMs = Math.max(250, outMs - inMs);
  const selectedDurationSec = Math.max(1, Math.ceil(selectedDurationMs / 1_000));

  const discordCalc = useMemo(
    () => calcularBitrateDiscord(discordMb, selectedDurationSec, 128),
    [discordMb, selectedDurationSec],
  );

  // Atajos de teclado profesionales del editor (respetando inputs de formulario)
  useEffect(() => {
    if (!detail) {
      return undefined;
    }
    const onKeyDown = (e: KeyboardEvent) => {
      const target = e.target as HTMLElement | null;
      if (
        target &&
        (target.tagName === "INPUT" ||
          target.tagName === "TEXTAREA" ||
          target.tagName === "SELECT" ||
          target.isContentEditable)
      ) {
        return;
      }

      const key = e.key.toLowerCase();
      if (e.code === "Space") {
        e.preventDefault();
        onTogglePlay();
      } else if (key === "j") {
        e.preventDefault();
        onSetPlaybackRate(-2);
      } else if (key === "k") {
        e.preventDefault();
        onSetPlaybackRate(0);
      } else if (key === "l") {
        e.preventDefault();
        onSetPlaybackRate(2);
      } else if (key === "i") {
        e.preventDefault();
        onMarkIn();
      } else if (key === "o") {
        e.preventDefault();
        onMarkOut();
      } else if (e.key === "ArrowLeft") {
        e.preventDefault();
        onSeek(playheadMsRef.current - frameStepMs);
      } else if (e.key === "ArrowRight") {
        e.preventDefault();
        onSeek(playheadMsRef.current + frameStepMs);
      } else if (key === "b") {
        e.preventDefault();
        onJumpBookmark();
      }
    };

    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [
    detail,
    frameStepMs,
    onJumpBookmark,
    onMarkIn,
    onMarkOut,
    onSeek,
    onSetPlaybackRate,
    onTogglePlay,
    playheadMsRef,
  ]);

  if (!detail) {
    return (
      <div className="mx-auto max-w-4xl py-10 text-center">
        <Panel title="Estudio Trimmer Multi-Pista">
          <p className="text-sm text-text-secondary">
            Abrí cualquier clip desde la Biblioteca para recortar sin pérdida, remixear pistas de audio o comprimir en 1 click para Discord.
          </p>
          <div className="mt-4">
            <ActionButton variant="primary" onClick={onBackToClips}>
              Ir a Biblioteca de Clips
            </ActionButton>
          </div>
        </Panel>
      </div>
    );
  }

  const {
    clip,
    bookmarks,
    audio_tracks: audioTracks,
    waveforms,
    waveforms_available: waveformsAvailable,
  } = detail;
  const inPct = (inMs / durationMs) * 100;
  const outPct = (outMs / durationMs) * 100;

  const onTimelineClick = (e: React.MouseEvent<HTMLDivElement>) => {
    const rect = e.currentTarget.getBoundingClientRect();
    if (rect.width <= 0) {
      return;
    }
    const ratio = Math.max(0, Math.min(1, (e.clientX - rect.left) / rect.width));
    onSeek(Math.round(ratio * durationMs));
  };

  return (
    <div className="mx-auto w-full min-w-0 max-w-6xl space-y-4">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="flex min-w-0 flex-1 items-center gap-3">
          <ActionButton size="sm" variant="secondary" className="shrink-0" onClick={onBackToClips}>
            ← Clips
          </ActionButton>
          <div className="min-w-0 flex-1">
            <h1
              className="font-display truncate text-lg font-bold text-text-primary"
              title={`${clip.game_name} — ${nombreArchivoBase(clip.file_path)}`}
            >
              {clip.game_name} — {nombreArchivoBase(clip.file_path)}
            </h1>
            <p className="mamba-tabular text-xs text-text-secondary">
              {clip.width}×{clip.height} · {clip.fps} FPS · {clip.codec.toUpperCase()} ·{" "}
              {formatearBytes(clip.size_bytes)} · {audioTracks.length} pistas
            </p>
          </div>
        </div>

        <div className="flex shrink-0 flex-wrap items-center gap-1.5">
          <ActionButton
            size="sm"
            variant="secondary"
            onClick={() => {
              void onClipAction(clip.id, "open_explorer");
            }}
          >
            Abrir en Explorador
          </ActionButton>
          <ActionButton
            size="sm"
            variant="secondary"
            onClick={() => {
              void onClipAction(clip.id, "duplicate");
            }}
          >
            Duplicar
          </ActionButton>
          <ActionButton
            size="sm"
            variant="danger"
            onClick={() => setConfirmDeleteOpen(true)}
          >
            Eliminar
          </ActionButton>
        </div>
      </div>

      {/* Reproductor acelerado + controles de transporte */}
      <Panel
        title="Vista Previa y Transporte"
        badge={
          <span className="mamba-tabular text-xs text-venom">
            <span ref={timecodeDisplayRef}>{formatearTiempoPrecisoMs(0)}</span> /{" "}
            {formatearTiempoPrecisoMs(durationMs)}
          </span>
        }
      >
        <div className="space-y-3">
          <div className="mamba-border-subtle relative mx-auto flex aspect-video w-full max-w-3xl items-center justify-center overflow-hidden rounded-xl border bg-canvas">
            {clip.thumbnail_data_url ? (
              <img
                src={clip.thumbnail_data_url}
                alt={`Vista previa de ${clip.game_name}`}
                className="h-full w-full object-cover"
              />
            ) : null}
            <div className="absolute inset-x-3 bottom-3 flex flex-wrap items-center gap-2">
              <Badge tone={isPlaying ? "venom" : "neutral"}>
                {isPlaying ? `Reproduciendo ${playbackRate}x` : "Pausado"}
              </Badge>
              <Badge tone="info">
                Selección: {formatearDuracionMs(selectedDurationMs)} ({formatearTiempoPrecisoMs(inMs)} →{" "}
                {formatearTiempoPrecisoMs(outMs)})
              </Badge>
            </div>
          </div>

          {/* Controles + Atajos */}
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex flex-wrap items-center gap-1.5">
              <ActionButton size="sm" variant="primary" onClick={onTogglePlay}>
                {isPlaying ? "Pausar" : "Reproducir"}
              </ActionButton>
              <ActionButton
                size="sm"
                variant="secondary"
                aria-label="Rebobinar 2x"
                onClick={() => onSetPlaybackRate(-2)}
              >
                -2x (J)
              </ActionButton>
              <ActionButton
                size="sm"
                variant="secondary"
                aria-label="Adelantar 2x"
                onClick={() => onSetPlaybackRate(2)}
              >
                +2x (L)
              </ActionButton>
              <ActionButton size="sm" variant="secondary" onClick={() => onMarkIn()}>
                Marcar Inicio (I)
              </ActionButton>
              <ActionButton size="sm" variant="secondary" onClick={() => onMarkOut()}>
                Marcar Fin (O)
              </ActionButton>
              <ActionButton
                size="sm"
                variant="secondary"
                onClick={() => {
                  void onAddBookmark();
                }}
              >
                <IconBookmark className="h-3.5 w-3.5" />
                Marcador
              </ActionButton>
              {bookmarks.length > 0 ? (
                <ActionButton size="sm" variant="secondary" onClick={onJumpBookmark}>
                  Saltar Bookmark (B)
                </ActionButton>
              ) : null}
            </div>

            <div className="flex flex-wrap items-center gap-1.5 text-[11px] text-text-muted">
              <Kbd>Espacio</Kbd>
              <Kbd>J</Kbd>
              <Kbd>K</Kbd>
              <Kbd>L</Kbd>
              <Kbd>I</Kbd>
              <Kbd>O</Kbd>
              <Kbd>←</Kbd>
              <Kbd>→</Kbd>
              <Kbd>B</Kbd>
            </div>
          </div>
        </div>
      </Panel>

      {/* Timeline Multi-Pista con Waveforms, Agujas de Bookmarks y Remix Post-Grabación */}
      <Panel
        title="Línea de Tiempo Multi-Pista y Remix de Audio Post-Grabación"
        subtitle="Muteá o ajustá cualquier pista (T2–T6) antes de exportar para generar un nuevo Track 1 Master Mix limpio"
      >
        <div className="space-y-4">
          {/* Regla temporal + rango In/Out + Agujas de Bookmarks + Playhead DOM Ref */}
          <div className="space-y-2">
            <div className="grid grid-cols-2 gap-3 text-xs">
              <div>
                <label htmlFor="trim-in-range" className="mb-1 flex justify-between text-text-secondary">
                  <span>Inicio (In)</span>
                  <span className="mamba-tabular text-venom">{formatearTiempoPrecisoMs(inMs)}</span>
                </label>
                <input
                  id="trim-in-range"
                  type="range"
                  min={0}
                  max={Math.max(0, outMs - 250)}
                  step={50}
                  value={inMs}
                  onChange={(e) => onMarkIn(Number(e.target.value))}
                  className="mamba-slider w-full"
                />
              </div>
              <div>
                <label htmlFor="trim-out-range" className="mb-1 flex justify-between text-text-secondary">
                  <span>Fin (Out)</span>
                  <span className="mamba-tabular text-venom">{formatearTiempoPrecisoMs(outMs)}</span>
                </label>
                <input
                  id="trim-out-range"
                  type="range"
                  min={Math.min(durationMs, inMs + 250)}
                  max={durationMs}
                  step={50}
                  value={outMs}
                  onChange={(e) => onMarkOut(Number(e.target.value))}
                  className="mamba-slider w-full"
                />
              </div>
            </div>

            <div
              onClick={onTimelineClick}
              className="mamba-border-strong relative cursor-pointer overflow-hidden rounded-xl border bg-elevated p-3"
            >
              {/* Ventana seleccionada In..Out */}
              <div
                aria-hidden="true"
                className="pointer-events-none absolute inset-y-0 bg-venom-soft"
                style={{
                  left: `${inPct}%`,
                  width: `${Math.max(0, outPct - inPct)}%`,
                }}
              />

              {/* Agujas de Bookmarks clicables */}
              {bookmarks.map((bm) => {
                const posPct = Math.max(0, Math.min(100, (bm.timestamp_ms / durationMs) * 100));
                return (
                  <button
                    key={bm.id}
                    type="button"
                    aria-label={`Saltar al marcador ${bm.label} (${formatearTiempoPrecisoMs(bm.timestamp_ms)})`}
                    onClick={(e) => {
                      e.stopPropagation();
                      onSeek(bm.timestamp_ms);
                    }}
                    className="absolute top-1 z-20 -translate-x-1/2 cursor-pointer rounded bg-venom px-1.5 py-0.5 text-[10px] font-bold text-text-inverse"
                    style={{ left: `${posPct}%` }}
                  >
                    ⚑ {bm.label}
                  </button>
                );
              })}

              {/* Playhead controlado 100 % por ref a 60 Hz */}
              <div
                ref={playheadLineRef}
                aria-hidden="true"
                className="pointer-events-none absolute inset-y-0 z-10 w-0.5 bg-rec"
                style={{ left: "0%" }}
              />

              {/* Pistas con formas de onda + controles de remix */}
              <div className="relative z-10 mt-6 space-y-2">
                {!waveformsAvailable && (
                  <p
                    role="status"
                    className="mamba-border-subtle rounded-lg border bg-surface px-3 py-2 text-xs text-text-muted"
                  >
                    Sin datos de forma de onda disponibles
                  </p>
                )}
                {waveforms.map((wf) => {
                  const gain = trackGains[wf.track_index] ?? {
                    track_index: wf.track_index,
                    gain_db: 0,
                    muted: false,
                  };
                  const isMaster = wf.track_index === 1;
                  const pct = dbAPorcentaje(gain.gain_db);

                  return (
                    <div
                      key={wf.track_index}
                      onClick={(e) => e.stopPropagation()}
                      className="mamba-border-subtle grid min-w-0 grid-cols-1 items-center gap-2 rounded-lg border bg-surface p-2 md:grid-cols-12"
                    >
                      <div className="flex items-center justify-between gap-2 md:col-span-4">
                        <div className="min-w-0">
                          <p
                            className="truncate text-xs font-semibold text-text-primary"
                            title={wf.label}
                          >
                            {wf.label}
                          </p>
                          <p className="mamba-tabular text-[11px] text-text-muted">
                            {isMaster
                              ? "Master Mix (Regenerado al exportar)"
                              : gain.muted
                                ? "Silenciada en mezcla final"
                                : `${gain.gain_db >= 0 ? "+" : ""}${gain.gain_db.toFixed(1)} dB (${pct}%)`}
                          </p>
                        </div>

                        {!isMaster ? (
                          <button
                            type="button"
                            aria-label={gain.muted ? `Desmutear pista ${wf.label}` : `Mutear pista ${wf.label}`}
                            aria-pressed={gain.muted}
                            onClick={() =>
                              onUpdateTrackRemix(wf.track_index, { muted: !gain.muted })
                            }
                            className={`mamba-transition inline-flex h-7 w-7 shrink-0 cursor-pointer items-center justify-center rounded-md border ${
                              gain.muted
                                ? "mamba-border-rec bg-rec-soft text-rec"
                                : "mamba-border-default bg-interactive text-text-primary"
                            }`}
                          >
                            <IconVolume muted={gain.muted} className="h-3.5 w-3.5" />
                          </button>
                        ) : (
                          <Badge tone="venom">T1</Badge>
                        )}
                      </div>

                      <div className="min-w-0 md:col-span-6">
                        <WaveformCanvas
                          waveform={wf}
                          muted={!isMaster && gain.muted}
                          isMaster={isMaster}
                        />
                      </div>

                      <div className="min-w-0 md:col-span-2">
                        {!isMaster ? (
                          <input
                            type="range"
                            aria-label={`Ganancia de remix ${wf.label}`}
                            min={0}
                            max={150}
                            value={gain.muted ? 0 : Math.min(150, pct)}
                            onChange={(e) => {
                              const nextDb = porcentajeADb(Number(e.target.value));
                              onUpdateTrackRemix(wf.track_index, {
                                gain_db: nextDb,
                                muted: nextDb <= -90,
                              });
                            }}
                            className="mamba-slider w-full"
                          />
                        ) : (
                          <span className="text-[11px] text-text-muted">Auto-Mix</span>
                        )}
                      </div>
                    </div>
                  );
                })}
              </div>
            </div>
          </div>
        </div>
      </Panel>

      {/* Barra de exportación 1-Click + Compresor Discord */}
      <Panel
        title="Exportación 1-Click y Compresor Discord"
        subtitle="Elegí recorte instantáneo sin pérdida, remix frame-exact por GPU o tamaño exacto para Discord con copia CF_HDROP"
      >
        <div className="space-y-4">
          <div className="flex flex-wrap items-center justify-between gap-3">
            <div className="flex flex-wrap items-center gap-2">
              <ActionButton
                variant="secondary"
                disabled={isExporting}
                onClick={() => {
                  void onExport({ mode: "lossless", copyClipboard: false });
                }}
              >
                <IconScissors />
                Recorte Instantáneo (Sin pérdida · &lt;0.5s)
              </ActionButton>

              <ActionButton
                variant="secondary"
                disabled={isExporting}
                onClick={() => {
                  void onExport({ mode: "reencode", copyClipboard: false });
                }}
              >
                Exportar con Remix de Audio (GPU)
              </ActionButton>
            </div>

            <div className="mamba-border-venom flex flex-wrap items-center gap-2 rounded-xl border bg-elevated p-2">
              <div role="group" aria-label="Tamaño objetivo para Discord" className="flex items-center gap-1">
                {DISCORD_TARGETS_MB.map((mb) => (
                  <button
                    key={mb}
                    type="button"
                    aria-pressed={discordMb === mb}
                    onClick={() => setDiscordMb(mb)}
                    className={`mamba-tabular mamba-transition min-h-7 cursor-pointer rounded-md px-2 text-xs font-semibold ${
                      discordMb === mb
                        ? "bg-venom text-text-inverse"
                        : "bg-interactive text-text-secondary hover:text-text-primary"
                    }`}
                  >
                    {mb} MB
                  </button>
                ))}
              </div>

              <ActionButton
                variant="primary"
                disabled={isExporting || !discordCalc.ok}
                onClick={() => {
                  void onExport({
                    mode: "discord_target",
                    targetMb: discordMb,
                    copyClipboard: true,
                  });
                }}
              >
                {isExporting
                  ? "Exportando..."
                  : `Para Discord (${discordMb} MB) + Copiar`}
              </ActionButton>
            </div>
          </div>

          <div className="mamba-tabular flex flex-wrap items-center justify-between gap-2 text-xs text-text-secondary">
            <span>
              {discordCalc.ok
                ? `Bitrate de video exacto calculado (SSOT): ${discordCalc.videoKbps} kbps + 128 kbps audio · Listo para Ctrl+V`
                : discordCalc.mensaje}
            </span>
            {lastExport ? (
              <Badge tone="venom">
                Última exportación: {formatearBytes(lastExport.size_bytes)} en {lastExport.elapsed_ms} ms
                {lastExport.copied_to_clipboard ? " · En portapapeles ✓" : ""}
              </Badge>
            ) : null}
          </div>
        </div>
      </Panel>

      <ModalDialog
        open={confirmDeleteOpen}
        title="¿Eliminar este clip definitivamente?"
        subtitle={nombreArchivoBase(clip.file_path)}
        onClose={() => setConfirmDeleteOpen(false)}
        footer={
          <>
            <ActionButton variant="secondary" autoFocus onClick={() => setConfirmDeleteOpen(false)}>
              Cancelar
            </ActionButton>
            <ActionButton
              variant="danger"
              onClick={() => {
                setConfirmDeleteOpen(false);
                void onClipAction(clip.id, "delete").then(() => {
                  onBackToClips();
                });
              }}
            >
              Eliminar clip
            </ActionButton>
          </>
        }
      >
        <p className="text-sm text-text-secondary">
          El archivo y sus marcadores se eliminarán permanentemente del disco y de SQLite.
        </p>
      </ModalDialog>
    </div>
  );
}
