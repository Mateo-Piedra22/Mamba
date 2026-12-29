import { useState, type MutableRefObject } from "react";
import { ActionButton, Badge, Kbd, ModalDialog, ToggleSwitch } from "./Primitives";
import { VuMeterCanvas } from "./VuMeterCanvas";
import { estimarImpacto } from "../lib/costos";
import type {
  FivemAudioMode,
  ListCaptureTargetsResult,
  MambaConfig,
  VideoCodec,
  VuMeterSample,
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
            <div className="mb-2 flex items-center justify-between">
              <span className="text-xs font-semibold text-text-primary">
                Prueba de Micrófono en Vivo (VU)
              </span>
              <Badge tone={rnnoise ? "venom" : "neutral"}>
                {rnnoise ? "RNNoise Activo" : "RNNoise Desactivado"}
              </Badge>
            </div>
            <VuMeterCanvas channelId="mic" vuFramesRef={vuFramesRef} height={20} label="Micrófono" />
            <div className="mt-3">
              <ToggleSwitch
                label="Supresión de ruido con IA (RNNoise)"
                description="Elimina teclado mecánico, ventiladores y ruido ambiente en tiempo real"
                checked={rnnoise}
                onChange={setRnnoise}
              />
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
