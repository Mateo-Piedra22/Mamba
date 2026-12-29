/**
 * Store unidireccional espejo del estado vivo de `mamba-daemon` (Unidirectional Daemon Mirror Store).
 *
 * La interfaz jamás muta `config.toml` ni `mamba.db` ni inventa estados de grabación:
 * únicamente proyecta las respuestas oficiales recibidas por IPC desde `mamba-daemon`.
 */

import type {
  ClipMeta,
  DaemonStatus,
  ExportClipResult,
  ExportDiagnosticsResult,
  GameProfileItem,
  GetClipDetailResult,
  GetConfigResult,
  ListAudioSessionsResult,
  ListCaptureTargetsResult,
  ListClipsResult,
  MambaConfig,
  PingResult,
  StartRecordingResult,
  StopRecordingResult,
  StorageUsageSummary,
  UpdaterStatusResult,
} from "../lib/ipc";

/** Estado de conexión entre `mamba-ui` y `mamba-daemon`. */
export type ConnectionStatus = "connecting" | "connected" | "disconnected";

/** Sección principal activa en la navegación de Studio UI. */
export type StudioSection =
  | "captura"
  | "audio"
  | "clips"
  | "trimmer"
  | "ajustes"
  | "novedades";

/** Notificación breve anunciada en la región `aria-live="polite"`. */
export interface StudioToast {
  id: number;
  tone: "venom" | "rec" | "warn" | "info";
  message: string;
}

/** Resultado de la última prueba manual de latencia `daemon.ping`. */
export interface PingDiagnostic {
  result: PingResult;
  rttMs: number;
  checkedAtIso: string;
}

/** Fotografía inmutable del store espejo del daemon. */
export interface DaemonMirrorSnapshot {
  connection: ConnectionStatus;
  status: DaemonStatus | null;
  config: MambaConfig | null;
  profiles: GameProfileItem[];
  storageUsage: StorageUsageSummary | null;
  dataDir: string | null;
  lastPing: PingDiagnostic | null;
  targets: ListCaptureTargetsResult | null;
  audioState: ListAudioSessionsResult | null;
  clips: ClipMeta[];
  clipsTotal: number;
  clipsGames: string[];
  quotaUsedBytes: number;
  quotaMaxBytes: number;
  activeClipDetail: GetClipDetailResult | null;
  activeRecording: StartRecordingResult | null;
  lastClip: StopRecordingResult | null;
  lastExport: ExportClipResult | null;
  isExporting: boolean;
  updaterStatus: UpdaterStatusResult | null;
  lastDiagnostics: ExportDiagnosticsResult | null;
  lastError: string | null;
  toast: StudioToast | null;
  isBusy: boolean;
}

const INITIAL_SNAPSHOT: DaemonMirrorSnapshot = {
  connection: "connecting",
  status: null,
  config: null,
  profiles: [],
  storageUsage: null,
  dataDir: null,
  lastPing: null,
  targets: null,
  audioState: null,
  clips: [],
  clipsTotal: 0,
  clipsGames: [],
  quotaUsedBytes: 0,
  quotaMaxBytes: 50_000_000_000,
  activeClipDetail: null,
  activeRecording: null,
  lastClip: null,
  lastExport: null,
  isExporting: false,
  updaterStatus: null,
  lastDiagnostics: null,
  lastError: null,
  toast: null,
  isBusy: false,
};

type Listener = () => void;

class DaemonMirrorStore {
  private snapshot: DaemonMirrorSnapshot = INITIAL_SNAPSHOT;
  private readonly listeners = new Set<Listener>();
  private toastSeq = 1;

  getSnapshot = (): DaemonMirrorSnapshot => this.snapshot;

  subscribe = (listener: Listener): (() => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };

  setBusy(isBusy: boolean): void {
    this.update({ isBusy });
  }

  setExporting(isExporting: boolean): void {
    this.update({ isExporting });
  }

  showToast(tone: StudioToast["tone"], message: string): void {
    this.update({
      toast: { id: this.toastSeq++, tone, message },
    });
  }

  clearToast(): void {
    this.update({ toast: null });
  }

  applyStatus(status: DaemonStatus): void {
    this.update({
      connection: "connected",
      status,
      activeRecording: status.mode === "recording" ? this.snapshot.activeRecording : null,
      lastError: null,
    });
  }

  applyConfig(res: GetConfigResult): void {
    this.update({
      config: res.config,
      profiles: res.profiles,
      storageUsage: res.storage_usage,
      quotaUsedBytes: res.storage_usage.used_bytes,
      quotaMaxBytes: res.storage_usage.quota_bytes,
      dataDir: res.data_dir,
      lastError: null,
    });
  }

  applyProfiles(profiles: GameProfileItem[]): void {
    this.update({ profiles, lastError: null });
  }

  applyPing(ping: PingDiagnostic): void {
    this.update({
      connection: "connected",
      lastPing: ping,
      lastError: null,
    });
  }

  applyTargets(targets: ListCaptureTargetsResult): void {
    this.update({
      targets,
      lastError: null,
    });
  }

  applyAudioState(audioState: ListAudioSessionsResult): void {
    this.update({
      audioState,
      lastError: null,
    });
  }

  applyClips(res: ListClipsResult): void {
    this.update({
      clips: res.items,
      clipsTotal: res.total,
      clipsGames: res.games,
      quotaUsedBytes: res.quota_used_bytes,
      quotaMaxBytes: res.quota_max_bytes,
      lastError: null,
    });
  }

  applyClipDetail(detail: GetClipDetailResult | null): void {
    this.update({
      activeClipDetail: detail,
      lastError: null,
    });
  }

  applyExportResult(res: ExportClipResult): void {
    this.update({
      lastExport: res,
      isExporting: false,
      lastError: null,
    });
  }

  applyRecordingStarted(started: StartRecordingResult): void {
    this.update({
      activeRecording: started,
      lastError: null,
    });
  }

  applyRecordingStopped(clip: StopRecordingResult): void {
    this.update({
      activeRecording: null,
      lastClip: clip,
      lastError: null,
    });
  }

  applyUpdaterStatus(updaterStatus: UpdaterStatusResult): void {
    this.update({
      updaterStatus,
      lastError: null,
    });
  }

  applyDiagnostics(lastDiagnostics: ExportDiagnosticsResult): void {
    this.update({
      lastDiagnostics,
      lastError: null,
    });
  }

  applyError(mensaje: string): void {
    this.update({
      connection: "disconnected",
      lastError: mensaje,
    });
  }

  applyActionError(mensaje: string): void {
    this.update({
      lastError: mensaje,
    });
  }

  clearError(): void {
    this.update({ lastError: null });
  }

  reset(): void {
    this.snapshot = INITIAL_SNAPSHOT;
    this.emit();
  }

  private update(patch: Partial<DaemonMirrorSnapshot>): void {
    this.snapshot = { ...this.snapshot, ...patch };
    this.emit();
  }

  private emit(): void {
    for (const listener of this.listeners) {
      listener();
    }
  }
}

/** Instancia única del store espejo para toda la sesión de `mamba-ui`. */
export const daemonStore = new DaemonMirrorStore();
