/**
 * Contratos IPC TypeScript espejo de `crates/mamba-common/src/ipc.rs` (SSOT).
 *
 * Cualquier método o evento declarado aquí es validado automáticamente contra
 * Rust y `fixtures/vectores_paridad.json` por `scripts/verificar-ipc.mjs`.
 */

import { invoke } from "@tauri-apps/api/core";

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
  "config.update",
  "library.list_clips",
  "studio.export_clip",
  "updater.check",
  "updater.install",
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
  cpu_pct: number;
  gpu_enc_pct: number;
  dropped_frames: number;
  replay_fill_sec: number;
  disk_free_gb: number;
  daemon_pid: number;
  pipe_name: string;
  vu_shm_name: string;
  uptime_ms: number;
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
}

/** Respuesta del comando `audio.list_sessions`. */
export interface ListAudioSessionsResult {
  sessions: AudioSessionInfo[];
  fivem_mode: FivemAudioMode;
  process_loopback_supported: boolean;
  channels: AudioChannelConfig[];
  warnings: string[];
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

/** Detecta si la UI se está ejecutando dentro del runtime nativo Tauri v2. */
export function esEntornoTauri(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

let secuenciaIpc = 1;

/**
 * Envía un comando IPC tipado a `mamba-daemon` a través del comando puente Tauri `ipc_call`.
 */
export async function invocarDaemon<TResult>(
  method: IpcMethod,
  params: Record<string, unknown> = {},
): Promise<TResult> {
  if (!esEntornoTauri()) {
    throw new Error(
      "Mamba Studio debe ejecutarse dentro de mamba-ui.exe (Tauri) para conectarse por Named Pipe con mamba-daemon.",
    );
  }

  const request: IpcRequest = {
    id: secuenciaIpc++,
    method,
    params,
  };

  const response = await invoke<IpcResponse<TResult>>("ipc_call", { request });
  if (!response.ok) {
    const detalle = response.error?.message ?? "Error desconocido devuelto por mamba-daemon";
    throw new Error(detalle);
  }
  if (response.result === undefined) {
    throw new Error(`El daemon respondió sin payload para '${method}'`);
  }
  return response.result;
}
