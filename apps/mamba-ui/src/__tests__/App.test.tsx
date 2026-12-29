import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { ErrorBoundary } from "../components/ErrorBoundary";
import type {
  ClipMeta,
  DaemonStatus,
  GetClipDetailResult,
  GetConfigResult,
  IpcRequest,
  IpcResponse,
  ListAudioSessionsResult,
  ListCaptureTargetsResult,
  ReleaseManifest,
  UpdaterStatusResult,
} from "../lib/ipc";
import { daemonStore } from "../store/daemonStore";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    minimize: vi.fn(),
    toggleMaximize: vi.fn(),
    close: vi.fn(),
  }),
}));

const MOCK_STATUS: DaemonStatus = {
  mode: "replay_armed",
  tray_state: "replay",
  active_game: "FiveM",
  encoder: "AMD AMF (AMD H264 Hardware MFT Encoder)",
  ram_mb: 14.2,
  cpu_pct: 0.35,
  gpu_enc_pct: 2.1,
  dropped_frames: 0,
  replay_fill_sec: 85,
  disk_free_gb: 312.4,
  daemon_pid: 4321,
  pipe_name: "\\\\.\\pipe\\mamba-control-v1-test",
  vu_shm_name: "Local\\MambaVuShmV1-test",
  uptime_ms: 65_000,
};

const MOCK_CONFIG: GetConfigResult = {
  config: {
    schema_version: 1,
    video: {
      width: 1920,
      height: 1080,
      fps: 60,
      codec: "h264",
      rate_control: "cqp",
      cqp_level: 20,
      bitrate_kbps: 20_000,
      gop_secs: 2,
      stretch_4_3_to_16_9: false,
      hdr_to_sdr: true,
      capture_cursor: true,
    },
    replay: {
      enabled_on_startup: true,
      duration_secs: 120,
      storage_mode: "ram",
      prepend_on_record: true,
    },
    audio: {
      fivem_mode: "pro_split",
      codec: "aac_lc",
      track_bitrate_kbps: 192,
      active_tracks: 4,
      mic_rnnoise_enabled: true,
    },
    hotkeys: {
      save_replay: "F8",
      toggle_recording: "Alt+F9",
      add_bookmark: "F7",
      screenshot: "F11",
      open_studio: "Alt+M",
      push_to_talk: "Mouse4",
    },
    storage: {
      recordings_dir: "C:\\Videos\\Mamba",
      max_quota_gb: 50,
      max_age_days: 30,
    },
    hud: {
      enabled: true,
      opacity_pct: 85,
      sound_feedback: true,
      sound_volume_pct: 60,
      corner: "top_right",
      offset_x: 20,
      offset_y: 20,
      scale: "medium",
      auto_hide_when_armed: false,
    },
    watcher: {
      auto_switch_profiles: true,
      privacy_pause_on_alt_tab: true,
      poll_interval_ms: 500,
    },
    updater: {
      channel: "stable",
      auto_check: true,
    },
    onboarding_completed: true,
  },
  profiles: [
    {
      id: 1,
      name: "FiveM",
      exe_pattern: "FiveM_*GTAProcess.exe",
      video_codec: "h264",
      cqp_level: 20,
      fivem_mode: "pro_split",
      replay_duration_secs: 120,
    },
  ],
  storage_usage: {
    recordings_dir: "C:\\Videos\\Mamba",
    used_bytes: 18_400_000_000,
    quota_bytes: 50_000_000_000,
    total_clips: 2,
    protected_clips: 1,
  },
  data_dir: "C:\\Users\\Test\\AppData\\Local\\Mamba",
};

const MOCK_TARGETS: ListCaptureTargetsResult = {
  monitors: [
    {
      id: "monitor:0",
      kind: "monitor",
      title: "Monitor 1 (1920x1080 · Principal)",
      exe_name: null,
      width: 1920,
      height: 1080,
      is_primary: true,
      handle_raw: 1,
    },
  ],
  windows: [
    {
      id: "window:245",
      kind: "window",
      title: "FiveM® by Cfx.re",
      exe_name: "FiveM_b3095_GTAProcess.exe",
      width: 1440,
      height: 1080,
      is_primary: false,
      handle_raw: 245,
    },
  ],
  encoders: [
    {
      vendor: "amd_amf",
      name: "AMD H264 Hardware MFT Encoder",
      codec: "h264",
      supports_hardware: true,
      adapter_luid: null,
    },
  ],
};

const MOCK_AUDIO: ListAudioSessionsResult = {
  sessions: [
    {
      pid: 14820,
      parent_pid: 1000,
      exe_name: "FiveM_b3095_GTAProcess.exe",
      exe_path: null,
      display_name: "FiveM Juego",
      icon_b64: null,
      is_emitting_audio: true,
      peak_level: 0.72,
      matched_family: "fivem",
      matched_group: "game",
      is_internal_excluded: false,
    },
    {
      pid: 19204,
      parent_pid: 14820,
      exe_name: "FiveM_b3095_ChromeBrowser.exe",
      exe_path: null,
      display_name: "FiveM NUI / Radios",
      icon_b64: null,
      is_emitting_audio: true,
      peak_level: 0.45,
      matched_family: "fivem",
      matched_group: "nui",
      is_internal_excluded: false,
    },
    {
      pid: 5510,
      parent_pid: 1200,
      exe_name: "Discord.exe",
      exe_path: null,
      display_name: "Discord",
      icon_b64: null,
      is_emitting_audio: true,
      peak_level: 0.55,
      matched_family: "discord",
      matched_group: null,
      is_internal_excluded: false,
    },
  ],
  fivem_mode: "pro_split",
  process_loopback_supported: true,
  channels: [
    {
      channel_id: "fivem-game",
      display_name: "FiveM (Juego + Voz RP)",
      volume_db: 0,
      muted: false,
      tracks: [1, 2],
      mode: "include_tree",
    },
    {
      channel_id: "fivem-nui",
      display_name: "FiveM (NUI / Radios)",
      volume_db: -3,
      muted: false,
      tracks: [1, 3],
      mode: "include_tree",
    },
    {
      channel_id: "mic",
      display_name: "Micrófono",
      volume_db: 0,
      muted: false,
      tracks: [1, 4],
      mode: "microphone",
    },
    {
      channel_id: "discord",
      display_name: "Discord",
      volume_db: -2,
      muted: false,
      tracks: [1, 5],
      mode: "include_tree",
    },
  ],
  warnings: [],
};

const MOCK_CLIPS: ClipMeta[] = [
  {
    id: 10,
    profile_id: 1,
    game_name: "FiveM",
    file_path: "C:\\Videos\\Mamba\\Mamba_Replay_FiveM_01.mp4",
    capture_kind: "replay",
    duration_ms: 90_000,
    size_bytes: 84_000_000,
    is_favorite: true,
    created_at: "2026-12-29T12:00:00Z",
    width: 1920,
    height: 1080,
    fps: 60,
    codec: "h264",
    thumbnail_path: null,
    thumbnail_data_url: null,
    bookmark_count: 2,
    audio_tracks_count: 5,
  },
  {
    id: 11,
    profile_id: null,
    game_name: "CS2",
    file_path: "C:\\Videos\\Mamba\\Mamba_Rec_CS2_02.mp4",
    capture_kind: "recording",
    duration_ms: 45_000,
    size_bytes: 42_000_000,
    is_favorite: false,
    created_at: "2026-12-29T11:30:00Z",
    width: 1920,
    height: 1080,
    fps: 60,
    codec: "hevc",
    thumbnail_path: null,
    thumbnail_data_url: null,
    bookmark_count: 0,
    audio_tracks_count: 4,
  },
];

const MOCK_CLIP_DETAIL: GetClipDetailResult = {
  clip: MOCK_CLIPS[0]!,
  bookmarks: [
    { id: 1, clip_id: 10, timestamp_ms: 15_000, label: "Persecución" },
    { id: 2, clip_id: 10, timestamp_ms: 52_000, label: "Headshot" },
  ],
  audio_tracks: [
    { track_index: 1, name: "Track 1 — Master Mix", codec: "mp4a", enabled: true, is_master: true },
    { track_index: 2, name: "Track 2 — FiveM Juego", codec: "mp4a", enabled: true, is_master: false },
    { track_index: 5, name: "Track 5 — Discord", codec: "mp4a", enabled: true, is_master: false },
  ],
  waveforms: [
    { track_index: 1, label: "Track 1 — Master Mix", peaks: [0.2, 0.7, 0.5, 0.9] },
    { track_index: 2, label: "Track 2 — FiveM Juego", peaks: [0.3, 0.8, 0.4, 0.6] },
    { track_index: 5, label: "Track 5 — Discord", peaks: [0.1, 0.9, 0.2, 0.3] },
  ],
  file_exists: true,
  waveforms_available: true,
};

const MOCK_RELEASE_V1: ReleaseManifest = {
  version: "1.0.0",
  channel: "stable",
  pub_date: "2026-12-29T18:00:00Z",
  min_os_build: 19041,
  headline: "Mamba v1.0.0 — Instalador NSIS, Auto-Updater Ed25519 y Changelogs In-App",
  highlights: [
    "Verificación criptográfica doble SHA-256 + Ed25519 en cada actualización.",
    "Instalador NSIS sin privilegios de admin por debajo de 15 MB.",
  ],
  sections: [
    {
      category: "fivem",
      label: "FiveM",
      items: [
        {
          title: "Espera inteligente con FiveM activo",
          detail: "Jamás reinicia ni interrumpe mientras grabás o jugás FiveM.",
        },
      ],
    },
    {
      category: "perf",
      label: "Rendimiento",
      items: [
        {
          title: "Daemon residente ultra-ligero",
          detail: "Consumo en reposo verificado en System Tray.",
          metric_badge: "5.8 MB RAM",
        },
      ],
    },
  ],
  platforms: {
    "windows-x86_64": {
      url: "https://github.com/Mateo-Piedra22/Mamba/releases/download/v1.0.0/Mamba-Setup-1.0.0-x64.exe",
      portable_url:
        "https://github.com/Mateo-Piedra22/Mamba/releases/download/v1.0.0/Mamba-Portable-1.0.0-x64.zip",
      sha256: "a".repeat(64),
      signature: "ZmFrZV9lZDI1NTE5X3NpZ25hdHVyZQ==",
      size_bytes: 9_800_000,
    },
  },
};

function instalarPuenteMock(
  overrides?: Partial<{
    onboardingDone: boolean;
    showWhatsNew: boolean;
    updateReadyDeferred: boolean;
    exitSpy: () => void;
  }>,
) {
  const calls: IpcRequest[] = [];
  let fivemMode: "unified" | "pro_split" = "pro_split";
  let showWhatsNew = overrides?.showWhatsNew ?? false;
  let updaterState: UpdaterStatusResult = {
    phase: overrides?.updateReadyDeferred ? "ready_to_install" : "up_to_date",
    current_version: "1.0.0",
    channel: "stable",
    mode: "notify",
    downloaded_bytes: overrides?.updateReadyDeferred ? 9_800_000 : 0,
    total_bytes: overrides?.updateReadyDeferred ? 9_800_000 : 0,
    speed_mbps: overrides?.updateReadyDeferred ? 24.5 : 0,
    sha256_verified: Boolean(overrides?.updateReadyDeferred),
    ed25519_verified: Boolean(overrides?.updateReadyDeferred),
    can_apply_now: !overrides?.updateReadyDeferred,
    deferred_reason: overrides?.updateReadyDeferred
      ? "Hay una grabación en curso. La actualización se aplicará automáticamente al finalizar."
      : undefined,
    pending_release: overrides?.updateReadyDeferred ? MOCK_RELEASE_V1 : undefined,
    history: [MOCK_RELEASE_V1],
    show_whats_new_modal: showWhatsNew,
    whats_new_release: MOCK_RELEASE_V1,
  };
  const cfg = structuredClone(MOCK_CONFIG);
  if (overrides?.onboardingDone !== undefined) {
    cfg.config.onboarding_completed = overrides.onboardingDone;
  }

  window.__MAMBA_TEST_BRIDGE__ = {
    ipcCall: async (req: IpcRequest): Promise<IpcResponse> => {
      calls.push(req);
      switch (req.method) {
        case "daemon.status":
          return { id: req.id, ok: true, result: MOCK_STATUS };
        case "daemon.ping":
          return {
            id: req.id,
            ok: true,
            result: {
              pong: true,
              protocol_version: 1,
              daemon_version: "0.1.0",
              daemon_pid: 4321,
              uptime_ms: 65_000,
            },
          };
        case "config.get":
          return { id: req.id, ok: true, result: cfg };
        case "config.update":
          cfg.config.onboarding_completed = true;
          return { id: req.id, ok: true, result: { applied: true, restart_pipeline: false } };
        case "capture.list_targets":
          return { id: req.id, ok: true, result: MOCK_TARGETS };
        case "audio.list_sessions":
          return { id: req.id, ok: true, result: { ...MOCK_AUDIO, fivem_mode: fivemMode } };
        case "audio.set_fivem_mode":
          fivemMode = (req.params as { mode: "unified" | "pro_split" }).mode;
          return {
            id: req.id,
            ok: true,
            result: { ok: true, mode: fivemMode, channels: MOCK_AUDIO.channels },
          };
        case "audio.vu_snapshot":
          return {
            id: req.id,
            ok: true,
            result: {
              sequence: 10,
              shm_name: "Local\\MambaVuShmV1-test",
              channels: [
                {
                  channel_id: "mic",
                  rms_left: 0.4,
                  rms_right: 0.4,
                  peak_left: 0.6,
                  peak_right: 0.6,
                  clipped: false,
                  active_pids: 1,
                },
              ],
            },
          };
        case "audio.test_monitor":
          return {
            id: req.id,
            ok: true,
            result: { active: true, remaining_secs: 5, gain_reduction_db: -4.2 },
          };
        case "library.list_clips":
          return {
            id: req.id,
            ok: true,
            result: {
              items: MOCK_CLIPS,
              total: MOCK_CLIPS.length,
              quota_used_bytes: 18_400_000_000,
              quota_max_bytes: 50_000_000_000,
              games: ["CS2", "FiveM"],
            },
          };
        case "library.get_clip_detail":
          return { id: req.id, ok: true, result: MOCK_CLIP_DETAIL };
        case "studio.export_clip":
          return {
            id: req.id,
            ok: true,
            result: {
              job_id: "exp_1",
              output_clip_id: 99,
              output_path: "C:\\Videos\\Mamba\\Exports\\Discord_10MB.mp4",
              mode: "discord_target",
              duration_ms: 90_000,
              size_bytes: 9_400_000,
              elapsed_ms: 140,
              target_video_kbps: 743,
              copied_to_clipboard: true,
              audio_remixed: true,
            },
          };
        case "library.run_prune":
          return {
            id: req.id,
            ok: true,
            result: {
              pruned_count: 1,
              freed_bytes: 42_000_000,
              protected_skipped: 1,
              storage_usage: cfg.storage_usage,
            },
          };
        case "updater.status":
          return {
            id: req.id,
            ok: true,
            result: { ...updaterState, show_whats_new_modal: showWhatsNew },
          };
        case "updater.check":
          updaterState = {
            ...updaterState,
            phase: "update_available",
            pending_release: MOCK_RELEASE_V1,
          };
          return {
            id: req.id,
            ok: true,
            result: {
              update_available: true,
              current_version: "1.0.0-rc1",
              release: MOCK_RELEASE_V1,
              status: updaterState,
            },
          };
        case "updater.download":
          updaterState = {
            ...updaterState,
            phase: "ready_to_install",
            downloaded_bytes: 9_800_000,
            total_bytes: 9_800_000,
            speed_mbps: 28.4,
            sha256_verified: true,
            ed25519_verified: true,
          };
          return {
            id: req.id,
            ok: true,
            result: {
              verified: true,
              installer_path: "C:\\Users\\Test\\AppData\\Local\\Mamba\\cache\\updates\\Mamba-Setup-1.0.0-x64.exe",
              sha256: "a".repeat(64),
              ed25519_verified: true,
              size_bytes: 9_800_000,
              status: updaterState,
            },
          };
        case "updater.install":
          updaterState = {
            ...updaterState,
            phase: "deferred_wait",
          };
          return {
            id: req.id,
            ok: true,
            result: {
              scheduled: true,
              applied_immediately: false,
              deferred: true,
              message: "Instalación programada al terminar la grabación.",
              status: updaterState,
            },
          };
        case "updater.dismiss_whats_new":
          showWhatsNew = false;
          return {
            id: req.id,
            ok: true,
            result: { ok: true, last_seen_version: "1.0.0", show_whats_new: true },
          };
        case "diagnostics.export_bundle":
          return {
            id: req.id,
            ok: true,
            result: {
              zip_path: "C:\\Users\\Test\\AppData\\Local\\Mamba\\diagnostics\\Mamba-Diagnostico-20261229.zip",
              size_bytes: 48_120,
              files_included: ["sistema.json", "audio_sesiones.json", "config_sanitizado.toml", "LEEME.txt"],
              sanitized: true,
            },
          };
        default:
          return { id: req.id, ok: true, result: { ok: true } };
      }
    },
    exitApp: async () => {
      overrides?.exitSpy?.();
    },
  };

  return calls;
}

describe("Mamba Studio UI (Fase M4 — Obsidian & Venom)", () => {
  beforeEach(() => {
    daemonStore.reset();
    delete window.__MAMBA_TEST_BRIDGE__;
  });

  afterEach(() => {
    delete window.__MAMBA_TEST_BRIDGE__;
  });

  it("proyecta telemetría real del daemon y permite navegar por las 5 vistas de Studio", async () => {
    const user = userEvent.setup();
    instalarPuenteMock();

    render(<App autoPoll={true} />);

    expect(await screen.findByText("Control Rápido y Captura Zero-Copy")).toBeInTheDocument();
    expect(screen.getByText("14.2 MB")).toBeInTheDocument();
    expect(screen.getByText("312.4 GB")).toBeInTheDocument();

    // Vista 2: Audio Mixer + FiveM Smart Group
    await user.click(screen.getByRole("button", { name: /^Audio/i }));
    expect(await screen.findByText("Mixer de Audio Multi-Proceso (6 Pistas)")).toBeInTheDocument();
    expect(await screen.findByText(/GTAProcess PID 14820/i)).toBeInTheDocument();
    expect(screen.getByText(/ChromeBrowser NUI/i)).toBeInTheDocument();

    // Cambiar FiveM a Unificado
    await user.click(screen.getByRole("button", { name: "Unificado" }));
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Unificado" })).toHaveAttribute(
        "aria-pressed",
        "true",
      );
    });

    // Vista 3: Biblioteca de Clips virtualizada
    await user.click(screen.getByRole("button", { name: /^Clips/i }));
    expect(await screen.findByText(/Biblioteca de Clips \(2\)/i)).toBeInTheDocument();

    // Abrir clip en Vista 4 (Trimmer) y probar exportación 1-Click Discord
    const botonesRecortar = screen.getAllByRole("button", { name: /Recortar/i });
    await user.click(botonesRecortar[0]!);
    expect(
      await screen.findByText("Línea de Tiempo Multi-Pista y Remix de Audio Post-Grabación"),
    ).toBeInTheDocument();
    expect(screen.getByText(/Bitrate de video exacto calculado \(SSOT\): 743 kbps/i)).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: /Para Discord \(10 MB\) \+ Copiar/i }));
    expect(await screen.findByText(/En portapapeles ✓/i)).toBeInTheDocument();

    // Vista 5: Ajustes + Impacto Estimado SSOT
    await user.click(screen.getByRole("button", { name: /^Ajustes/i }));
    expect(await screen.findByText("Impacto Estimado en tu PC")).toBeInTheDocument();
    expect(screen.getByText(/~9\.35 GB\/h/i)).toBeInTheDocument();
  });

  it("completa el asistente de Onboarding de 3 pasos y dispara el cierre limpio de mamba-ui.exe", async () => {
    const user = userEvent.setup();
    const exitSpy = vi.fn();
    const calls = instalarPuenteMock({ onboardingDone: false, exitSpy });

    render(<App autoPoll={true} />);

    expect(
      await screen.findByText("Configuración Rápida de Mamba (30 segundos)"),
    ).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Siguiente paso" }));
    expect(screen.getByText("Micrófono y Prueba en Vivo (VU)")).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Siguiente paso" }));
    await user.click(screen.getByRole("button", { name: "¡Listo para jugar!" }));

    await waitFor(() => {
      expect(calls.some((c) => c.method === "config.update")).toBe(true);
    });

    // Cierre limpio directo al no haber exportación activa
    await user.click(screen.getByRole("button", { name: "Cerrar Mamba Studio" }));
    expect(exitSpy).toHaveBeenCalledTimes(1);
  });

  it("intercepta el cierre con diálogo modal nativo solo cuando hay una exportación activa", async () => {
    const user = userEvent.setup();
    const exitSpy = vi.fn();
    instalarPuenteMock({ exitSpy });
    daemonStore.setExporting(true);

    render(<App autoPoll={false} />);

    await user.click(screen.getByRole("button", { name: "Cerrar Mamba Studio" }));
    expect(exitSpy).not.toHaveBeenCalled();
    expect(screen.getByText("Hay una exportación en curso")).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Cerrar de todos modos" }));
    expect(exitSpy).toHaveBeenCalledTimes(1);
  });

  it("captura errores de renderizado en ErrorBoundary sin pantalla en blanco", () => {
    const consoleErrorSpy = vi.spyOn(console, "error").mockImplementation(() => {});

    function ComponenteFallido(): never {
      throw new Error("Fallo simulado de UI");
    }

    render(
      <ErrorBoundary>
        <ComponenteFallido />
      </ErrorBoundary>,
    );

    expect(screen.getByRole("alert")).toHaveTextContent("Ocurrió un error en Mamba Studio");
    expect(screen.getByText("Fallo simulado de UI")).toBeInTheDocument();

    consoleErrorSpy.mockRestore();
  });

  it("muestra modal Qué hay de nuevo, Vista 6 Changelogs con firma Ed25519 y exporta Diagnóstico .zip", async () => {
    const user = userEvent.setup();
    instalarPuenteMock({ showWhatsNew: true, updateReadyDeferred: true });

    render(<App autoPoll={true} />);

    // Modal automático "Qué hay de nuevo"
    expect(await screen.findByText(/Qué hay de nuevo en Mamba v1\.0\.0/i)).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Entendido" }));

    // Vista 6: Novedades y Actualizador
    await user.click(screen.getByRole("button", { name: /^Novedades/i }));
    expect(await screen.findByText("Novedades y Actualizador")).toBeInTheDocument();
    expect(screen.getByText("Firma Ed25519 verificada ✓")).toBeInTheDocument();
    expect(screen.getByText("5.8 MB RAM")).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Instalar al terminar grabación" }),
    ).toBeInTheDocument();

    // Acordeón técnico SHA-256
    await user.click(screen.getByText("Detalles técnicos y hashes SHA-256"));
    expect(screen.getByText("a".repeat(64))).toBeInTheDocument();

    // Ajustes -> Diagnóstico -> Exportar Paquete de Diagnóstico (.zip)
    await user.click(screen.getByRole("button", { name: /^Ajustes/i }));
    await user.click(screen.getByRole("tab", { name: "Diagnóstico" }));
    await user.click(
      screen.getByRole("button", { name: "Exportar Paquete de Diagnóstico (.zip)" }),
    );
    expect(await screen.findByText(/Mamba-Diagnostico-20261229\.zip/i)).toBeInTheDocument();
  });
});
