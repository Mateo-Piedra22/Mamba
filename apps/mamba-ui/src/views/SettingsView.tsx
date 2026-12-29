import { useMemo, useState } from "react";
import { ActionButton, Badge, Panel, ToggleSwitch } from "../components/Primitives";
import { calcularBitrateDiscord, estimarImpacto } from "../lib/costos";
import { formatearBytes } from "../lib/format";
import type {
  DaemonStatus,
  ExportDiagnosticsResult,
  FivemAudioMode,
  GameProfileItem,
  HudCorner,
  HudScale,
  MambaConfig,
  RateControlMode,
  ReplayStorageMode,
  SaveProfileParams,
  StorageUsageSummary,
  UpdateChannel,
  UpdateMode,
  VideoCodec,
} from "../lib/ipc";
import type { PingDiagnostic } from "../store/daemonStore";

type SettingsTab =
  | "video"
  | "replay"
  | "hotkeys"
  | "perfiles"
  | "hud"
  | "almacenamiento"
  | "actualizaciones"
  | "diagnostico";

const TABS: ReadonlyArray<{ id: SettingsTab; label: string }> = [
  { id: "video", label: "Video" },
  { id: "replay", label: "Replay & Grabación" },
  { id: "hotkeys", label: "Atajos (Hotkeys)" },
  { id: "perfiles", label: "Perfiles por Juego" },
  { id: "hud", label: "HUD & Sonidos" },
  { id: "almacenamiento", label: "Almacenamiento" },
  { id: "actualizaciones", label: "Actualizaciones" },
  { id: "diagnostico", label: "Diagnóstico" },
];

interface SettingsViewProps {
  config: MambaConfig | null;
  profiles: GameProfileItem[];
  storageUsage: StorageUsageSummary | null;
  status: DaemonStatus | null;
  lastPing: PingDiagnostic | null;
  lastDiagnostics: ExportDiagnosticsResult | null;
  isBusy: boolean;
  isExportingDiag: boolean;
  onUpdateConfig: (patch: Record<string, unknown>, msg?: string) => Promise<boolean>;
  onSaveProfile: (params: SaveProfileParams) => Promise<boolean>;
  onRunAutoPrune: () => Promise<void>;
  onTestPing: () => Promise<void>;
  onExportDiagnostics: (sanitizeUserPaths: boolean) => Promise<ExportDiagnosticsResult | null>;
  onOpenChangelogs: () => void;
  onOpenOnboarding: () => void;
}

/**
 * Vista 5 — Ajustes Completos + Panel Fijo "Impacto Estimado en tu PC" (SSOT `lib/costos.ts`).
 */
export function SettingsView({
  config,
  profiles,
  storageUsage,
  status,
  lastPing,
  lastDiagnostics,
  isBusy,
  isExportingDiag,
  onUpdateConfig,
  onSaveProfile,
  onRunAutoPrune,
  onTestPing,
  onExportDiagnostics,
  onOpenChangelogs,
  onOpenOnboarding,
}: SettingsViewProps) {
  const [activeTab, setActiveTab] = useState<SettingsTab>("video");
  const [sanitizePaths, setSanitizePaths] = useState(true);
  const [profileName, setProfileName] = useState("");
  const [profileExe, setProfileExe] = useState("");
  const [profileCodec, setProfileCodec] = useState<VideoCodec>("h264");
  const [profileCqp, setProfileCqp] = useState(20);
  const [profileFivemMode, setProfileFivemMode] = useState<FivemAudioMode>("pro_split");
  const [profileReplaySecs, setProfileReplaySecs] = useState(120);

  const videoKbps = config?.video.bitrate_kbps ?? 20_000;
  const audioTotalKbps = (config?.audio.track_bitrate_kbps ?? 192) * (config?.audio.active_tracks ?? 4);
  const replaySecs = config?.replay.duration_secs ?? 120;
  const quotaGb = config?.storage.max_quota_gb ?? 50;

  const impacto = useMemo(
    () => estimarImpacto(videoKbps, audioTotalKbps, replaySecs, quotaGb),
    [audioTotalKbps, quotaGb, replaySecs, videoKbps],
  );

  const discord90s = useMemo(() => calcularBitrateDiscord(10, 90, 128), []);

  const crearPerfil = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!profileName.trim() || !profileExe.trim()) {
      return;
    }
    const ok = await onSaveProfile({
      action: "upsert",
      name: profileName.trim(),
      exe_pattern: profileExe.trim(),
      video_codec: profileCodec,
      cqp_level: profileCqp,
      fivem_mode: profileFivemMode,
      replay_duration_secs: profileReplaySecs,
    });
    if (ok) {
      setProfileName("");
      setProfileExe("");
    }
  };

  if (!config) {
    return (
      <div className="mx-auto max-w-5xl py-10 text-center text-sm text-text-secondary">
        Cargando configuración desde <code className="text-venom">mamba-daemon</code>...
      </div>
    );
  }

  return (
    <div className="mx-auto max-w-6xl space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="font-display text-xl font-bold text-text-primary">
            Ajustes de Mamba Studio
          </h1>
          <p className="text-xs text-text-secondary">
            Única fuente de verdad persistida de forma atómica en <code className="text-text-primary">config.toml</code> por mamba-daemon
          </p>
        </div>

        <ActionButton size="sm" variant="secondary" onClick={onOpenOnboarding}>
          Volver a abrir Asistente 30s
        </ActionButton>
      </div>

      {/* Panel Fijo "Impacto Estimado en tu PC" (SSOT paridad con fixtures/vectores_paridad.json) */}
      <Panel
        title="Impacto Estimado en tu PC"
        subtitle="Cálculo SSOT en vivo idéntico a crates/mamba-common (0 % deriva)"
        badge={<Badge tone="venom">★★★★★ Excelente para FiveM</Badge>}
      >
        <dl className="grid grid-cols-2 gap-3 sm:grid-cols-5">
          <div className="mamba-border-subtle rounded-lg border bg-elevated p-3">
            <dt className="text-[11px] text-text-muted">Disco / hora</dt>
            <dd className="mamba-tabular mt-1 text-base font-bold text-text-primary">
              ~{impacto.gbPorHora.toFixed(2)} GB/h
            </dd>
          </div>
          <div className="mamba-border-subtle rounded-lg border bg-elevated p-3">
            <dt className="text-[11px] text-text-muted">
              Buffer {config.replay.storage_mode === "ram" ? "RAM" : "NVMe"} ({replaySecs}s)
            </dt>
            <dd className="mamba-tabular mt-1 text-base font-bold text-venom">
              {config.replay.storage_mode === "disk"
                ? "< 1 MB RAM"
                : `~${impacto.ramBufferMb.toFixed(1)} MB`}
            </dd>
          </div>
          <div className="mamba-border-subtle rounded-lg border bg-elevated p-3">
            <dt className="text-[11px] text-text-muted">Capacidad en cuota</dt>
            <dd className="mamba-tabular mt-1 text-base font-bold text-text-primary">
              ~{impacto.horasEnCuota.toFixed(1)} h
            </dd>
          </div>
          <div className="mamba-border-subtle rounded-lg border bg-elevated p-3">
            <dt className="text-[11px] text-text-muted">Encoder Hardware</dt>
            <dd className="mt-1 truncate text-xs font-semibold text-info">
              {status?.encoder ?? "GPU Zero-Copy"}
            </dd>
          </div>
          <div className="mamba-border-subtle rounded-lg border bg-elevated p-3">
            <dt className="text-[11px] text-text-muted">Discord 10 MB (90s)</dt>
            <dd className="mamba-tabular mt-1 text-base font-bold text-text-primary">
              {discord90s.ok ? `${discord90s.videoKbps} kbps` : "N/A"}
            </dd>
          </div>
        </dl>
      </Panel>

      {/* Pestañas de Ajustes (ARIA tablist) */}
      <div
        role="tablist"
        aria-label="Categorías de ajustes"
        className="mamba-border-subtle flex flex-wrap gap-1.5 border-b pb-2"
      >
        {TABS.map((tab) => {
          const selected = activeTab === tab.id;
          return (
            <button
              key={tab.id}
              role="tab"
              id={`tab-${tab.id}`}
              aria-selected={selected}
              aria-controls={`panel-${tab.id}`}
              type="button"
              onClick={() => setActiveTab(tab.id)}
              className={`mamba-transition min-h-9 cursor-pointer rounded-lg border px-3 text-xs font-semibold ${
                selected
                  ? "mamba-border-venom bg-venom-soft text-venom"
                  : "border-transparent bg-surface text-text-secondary hover:bg-elevated hover:text-text-primary"
              }`}
            >
              {tab.label}
            </button>
          );
        })}
      </div>

      {/* Contenido de cada pestaña */}
      <div role="tabpanel" id={`panel-${activeTab}`} aria-labelledby={`tab-${activeTab}`}>
        {activeTab === "video" ? (
          <Panel title="Codificación de Video Zero-Copy GPU">
            <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
              <div>
                <label htmlFor="set-res" className="mb-1 block text-xs font-medium text-text-secondary">
                  Resolución de salida
                </label>
                <select
                  id="set-res"
                  value={`${config.video.width}x${config.video.height}`}
                  onChange={(e) => {
                    const [w, h] = e.target.value.split("x").map(Number);
                    void onUpdateConfig({ video: { width: w, height: h } }, "Resolución actualizada");
                  }}
                  className="mamba-border-strong w-full rounded-lg border bg-interactive px-3 py-2 text-sm text-text-primary"
                >
                  <option value="1920x1080">1920×1080 (Full HD 16:9)</option>
                  <option value="2560x1440">2560×1440 (QHD 1440p)</option>
                  <option value="1280x720">1280×720 (HD Ligero)</option>
                  <option value="3840x2160">3840×2160 (4K UHD)</option>
                </select>
              </div>

              <div>
                <label htmlFor="set-fps" className="mb-1 block text-xs font-medium text-text-secondary">
                  Cuadros por segundo (FPS)
                </label>
                <select
                  id="set-fps"
                  value={config.video.fps}
                  onChange={(e) => {
                    void onUpdateConfig({ video: { fps: Number(e.target.value) } }, "FPS actualizados");
                  }}
                  className="mamba-border-strong w-full rounded-lg border bg-interactive px-3 py-2 text-sm text-text-primary"
                >
                  {[30, 60, 90, 120, 144, 240].map((v) => (
                    <option key={v} value={v}>
                      {v} FPS
                    </option>
                  ))}
                </select>
              </div>

              <div>
                <label htmlFor="set-codec" className="mb-1 block text-xs font-medium text-text-secondary">
                  Codec Hardware
                </label>
                <select
                  id="set-codec"
                  value={config.video.codec}
                  onChange={(e) => {
                    void onUpdateConfig(
                      { video: { codec: e.target.value as VideoCodec } },
                      "Codec actualizado",
                    );
                  }}
                  className="mamba-border-strong w-full rounded-lg border bg-interactive px-3 py-2 text-sm text-text-primary"
                >
                  <option value="h264">H.264 / AVC (Discord universal)</option>
                  <option value="hevc">HEVC / H.265 (Alta eficiencia)</option>
                  <option value="av1">AV1 (RTX 40+ / RX 7000+ / Arc)</option>
                </select>
              </div>

              <div>
                <label htmlFor="set-rc" className="mb-1 block text-xs font-medium text-text-secondary">
                  Control de tasa
                </label>
                <select
                  id="set-rc"
                  value={config.video.rate_control}
                  onChange={(e) => {
                    void onUpdateConfig(
                      { video: { rate_control: e.target.value as RateControlMode } },
                      "Control de tasa guardado",
                    );
                  }}
                  className="mamba-border-strong w-full rounded-lg border bg-interactive px-3 py-2 text-sm text-text-primary"
                >
                  <option value="cqp">CQP (Calidad constante — Recomendado)</option>
                  <option value="vbr">VBR (Bitrate variable)</option>
                  <option value="cbr">CBR (Bitrate constante)</option>
                </select>
              </div>

              <div>
                <label htmlFor="set-cqp" className="mb-1 flex justify-between text-xs text-text-secondary">
                  <span>Nivel CQP (menor = mayor calidad)</span>
                  <strong className="mamba-tabular text-venom">CQP {config.video.cqp_level}</strong>
                </label>
                <input
                  id="set-cqp"
                  type="range"
                  min={14}
                  max={32}
                  value={config.video.cqp_level}
                  onChange={(e) => {
                    void onUpdateConfig({ video: { cqp_level: Number(e.target.value) } });
                  }}
                  className="mamba-slider w-full"
                />
              </div>

              <div>
                <label htmlFor="set-bitrate" className="mb-1 flex justify-between text-xs text-text-secondary">
                  <span>Bitrate objetivo / referencia</span>
                  <strong className="mamba-tabular text-text-primary">
                    {(config.video.bitrate_kbps / 1_000).toFixed(1)} Mbps
                  </strong>
                </label>
                <input
                  id="set-bitrate"
                  type="range"
                  min={4_000}
                  max={60_000}
                  step={1_000}
                  value={config.video.bitrate_kbps}
                  onChange={(e) => {
                    void onUpdateConfig({ video: { bitrate_kbps: Number(e.target.value) } });
                  }}
                  className="mamba-slider w-full"
                />
              </div>
            </div>
          </Panel>
        ) : null}

        {activeTab === "replay" ? (
          <Panel title="Instant Replay y Prepend Buffer">
            <div className="space-y-4">
              <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
                <div>
                  <label htmlFor="set-replay-dur" className="mb-1 flex justify-between text-xs text-text-secondary">
                    <span>Duración del buffer circular</span>
                    <strong className="mamba-tabular text-venom">
                      {config.replay.duration_secs} s ({(config.replay.duration_secs / 60).toFixed(1)} min)
                    </strong>
                  </label>
                  <input
                    id="set-replay-dur"
                    type="range"
                    min={15}
                    max={900}
                    step={15}
                    value={config.replay.duration_secs}
                    onChange={(e) => {
                      void onUpdateConfig({ replay: { duration_secs: Number(e.target.value) } });
                    }}
                    className="mamba-slider w-full"
                  />
                </div>

                <div>
                  <label htmlFor="set-replay-storage" className="mb-1 block text-xs font-medium text-text-secondary">
                    Almacenamiento del Ring Buffer
                  </label>
                  <select
                    id="set-replay-storage"
                    value={config.replay.storage_mode}
                    onChange={(e) => {
                      void onUpdateConfig(
                        { replay: { storage_mode: e.target.value as ReplayStorageMode } },
                        "Modo de Replay Ring actualizado",
                      );
                    }}
                    className="mamba-border-strong w-full rounded-lg border bg-interactive px-3 py-2 text-sm text-text-primary"
                  >
                    <option value="ram">RAM Ring (0 escrituras SSD · volcado &lt;100 ms)</option>
                    <option value="disk">Híbrido NVMe/SSD (&lt;1 MB RAM · hasta 15 min)</option>
                  </select>
                </div>
              </div>

              <ToggleSwitch
                label="Armar Instant Replay automáticamente al iniciar Windows"
                checked={config.replay.enabled_on_startup}
                onChange={(val) => {
                  void onUpdateConfig({ replay: { enabled_on_startup: val } });
                }}
              />
              <ToggleSwitch
                label="Prepend Replay al iniciar grabación completa"
                description="Si apretás Alt+F9 mientras el Replay está armado, incluye los últimos minutos al principio"
                checked={config.replay.prepend_on_record}
                onChange={(val) => {
                  void onUpdateConfig({ replay: { prepend_on_record: val } });
                }}
              />
            </div>
          </Panel>
        ) : null}

        {activeTab === "hotkeys" ? (
          <Panel
            title="Atajos Globales (Win32 RegisterHotKey + Raw Input)"
            subtitle="100 % Anti-Cheat Safe — cero hooks globales de teclado o mouse"
          >
            <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
              {[
                { key: "save_replay", label: "Guardar Instant Replay", value: config.hotkeys.save_replay },
                { key: "toggle_recording", label: "Iniciar / Detener Grabación", value: config.hotkeys.toggle_recording },
                { key: "add_bookmark", label: "Insertar Marcador (Bookmark)", value: config.hotkeys.add_bookmark },
                { key: "screenshot", label: "Captura de Pantalla", value: config.hotkeys.screenshot },
                { key: "open_studio", label: "Abrir Mamba Studio", value: config.hotkeys.open_studio },
                { key: "push_to_talk", label: "Push-to-Talk Sync (opcional)", value: config.hotkeys.push_to_talk ?? "" },
              ].map((hk) => (
                <div key={hk.key}>
                  <label htmlFor={`hk-${hk.key}`} className="mb-1 block text-xs font-medium text-text-secondary">
                    {hk.label}
                  </label>
                  <input
                    id={`hk-${hk.key}`}
                    type="text"
                    defaultValue={hk.value}
                    onBlur={(e) => {
                      const trimmed = e.target.value.trim();
                      if (trimmed !== hk.value) {
                        void onUpdateConfig(
                          { hotkeys: { [hk.key]: trimmed || null } },
                          `Atajo '${hk.label}' actualizado`,
                        );
                      }
                    }}
                    className="mamba-border-strong mamba-tabular w-full rounded-lg border bg-interactive px-3 py-2 text-sm text-text-primary"
                  />
                </div>
              ))}
            </div>
          </Panel>
        ) : null}

        {activeTab === "perfiles" ? (
          <div className="space-y-4">
            <Panel
              title="Game Watcher y Privacidad"
              subtitle="Cambia de perfil automáticamente al abrir FiveM u otro juego"
            >
              <div className="space-y-3">
                <ToggleSwitch
                  label="Activar perfiles automáticos por juego"
                  checked={config.watcher.auto_switch_profiles}
                  onChange={(val) => {
                    void onUpdateConfig({ watcher: { auto_switch_profiles: val } });
                  }}
                />
                <ToggleSwitch
                  label="Protección de privacidad en Alt-Tab"
                  description="Pausa la captura temporalmente cuando salís del juego hacia WhatsApp, bancos o escritorio"
                  checked={config.watcher.privacy_pause_on_alt_tab}
                  onChange={(val) => {
                    void onUpdateConfig({ watcher: { privacy_pause_on_alt_tab: val } });
                  }}
                />
              </div>
            </Panel>

            <Panel title="Perfiles Configurados en SQLite">
              <div className="space-y-3">
                <ul className="space-y-2">
                  {profiles.map((p) => (
                    <li
                      key={p.id}
                      className="mamba-border-subtle flex flex-wrap items-center justify-between gap-2 rounded-lg border bg-elevated px-3 py-2.5 text-xs"
                    >
                      <div>
                        <span className="font-semibold text-text-primary">{p.name}</span>{" "}
                        <code className="text-venom">{p.exe_pattern}</code>
                        <p className="mamba-tabular text-[11px] text-text-muted">
                          {p.video_codec.toUpperCase()} · CQP {p.cqp_level} · Replay {p.replay_duration_secs}s ·{" "}
                          {p.fivem_mode === "pro_split" ? "Pro-Split" : "Unificado"}
                        </p>
                      </div>
                      <ActionButton
                        size="sm"
                        variant="ghost"
                        disabled={isBusy}
                        onClick={() => {
                          void onSaveProfile({ action: "delete", id: p.id });
                        }}
                        className="text-rec hover:bg-rec-soft hover:text-rec"
                      >
                        Eliminar
                      </ActionButton>
                    </li>
                  ))}
                </ul>

                <form onSubmit={(e) => { void crearPerfil(e); }} className="mamba-border-default grid grid-cols-1 gap-2.5 rounded-xl border bg-elevated p-3 sm:grid-cols-4">
                  <input
                    type="text"
                    aria-label="Nombre del nuevo perfil"
                    placeholder="Ej. Valorant / CS2"
                    value={profileName}
                    onChange={(e) => setProfileName(e.target.value)}
                    required
                    className="mamba-border-strong rounded-lg border bg-interactive px-2.5 py-1.5 text-xs text-text-primary"
                  />
                  <input
                    type="text"
                    aria-label="Patrón del ejecutable"
                    placeholder="Ej. cs2.exe"
                    value={profileExe}
                    onChange={(e) => setProfileExe(e.target.value)}
                    required
                    className="mamba-border-strong mamba-tabular rounded-lg border bg-interactive px-2.5 py-1.5 text-xs text-text-primary"
                  />
                  <div className="flex gap-1.5">
                    <select
                      aria-label="Codec del perfil"
                      value={profileCodec}
                      onChange={(e) => setProfileCodec(e.target.value as VideoCodec)}
                      className="mamba-border-strong flex-1 rounded-lg border bg-interactive px-2 py-1.5 text-xs text-text-primary"
                    >
                      <option value="h264">H264</option>
                      <option value="hevc">HEVC</option>
                      <option value="av1">AV1</option>
                    </select>
                    <input
                      type="number"
                      aria-label="CQP del perfil"
                      min={14}
                      max={32}
                      value={profileCqp}
                      onChange={(e) => setProfileCqp(Number(e.target.value))}
                      className="mamba-border-strong mamba-tabular w-16 rounded-lg border bg-interactive px-2 py-1.5 text-xs text-text-primary"
                    />
                  </div>
                  <div className="flex gap-1.5">
                    <select
                      aria-label="Modo FiveM del perfil"
                      value={profileFivemMode}
                      onChange={(e) => setProfileFivemMode(e.target.value as FivemAudioMode)}
                      className="mamba-border-strong flex-1 rounded-lg border bg-interactive px-2 py-1.5 text-xs text-text-primary"
                    >
                      <option value="pro_split">Pro-Split</option>
                      <option value="unified">Unificado</option>
                    </select>
                    <input
                      type="number"
                      aria-label="Duración Replay del perfil"
                      min={15}
                      max={900}
                      value={profileReplaySecs}
                      onChange={(e) => setProfileReplaySecs(Number(e.target.value))}
                      className="mamba-border-strong mamba-tabular w-16 rounded-lg border bg-interactive px-2 py-1.5 text-xs text-text-primary"
                    />
                    <ActionButton size="sm" variant="primary" type="submit" disabled={isBusy}>
                      Agregar
                    </ActionButton>
                  </div>
                </form>
              </div>
            </Panel>
          </div>
        ) : null}

        {activeTab === "hud" ? (
          <Panel
            title="Cápsula HUD Cero-Hook y Feedback Sonoro"
            subtitle="DirectComposition excluido de la captura con WDA_EXCLUDEFROMCAPTURE"
          >
            <div className="space-y-4">
              <ToggleSwitch
                label="Mostrar cápsula HUD en juego"
                checked={config.hud.enabled}
                onChange={(val) => {
                  void onUpdateConfig({ hud: { enabled: val } });
                }}
              />
              <ToggleSwitch
                label="Auto-ocultar cuando Replay está armado"
                description="Aparece solo 2.5 s como toast al guardar un clip o bookmark"
                checked={config.hud.auto_hide_when_armed}
                onChange={(val) => {
                  void onUpdateConfig({ hud: { auto_hide_when_armed: val } });
                }}
              />
              <ToggleSwitch
                label="Confirmaciones sonoras (excluidas de la grabación)"
                checked={config.hud.sound_feedback}
                onChange={(val) => {
                  void onUpdateConfig({ hud: { sound_feedback: val } });
                }}
              />

              <div className="grid grid-cols-1 gap-4 sm:grid-cols-3">
                <div>
                  <label htmlFor="set-hud-corner" className="mb-1 block text-xs text-text-secondary">
                    Esquina de pantalla
                  </label>
                  <select
                    id="set-hud-corner"
                    value={config.hud.corner}
                    onChange={(e) => {
                      void onUpdateConfig({ hud: { corner: e.target.value as HudCorner } });
                    }}
                    className="mamba-border-strong w-full rounded-lg border bg-interactive px-3 py-2 text-xs text-text-primary"
                  >
                    <option value="top_left">Superior izquierda</option>
                    <option value="top_right">Superior derecha</option>
                    <option value="bottom_left">Inferior izquierda</option>
                    <option value="bottom_right">Inferior derecha</option>
                  </select>
                </div>

                <div>
                  <label htmlFor="set-hud-scale" className="mb-1 block text-xs text-text-secondary">
                    Escala HUD
                  </label>
                  <select
                    id="set-hud-scale"
                    value={config.hud.scale}
                    onChange={(e) => {
                      void onUpdateConfig({ hud: { scale: e.target.value as HudScale } });
                    }}
                    className="mamba-border-strong w-full rounded-lg border bg-interactive px-3 py-2 text-xs text-text-primary"
                  >
                    <option value="small">Compacta (S)</option>
                    <option value="medium">Estándar (M)</option>
                    <option value="large">Grande (L)</option>
                  </select>
                </div>

                <div>
                  <label htmlFor="set-hud-op" className="mb-1 flex justify-between text-xs text-text-secondary">
                    <span>Opacidad</span>
                    <strong className="mamba-tabular text-text-primary">{config.hud.opacity_pct} %</strong>
                  </label>
                  <input
                    id="set-hud-op"
                    type="range"
                    min={20}
                    max={100}
                    value={config.hud.opacity_pct}
                    onChange={(e) => {
                      void onUpdateConfig({ hud: { opacity_pct: Number(e.target.value) } });
                    }}
                    className="mamba-slider mt-2 w-full"
                  />
                </div>
              </div>
            </div>
          </Panel>
        ) : null}

        {activeTab === "almacenamiento" ? (
          <Panel
            title="Almacenamiento, Auto-Prune y Diagnóstico IPC"
            subtitle="Los clips marcados como favoritos nunca son borrados por Auto-Prune"
          >
            <div className="space-y-4">
              <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                <div>
                  <label htmlFor="set-dir" className="mb-1 block text-xs text-text-secondary">
                    Carpeta de salida de clips
                  </label>
                  <input
                    id="set-dir"
                    type="text"
                    defaultValue={config.storage.recordings_dir ?? storageUsage?.recordings_dir ?? ""}
                    onBlur={(e) => {
                      void onUpdateConfig(
                        { storage: { recordings_dir: e.target.value.trim() || null } },
                        "Carpeta de clips actualizada",
                      );
                    }}
                    className="mamba-border-strong mamba-tabular w-full rounded-lg border bg-interactive px-3 py-2 text-xs text-text-primary"
                  />
                </div>

                <div className="grid grid-cols-2 gap-3">
                  <div>
                    <label htmlFor="set-quota" className="mb-1 block text-xs text-text-secondary">
                      Cuota máxima (GB)
                    </label>
                    <input
                      id="set-quota"
                      type="number"
                      min={1}
                      max={10000}
                      value={config.storage.max_quota_gb}
                      onChange={(e) => {
                        void onUpdateConfig({ storage: { max_quota_gb: Number(e.target.value) } });
                      }}
                      className="mamba-border-strong mamba-tabular w-full rounded-lg border bg-interactive px-3 py-2 text-xs text-text-primary"
                    />
                  </div>
                  <div>
                    <label htmlFor="set-days" className="mb-1 block text-xs text-text-secondary">
                      Retención máx. (días)
                    </label>
                    <input
                      id="set-days"
                      type="number"
                      min={0}
                      max={3650}
                      value={config.storage.max_age_days}
                      onChange={(e) => {
                        void onUpdateConfig({ storage: { max_age_days: Number(e.target.value) } });
                      }}
                      className="mamba-border-strong mamba-tabular w-full rounded-lg border bg-interactive px-3 py-2 text-xs text-text-primary"
                    />
                  </div>
                </div>
              </div>

              <div className="mamba-border-subtle flex flex-wrap items-center justify-between gap-3 rounded-xl border bg-elevated p-3 text-xs">
                <div>
                  <p className="font-semibold text-text-primary">
                    Uso actual:{" "}
                    <span className="mamba-tabular text-venom">
                      {storageUsage ? formatearBytes(storageUsage.used_bytes) : "0 B"}
                    </span>{" "}
                    de{" "}
                    <span className="mamba-tabular">
                      {storageUsage ? formatearBytes(storageUsage.quota_bytes) : `${quotaGb} GB`}
                    </span>
                  </p>
                  <p className="text-[11px] text-text-muted">
                    {storageUsage?.total_clips ?? 0} clips indexados · {storageUsage?.protected_clips ?? 0} favoritos protegidos
                  </p>
                </div>

                <div className="flex items-center gap-2">
                  <ActionButton
                    size="sm"
                    variant="secondary"
                    disabled={isBusy}
                    onClick={() => {
                      void onRunAutoPrune();
                    }}
                  >
                    Ejecutar Auto-Prune
                  </ActionButton>
                  <ActionButton
                    size="sm"
                    variant="primary"
                    disabled={isBusy}
                    onClick={() => {
                      void onTestPing();
                    }}
                  >
                    {lastPing ? `Ping IPC (${lastPing.rttMs.toFixed(1)} ms)` : "Probar Ping IPC"}
                  </ActionButton>
                </div>
              </div>
            </div>
          </Panel>
        ) : null}

        {activeTab === "actualizaciones" ? (
          <Panel
            title="Auto-Updater Verificado (Ed25519 + SHA-256)"
            subtitle="Consultas opcionales a GitHub Releases; jamás reinicia durante una grabación"
            badge={<Badge tone="venom">Zero Trust ✓</Badge>}
          >
            <div className="space-y-4">
              <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                <div>
                  <label htmlFor="set-upd-channel" className="mb-1 block text-xs font-medium text-text-secondary">
                    Canal de actualizaciones
                  </label>
                  <select
                    id="set-upd-channel"
                    value={config.updater.channel}
                    onChange={(e) => {
                      void onUpdateConfig(
                        { updater: { channel: e.target.value as UpdateChannel } },
                        "Canal de actualizaciones actualizado",
                      );
                    }}
                    className="mamba-border-strong w-full rounded-lg border bg-interactive px-3 py-2 text-xs text-text-primary"
                  >
                    <option value="stable">Estable (recomendado)</option>
                    <option value="beta">Beta / Pre-release (opt-in)</option>
                  </select>
                </div>

                <div>
                  <label htmlFor="set-upd-mode" className="mb-1 block text-xs font-medium text-text-secondary">
                    Comportamiento de actualizaciones
                  </label>
                  <select
                    id="set-upd-mode"
                    value={config.updater.mode ?? "notify"}
                    onChange={(e) => {
                      const mode = e.target.value as UpdateMode;
                      void onUpdateConfig(
                        { updater: { mode, auto_check: mode !== "manual" } },
                        "Preferencia de actualizaciones guardada",
                      );
                    }}
                    className="mamba-border-strong w-full rounded-lg border bg-interactive px-3 py-2 text-xs text-text-primary"
                  >
                    <option value="auto">Automático (descargar e instalar al cerrar)</option>
                    <option value="notify">Solo notificar (yo elijo cuándo bajar)</option>
                    <option value="manual">Manual (cero peticiones de red en segundo plano)</option>
                  </select>
                </div>
              </div>

              <ToggleSwitch
                label='Mostrar modal "Qué hay de nuevo" al abrir tras actualizar'
                description="Resume mejoras y métricas de rendimiento de la versión recién instalada"
                checked={config.updater.show_whats_new ?? true}
                onChange={(val) => {
                  void onUpdateConfig({ updater: { show_whats_new: val } });
                }}
              />

              <div className="flex flex-wrap items-center justify-between gap-2 pt-1">
                <p className="text-xs text-text-muted">
                  Antes de instalar, Mamba respalda <code>config.toml</code> y <code>mamba.db</code> en{" "}
                  <code>backups/backup-vX.Y.Z/</code>.
                </p>
                <ActionButton size="sm" variant="primary" onClick={onOpenChangelogs}>
                  Abrir Novedades y Actualizador
                </ActionButton>
              </div>
            </div>
          </Panel>
        ) : null}

        {activeTab === "diagnostico" ? (
          <Panel
            title="Diagnóstico Local y Soporte"
            subtitle="100 % local — genera un paquete .zip sanitizado listo para adjuntar en GitHub Issues"
          >
            <div className="space-y-4">
              <ToggleSwitch
                label="Sanitizar rutas personales de usuario"
                description="Reemplaza C:\Users\<tu_usuario> por C:\Users\<USUARIO> y redacta cualquier secreto preventivo"
                checked={sanitizePaths}
                onChange={setSanitizePaths}
              />

              <div className="mamba-border-subtle flex flex-wrap items-center justify-between gap-3 rounded-xl border bg-elevated p-3.5 text-xs">
                <div>
                  <p className="font-semibold text-text-primary">
                    Paquete de Diagnóstico (.zip)
                  </p>
                  <p className="mt-0.5 text-[11px] text-text-muted">
                    Incluye logs recientes, encoders GPU, estado del daemon, sesiones WASAPI y{" "}
                    <code>config.toml</code> sanitizado.
                  </p>
                </div>

                <div className="flex flex-wrap items-center gap-2">
                  <ActionButton
                    size="sm"
                    variant="secondary"
                    disabled={isBusy}
                    onClick={() => {
                      void onTestPing();
                    }}
                  >
                    {lastPing ? `Ping IPC (${lastPing.rttMs.toFixed(1)} ms)` : "Probar Ping IPC"}
                  </ActionButton>
                  <ActionButton
                    size="sm"
                    variant="primary"
                    disabled={isExportingDiag}
                    onClick={() => {
                      void onExportDiagnostics(sanitizePaths);
                    }}
                  >
                    {isExportingDiag
                      ? "Generando paquete..."
                      : "Exportar Paquete de Diagnóstico (.zip)"}
                  </ActionButton>
                </div>
              </div>

              {lastDiagnostics ? (
                <div className="mamba-border-venom rounded-xl border bg-venom-soft p-3.5 text-xs">
                  <p className="font-semibold text-venom">
                    Paquete generado correctamente ({formatearBytes(lastDiagnostics.size_bytes)})
                  </p>
                  <p className="mamba-tabular mt-1 break-all text-text-primary">
                    {lastDiagnostics.zip_path}
                  </p>
                  <p className="mt-1 text-[11px] text-text-secondary">
                    Archivos incluidos ({lastDiagnostics.files_included.length}):{" "}
                    {lastDiagnostics.files_included.join(", ")}
                  </p>
                </div>
              ) : null}
            </div>
          </Panel>
        ) : null}
      </div>
    </div>
  );
}
