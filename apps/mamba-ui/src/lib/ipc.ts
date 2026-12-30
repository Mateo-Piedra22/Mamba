/**
 * Contratos IPC TypeScript espejo de `crates/mamba-common/src/ipc.rs` (SSOT).
 *
 * Cualquier método o evento declarado aquí es validado automáticamente contra
 * Rust y `fixtures/vectores_paridad.json` por `scripts/verificar-ipc.mjs`.
 */

import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

/** Versión del protocolo IPC compartida con `mamba-common`. */
export const IPC_PROTOCOL_VERSION = 1;

/** Prefijo del Named Pipe de control aislado por SID de usuario. */
export const IPC_PIPE_PREFIX = "\\\\.\\pipe\\mamba-control-v1-";

/** Prefijo del bloque Shared Memory VU de 60 Hz. */
export const VU_SHM_PREFIX = "Local\\MambaVuShmV1-";

/** Tamaño máximo permitido de un frame IPC en bytes (4 MiB). */
export const IPC_MAX_FRAME_BYTES = 4 * 1024 * 1024;

/** Catálogo exhaustivo de métodos IPC (UI → Daemon). */
export const IPC_METHODS = [
  "daemon.ping",
  "daemon.status",
  "capture.list_targets",
  "capture.start_recording",
  "capture.stop_recording",
  "capture.save_replay",
  "capture.toggle_replay",
  "capture.add_bookmark",
  "capture.screenshot",
  "audio.list_sessions",
  "audio.set_channel",
  "audio.set_fivem_mode",
  "audio.vu_snapshot",
  "audio.test_monitor",
  "audio.list_devices",
  "audio.remove_channel",
  "config.get",
  "config.update",
  "profiles.save",
  "library.list_clips",
  "library.get_clip_detail",
  "library.update_clip",
  "library.run_prune",
  "studio.export_clip",
  "studio.stitch_clips",
  "studio.copy_to_clipboard",
  "updater.status",
  "updater.check",
  "updater.download",
  "updater.install",
  "updater.dismiss_whats_new",
  "diagnostics.export_bundle",
] as const;

/** Unión literal de métodos IPC válidos. */
export type IpcMethod = (typeof IPC_METHODS)[number];

/** Catálogo exhaustivo de eventos push (Daemon → UI). */
export const IPC_EVENTS = [
  "event.state_changed",
  "event.game_detected",
  "event.clip_saved",
  "event.export_progress",
  "event.audio_sessions_changed",
  "event.warning",
] as const;

/** Unión literal de eventos push válidos. */
export type IpcEventName = (typeof IPC_EVENTS)[number];

/** Evento push emitido por el daemon por el Named Pipe. */
export interface IpcPushEvent<TPayload = unknown> {
  event: IpcEventName;
  payload: TPayload;
}

/**
 * Marco de servidor recibido por el Named Pipe: respuesta correlacionada o evento push.
 * Espejo de `mamba_common::ipc::ServerFrame` (variante `untagged`).
 */
export type ServerFrame<TResult = unknown> =
  | IpcResponse<TResult>
  | IpcPushEvent;

/** Nombre del evento Tauri que el shell nativo emite por cada `IpcPushEvent` recibido. */
export const TAURI_EVENTO_PUSH = "mamba://event";

/**
 * Suscribe un callback a los eventos push reenviados por el shell Tauri.
 * Devuelve la función para cancelar la suscripción.
 */
export async function suscribirEventosPush(
  onEvento: (evento: IpcPushEvent) => void,
): Promise<UnlistenFn> {
  if (!esEntornoTauri()) {
    return () => undefined;
  }
  return listen<IpcPushEvent>(TAURI_EVENTO_PUSH, (evt) => {
    onEvento(evt.payload);
  });
}

/** Estado operativo de la máquina de estados del daemon. */
export type DaemonMode =
  | "idle"
  | "replay_armed"
  | "recording"
  | "saving"
  | "finalizing";

/** Estado visual del ícono en System Tray (3 SVG oficiales). */
export type TrayState = "idle" | "replay" | "recording";

/** Modo de audio del grupo inteligente de FiveM. */
export type FivemAudioMode = "unified" | "pro_split";

/** Solicitud IPC correlacionada por `id`. */
export interface IpcRequest<TParams = Record<string, unknown>> {
  id: number;
  method: IpcMethod;
  params: TParams;
}

/** Error estructurado retornado por el daemon. */
export interface IpcErrorPayload {
  code: string;
  message: string;
}

/** Respuesta IPC correlacionada por `id`. */
export interface IpcResponse<TResult = unknown> {
  id: number;
  ok: boolean;
  result?: TResult;
  error?: IpcErrorPayload;
}

/** Respuesta del comando `daemon.ping`. */
export interface PingResult {
  pong: boolean;
  protocol_version: number;
  daemon_version: string;
  daemon_pid: number;
  uptime_ms: number;
}

/** Respuesta del comando `daemon.status`. */
export interface DaemonStatus {
  mode: DaemonMode;
  tray_state: TrayState;
  active_game: string | null;
  encoder: string;
  ram_mb: number;
  private_mb?: number;
  cpu_pct: number;
  gpu_enc_pct: number | null;
  dropped_frames: number;
  replay_fill_sec: number;
  disk_free_gb: number;
  daemon_pid: number;
  pipe_name: string;
  vu_shm_name: string;
  uptime_ms: number;
  tray_ok?: boolean;
  ipc_ok?: boolean;
  watcher_ok?: boolean;
  hud_ok?: boolean;
  replay_ring_ok?: boolean;
  last_error?: string | null;
  audio_health?: AudioCaptureHealth;
}

/** Tipo de origen capturable en Windows. */
export type CaptureTargetKind = "monitor" | "window";

/** Backend de captura de video utilizado en una sesión. */
export type CaptureBackendKind = "wgc" | "dxgi_desktop_duplication" | "fake";

/** Codec de video hardware soportado. */
export type VideoCodec = "h264" | "hevc" | "av1";

/** Fabricante del codificador hardware detectado. */
export type GpuVendor =
  | "nvidia_nvenc"
  | "amd_amf"
  | "intel_qsv"
  | "hardware_generico"
  | "fake";

/** Monitor o ventana disponible para captura. */
export interface CaptureTarget {
  id: string;
  kind: CaptureTargetKind;
  title: string;
  exe_name: string | null;
  width: number;
  height: number;
  is_primary: boolean;
  handle_raw: number;
}

/** Encoder hardware detectado en el sistema vía Media Foundation. */
export interface EncoderInfo {
  vendor: GpuVendor;
  name: string;
  codec: VideoCodec;
  supports_hardware: boolean;
  adapter_luid: number | null;
}

/** Respuesta del comando `capture.list_targets`. */
export interface ListCaptureTargetsResult {
  monitors: CaptureTarget[];
  windows: CaptureTarget[];
  encoders: EncoderInfo[];
}

/** Parámetros del comando `capture.start_recording`. */
export interface StartRecordingParams {
  profile_id?: number;
  prepend_replay?: boolean;
  target_id?: string;
  game_name?: string;
  backend?: CaptureBackendKind;
  stretch_4_3_to_16_9?: boolean;
  hdr_to_sdr?: boolean;
  capture_cursor?: boolean;
  codec?: VideoCodec;
  fps?: number;
}

/** Respuesta del comando `capture.start_recording`. */
export interface StartRecordingResult {
  session_id: string;
  file_path: string;
  backend: CaptureBackendKind;
  encoder: string;
  width: number;
  height: number;
  fps: number;
}

/** Respuesta del comando `capture.stop_recording`. */
export interface StopRecordingResult {
  clip_id: number;
  file_path: string;
  duration_ms: number;
  bytes: number;
  frames_encoded: number;
  dropped_frames: number;
  fragments_written: number;
}

/** Respuesta del comando `capture.toggle_replay`. */
export interface ToggleReplayResult {
  enabled: boolean;
  mode: DaemonMode;
  tray_state: TrayState;
}

/** Parámetros del comando `capture.save_replay`. */
export interface SaveReplayParams {
  duration_sec?: number;
  game_name?: string;
}

/** Respuesta del comando `capture.save_replay`. */
export interface SaveReplayResult {
  clip_id: number;
  file_path: string;
  duration_ms: number;
  bytes: number;
  dump_elapsed_ms: number;
  bookmarks_attached: number;
}

/** Parámetros del comando `capture.add_bookmark`. */
export interface AddBookmarkParams {
  label?: string;
}

/** Respuesta del comando `capture.add_bookmark`. */
export interface AddBookmarkResult {
  bookmark_id: number;
  timestamp_ms: number;
  label: string;
  clip_id?: number;
}

/** Formato soportado para capturas de pantalla instantáneas (`F11`). */
export type ScreenshotFormat = "png" | "webp";

/** Parámetros del comando `capture.screenshot`. */
export interface ScreenshotParams {
  format: ScreenshotFormat;
}

/** Respuesta del comando `capture.screenshot`. */
export interface ScreenshotResult {
  file_path: string;
  format: ScreenshotFormat;
  width: number;
  height: number;
  bytes: number;
}

/** PIDs de FiveM enlazados en el evento `event.game_detected`. */
export interface FivemDetectedPids {
  game_pid: number | null;
  nui_pids: number[];
}

/** Metadatos de un clip indexado en SQLite. */
export interface ClipMeta {
  id: number;
  profile_id: number | null;
  game_name: string;
  file_path: string;
  capture_kind: string;
  duration_ms: number;
  size_bytes: number;
  is_favorite: boolean;
  created_at: string;
  width: number;
  height: number;
  fps: number;
  codec: string;
  thumbnail_path: string | null;
  thumbnail_data_url: string | null;
  bookmark_count: number;
  audio_tracks_count: number;
}

/** Respuesta del comando `library.list_clips`. */
export interface ListClipsResult {
  items: ClipMeta[];
  total: number;
  quota_used_bytes: number;
  quota_max_bytes: number;
  games: string[];
}

/** Payload del evento push `event.game_detected`. */
export interface GameDetectedEvent {
  exe: string;
  title: string;
  matched_profile: string | null;
  fivem_pids: FivemDetectedPids;
  privacy_paused: boolean;
}

/** Payload del evento push `event.clip_saved`. */
export interface ClipSavedEvent {
  clip_meta: ClipMeta;
}

/** Payload del evento push `event.state_changed`. */
export interface StateChangedEvent {
  mode: DaemonMode;
  tray_state: TrayState;
  active_game: string | null;
  replay_fill_sec: number;
}

/** Payload del evento push `event.warning`. */
export interface WarningEvent {
  code: string;
  message: string;
}

/** Códigos estables de advertencia de salud de captura de audio (espejo de `AudioHealthWarningCode`). */
export const AUDIO_HEALTH_WARNING_CODES = [
  "audio_device_invalidated",
  "audio_exclusive_conflict",
  "audio_capture_errors",
  "audio_frames_dropped",
  "audio_discontinuities",
  "audio_session_start_failed",
] as const;

/** Código de advertencia de salud de captura de audio. */
export type AudioHealthWarningCode = (typeof AUDIO_HEALTH_WARNING_CODES)[number];

/** Aviso de salud de captura de audio con acción sugerida en `es-AR`. */
export interface AudioCaptureWarning {
  code: AudioHealthWarningCode;
  message: string;
}

/**
 * Salud de captura de audio publicada en `daemon.status` y `audio.list_sessions`.
 * Un objeto vacío equivale a una captura sana (`Default` en Rust).
 */
export interface AudioCaptureHealth {
  session_active?: boolean;
  session_failed?: boolean;
  device_invalidated?: boolean;
  exclusive_conflict?: boolean;
  capture_errors?: number;
  frames_dropped?: number;
  discontinuities?: number;
  warnings?: AudioCaptureWarning[];
}

/** Codec de audio soportado por el muxer multi-pista. */
export type AudioCodec = "aac_lc" | "opus";

/** Modo de captura WASAPI de un canal del mezclador. */
export type AudioCaptureMode =
  | "include_tree"
  | "include_tree_root"
  | "exclude_tree"
  | "default_output_device"
  | "microphone";

/** Configuración de la cadena DSP de micrófono en tiempo real. */
export interface AudioDspConfig {
  high_pass_enabled: boolean;
  high_pass_hz: number;
  rnnoise_enabled: boolean;
  rnnoise_wet: number;
  gate_enabled: boolean;
  gate_open_db: number;
  gate_close_db: number;
  gate_attack_ms: number;
  gate_hold_ms: number;
  gate_release_ms: number;
  compressor_enabled: boolean;
  compressor_threshold_db: number;
  compressor_ratio: number;
  compressor_attack_ms: number;
  compressor_release_ms: number;
  compressor_auto_makeup: boolean;
  limiter_ceiling_db: number;
  ptt_enabled: boolean;
  ptt_release_tail_ms: number;
  ptt_key_label: string | null;
}

/** Sesión de audio activa detectada por WASAPI (`audio.list_sessions`). */
export interface AudioSessionInfo {
  pid: number;
  parent_pid: number | null;
  exe_name: string;
  exe_path: string | null;
  display_name: string;
  icon_b64: string | null;
  is_emitting_audio: boolean;
  peak_level: number;
  matched_family: string | null;
  matched_group: string | null;
  is_internal_excluded: boolean;
}

/** Configuración viva de un canal del mezclador de audio. */
export interface AudioChannelConfig {
  channel_id: string;
  display_name: string;
  volume_db: number;
  muted: boolean;
  tracks: number[];
  mode: AudioCaptureMode;
  dsp?: AudioDspConfig;
  source_exe?: string | null;
  device_id?: string | null;
}

/** Dispositivo de audio enumerado por WASAPI. */
export interface AudioDeviceInfo {
  id: string;
  name: string;
  is_default?: boolean;
}

/** Respuesta de `audio.list_devices`. */
export interface AudioDevicesResult {
  outputs: AudioDeviceInfo[];
  inputs: AudioDeviceInfo[];
}

/** Parámetros de `audio.remove_channel`. */
export interface RemoveChannelParams {
  channel_id: string;
}

/** Respuesta de `audio.remove_channel`. */
export interface RemoveChannelResult {
  ok: boolean;
  channels: AudioChannelConfig[];
}

/** Respuesta del comando `audio.list_sessions`. */
export interface ListAudioSessionsResult {
  sessions: AudioSessionInfo[];
  fivem_mode: FivemAudioMode;
  process_loopback_supported: boolean;
  channels: AudioChannelConfig[];
  warnings: string[];
  health?: AudioCaptureHealth;
}

/** Parámetros del comando `audio.set_channel`. */
export interface SetAudioChannelParams {
  channel_id: string;
  display_name?: string;
  volume_db: number;
  muted: boolean;
  tracks: number[];
  mode?: AudioCaptureMode;
  dsp?: AudioDspConfig;
  source_exe?: string | null;
  device_id?: string | null;
}

/** Respuesta del comando `audio.set_channel`. */
export interface SetAudioChannelResult {
  ok: boolean;
  channel: AudioChannelConfig;
}

/** Parámetros del comando `audio.set_fivem_mode`. */
export interface SetFivemModeParams {
  mode: FivemAudioMode;
}

/** Respuesta del comando `audio.set_fivem_mode`. */
export interface SetFivemModeResult {
  ok: boolean;
  mode: FivemAudioMode;
  channels: AudioChannelConfig[];
}

/** Modo de control de tasa del encoder hardware. */
export type RateControlMode = "cqp" | "vbr" | "cbr";

/** Modo de almacenamiento del buffer circular de Instant Replay. */
export type ReplayStorageMode = "ram" | "disk";

/** Esquina de pantalla de la cápsula HUD cero-hook. */
export type HudCorner = "top_left" | "top_right" | "bottom_left" | "bottom_right";

/** Escala visual de la cápsula HUD. */
export type HudScale = "small" | "medium" | "large";

/** Canal de actualizaciones de Mamba. */
export type UpdateChannel = "stable" | "beta";

/** Preferencia de comportamiento del actualizador automático. */
export type UpdateMode = "auto" | "notify" | "manual";

/** Configuración de video persistida en `config.toml`. */
export interface VideoConfig {
  width: number;
  height: number;
  fps: number;
  codec: VideoCodec;
  rate_control: RateControlMode;
  cqp_level: number;
  bitrate_kbps: number;
  gop_secs: number;
  stretch_4_3_to_16_9: boolean;
  hdr_to_sdr: boolean;
  capture_cursor: boolean;
}

/** Configuración del motor de Instant Replay. */
export interface ReplayConfig {
  enabled_on_startup: boolean;
  duration_secs: number;
  storage_mode: ReplayStorageMode;
  prepend_on_record: boolean;
}

/** Configuración general de audio. */
export interface AudioConfig {
  fivem_mode: FivemAudioMode;
  codec: AudioCodec;
  track_bitrate_kbps: number;
  active_tracks: number;
  mic_rnnoise_enabled: boolean;
}

/** Configuración de atajos globales. */
export interface HotkeysConfig {
  save_replay: string;
  toggle_recording: string;
  add_bookmark: string;
  screenshot: string;
  open_studio: string;
  push_to_talk: string | null;
}

/** Configuración de carpeta y cuotas de almacenamiento. */
export interface StorageConfig {
  recordings_dir: string | null;
  max_quota_gb: number;
  max_age_days: number;
}

/** Configuración del HUD cero-hook y feedback sonoro. */
export interface HudConfig {
  enabled: boolean;
  opacity_pct: number;
  sound_feedback: boolean;
  sound_volume_pct: number;
  corner: HudCorner;
  offset_x: number;
  offset_y: number;
  scale: HudScale;
  auto_hide_when_armed: boolean;
}

/** Configuración del Game Watcher y privacidad en Alt-Tab. */
export interface WatcherConfig {
  auto_switch_profiles: boolean;
  privacy_pause_on_alt_tab: boolean;
  poll_interval_ms: number;
}

/** Configuración del actualizador in-app. */
export interface UpdaterConfig {
  channel: UpdateChannel;
  auto_check: boolean;
  mode?: UpdateMode;
  show_whats_new?: boolean;
  last_seen_version?: string | null;
}

/** Categoría visual de una sección en Changelogs in-app. */
export type ChangelogCategory = "fivem" | "feature" | "perf" | "fix";

/** Ítem individual de un changelog estructurado. */
export interface ChangelogItem {
  title: string;
  detail: string;
  metric_badge?: string;
}

/** Sección categorizada dentro de una versión. */
export interface ChangelogSection {
  category: ChangelogCategory;
  label: string;
  items: ChangelogItem[];
}

/** Artefacto distribuible por plataforma en `latest.json`. */
export interface PlatformArtifact {
  url: string;
  portable_url?: string;
  sha256: string;
  signature: string;
  size_bytes: number;
}

/** Manifiesto estructurado de versión (`latest.json` e historial offline). */
export interface ReleaseManifest {
  version: string;
  channel: UpdateChannel;
  pub_date: string;
  min_os_build: number;
  headline: string;
  highlights: string[];
  sections: ChangelogSection[];
  platforms: Record<string, PlatformArtifact>;
}

/** Fase actual de la máquina de estados del actualizador Ed25519. */
export type UpdaterPhase =
  | "idle"
  | "checking"
  | "up_to_date"
  | "update_available"
  | "downloading"
  | "verifying"
  | "verification_failed"
  | "ready_to_install"
  | "deferred_wait"
  | "applying";

/** Estado consolidado del actualizador y del historial offline (`updater.status`). */
export interface UpdaterStatusResult {
  phase: UpdaterPhase;
  current_version: string;
  channel: UpdateChannel;
  mode: UpdateMode;
  downloaded_bytes: number;
  total_bytes: number;
  speed_mbps: number;
  sha256_verified: boolean;
  ed25519_verified: boolean;
  can_apply_now: boolean;
  deferred_reason?: string;
  last_error?: string;
  backup_path?: string;
  pending_release?: ReleaseManifest;
  history: ReleaseManifest[];
  show_whats_new_modal: boolean;
  whats_new_release?: ReleaseManifest;
}

/** Parámetros de `updater.check`. */
export interface UpdaterCheckParams {
  channel?: UpdateChannel;
  force?: boolean;
}

/** Respuesta de `updater.check`. */
export interface UpdaterCheckResult {
  update_available: boolean;
  current_version: string;
  release?: ReleaseManifest;
  status: UpdaterStatusResult;
}

/** Parámetros de `updater.download`. */
export interface UpdaterDownloadParams {
  version?: string;
}

/** Respuesta de `updater.download`. */
export interface UpdaterDownloadResult {
  verified: boolean;
  installer_path: string;
  sha256: string;
  ed25519_verified: boolean;
  size_bytes: number;
  status: UpdaterStatusResult;
}

/** Parámetros de `updater.install`. */
export interface UpdaterInstallParams {
  defer_until_idle?: boolean;
}

/** Respuesta de `updater.install`. */
export interface UpdaterInstallResult {
  scheduled: boolean;
  applied_immediately: boolean;
  deferred: boolean;
  backup_path?: string;
  message: string;
  status: UpdaterStatusResult;
}

/** Parámetros de `updater.dismiss_whats_new`. */
export interface DismissWhatsNewParams {
  version: string;
  disable_future?: boolean;
}

/** Respuesta de `updater.dismiss_whats_new`. */
export interface DismissWhatsNewResult {
  ok: boolean;
  last_seen_version: string;
  show_whats_new: boolean;
}

/** Parámetros de `diagnostics.export_bundle`. */
export interface ExportDiagnosticsParams {
  sanitize_user_paths?: boolean;
}

/** Respuesta de `diagnostics.export_bundle`. */
export interface ExportDiagnosticsResult {
  zip_path: string;
  size_bytes: number;
  files_included: string[];
  sanitized: boolean;
}

/** Configuración raíz completa de `config.toml`. */
export interface MambaConfig {
  schema_version: number;
  video: VideoConfig;
  replay: ReplayConfig;
  audio: AudioConfig;
  hotkeys: HotkeysConfig;
  storage: StorageConfig;
  hud: HudConfig;
  watcher: WatcherConfig;
  updater: UpdaterConfig;
  onboarding_completed: boolean;
}

/** Lectura instantánea de un canal VU desde Shared Memory lock-free. */
export interface VuMeterSample {
  channel_id: string;
  rms_left: number;
  rms_right: number;
  peak_left: number;
  peak_right: number;
  clipped: boolean;
  active_pids: number;
}

/** Respuesta del comando `audio.vu_snapshot`. */
export interface VuSnapshotResult {
  sequence: number;
  shm_name: string;
  channels: VuMeterSample[];
}

/** Parámetros del comando `audio.test_monitor`. */
export interface TestMonitorParams {
  enabled: boolean;
  duration_secs?: number;
}

/** Respuesta del comando `audio.test_monitor`. */
export interface TestMonitorResult {
  active: boolean;
  remaining_secs: number;
  gain_reduction_db: number;
}

/** Perfil por juego almacenado en SQLite. */
export interface GameProfileItem {
  id: number;
  name: string;
  exe_pattern: string;
  video_codec: string;
  cqp_level: number;
  fivem_mode: FivemAudioMode;
  replay_duration_secs: number;
}

/** Resumen de uso de almacenamiento y cuota de Auto-Prune. */
export interface StorageUsageSummary {
  recordings_dir: string;
  used_bytes: number;
  quota_bytes: number;
  total_clips: number;
  protected_clips: number;
}

/** Respuesta del comando `config.get`. */
export interface GetConfigResult {
  config: MambaConfig;
  profiles: GameProfileItem[];
  storage_usage: StorageUsageSummary;
  data_dir: string;
}

/** Acción para gestionar perfiles por juego (`profiles.save`). */
export type SaveProfileAction = "upsert" | "delete";

/** Parámetros del comando `profiles.save`. */
export interface SaveProfileParams {
  action: SaveProfileAction;
  id?: number | null;
  name?: string;
  exe_pattern?: string;
  video_codec?: string;
  cqp_level?: number;
  fivem_mode?: FivemAudioMode;
  replay_duration_secs?: number;
}

/** Respuesta del comando `profiles.save`. */
export interface SaveProfileResult {
  profiles: GameProfileItem[];
  saved?: GameProfileItem;
}

/** Parámetros del comando `library.list_clips`. */
export interface ListClipsParams {
  filter?: string;
  game?: string;
  search?: string;
  sort?: string;
  limit?: number;
  offset?: number;
}

/** Marcador temporal asociado a un clip. */
export interface BookmarkItem {
  id: number;
  clip_id: number;
  timestamp_ms: number;
  label: string;
}

/** Pista de audio embebida dentro de un archivo `fMP4`. */
export interface ClipAudioTrackInfo {
  track_index: number;
  name: string;
  codec: string;
  enabled: boolean;
  is_master: boolean;
}

/** Envolvente de forma de onda normalizada (`0.0..=1.0`) por pista. */
export interface TrackWaveform {
  track_index: number;
  label: string;
  peaks: number[];
}

/** Parámetros del comando `library.get_clip_detail`. */
export interface GetClipDetailParams {
  clip_id: number;
  waveform_bins?: number;
}

/** Respuesta del comando `library.get_clip_detail`. */
export interface GetClipDetailResult {
  clip: ClipMeta;
  bookmarks: BookmarkItem[];
  audio_tracks: ClipAudioTrackInfo[];
  waveforms: TrackWaveform[];
  file_exists: boolean;
  waveforms_available: boolean;
}

/** Acciones permitidas en `library.update_clip`. */
export type ClipAction =
  | "toggle_favorite"
  | "delete"
  | "open_explorer"
  | "duplicate"
  | "add_bookmark";

/** Parámetros del comando `library.update_clip`. */
export interface UpdateClipParams {
  clip_id: number;
  action: ClipAction;
  timestamp_ms?: number;
  label?: string;
}

/** Respuesta del comando `library.update_clip`. */
export interface UpdateClipResult {
  ok: boolean;
  clip?: ClipMeta;
  bookmark?: BookmarkItem;
  message: string;
}

/** Parámetros del comando `library.run_prune`. */
export interface RunPruneParams {
  dry_run?: boolean;
}

/** Respuesta del comando `library.run_prune`. */
export interface RunPruneResult {
  pruned_count: number;
  freed_bytes: number;
  protected_skipped: number;
  storage_usage: StorageUsageSummary;
}

/** Modo de exportación en el Trimmer (`studio.export_clip`). */
export type ExportMode = "lossless" | "reencode" | "discord_target";

/** Ajuste de remix por pista de audio post-grabación. */
export interface TrackRemixGain {
  track_index: number;
  gain_db: number;
  muted: boolean;
}

/** Parámetros del comando `studio.export_clip`. */
export interface ExportClipParams {
  clip_id: number;
  in_ms: number;
  out_ms: number;
  mode: ExportMode;
  target_mb?: number;
  track_gains?: TrackRemixGain[];
  copy_clipboard: boolean;
}

/** Respuesta del comando `studio.export_clip`. */
export interface ExportClipResult {
  job_id: string;
  output_clip_id: number;
  output_path: string;
  mode: ExportMode;
  duration_ms: number;
  size_bytes: number;
  elapsed_ms: number;
  target_video_kbps?: number;
  copied_to_clipboard: boolean;
  audio_remixed: boolean;
}

/** Evento push de progreso de exportación (`event.export_progress`). */
export interface ExportProgressEvent {
  job_id: string;
  pct: number;
  speed_x: number;
  done: boolean;
  output_path?: string;
}

/** Parámetros del comando `studio.stitch_clips`. */
export interface StitchClipsParams {
  clip_ids: number[];
  output_title?: string;
  copy_clipboard?: boolean;
}

/** Respuesta del comando `studio.stitch_clips`. */
export interface StitchClipsResult {
  output_clip_id: number;
  output_path: string;
  clips_merged: number;
  duration_ms: number;
  size_bytes: number;
  elapsed_ms: number;
  copied_to_clipboard: boolean;
}

/** Parámetros del comando `studio.copy_to_clipboard`. */
export interface CopyClipboardParams {
  file_path: string;
}

/** Respuesta del comando `studio.copy_to_clipboard`. */
export interface CopyClipboardResult {
  copied: boolean;
  file_path: string;
}

/** Codifica la cabecera de 4 bytes little-endian del protocolo Named Pipe. */
export function encodeFrameHeader(payloadLen: number): Uint8Array {
  if (!Number.isInteger(payloadLen) || payloadLen <= 0 || payloadLen > IPC_MAX_FRAME_BYTES) {
    throw new Error(
      `Longitud de frame IPC inválida: ${payloadLen} bytes (rango permitido: 1..${IPC_MAX_FRAME_BYTES})`,
    );
  }
  const buffer = new ArrayBuffer(4);
  const view = new DataView(buffer);
  view.setUint32(0, payloadLen, true);
  return new Uint8Array(buffer);
}

/** Decodifica la cabecera de 4 bytes little-endian del protocolo Named Pipe. */
export function decodeFrameHeader(header: Uint8Array | readonly number[]): number {
  if (header.length !== 4) {
    throw new Error(`La cabecera IPC debe medir exactamente 4 bytes, recibidos ${header.length}`);
  }
  const b0 = header[0] ?? 0;
  const b1 = header[1] ?? 0;
  const b2 = header[2] ?? 0;
  const b3 = header[3] ?? 0;
  const len = (b0 | (b1 << 8) | (b2 << 16) | (b3 << 24)) >>> 0;
  if (len === 0 || len > IPC_MAX_FRAME_BYTES) {
    throw new Error(`Longitud de frame IPC fuera de rango: ${len}`);
  }
  return len;
}

/**
 * Calcula hash FNV-1a de 64 bits en hexadecimal minúsculo (16 dígitos),
 * idéntico a `mamba_common::ipc::fnv1a_hex_64`.
 */
export function fnv1aHex64(entrada: string): string {
  const OFFSET_BASIS = 0xcbf29ce484222325n;
  const PRIME = 0x00000100000001b3n;
  const MASK_64 = 0xffffffffffffffffn;

  const bytes = new TextEncoder().encode(entrada);
  let hash = OFFSET_BASIS;
  for (const byte of bytes) {
    hash ^= BigInt(byte);
    hash = (hash * PRIME) & MASK_64;
  }
  return hash.toString(16).padStart(16, "0");
}

/** Puente opcional inyectado únicamente en suites E2E (Playwright) o tests automatizados. */
export interface MambaTestBridge {
  ipcCall: (request: IpcRequest) => Promise<IpcResponse>;
  exitApp?: () => Promise<void>;
  windowAction?: (action: "minimize" | "toggle_maximize" | "close") => Promise<void>;
}

declare global {
  interface Window {
    __MAMBA_TEST_BRIDGE__?: MambaTestBridge;
  }
}

/** Detecta si la UI se está ejecutando dentro del runtime nativo Tauri v2. */
export function esEntornoTauri(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

/** Detecta si hay un puente E2E de prueba inyectado en `window`. */
export function tienePuentePruebas(): boolean {
  return typeof window !== "undefined" && window.__MAMBA_TEST_BRIDGE__ !== undefined;
}

let secuenciaIpc = 1;

/**
 * Envía un comando IPC tipado a `mamba-daemon` a través del comando puente Tauri `ipc_call`.
 */
export async function invocarDaemon<TResult>(
  method: IpcMethod,
  params: Record<string, unknown> = {},
): Promise<TResult> {
  const request: IpcRequest = {
    id: secuenciaIpc++,
    method,
    params,
  };

  let response: IpcResponse<TResult>;
  if (typeof window !== "undefined" && window.__MAMBA_TEST_BRIDGE__) {
    response = (await window.__MAMBA_TEST_BRIDGE__.ipcCall(request)) as IpcResponse<TResult>;
  } else if (esEntornoTauri()) {
    response = await invoke<IpcResponse<TResult>>("ipc_call", { request });
  } else {
    throw new Error(
      "Mamba Studio debe ejecutarse dentro de mamba-ui.exe (Tauri) para conectarse por Named Pipe con mamba-daemon.",
    );
  }

  if (!response.ok) {
    const detalle = response.error?.message ?? "Error desconocido devuelto por mamba-daemon";
    throw new Error(detalle);
  }
  if (response.result === undefined) {
    throw new Error(`El daemon respondió sin payload para '${method}'`);
  }
  return response.result;
}

/**
 * Cierra completamente el proceso `mamba-ui.exe` devolviendo el 100 % de RAM de WebView2.
 */
export async function cerrarProcesoUi(): Promise<void> {
  if (typeof window !== "undefined" && window.__MAMBA_TEST_BRIDGE__?.exitApp) {
    await window.__MAMBA_TEST_BRIDGE__.exitApp();
    return;
  }
  if (esEntornoTauri()) {
    await invoke<void>("exit_app");
  }
}
