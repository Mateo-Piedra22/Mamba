import { useCallback, useEffect, useRef, useState, type MutableRefObject } from "react";
import { ActionButton, Badge, Kbd, ModalDialog, ToggleSwitch } from "./Primitives";
import { VuMeterCanvas } from "./VuMeterCanvas";
import { estimarImpacto } from "../lib/costos";
import {
  invocarDaemon,
  type AudioChannelConfig,
  type AudioDevicesResult,
  type AudioSessionInfo,
  type FivemAudioMode,
  type ListAudioSessionsResult,
  type ListCaptureTargetsResult,
  type MambaConfig,
  type SetAudioChannelParams,
  type SetAudioChannelResult,
  type TestMonitorResult,
  type VideoCodec,
  type VuMeterSample,
} from "../lib/ipc";

interface OnboardingWizardProps {
  open: boolean;
  config: MambaConfig | null;
  targets: ListCaptureTargetsResult | null;
  detectedEncoder: string | undefined;
  vuFramesRef: MutableRefObject<Map<string, VuMeterSample>>;
  onFinish: (patch: Record<string, unknown>, fivemMode: FivemAudioMode) => Promise<void>;
  onDismiss: () => void;
}

/**
 * Asistente de Primera Vez de 30 segundos en 3 pasos (sin cuentas ni telemetría):
 * 1. Detección GPU + Monitor y preset óptimo.
 * 2. Micrófono con barra VU en vivo + RNNoise + Perfil Inteligente FiveM & Discord.
 * 3. Carpeta de clips, cuota máxima en GB y confirmación de atajos globales.
 */
export function OnboardingWizard({
  open,
  config,
  targets,
  detectedEncoder,
  vuFramesRef,
  onFinish,
  onDismiss,
}: OnboardingWizardProps) {
  const [paso, setPaso] = useState<1 | 2 | 3>(1);
  const [codec, setCodec] = useState<VideoCodec>(config?.video.codec ?? "h264");
  const [fps, setFps] = useState<number>(config?.video.fps ?? 60);
  const [rnnoise, setRnnoise] = useState<boolean>(config?.audio.mic_rnnoise_enabled ?? true);
  const [fivemMode, setFivemMode] = useState<FivemAudioMode>(
    config?.audio.fivem_mode ?? "pro_split",
  );
  const [incluirDiscord, setIncluirDiscord] = useState<boolean>(true);
  const [recordingsDir, setRecordingsDir] = useState<string>(
    config?.storage.recordings_dir ?? "Videos\\Mamba",
  );
  const [quotaGb, setQuotaGb] = useState<number>(config?.storage.max_quota_gb ?? 50);
  const [replayKey, setReplayKey] = useState<string>(config?.hotkeys.save_replay ?? "F8");
  const [recKey, setRecKey] = useState<string>(config?.hotkeys.toggle_recording ?? "Alt+F9");
  const [guardando, setGuardando] = useState<boolean>(false);
  const [audioCanales, setAudioCanales] = useState<AudioChannelConfig[]>([]);
  const [audioDispositivos, setAudioDispositivos] = useState<AudioDevicesResult>({
    outputs: [],
    inputs: [],
  });
  const [audioSesiones, setAudioSesiones] = useState<AudioSessionInfo[]>([]);
  const [audioAvisos, setAudioAvisos] = useState<string[]>([]);
  const [audioMsg, setAudioMsg] = useState<string | null>(null);
  const [monitor, setMonitor] = useState<TestMonitorResult | null>(null);
  const [monitorRestante, setMonitorRestante] = useState<number>(0);
  const monitorTimer = useRef<number | null>(null);

  const cargarAudio = useCallback(async () => {
    try {
      const res = await invocarDaemon<ListAudioSessionsResult>("audio.list_sessions");
      setAudioCanales(res.channels);
      setAudioSesiones(res.sessions);
      setAudioAvisos(res.warnings);
      try {
        const devs = await invocarDaemon<AudioDevicesResult>("audio.list_devices");
        setAudioDispositivos({
          outputs: Array.isArray(devs?.outputs) ? devs.outputs : [],
          inputs: Array.isArray(devs?.inputs) ? devs.inputs : [],
        });
      } catch {
        setAudioDispositivos({ outputs: [], inputs: [] });
      }
    } catch (err) {
      setAudioMsg(err instanceof Error ? err.message : "No se pudo consultar el audio del sistema");
    }
  }, []);

  useEffect(() => {
    if (open && paso === 2) {
      void cargarAudio();
    }
  }, [open, paso, cargarAudio]);

  useEffect(() => {
    return () => {
      if (monitorTimer.current !== null) {
        window.clearInterval(monitorTimer.current);
      }
    };
  }, []);

  const canalMic = audioCanales.find((c) => c.channel_id === "mic");

  const actualizarCanal = useCallback(
    async (canal: AudioChannelConfig, patch: Partial<SetAudioChannelParams>) => {
      setAudioMsg(null);
      try {
        const params: SetAudioChannelParams = {
          channel_id: canal.channel_id,
          display_name: canal.display_name,
          volume_db: canal.volume_db,
          muted: canal.muted,
          tracks: canal.tracks,
          mode: canal.mode,
          ...(canal.dsp ? { dsp: canal.dsp } : {}),
          ...patch,
        };
        const res = await invocarDaemon<SetAudioChannelResult>(
          "audio.set_channel",
          params as unknown as Record<string, unknown>,
        );
        setAudioCanales((prev) =>
          prev.map((c) => (c.channel_id === res.channel.channel_id ? res.channel : c)),
        );
      } catch (err) {
        setAudioMsg(err instanceof Error ? err.message : "No se pudo aplicar el cambio de audio");
      }
    },
    [],
  );

  const alternarTrack = (canal: AudioChannelConfig, track: number) => {
    const actuales = new Set(canal.tracks);
    if (actuales.has(track)) {
      actuales.delete(track);
    } else {
      actuales.add(track);
    }
    if (actuales.size === 0) {
      actuales.add(1);
    }
    const tracks = [...actuales].sort((a, b) => a - b);
    void actualizarCanal(canal, { tracks });
  };

  const probarMicrofono = async () => {
    setAudioMsg(null);
    try {
      if (monitor?.active) {
        const res = await invocarDaemon<TestMonitorResult>("audio.test_monitor", {
          enabled: false,
        });
        setMonitor(res);
        setMonitorRestante(0);
        if (monitorTimer.current !== null) {
          window.clearInterval(monitorTimer.current);
          monitorTimer.current = null;
        }
        setAudioMsg("Prueba de micrófono detenida.");
        return;
      }
      const res = await invocarDaemon<TestMonitorResult>("audio.test_monitor", {
        enabled: true,
        duration_secs: 5,
      });
      setMonitor(res);
      setMonitorRestante(res.remaining_secs);
      if (res.active) {
        setAudioMsg("Prueba activa: hablá y mirá cómo se mueve la barra VU del micrófono.");
        if (monitorTimer.current !== null) {
          window.clearInterval(monitorTimer.current);
        }
        monitorTimer.current = window.setInterval(() => {
          setMonitorRestante((prev) => {
            if (prev <= 1) {
              if (monitorTimer.current !== null) {
                window.clearInterval(monitorTimer.current);
                monitorTimer.current = null;
              }
              setMonitor({ active: false, remaining_secs: 0, gain_reduction_db: 0 });
              return 0;
            }
            return prev - 1;
          });
        }, 1000);
      } else {
        setAudioMsg("La prueba finalizó.");
      }
    } catch (err) {
      setMonitor(null);
      setMonitorRestante(0);
      setAudioMsg(
        err instanceof Error
          ? err.message
          : "No se pudo iniciar la prueba del micrófono (verificá que haya un micrófono conectado)",
      );
    }
  };

  const agregarCanalDesdeSesion = (sesion: AudioSessionInfo) => {
    const base = sesion.exe_name.toLowerCase().replace(/\.exe$/i, "");
    const id = base.replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "") || `app-${sesion.pid}`;
    const existente = audioCanales.find((c) => c.channel_id === id);
    const nuevo: AudioChannelConfig = existente ?? {
      channel_id: id,
      display_name: sesion.display_name || sesion.exe_name,
      volume_db: 0,
      muted: false,
      tracks: [1],
      mode: "include_tree",
      source_exe: sesion.exe_name,
      device_id: null,
    };
    void actualizarCanal(nuevo, { mode: "include_tree", source_exe: sesion.exe_name }).then(() =>
      cargarAudio(),
    );
  };

  const primaryMonitor = targets?.monitors.find((m) => m.is_primary) ?? targets?.monitors[0];
  const primaryEncoder = targets?.encoders[0];
  const impacto = estimarImpacto(20_000, incluirDiscord ? 512 : 384, 120, quotaGb);

  const completar = async () => {
    setGuardando(true);
    try {
      await onFinish(
        {
          onboarding_completed: true,
          video: {
            width: primaryMonitor?.width ?? 1920,
            height: primaryMonitor?.height ?? 1080,
            fps,
            codec,
          },
          audio: {
            fivem_mode: fivemMode,
            mic_rnnoise_enabled: rnnoise,
            active_tracks: incluirDiscord ? 5 : 4,
          },
          storage: {
            recordings_dir: recordingsDir.trim() || null,
            max_quota_gb: quotaGb,
          },
          hotkeys: {
            save_replay: replayKey.trim() || "F8",
            toggle_recording: recKey.trim() || "Alt+F9",
          },
        },
        fivemMode,
      );
      setPaso(1);
    } finally {
      setGuardando(false);
    }
  };

  return (
    <ModalDialog
      open={open}
      title="Configuración Rápida de Mamba (30 segundos)"
      subtitle={`Paso ${paso} de 3 · 100 % local, sin cuentas ni telemetría`}
      onClose={onDismiss}
      footer={
        <>
          <ActionButton variant="ghost" onClick={onDismiss}>
            Omitir por ahora
          </ActionButton>
          {paso > 1 ? (
            <ActionButton
              variant="secondary"
              onClick={() => setPaso((prev) => (prev === 3 ? 2 : 1))}
            >
              Anterior
            </ActionButton>
          ) : null}
          {paso < 3 ? (
            <ActionButton
              variant="primary"
              onClick={() => setPaso((prev) => (prev === 1 ? 2 : 3))}
            >
              Siguiente paso
            </ActionButton>
          ) : (
            <ActionButton
              variant="primary"
              disabled={guardando}
              onClick={() => {
                void completar();
              }}
            >
              {guardando ? "Guardando..." : "¡Listo para jugar!"}
            </ActionButton>
          )}
        </>
      }
    >
      {/* Barra de progreso de 3 pasos */}
      <ol aria-label="Progreso del asistente" className="mb-5 grid grid-cols-3 gap-2">
        {[
          { num: 1, label: "1. Hardware GPU" },
          { num: 2, label: "2. Audio y FiveM" },
          { num: 3, label: "3. Carpeta y Hotkeys" },
        ].map((step) => (
          <li
            key={step.num}
            className={`rounded-lg border px-3 py-2 text-center text-xs font-medium ${
              paso === step.num
                ? "mamba-border-venom bg-venom-soft text-venom"
                : paso > step.num
                  ? "mamba-border-default bg-elevated text-text-primary"
                  : "mamba-border-subtle bg-canvas text-text-muted"
            }`}
          >
            {step.label}
          </li>
        ))}
      </ol>

      {paso === 1 ? (
        <div className="space-y-4">
          <div className="mamba-border-venom rounded-xl border bg-elevated p-4">
            <div className="flex items-center justify-between gap-2">
              <p className="text-xs font-semibold uppercase tracking-wide text-venom">
                Hardware Detectado Automáticamente
              </p>
              <Badge tone="venom">Zero-Copy GPU</Badge>
            </div>
            <p className="mt-2 font-display text-base font-bold text-text-primary">
              {primaryEncoder?.name ?? detectedEncoder ?? "Codificador Hardware Media Foundation"}
            </p>
            <p className="mamba-tabular mt-1 text-xs text-text-secondary">
              Monitor principal:{" "}
              {primaryMonitor
                ? `${primaryMonitor.title} (${primaryMonitor.width}×${primaryMonitor.height})`
                : "1920×1080"}
            </p>
          </div>

          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <div>
              <label htmlFor="onb-codec" className="mb-1 block text-xs font-medium text-text-secondary">
                Codec sugerido
              </label>
              <select
                id="onb-codec"
                value={codec}
                onChange={(e) => setCodec(e.target.value as VideoCodec)}
                className="mamba-border-strong w-full rounded-lg border bg-interactive px-3 py-2 text-sm text-text-primary"
              >
                <option value="h264">H.264 (Máxima compatibilidad Discord)</option>
                <option value="hevc">HEVC / H.265 (Mejor compresión)</option>
                <option value="av1">AV1 (GPU de última generación)</option>
              </select>
            </div>
            <div>
              <label htmlFor="onb-fps" className="mb-1 block text-xs font-medium text-text-secondary">
                Cuadros por segundo (FPS)
              </label>
              <select
                id="onb-fps"
                value={fps}
                onChange={(e) => setFps(Number(e.target.value))}
                className="mamba-border-strong w-full rounded-lg border bg-interactive px-3 py-2 text-sm text-text-primary"
              >
                <option value={60}>60 FPS (Recomendado FiveM)</option>
                <option value={30}>30 FPS (Mínimo peso)</option>
                <option value={120}>120 FPS (Alta fluidez)</option>
              </select>
            </div>
          </div>
        </div>
      ) : null}

      {paso === 2 ? (
        <div className="space-y-4">
          <div className="mamba-border-default rounded-xl border bg-elevated p-4">
            <div className="mb-2 flex items-center justify-between gap-2">
              <span className="text-xs font-semibold text-text-primary">
                Micrófono y Prueba en Vivo (VU)
              </span>
              <Badge tone={canalMic?.dsp?.rnnoise_enabled ?? rnnoise ? "venom" : "neutral"}>
                {(canalMic?.dsp?.rnnoise_enabled ?? rnnoise) ? "RNNoise Activo" : "RNNoise Desactivado"}
              </Badge>
            </div>
            <div className="mb-3">
              <label
                htmlFor="onb-mic-dispositivo"
                className="mb-1 block text-[11px] font-medium text-text-secondary"
              >
                Micrófono de entrada
              </label>
              <select
                id="onb-mic-dispositivo"
                value={
                  canalMic?.device_id ??
                  audioDispositivos.inputs.find((d) => d.is_default)?.id ??
                  ""
                }
                disabled={!canalMic || audioDispositivos.inputs.length === 0}
                onChange={(e) => {
                  if (canalMic) {
                    void actualizarCanal(canalMic, {
                      device_id: e.target.value,
                      mode: "microphone",
                    });
                  }
                }}
                className="mamba-border-strong w-full rounded-lg border bg-interactive px-3 py-2 text-xs text-text-primary disabled:opacity-60"
              >
                {audioDispositivos.inputs.length === 0 ? (
                  <option value="">No se detectaron micrófonos activos</option>
                ) : (
                  audioDispositivos.inputs.map((d) => (
                    <option key={d.id} value={d.id}>
                      {d.name}
                      {d.is_default ? " (predeterminado)" : ""}
                    </option>
                  ))
                )}
              </select>
              <p className="mt-1 text-[11px] text-text-muted">
                {audioDispositivos.inputs.length === 0
                  ? "Conectá un micrófono o verificá que esté habilitado en Sonido de Windows."
                  : `Se detectaron ${audioDispositivos.inputs.length} entrada(s) de audio. La selección se guarda por canal.`}
              </p>
            </div>
            <VuMeterCanvas channelId="mic" vuFramesRef={vuFramesRef} height={20} label="Micrófono" />
            <div className="mt-3 flex flex-wrap items-center gap-2">
              <ActionButton variant={monitor?.active ? "danger" : "primary"} onClick={() => void probarMicrofono()}>
                {monitor?.active
                  ? `Detener prueba (${monitorRestante} s)`
                  : "Probar micrófono (5 s)"}
              </ActionButton>
              {audioMsg ? (
                <span className="text-[11px] text-text-secondary" role="status">
                  {audioMsg}
                </span>
              ) : null}
            </div>

            {canalMic ? (
              <div className="mt-4 space-y-3 border-t border-[var(--mamba-border-subtle)] pt-3">
                <div className="flex items-center justify-between gap-3">
                  <span className="text-xs font-medium text-text-primary">Silenciar micrófono</span>
                  <button
                    type="button"
                    role="switch"
                    aria-checked={canalMic.muted}
                    onClick={() => void actualizarCanal(canalMic, { muted: !canalMic.muted })}
                    className={`mamba-transition cursor-pointer rounded-lg border px-3 py-1 text-[11px] font-semibold ${
                      canalMic.muted
                        ? "border-warn bg-warn-soft text-warn"
                        : "mamba-border-default bg-surface text-text-secondary"
                    }`}
                  >
                    {canalMic.muted ? "Silenciado" : "Activo"}
                  </button>
                </div>
                <div>
                  <label htmlFor="onb-mic-vol" className="mb-1 flex justify-between text-[11px] text-text-secondary">
                    <span>Volumen del micrófono</span>
                    <span className="mamba-tabular text-text-primary">
                      {canalMic.volume_db >= 0 ? "+" : ""}
                      {canalMic.volume_db.toFixed(1)} dB
                    </span>
                  </label>
                  <input
                    id="onb-mic-vol"
                    type="range"
                    min={-24}
                    max={12}
                    step={0.5}
                    value={canalMic.volume_db}
                    onChange={(e) => {
                      const v = Number(e.target.value);
                      setAudioCanales((prev) =>
                        prev.map((c) => (c.channel_id === "mic" ? { ...c, volume_db: v } : c)),
                      );
                    }}
                    onPointerUp={(e) => {
                      const v = Number((e.target as HTMLInputElement).value);
                      void actualizarCanal(canalMic, { volume_db: v });
                    }}
                    onKeyUp={(e) => {
                      const v = Number((e.target as HTMLInputElement).value);
                      void actualizarCanal(canalMic, { volume_db: v });
                    }}
                    className="mamba-slider w-full"
                  />
                </div>
                <div className="flex flex-wrap items-center gap-2 text-[11px] text-text-secondary">
                  <span>Pistas:</span>
                  {[1, 2, 3, 4, 5, 6].map((track) => (
                    <button
                      key={track}
                      type="button"
                      aria-pressed={canalMic.tracks.includes(track)}
                      onClick={() => alternarTrack(canalMic, track)}
                      className={`mamba-tabular cursor-pointer rounded-md border px-2 py-0.5 font-semibold ${
                        canalMic.tracks.includes(track)
                          ? "mamba-border-venom bg-venom-soft text-venom"
                          : "mamba-border-default bg-surface text-text-muted"
                      }`}
                    >
                      T{track}
                    </button>
                  ))}
                </div>
                <ToggleSwitch
                  label="Supresión de ruido con IA (RNNoise)"
                  description="Elimina teclado mecánico, ventiladores y ruido ambiente en tiempo real"
                  checked={canalMic.dsp?.rnnoise_enabled ?? rnnoise}
                  onChange={(checked) => {
                    setRnnoise(checked);
                    const dsp = canalMic.dsp;
                    if (dsp) {
                      void actualizarCanal(canalMic, { dsp: { ...dsp, rnnoise_enabled: checked } });
                    }
                  }}
                />
              </div>
            ) : null}
          </div>

          <div className="mamba-border-default space-y-3 rounded-xl border bg-elevated p-4">
            <div className="flex items-center justify-between">
              <span className="text-xs font-semibold text-fivem">
                Canales del mezclador (volumen, mute y pistas)
              </span>
              <Badge tone="fivem">Multi-Proceso</Badge>
            </div>
            {audioAvisos.length > 0 ? (
              <p className="text-[11px] text-text-muted">{audioAvisos[0]}</p>
            ) : null}
            {audioCanales.filter((c) => c.channel_id !== "mic").length === 0 ? (
              <p className="text-[11px] text-text-muted">
                No se detectaron canales adicionales todavía. Reproducí audio en una app y volvé a
                abrir este paso.
              </p>
            ) : (
              <ul className="space-y-2">
                {audioCanales
                  .filter((c) => c.channel_id !== "mic")
                  .map((canal) => (
                    <li
                      key={canal.channel_id}
                      className="mamba-border-subtle rounded-lg border bg-surface p-2.5"
                    >
                      <div className="flex items-center justify-between gap-2">
                        <span className="text-xs font-medium text-text-primary">
                          {canal.display_name}
                        </span>
                        <div className="flex items-center gap-2">
                          <button
                            type="button"
                            aria-label={`Quitar canal ${canal.display_name}`}
                            onClick={() => {
                              void invocarDaemon("audio.remove_channel", {
                                channel_id: canal.channel_id,
                              })
                                .then(() => cargarAudio())
                                .catch((err: unknown) =>
                                  setAudioMsg(
                                    err instanceof Error ? err.message : "No se pudo quitar el canal",
                                  ),
                                );
                            }}
                            className="mamba-transition cursor-pointer rounded-md border border-transparent px-1.5 py-0.5 text-[11px] text-text-muted hover:bg-rec-soft hover:text-rec"
                          >
                            Quitar
                          </button>
                          <button
                            type="button"
                            aria-pressed={canal.muted}
                            onClick={() => void actualizarCanal(canal, { muted: !canal.muted })}
                            className={`mamba-transition cursor-pointer rounded-md border px-2 py-0.5 text-[11px] font-semibold ${
                              canal.muted
                                ? "border-warn bg-warn-soft text-warn"
                                : "mamba-border-default bg-elevated text-text-secondary"
                            }`}
                          >
                            {canal.muted ? "Muteado" : "Mute"}
                          </button>
                          <div className="flex items-center gap-1">
                            {[1, 2, 3, 4, 5, 6].map((track) => (
                              <button
                                key={track}
                                type="button"
                                aria-pressed={canal.tracks.includes(track)}
                                onClick={() => alternarTrack(canal, track)}
                                className={`mamba-tabular cursor-pointer rounded border px-1.5 py-0.5 text-[10px] font-semibold ${
                                  canal.tracks.includes(track)
                                    ? "mamba-border-venom bg-venom-soft text-venom"
                                    : "mamba-border-default bg-elevated text-text-muted"
                                }`}
                              >
                                T{track}
                              </button>
                            ))}
                          </div>
                        </div>
                      </div>
                      <div className="mt-2 flex items-center gap-2">
                        <span className="mamba-tabular w-14 text-[11px] text-text-secondary">
                          {canal.volume_db >= 0 ? "+" : ""}
                          {canal.volume_db.toFixed(1)} dB
                        </span>
                        <input
                          type="range"
                          min={-24}
                          max={12}
                          step={0.5}
                          aria-label={`Volumen de ${canal.display_name}`}
                          value={canal.volume_db}
                          onChange={(e) => {
                            const v = Number(e.target.value);
                            setAudioCanales((prev) =>
                              prev.map((c) =>
                                c.channel_id === canal.channel_id ? { ...c, volume_db: v } : c,
                              ),
                            );
                          }}
                          onPointerUp={(e) => {
                            const v = Number((e.target as HTMLInputElement).value);
                            void actualizarCanal(canal, { volume_db: v });
                          }}
                          onKeyUp={(e) => {
                            const v = Number((e.target as HTMLInputElement).value);
                            void actualizarCanal(canal, { volume_db: v });
                          }}
                          className="mamba-slider flex-1"
                        />
                      </div>
                    </li>
                  ))}
              </ul>
            )}
            <div className="border-t border-[var(--mamba-border-subtle)] pt-3">
              <p className="mb-2 text-[11px] font-medium text-text-secondary">
                Aplicaciones con audio detectadas
              </p>
              {audioSesiones.length === 0 ? (
                <p className="text-[11px] text-text-muted">
                  Sin sesiones de audio activas en este momento.
                </p>
              ) : (
                <ul className="space-y-1.5">
                  {audioSesiones.slice(0, 8).map((sesion) => (
                    <li
                      key={`${sesion.pid}-${sesion.exe_name}`}
                      className="flex items-center justify-between gap-2 text-[11px]"
                    >
                      <span className="truncate text-text-secondary">
                        {sesion.display_name || sesion.exe_name}
                        {sesion.is_emitting_audio ? " · emitiendo" : ""}
                      </span>
                      <button
                        type="button"
                        onClick={() => agregarCanalDesdeSesion(sesion)}
                        className="mamba-border-venom mamba-transition shrink-0 cursor-pointer rounded-md border bg-venom-soft px-2 py-0.5 font-semibold text-venom"
                      >
                        Incluir en mezclador
                      </button>
                    </li>
                  ))}
                </ul>
              )}
            </div>
          </div>

          <div className="mamba-border-default space-y-3 rounded-xl border bg-elevated p-4">
            <div className="flex items-center justify-between">
              <span className="text-xs font-semibold text-fivem">
                Perfil Inteligente de FiveM (GTAProcess + ChromeBrowser)
              </span>
              <Badge tone="fivem">Multi-Proceso</Badge>
            </div>
            <div className="grid grid-cols-2 gap-2">
              <button
                type="button"
                onClick={() => setFivemMode("pro_split")}
                aria-pressed={fivemMode === "pro_split"}
                className={`mamba-transition cursor-pointer rounded-lg border p-3 text-left text-xs ${
                  fivemMode === "pro_split"
                    ? "mamba-border-venom bg-venom-soft text-text-primary"
                    : "mamba-border-default bg-surface text-text-secondary"
                }`}
              >
                <p className="font-semibold text-venom">Pro-Split (Recomendado)</p>
                <p className="mt-0.5 text-[11px] text-text-secondary">
                  Juego + Voz RP (T2) separado de Radios NUI (T3).
                </p>
              </button>
              <button
                type="button"
                onClick={() => setFivemMode("unified")}
                aria-pressed={fivemMode === "unified"}
                className={`mamba-transition cursor-pointer rounded-lg border p-3 text-left text-xs ${
                  fivemMode === "unified"
                    ? "mamba-border-venom bg-venom-soft text-text-primary"
                    : "mamba-border-default bg-surface text-text-secondary"
                }`}
              >
                <p className="font-semibold text-text-primary">Unificado</p>
                <p className="mt-0.5 text-[11px] text-text-secondary">
                  Un solo fader para todo FiveM en pista T2.
                </p>
              </button>
            </div>

            <ToggleSwitch
              label="Capturar Discord en pista separada (Track 5)"
              description="Te permite mutear a tus amigos después de grabar en el Trimmer"
              checked={incluirDiscord}
              onChange={setIncluirDiscord}
            />
          </div>
        </div>
      ) : null}

      {paso === 3 ? (
        <div className="space-y-4">
          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <div>
              <label htmlFor="onb-dir" className="mb-1 block text-xs font-medium text-text-secondary">
                Carpeta de clips y grabaciones
              </label>
              <input
                id="onb-dir"
                type="text"
                value={recordingsDir}
                onChange={(e) => setRecordingsDir(e.target.value)}
                className="mamba-border-strong mamba-tabular w-full rounded-lg border bg-interactive px-3 py-2 text-sm text-text-primary"
              />
            </div>
            <div>
              <label htmlFor="onb-quota" className="mb-1 block text-xs font-medium text-text-secondary">
                Cuota máxima Auto-Prune (GB): <strong className="mamba-tabular text-venom">{quotaGb} GB</strong>
              </label>
              <input
                id="onb-quota"
                type="range"
                min={10}
                max={500}
                step={10}
                value={quotaGb}
                onChange={(e) => setQuotaGb(Number(e.target.value))}
                className="mamba-slider mt-2 w-full"
              />
              <p className="mamba-tabular mt-1 text-[11px] text-text-muted">
                ~{impacto.horasEnCuota.toFixed(1)} horas de grabación · Favoritos siempre protegidos
              </p>
            </div>
          </div>

          <div className="mamba-border-default grid grid-cols-1 gap-3 rounded-xl border bg-elevated p-4 sm:grid-cols-2">
            <div>
              <label htmlFor="onb-hk-replay" className="mb-1 block text-xs font-medium text-text-secondary">
                Atajo Guardar Instant Replay
              </label>
              <input
                id="onb-hk-replay"
                type="text"
                value={replayKey}
                onChange={(e) => setReplayKey(e.target.value)}
                className="mamba-border-strong mamba-tabular w-full rounded-lg border bg-interactive px-3 py-1.5 text-sm text-text-primary"
              />
            </div>
            <div>
              <label htmlFor="onb-hk-rec" className="mb-1 block text-xs font-medium text-text-secondary">
                Atajo Grabar / Detener Sesión
              </label>
              <input
                id="onb-hk-rec"
                type="text"
                value={recKey}
                onChange={(e) => setRecKey(e.target.value)}
                className="mamba-border-strong mamba-tabular w-full rounded-lg border bg-interactive px-3 py-1.5 text-sm text-text-primary"
              />
            </div>
            <div className="col-span-full flex flex-wrap items-center gap-3 text-xs text-text-secondary">
              <span className="flex items-center gap-1.5">
                Bookmark: <Kbd>F7</Kbd>
              </span>
              <span className="flex items-center gap-1.5">
                Captura: <Kbd>F11</Kbd>
              </span>
              <span className="flex items-center gap-1.5">
                Abrir Studio: <Kbd>Alt+M</Kbd>
              </span>
            </div>
          </div>
        </div>
      ) : null}
    </ModalDialog>
  );
}
