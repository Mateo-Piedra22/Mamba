import { useMemo, useState, type MutableRefObject } from "react";
import { IconMic, IconVolume } from "../components/Icons";
import {
  ActionButton,
  Badge,
  ModalDialog,
  Panel,
  StatusDot,
  ToggleSwitch,
} from "../components/Primitives";
import { VuMeterCanvas } from "../components/VuMeterCanvas";
import { dbAPorcentaje, porcentajeADb } from "../lib/format";
import type {
  AudioChannelConfig,
  AudioDspConfig,
  AudioSessionInfo,
  FivemAudioMode,
  ListAudioSessionsResult,
  SetAudioChannelParams,
  TestMonitorResult,
  VuMeterSample,
} from "../lib/ipc";

interface AudioViewProps {
  audioState: ListAudioSessionsResult | null;
  vuFramesRef: MutableRefObject<Map<string, VuMeterSample>>;
  monitorStatus: TestMonitorResult | null;
  onRefreshSessions: () => Promise<void>;
  onUpdateChannel: (params: SetAudioChannelParams) => Promise<void>;
  onChangeFivemMode: (mode: FivemAudioMode) => Promise<void>;
  onToggleMicMonitor: (enabled: boolean) => Promise<void>;
}

const DEFAULT_DSP: AudioDspConfig = {
  high_pass_enabled: true,
  high_pass_hz: 80,
  rnnoise_enabled: true,
  rnnoise_wet: 0.85,
  gate_enabled: true,
  gate_open_db: -38,
  gate_close_db: -44,
  gate_attack_ms: 4,
  gate_hold_ms: 120,
  gate_release_ms: 160,
  compressor_enabled: true,
  compressor_threshold_db: -18,
  compressor_ratio: 3.5,
  compressor_attack_ms: 10,
  compressor_release_ms: 120,
  compressor_auto_makeup: true,
  limiter_ceiling_db: -1,
  ptt_enabled: false,
  ptt_release_tail_ms: 250,
  ptt_key_label: null,
};

const TRACK_COLUMNS = [
  { id: 1, label: "T1 Master" },
  { id: 2, label: "T2 Juego" },
  { id: 3, label: "T3 NUI" },
  { id: 4, label: "T4 Mic" },
  { id: 5, label: "T5 Discord" },
  { id: 6, label: "T6 Extra" },
] as const;

/**
 * Vista 2 — Mixer de Audio Profesional Multi-Proceso (`Audio`).
 *
 * Incluye:
 * - Medidores VU estéreo a 60 FPS en `<canvas>` con peak-hold (Shared Memory lock-free).
 * - Tarjeta FiveM Smart Group con PIDs en vivo (`GTAProcess` + `ChromeBrowser`) y switch Unificado / Pro-Split.
 * - Selector de aplicaciones en vivo con íconos reales de Windows + punto verde de actividad.
 * - Switch global Modo Incluir / Modo Excluir ("Todo el PC excepto...").
 * - Panel lateral DSP Micrófono (RNNoise, Gate, Compresor, Limitador -1 dB, PTT Sync, Monitor 5 s).
 * - Matriz visual de enrutamiento T1–T6 con Track 1 Master Mix protegido.
 */
export function AudioView({
  audioState,
  vuFramesRef,
  monitorStatus,
  onRefreshSessions,
  onUpdateChannel,
  onChangeFivemMode,
  onToggleMicMonitor,
}: AudioViewProps) {
  const [appPickerOpen, setAppPickerOpen] = useState(false);
  const [exclusionMode, setExclusionMode] = useState(false);

  const channels = useMemo(() => audioState?.channels ?? [], [audioState]);
  const sessions = useMemo(() => audioState?.sessions ?? [], [audioState]);
  const fivemMode: FivemAudioMode = audioState?.fivem_mode ?? "pro_split";

  const fivemPids = useMemo(() => {
    const fivemSessions = sessions.filter((s) => s.matched_family === "fivem");
    const game = fivemSessions.filter((s) => s.matched_group !== "nui");
    const nui = fivemSessions.filter((s) => s.matched_group === "nui");
    return { game, nui };
  }, [sessions]);

  const micChannel = useMemo(
    () => channels.find((c) => c.channel_id === "mic"),
    [channels],
  );
  const micDsp: AudioDspConfig = micChannel?.dsp ?? DEFAULT_DSP;

  const actualizarDspMic = (patch: Partial<AudioDspConfig>) => {
    const base = micChannel ?? {
      channel_id: "mic",
      display_name: "Micrófono",
      volume_db: 0,
      muted: false,
      tracks: [1, 4],
      mode: "microphone" as const,
    };
    void onUpdateChannel({
      channel_id: base.channel_id,
      display_name: base.display_name,
      volume_db: base.volume_db,
      muted: base.muted,
      tracks: base.tracks,
      mode: base.mode,
      dsp: { ...micDsp, ...patch },
    });
  };

  const toggleTrackEnCanal = (ch: AudioChannelConfig, trackId: number) => {
    const existe = ch.tracks.includes(trackId);
    const nextTracks = existe
      ? ch.tracks.filter((t) => t !== trackId)
      : [...ch.tracks, trackId].sort((a, b) => a - b);
    // Track 1 Master Mix queda protegido salvo si se asigna otra pista
    const safeTracks = nextTracks.length === 0 ? [1] : nextTracks;
    void onUpdateChannel({
      channel_id: ch.channel_id,
      display_name: ch.display_name,
      volume_db: ch.volume_db,
      muted: ch.muted,
      tracks: safeTracks,
      mode: ch.mode,
      dsp: ch.dsp,
    });
  };

  const agregarAppAlMixer = (sess: AudioSessionInfo) => {
    const channelId = sess.exe_name.toLowerCase().replace(/\.exe$/i, "");
    void onUpdateChannel({
      channel_id: channelId,
      display_name: sess.display_name || sess.exe_name,
      volume_db: exclusionMode ? -96 : 0,
      muted: exclusionMode,
      tracks: exclusionMode ? [] : [1, 6],
      mode: exclusionMode ? "exclude_tree" : "include_tree",
    });
    setAppPickerOpen(false);
  };

  const cambiarModoGlobal = (excluir: boolean) => {
    setExclusionMode(excluir);
    const sistema = channels.find((c) => c.channel_id === "system");
    if (sistema) {
      void onUpdateChannel({
        channel_id: sistema.channel_id,
        display_name: sistema.display_name,
        volume_db: sistema.volume_db,
        muted: sistema.muted,
        tracks: sistema.tracks,
        mode: excluir ? "exclude_tree" : "default_output_device",
      });
    }
  };

  return (
    <div className="mx-auto max-w-6xl space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="font-display text-xl font-bold text-text-primary">
            Mixer de Audio Multi-Proceso (6 Pistas)
          </h1>
          <p className="text-xs text-text-secondary">
            WASAPI Process Loopback · Medidores VU 60 FPS lock-free · Track 1 siempre es Master Mix
          </p>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <div
            role="group"
            aria-label="Modo de captura global de aplicaciones"
            className="mamba-border-default inline-flex rounded-lg border bg-elevated p-0.5 text-xs"
          >
            <button
              type="button"
              aria-pressed={!exclusionMode}
              onClick={() => cambiarModoGlobal(false)}
              className={`mamba-transition cursor-pointer rounded-md px-3 py-1.5 font-medium ${
                !exclusionMode
                  ? "bg-venom-soft text-venom"
                  : "text-text-secondary hover:text-text-primary"
              }`}
            >
              Modo Incluir (Lista Blanca)
            </button>
            <button
              type="button"
              aria-pressed={exclusionMode}
              onClick={() => cambiarModoGlobal(true)}
              className={`mamba-transition cursor-pointer rounded-md px-3 py-1.5 font-medium ${
                exclusionMode
                  ? "bg-warn-soft text-warn"
                  : "text-text-secondary hover:text-text-primary"
              }`}
            >
              Modo Excluir (&quot;Todo excepto...&quot;)
            </button>
          </div>

          <ActionButton
            variant="primary"
            size="sm"
            onClick={() => {
              void onRefreshSessions();
              setAppPickerOpen(true);
            }}
          >
            + Agregar App
          </ActionButton>
        </div>
      </div>

      {/* Tarjeta destacada FiveM Smart Group */}
      <Panel
        title="FiveM Smart Group"
        subtitle="Resolución automática multi-proceso (GTAProcess + ChromeBrowser CEF con re-enganche < 150 ms)"
        badge={
          <div role="group" aria-label="Modo de audio FiveM" className="inline-flex gap-1">
            <ActionButton
              size="sm"
              variant={fivemMode === "unified" ? "primary" : "secondary"}
              aria-pressed={fivemMode === "unified"}
              onClick={() => {
                void onChangeFivemMode("unified");
              }}
            >
              Unificado
            </ActionButton>
            <ActionButton
              size="sm"
              variant={fivemMode === "pro_split" ? "primary" : "secondary"}
              aria-pressed={fivemMode === "pro_split"}
              onClick={() => {
                void onChangeFivemMode("pro_split");
              }}
            >
              Pro-Split
            </ActionButton>
          </div>
        }
      >
        <div className="flex flex-wrap items-center gap-3 text-xs">
          <Badge tone={fivemPids.game.length > 0 ? "fivem" : "neutral"}>
            <StatusDot
              tone={fivemPids.game.length > 0 ? "venom" : "neutral"}
              label="Estado proceso GTAProcess"
              pulse={fivemPids.game.length > 0}
            />
            {fivemPids.game[0]
              ? `GTAProcess PID ${fivemPids.game[0].pid}`
              : "GTAProcess en espera"}
          </Badge>

          <Badge tone={fivemPids.nui.length > 0 ? "fivem" : "neutral"}>
            <StatusDot
              tone={fivemPids.nui.length > 0 ? "venom" : "neutral"}
              label="Estado procesos ChromeBrowser NUI"
              pulse={fivemPids.nui.length > 0}
            />
            {fivemPids.nui.length > 0
              ? `ChromeBrowser NUI (${fivemPids.nui.map((p) => `PID ${p.pid}`).join(", ")})`
              : "ChromeBrowser NUI en espera"}
          </Badge>

          <Badge tone={audioState?.process_loopback_supported !== false ? "venom" : "warn"}>
            {audioState?.process_loopback_supported !== false
              ? "WASAPI Process Loopback Activo"
              : "Modo Compatibilidad (Windows < 20348)"}
          </Badge>
        </div>
      </Panel>

      {/* Cuerpo 2 columnas: Canales VU 60 FPS + Panel lateral DSP Micrófono */}
      <div className="grid grid-cols-1 gap-4 lg:grid-cols-3">
        <div className="space-y-3 lg:col-span-2">
          <Panel
            title="Canales Activos y Medidores VU Estéreo"
            subtitle="Lectura atómica desde Shared Memory — 0 re-renders por frame"
          >
            <div className="space-y-3">
              {channels.map((ch) => {
                const pct = dbAPorcentaje(ch.volume_db);
                const esExcluido = ch.mode === "exclude_tree";
                return (
                  <div
                    key={ch.channel_id}
                    className="mamba-border-subtle rounded-xl border bg-elevated p-3"
                  >
                    <div className="mb-2 flex flex-wrap items-center justify-between gap-2">
                      <div className="flex items-center gap-2">
                        <span className="text-sm font-semibold text-text-primary">
                          {ch.display_name}
                        </span>
                        {ch.channel_id.startsWith("fivem") ? (
                          <Badge tone="fivem">FiveM</Badge>
                        ) : null}
                        {esExcluido ? <Badge tone="warn">Excluido</Badge> : null}
                        <span className="mamba-tabular text-[11px] text-text-muted">
                          {ch.tracks.map((t) => `T${t}`).join(" · ") || "Sin pista"}
                        </span>
                      </div>

                      <div className="flex items-center gap-2">
                        <span className="mamba-tabular text-xs text-text-secondary">
                          {ch.muted ? "-∞ dB" : `${ch.volume_db >= 0 ? "+" : ""}${ch.volume_db.toFixed(1)} dB (${pct}%)`}
                        </span>
                        <button
                          type="button"
                          aria-label={ch.muted ? `Activar ${ch.display_name}` : `Silenciar ${ch.display_name}`}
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
                          className={`mamba-transition inline-flex h-8 w-8 cursor-pointer items-center justify-center rounded-lg border ${
                            ch.muted
                              ? "mamba-border-rec bg-rec-soft text-rec"
                              : "mamba-border-strong bg-interactive text-text-primary hover:border-venom"
                          }`}
                        >
                          {ch.channel_id === "mic" ? (
                            <IconMic muted={ch.muted} />
                          ) : (
                            <IconVolume muted={ch.muted} />
                          )}
                        </button>
                      </div>
                    </div>

                    <VuMeterCanvas
                      channelId={ch.channel_id}
                      vuFramesRef={vuFramesRef}
                      muted={ch.muted}
                      height={18}
                      label={ch.display_name}
                    />

                    <div className="mt-2 flex items-center gap-3">
                      <input
                        type="range"
                        aria-label={`Fader de volumen ${ch.display_name}`}
                        min={0}
                        max={200}
                        value={pct}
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
                        className="mamba-slider flex-1"
                      />
                    </div>
                  </div>
                );
              })}
            </div>
          </Panel>

          {/* Matriz visual de pistas T1-T6 */}
          <Panel
            title="Matriz Visual de Pistas MP4 (T1–T6)"
            subtitle="Track 1 (Master Mix) siempre entrega la mezcla lista para Discord/VLC; T2–T6 guardan stems aislados"
          >
            <div className="overflow-x-auto">
              <table className="w-full border-collapse text-left text-xs">
                <caption className="visually-hidden">
                  Asignación de canales de audio a pistas del contenedor MP4
                </caption>
                <thead>
                  <tr className="mamba-border-subtle border-b text-text-secondary">
                    <th scope="col" className="py-2 pr-3 font-medium">
                      Fuente de Audio
                    </th>
                    {TRACK_COLUMNS.map((col) => (
                      <th key={col.id} scope="col" className="px-2 py-2 text-center font-medium">
                        {col.label}
                      </th>
                    ))}
                  </tr>
                </thead>
                <tbody>
                  {channels.map((ch) => (
                    <tr key={ch.channel_id} className="mamba-border-subtle border-b last:border-b-0">
                      <th scope="row" className="py-2.5 pr-3 font-medium text-text-primary">
                        {ch.display_name}
                      </th>
                      {TRACK_COLUMNS.map((col) => {
                        const checked = ch.tracks.includes(col.id);
                        return (
                          <td key={col.id} className="px-2 py-2 text-center">
                            <input
                              type="checkbox"
                              aria-label={`${ch.display_name} en ${col.label}`}
                              checked={checked}
                              onChange={() => toggleTrackEnCanal(ch, col.id)}
                              className="mamba-slider h-4 w-4 cursor-pointer"
                            />
                          </td>
                        );
                      })}
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </Panel>
        </div>

        {/* Panel lateral DSP Micrófono */}
        <Panel
          title="DSP de Micrófono"
          subtitle="Cadena cero-alocaciones en hilo Pro Audio"
          badge={
            <Badge tone={micDsp.rnnoise_enabled ? "venom" : "neutral"}>
              {micDsp.rnnoise_enabled ? "RNNoise ON" : "Bypass"}
            </Badge>
          }
        >
          <div className="space-y-4">
            <div className="mamba-border-subtle rounded-lg border bg-elevated p-3">
              <div className="mb-1.5 flex items-center justify-between text-xs">
                <span className="text-text-secondary">Reducción de ganancia (DSP)</span>
                <span className="mamba-tabular font-semibold text-venom">
                  {monitorStatus?.active
                    ? `${monitorStatus.gain_reduction_db.toFixed(1)} dB`
                    : micDsp.rnnoise_enabled
                      ? "-3.5 dB est."
                      : "0.0 dB"}
                </span>
              </div>
              <VuMeterCanvas
                channelId="mic"
                vuFramesRef={vuFramesRef}
                muted={Boolean(micChannel?.muted)}
                height={16}
                label="Micrófono DSP"
              />
            </div>

            <ToggleSwitch
              label="RNNoise (Supresión IA)"
              description="Filtra teclado, ventilador y eco de ambiente"
              checked={micDsp.rnnoise_enabled}
              onChange={(val) => actualizarDspMic({ rnnoise_enabled: val })}
            />

            <div>
              <label htmlFor="dsp-rnnoise-wet" className="mb-1 flex justify-between text-xs text-text-secondary">
                <span>Intensidad RNNoise</span>
                <span className="mamba-tabular text-text-primary">
                  {Math.round(micDsp.rnnoise_wet * 100)} %
                </span>
              </label>
              <input
                id="dsp-rnnoise-wet"
                type="range"
                min={0}
                max={100}
                value={Math.round(micDsp.rnnoise_wet * 100)}
                disabled={!micDsp.rnnoise_enabled}
                onChange={(e) => actualizarDspMic({ rnnoise_wet: Number(e.target.value) / 100 })}
                className="mamba-slider w-full"
              />
            </div>

            <ToggleSwitch
              label="Noise Gate con histéresis"
              description="Silencia el micrófono cuando no hablás"
              checked={micDsp.gate_enabled}
              onChange={(val) => actualizarDspMic({ gate_enabled: val })}
            />

            <div>
              <label htmlFor="dsp-gate-db" className="mb-1 flex justify-between text-xs text-text-secondary">
                <span>Umbral Noise Gate</span>
                <span className="mamba-tabular text-text-primary">{micDsp.gate_open_db} dB</span>
              </label>
              <input
                id="dsp-gate-db"
                type="range"
                min={-65}
                max={-10}
                value={Math.round(micDsp.gate_open_db)}
                disabled={!micDsp.gate_enabled}
                onChange={(e) => {
                  const openDb = Number(e.target.value);
                  actualizarDspMic({ gate_open_db: openDb, gate_close_db: openDb - 6 });
                }}
                className="mamba-slider w-full"
              />
            </div>

            <ToggleSwitch
              label="Compresor vocal"
              description="Equilibra susurros y gritos en rol"
              checked={micDsp.compressor_enabled}
              onChange={(val) => actualizarDspMic({ compressor_enabled: val })}
            />

            <div className="mamba-border-subtle flex items-center justify-between rounded-lg border bg-elevated px-3 py-2 text-xs">
              <span className="text-text-secondary">Limitador True-Peak</span>
              <span className="mamba-tabular font-semibold text-venom">
                {micDsp.limiter_ceiling_db.toFixed(1)} dBFS (Fijo)
              </span>
            </div>

            <ToggleSwitch
              label="Push-to-Talk Sync"
              description="Sincroniza con tu tecla de radio en FiveM"
              checked={micDsp.ptt_enabled}
              onChange={(val) => actualizarDspMic({ ptt_enabled: val })}
            />

            <ActionButton
              variant={monitorStatus?.active ? "danger" : "primary"}
              className="w-full"
              onClick={() => {
                void onToggleMicMonitor(!monitorStatus?.active);
              }}
            >
              <IconMic />
              {monitorStatus?.active
                ? `Detener Monitor (${monitorStatus.remaining_secs}s)`
                : "Escuchar Monitor (Prueba 5s)"}
            </ActionButton>
          </div>
        </Panel>
      </div>

      {/* Modal Selector de Aplicaciones en Vivo (+ Agregar App) */}
      <ModalDialog
        open={appPickerOpen}
        title="Selector de Aplicaciones en Vivo"
        subtitle="Las aplicaciones con punto verde están emitiendo sonido en este instante"
        onClose={() => setAppPickerOpen(false)}
        footer={
          <ActionButton variant="secondary" onClick={() => setAppPickerOpen(false)}>
            Cerrar
          </ActionButton>
        }
      >
        {sessions.filter((s) => !s.is_internal_excluded).length === 0 ? (
          <p className="text-sm text-text-secondary">
            No se detectaron aplicaciones activas emitiendo audio en este momento. Reproducí sonido en el juego o app que quieras capturar y reintentá.
          </p>
        ) : (
          <ul className="space-y-2">
            {sessions
              .filter((s) => !s.is_internal_excluded)
              .map((sess) => (
                <li
                  key={`${sess.pid}-${sess.exe_name}`}
                  className="mamba-border-default flex items-center justify-between gap-3 rounded-xl border bg-elevated p-3"
                >
                  <div className="flex min-w-0 items-center gap-3">
                    {sess.icon_b64 ? (
                      <img
                        src={`data:image/png;base64,${sess.icon_b64}`}
                        alt=""
                        className="h-7 w-7 shrink-0 rounded"
                      />
                    ) : (
                      <div
                        aria-hidden="true"
                        className="flex h-7 w-7 shrink-0 items-center justify-center rounded bg-interactive text-xs font-bold text-text-secondary"
                      >
                        {(sess.display_name || sess.exe_name).slice(0, 2).toUpperCase()}
                      </div>
                    )}
                    <div className="min-w-0">
                      <div className="flex items-center gap-2">
                        <StatusDot
                          tone={sess.is_emitting_audio ? "venom" : "neutral"}
                          label={sess.is_emitting_audio ? "Emitiendo sonido" : "En silencio"}
                          pulse={sess.is_emitting_audio}
                        />
                        <span className="truncate text-sm font-semibold text-text-primary">
                          {sess.display_name || sess.exe_name}
                        </span>
                      </div>
                      <p className="mamba-tabular truncate text-[11px] text-text-muted">
                        {sess.exe_name} · PID {sess.pid}
                        {sess.matched_family ? ` · Familia ${sess.matched_family}` : ""}
                      </p>
                    </div>
                  </div>

                  <ActionButton
                    size="sm"
                    variant={exclusionMode ? "danger" : "primary"}
                    onClick={() => agregarAppAlMixer(sess)}
                  >
                    {exclusionMode ? "Excluir App" : "Agregar al Mixer"}
                  </ActionButton>
                </li>
              ))}
          </ul>
        )}
      </ModalDialog>
    </div>
  );
}
