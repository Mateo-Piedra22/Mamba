//! Contratos IPC SSOT (`mamba-daemon` ↔ `mamba-ui`) sobre Windows Named Pipe.
//!
//! Framing en cable: `[u32 little-endian payload_len][payload JSON-UTF8]`.
//! Cualquier cambio en [`IpcMethod`] o [`IpcEventName`] exige actualizar el espejo
//! en `apps/mamba-ui/src/lib/ipc.ts` y `fixtures/vectores_paridad.json`
//! (verificado automáticamente por `scripts/verificar-ipc.mjs`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::audio::{AudioCaptureMode, AudioChannelConfig, AudioDspConfig, AudioSessionInfo};
use crate::config::VideoCodec;
use crate::constants::{IPC_MAX_FRAME_BYTES, IPC_PIPE_PREFIX, IPC_PROTOCOL_VERSION, VU_SHM_PREFIX};
use crate::error::MambaError;
use crate::media::{CaptureBackendKind, CaptureTarget, EncoderInfo};
pub use crate::studio_ipc::{
    BookmarkItem, ClipAction, ClipAudioTrackInfo, CopyClipboardParams, CopyClipboardResult,
    ExportClipParams, ExportClipResult, ExportMode, ExportProgressEvent, GameProfileItem,
    GetClipDetailParams, GetClipDetailResult, GetConfigResult, ListClipsParams, RunPruneParams,
    RunPruneResult, SaveProfileAction, SaveProfileParams, SaveProfileResult, StitchClipsParams,
    StitchClipsResult, StorageUsageSummary, TestMonitorParams, TestMonitorResult, TrackRemixGain,
    TrackWaveform, UpdateClipParams, UpdateClipResult, VuMeterSample, VuSnapshotResult,
};
use crate::types::{Decibels, Milliseconds, Pid};
pub use crate::updater_ipc::{
    ChangelogCategory, ChangelogItem, ChangelogSection, DismissWhatsNewParams,
    DismissWhatsNewResult, ExportDiagnosticsParams, ExportDiagnosticsResult, PlatformArtifact,
    ReleaseManifest, UpdaterCheckParams, UpdaterCheckResult, UpdaterDownloadParams,
    UpdaterDownloadResult, UpdaterInstallParams, UpdaterInstallResult, UpdaterPhase,
    UpdaterStatusResult,
};

/// Todos los comandos IPC soportados desde `mamba-ui` hacia `mamba-daemon`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IpcMethod {
    /// Verificación ligera de conectividad, versión de protocolo y latencia.
    #[serde(rename = "daemon.ping")]
    DaemonPing,
    /// Consulta completa del estado vivo del daemon y telemetría local.
    #[serde(rename = "daemon.status")]
    DaemonStatus,
    /// Lista monitores, ventanas capturables y encoders hardware disponibles.
    #[serde(rename = "capture.list_targets")]
    CaptureListTargets,
    /// Inicia una sesión de grabación completa.
    #[serde(rename = "capture.start_recording")]
    CaptureStartRecording,
    /// Detiene la grabación activa y devuelve metadatos del clip generado.
    #[serde(rename = "capture.stop_recording")]
    CaptureStopRecording,
    /// Guarda los últimos segundos del buffer circular de Instant Replay.
    #[serde(rename = "capture.save_replay")]
    CaptureSaveReplay,
    /// Activa o desactiva el modo Instant Replay armado.
    #[serde(rename = "capture.toggle_replay")]
    CaptureToggleReplay,
    /// Inserta un marcador (Bookmark) en la sesión actual.
    #[serde(rename = "capture.add_bookmark")]
    CaptureAddBookmark,
    /// Toma una captura de pantalla instantánea.
    #[serde(rename = "capture.screenshot")]
    CaptureScreenshot,
    /// Enumera sesiones de audio activas detectadas por WASAPI.
    #[serde(rename = "audio.list_sessions")]
    AudioListSessions,
    /// Ajusta volumen, muteo, enrutamiento de pistas y DSP de un canal.
    #[serde(rename = "audio.set_channel")]
    AudioSetChannel,
    /// Cambia el grupo inteligente de FiveM entre Unificado y Pro-Split.
    #[serde(rename = "audio.set_fivem_mode")]
    AudioSetFivemMode,
    /// Lee una fotografía atómica del bloque Shared Memory VU (60 Hz lock-free).
    #[serde(rename = "audio.vu_snapshot")]
    AudioVuSnapshot,
    /// Activa o detiene la prueba de monitoreo de micrófono (5 s) con DSP.
    #[serde(rename = "audio.test_monitor")]
    AudioTestMonitor,
    /// Enumera dispositivos de audio de salida y entrada de Windows (WASAPI).
    #[serde(rename = "audio.list_devices")]
    AudioListDevices,
    /// Elimina un canal del mezclador de audio.
    #[serde(rename = "audio.remove_channel")]
    AudioRemoveChannel,
    /// Obtiene la configuración vigente, perfiles de juego y cuota de disco.
    #[serde(rename = "config.get")]
    ConfigGet,
    /// Aplica un parche parcial de configuración sobre `config.toml`.
    #[serde(rename = "config.update")]
    ConfigUpdate,
    /// Crea, actualiza o elimina un perfil de juego en SQLite.
    #[serde(rename = "profiles.save")]
    ProfilesSave,
    /// Lista clips indexados en la base de datos SQLite local.
    #[serde(rename = "library.list_clips")]
    LibraryListClips,
    /// Obtiene detalle completo de un clip (bookmarks, pistas de audio y waveforms).
    #[serde(rename = "library.get_clip_detail")]
    LibraryGetClipDetail,
    /// Actualiza un clip (favorito, borrar, duplicar, bookmark o abrir en Explorador).
    #[serde(rename = "library.update_clip")]
    LibraryUpdateClip,
    /// Ejecuta Auto-Prune por cuota de GB o días respetando siempre los favoritos.
    #[serde(rename = "library.run_prune")]
    LibraryRunPrune,
    /// Inicia un trabajo de recorte o exportación (lossless, GPU o Discord target).
    #[serde(rename = "studio.export_clip")]
    StudioExportClip,
    /// Une 2 o más clips en un único archivo `fMP4` continuo.
    #[serde(rename = "studio.stitch_clips")]
    StudioStitchClips,
    /// Copia un archivo de clip al portapapeles de Windows (`CF_HDROP`).
    #[serde(rename = "studio.copy_to_clipboard")]
    StudioCopyToClipboard,
    /// Consulta el estado actual del actualizador, progreso de descarga e historial offline.
    #[serde(rename = "updater.status")]
    UpdaterStatus,
    /// Consulta GitHub Releases para verificar si existe una actualización.
    #[serde(rename = "updater.check")]
    UpdaterCheck,
    /// Descarga el instalador de la nueva versión y verifica SHA-256 + firma Ed25519.
    #[serde(rename = "updater.download")]
    UpdaterDownload,
    /// Programa la instalación de una actualización verificada con Ed25519.
    #[serde(rename = "updater.install")]
    UpdaterInstall,
    /// Marca el modal "Qué hay de nuevo" como visto para la versión indicada.
    #[serde(rename = "updater.dismiss_whats_new")]
    UpdaterDismissWhatsNew,
    /// Exporta un paquete de diagnóstico local `.zip` sanitizado listo para soporte.
    #[serde(rename = "diagnostics.export_bundle")]
    DiagnosticsExportBundle,
}

impl IpcMethod {
    /// Lista exhaustiva de nombres de métodos en cable (usada por tests de paridad y auditoría).
    pub const ALL_NAMES: &'static [&'static str] = &[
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
    ];

    /// Devuelve el nombre canónico en cable del método IPC.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DaemonPing => "daemon.ping",
            Self::DaemonStatus => "daemon.status",
            Self::CaptureListTargets => "capture.list_targets",
            Self::CaptureStartRecording => "capture.start_recording",
            Self::CaptureStopRecording => "capture.stop_recording",
            Self::CaptureSaveReplay => "capture.save_replay",
            Self::CaptureToggleReplay => "capture.toggle_replay",
            Self::CaptureAddBookmark => "capture.add_bookmark",
            Self::CaptureScreenshot => "capture.screenshot",
            Self::AudioListSessions => "audio.list_sessions",
            Self::AudioSetChannel => "audio.set_channel",
            Self::AudioSetFivemMode => "audio.set_fivem_mode",
            Self::AudioVuSnapshot => "audio.vu_snapshot",
            Self::AudioTestMonitor => "audio.test_monitor",
            Self::AudioListDevices => "audio.list_devices",
            Self::AudioRemoveChannel => "audio.remove_channel",
            Self::ConfigGet => "config.get",
            Self::ConfigUpdate => "config.update",
            Self::ProfilesSave => "profiles.save",
            Self::LibraryListClips => "library.list_clips",
            Self::LibraryGetClipDetail => "library.get_clip_detail",
            Self::LibraryUpdateClip => "library.update_clip",
            Self::LibraryRunPrune => "library.run_prune",
            Self::StudioExportClip => "studio.export_clip",
            Self::StudioStitchClips => "studio.stitch_clips",
            Self::StudioCopyToClipboard => "studio.copy_to_clipboard",
            Self::UpdaterStatus => "updater.status",
            Self::UpdaterCheck => "updater.check",
            Self::UpdaterDownload => "updater.download",
            Self::UpdaterInstall => "updater.install",
            Self::UpdaterDismissWhatsNew => "updater.dismiss_whats_new",
            Self::DiagnosticsExportBundle => "diagnostics.export_bundle",
        }
    }
}

/// Eventos unidireccionales empujados desde `mamba-daemon` hacia `mamba-ui`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IpcEventName {
    /// Cambio de estado de la máquina de estados del daemon.
    #[serde(rename = "event.state_changed")]
    StateChanged,
    /// Detección de juego activo y PIDs de FiveM.
    #[serde(rename = "event.game_detected")]
    GameDetected,
    /// Confirmación de un nuevo clip guardado en disco e indexado.
    #[serde(rename = "event.clip_saved")]
    ClipSaved,
    /// Progreso incremental de una exportación en curso.
    #[serde(rename = "event.export_progress")]
    ExportProgress,
    /// Cambio en las sesiones de audio del sistema.
    #[serde(rename = "event.audio_sessions_changed")]
    AudioSessionsChanged,
    /// Advertencia operativa (disco bajo, actualización lista, etc.).
    #[serde(rename = "event.warning")]
    Warning,
}

impl IpcEventName {
    /// Lista exhaustiva de nombres de eventos push en cable.
    pub const ALL_NAMES: &'static [&'static str] = &[
        "event.state_changed",
        "event.game_detected",
        "event.clip_saved",
        "event.export_progress",
        "event.audio_sessions_changed",
        "event.warning",
    ];
}

/// Estado operativo de la máquina de estados de `mamba-daemon`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DaemonMode {
    /// En espera en System Tray sin captura activa.
    #[default]
    Idle,
    /// Instant Replay armado y listo para volcar clips.
    ReplayArmed,
    /// Grabación de sesión completa en curso.
    Recording,
    /// Volcando un clip del buffer circular de Replay.
    Saving,
    /// Cerrando y finalizando fragmentos `fMP4` de la grabación.
    Finalizing,
}

/// Estado visual del ícono de Mamba en el System Tray (3 SVG oficiales).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TrayState {
    /// Gris plateado (`mamba-tray-idle.svg`).
    #[default]
    Idle,
    /// Esmeralda (`mamba-tray-replay.svg`).
    Replay,
    /// Punto carmesí (`mamba-tray-recording.svg`).
    Recording,
}

/// Modo de captura del grupo inteligente de FiveM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FivemAudioMode {
    /// Un solo fader combinado para `GTAProcess` + `ChromeBrowser`.
    Unified,
    /// Dos faders y pistas separadas (`Juego + Voz RP` y `NUI / Radios`).
    #[default]
    ProSplit,
}

/// Solicitud IPC correlacionada por `id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcRequest {
    /// Identificador único de correlación de la solicitud.
    pub id: u64,
    /// Método invocado sobre `mamba-daemon`.
    pub method: IpcMethod,
    /// Parámetros JSON del comando (`{}` si no requiere argumentos).
    #[serde(default = "valor_objeto_vacio")]
    pub params: Value,
}

/// Error estructurado devuelto dentro de una [`IpcResponse`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcErrorPayload {
    /// Código estable del error (`MAMBA_*`).
    pub code: String,
    /// Mensaje claro en español (`es-AR`) apto para mostrar en la interfaz.
    pub message: String,
}

/// Respuesta IPC correlacionada por `id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcResponse {
    /// Identificador de la solicitud original.
    pub id: u64,
    /// Indica si la operación concluyó con éxito.
    pub ok: bool,
    /// Resultado JSON en caso de éxito.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Error tipado en caso de fallo.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<IpcErrorPayload>,
}

impl IpcResponse {
    /// Construye una respuesta exitosa con payload JSON.
    #[must_use]
    pub fn exito(id: u64, result: Value) -> Self {
        Self {
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    /// Construye una respuesta de error a partir de un [`MambaError`].
    #[must_use]
    pub fn desde_error(id: u64, err: &MambaError) -> Self {
        Self {
            id,
            ok: false,
            result: None,
            error: Some(IpcErrorPayload {
                code: err.codigo().to_owned(),
                message: err.to_string(),
            }),
        }
    }
}

/// Evento push enviado desde `mamba-daemon` hacia clientes suscriptos.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcPushEvent {
    /// Nombre canónico del evento.
    pub event: IpcEventName,
    /// Carga útil del evento.
    pub payload: Value,
}

/// Marco de servidor transmitido por el Named Pipe: respuesta correlacionada o evento push.
///
/// En cable se serializa como JSON plano: una [`IpcResponse`] conserva exactamente su forma
/// histórica (`id`/`ok`/`result`/`error`) y un evento push viaja como `{"event": ..., "payload": ...}`.
/// El cliente debe leer marcos hasta recibir la respuesta con su `id`, reenviando los eventos.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ServerFrame {
    /// Respuesta a una solicitud previa del cliente.
    Response(IpcResponse),
    /// Evento push emitido por el daemon (estado, clip guardado, advertencia, etc.).
    Event(IpcPushEvent),
}

/// Respuesta del comando `daemon.ping`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PingResult {
    /// Marca constante `"pong"`.
    pub pong: bool,
    /// Versión del protocolo IPC.
    pub protocol_version: u32,
    /// Versión semántica de `mamba-daemon`.
    pub daemon_version: String,
    /// PID del proceso `mamba-daemon.exe`.
    pub daemon_pid: Pid,
    /// Tiempo de actividad en milisegundos desde el arranque del daemon.
    pub uptime_ms: Milliseconds,
}

/// Respuesta completa del comando `daemon.status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonStatus {
    /// Estado actual de la máquina de estados.
    pub mode: DaemonMode,
    /// Estado visual actual del ícono de System Tray.
    pub tray_state: TrayState,
    /// Juego detectado actualmente (si hay alguno).
    pub active_game: Option<String>,
    /// Encoder hardware seleccionado o detectado.
    pub encoder: String,
    /// Memoria RAM residente (Working Set) usada por `mamba-daemon.exe` (MB).
    pub ram_mb: f64,
    /// Memoria privada asignada (`PrivateUsage`) del proceso en MB.
    #[serde(default)]
    pub private_mb: f64,
    /// Uso promedio de CPU del daemon (%).
    pub cpu_pct: f64,
    /// Uso del bloque de codificación de la GPU (%), o `None` si no hay medición disponible.
    #[serde(default)]
    pub gpu_enc_pct: Option<f32>,
    /// Total de cuadros perdidos en la sesión activa.
    pub dropped_frames: u64,
    /// Segundos cargados actualmente en el buffer de Instant Replay.
    pub replay_fill_sec: u32,
    /// Espacio libre en disco (GB) donde se guardan los clips.
    pub disk_free_gb: f64,
    /// PID del proceso `mamba-daemon.exe`.
    pub daemon_pid: Pid,
    /// Ruta activa del Named Pipe IPC.
    pub pipe_name: String,
    /// Nombre del bloque Shared Memory VU activo.
    pub vu_shm_name: String,
    /// Tiempo de actividad del daemon en milisegundos.
    pub uptime_ms: Milliseconds,
    /// El ícono del System Tray está registrado y visible.
    #[serde(default)]
    pub tray_ok: bool,
    /// El servidor Named Pipe está escuchando y atendiendo clientes.
    #[serde(default)]
    pub ipc_ok: bool,
    /// El Game Watcher está activo y con reglas cargadas.
    #[serde(default)]
    pub watcher_ok: bool,
    /// La cápsula HUD está inicializada.
    #[serde(default)]
    pub hud_ok: bool,
    /// El Replay Ring está disponible cuando el modo lo requiere.
    #[serde(default)]
    pub replay_ring_ok: bool,
    /// Último error operativo relevante (si existe), en español.
    #[serde(default)]
    pub last_error: Option<String>,
    /// Salud de captura de audio vigente (hot-swap, Modo Exclusivo, descartes) con avisos.
    #[serde(default)]
    pub audio_health: AudioCaptureHealth,
}

/// Parámetros del comando `capture.start_recording`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartRecordingParams {
    /// Perfil de juego opcional asociado en SQLite.
    #[serde(default)]
    pub profile_id: Option<i64>,
    /// Antepone el buffer de Instant Replay al iniciar la grabación (Fase M3).
    #[serde(default)]
    pub prepend_replay: bool,
    /// Identificador del monitor o ventana obtenido con `capture.list_targets`.
    #[serde(default)]
    pub target_id: Option<String>,
    /// Etiqueta descriptiva del juego o ventana capturada.
    #[serde(default)]
    pub game_name: Option<String>,
    /// Override opcional del backend de captura (`wgc` o `dxgi_desktop_duplication`).
    #[serde(default)]
    pub backend: Option<CaptureBackendKind>,
    /// Override opcional del modo Stretched Fix 4:3 → 16:9 (FiveM PvP).
    #[serde(default)]
    pub stretch_4_3_to_16_9: Option<bool>,
    /// Override opcional del tone-mapping automático HDR → SDR.
    #[serde(default)]
    pub hdr_to_sdr: Option<bool>,
    /// Override opcional para incluir o ocultar el cursor.
    #[serde(default)]
    pub capture_cursor: Option<bool>,
    /// Override opcional del codec hardware (`h264`, `hevc`, `av1`).
    #[serde(default)]
    pub codec: Option<VideoCodec>,
    /// Override opcional de cuadros por segundo (`30..=240`).
    #[serde(default)]
    pub fps: Option<u32>,
}

/// Respuesta del comando `capture.start_recording`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartRecordingResult {
    /// Identificador único de la sesión de grabación activa.
    pub session_id: String,
    /// Ruta absoluta en disco del archivo `.mp4` (fMP4 crash-safe).
    pub file_path: String,
    /// Backend de captura seleccionado para la sesión.
    pub backend: CaptureBackendKind,
    /// Nombre del encoder hardware activo.
    pub encoder: String,
    /// Ancho de salida codificado en píxeles.
    pub width: u32,
    /// Alto de salida codificado en píxeles.
    pub height: u32,
    /// Cuadros por segundo objetivo.
    pub fps: u32,
}

/// Respuesta del comando `capture.stop_recording`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopRecordingResult {
    /// Identificador del clip indexado en SQLite.
    pub clip_id: i64,
    /// Ruta absoluta del archivo `.mp4` finalizado.
    pub file_path: String,
    /// Duración total exacta en milisegundos.
    pub duration_ms: Milliseconds,
    /// Tamaño final en bytes del archivo `fMP4`.
    pub bytes: u64,
    /// Total de cuadros codificados y escritos.
    pub frames_encoded: u64,
    /// Total de cuadros perdidos durante la sesión.
    pub dropped_frames: u64,
    /// Cantidad de fragmentos `moof`+`mdat` volcados de forma crash-safe.
    pub fragments_written: u64,
}

/// Respuesta del comando `capture.list_targets`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListCaptureTargetsResult {
    /// Monitores físicos disponibles para captura.
    pub monitors: Vec<CaptureTarget>,
    /// Ventanas visibles disponibles para captura (incluyendo FiveM/juegos).
    pub windows: Vec<CaptureTarget>,
    /// Encoders hardware detectados en el sistema (NVENC / AMF / QSV).
    pub encoders: Vec<EncoderInfo>,
}

/// Parámetros del comando `capture.toggle_replay`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToggleReplayParams {
    /// Estado deseado para Instant Replay (`true` = armado, `false` = en espera).
    pub enabled: bool,
}

/// Respuesta del comando `capture.toggle_replay`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToggleReplayResult {
    /// Estado resultante tras aplicar la transición FSM.
    pub enabled: bool,
    /// Estado actualizado del daemon.
    pub mode: DaemonMode,
    /// Estado actualizado del ícono de Tray.
    pub tray_state: TrayState,
}

/// Parámetros del comando `capture.save_replay`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveReplayParams {
    /// Ventana opcional a guardar en segundos (si se omite usa `config.replay.duration_secs`).
    #[serde(default)]
    pub duration_sec: Option<u32>,
    /// Etiqueta opcional del juego para el archivo y SQLite.
    #[serde(default)]
    pub game_name: Option<String>,
}

/// Respuesta del comando `capture.save_replay`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveReplayResult {
    /// Identificador del clip indexado en SQLite.
    pub clip_id: i64,
    /// Ruta absoluta del archivo `.mp4` volcado sin recodificar.
    pub file_path: String,
    /// Duración exacta del clip en milisegundos.
    pub duration_ms: Milliseconds,
    /// Tamaño final en bytes del archivo `.mp4`.
    pub bytes: u64,
    /// Tiempo real de volcado a disco en milisegundos.
    pub dump_elapsed_ms: u64,
    /// Cantidad de marcadores (Bookmarks) adjuntados al clip.
    pub bookmarks_attached: u32,
}

/// Parámetros del comando `capture.add_bookmark`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddBookmarkParams {
    /// Etiqueta descriptiva opcional (por defecto `"Marcador #N"`).
    #[serde(default)]
    pub label: Option<String>,
}

/// Respuesta del comando `capture.add_bookmark`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddBookmarkResult {
    /// Identificador secuencial del marcador (o ID en SQLite si ya fue persistido).
    pub bookmark_id: i64,
    /// Marca temporal exacta relativa al inicio de la sesión/ventana en milisegundos.
    pub timestamp_ms: Milliseconds,
    /// Etiqueta final asignada al marcador.
    pub label: String,
    /// Identificador del clip en SQLite cuando el marcador ya quedó vinculado a un clip guardado.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clip_id: Option<i64>,
}

/// Formato de salida soportado para capturas de pantalla instantáneas (`F11`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ScreenshotFormat {
    /// PNG lossless (por defecto).
    #[default]
    Png,
    /// WebP lossless (`VP8L`).
    Webp,
}

impl ScreenshotFormat {
    /// Extensión de archivo sin punto (`"png"` o `"webp"`).
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Webp => "webp",
        }
    }
}

/// Parámetros del comando `capture.screenshot`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenshotParams {
    /// Formato deseado (`"png"` o `"webp"`).
    #[serde(default)]
    pub format: ScreenshotFormat,
}

/// Respuesta del comando `capture.screenshot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenshotResult {
    /// Ruta absoluta de la imagen guardada en disco.
    pub file_path: String,
    /// Formato efectivamente codificado.
    pub format: ScreenshotFormat,
    /// Ancho de la imagen en píxeles.
    pub width: u32,
    /// Alto de la imagen en píxeles.
    pub height: u32,
    /// Tamaño del archivo generado en bytes.
    pub bytes: u64,
}

/// PIDs de la familia FiveM reportados en el evento `event.game_detected`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FivemDetectedPids {
    /// PID principal de `FiveM_*GTAProcess.exe` si está activo.
    pub game_pid: Option<Pid>,
    /// PIDs activos de `FiveM_*ChromeBrowser.exe` / NUI asociados.
    #[serde(default)]
    pub nui_pids: Vec<Pid>,
}

/// Payload del evento push `event.game_detected`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameDetectedEvent {
    /// Nombre del ejecutable detectado (ej. `FiveM_b3095_GTAProcess.exe`).
    pub exe: String,
    /// Título visible de la ventana o del juego.
    pub title: String,
    /// Nombre del perfil automático aplicado (si coincidió alguna regla).
    pub matched_profile: Option<String>,
    /// PIDs enlazados de FiveM (`GTAProcess` + `ChromeBrowser`).
    pub fivem_pids: FivemDetectedPids,
    /// Indica si la protección de privacidad en Alt-Tab tiene pausada la captura.
    #[serde(default)]
    pub privacy_paused: bool,
}

/// Payload del evento push `event.clip_saved`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipSavedEvent {
    /// Metadatos completos del clip indexado en SQLite.
    pub clip_meta: ClipMeta,
}

/// Payload del evento push `event.state_changed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateChangedEvent {
    /// Estado actual de la FSM del daemon.
    pub mode: DaemonMode,
    /// Estado visual proyectado en System Tray.
    pub tray_state: TrayState,
    /// Juego activo detectado (si hay alguno).
    pub active_game: Option<String>,
    /// Segundos cargados actualmente en el buffer de Instant Replay.
    pub replay_fill_sec: u32,
}

/// Payload del evento push `event.warning`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WarningEvent {
    /// Código estable de la advertencia (ej. `"RECORDING_RECOVERED"`, `"PRIVACY_PAUSED"`).
    pub code: String,
    /// Mensaje legible en español rioplatense (`es-AR`).
    pub message: String,
}

/// Códigos estables de las advertencias de salud de captura de audio (`CaptureHealth`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AudioHealthWarningCode {
    /// El endpoint de audio fue invalidado por un hot-swap (auriculares/parlante/micrófono).
    #[serde(rename = "audio_device_invalidated")]
    DeviceInvalidated,
    /// Otra aplicación bloqueó el dispositivo en Modo Exclusivo.
    #[serde(rename = "audio_exclusive_conflict")]
    ExclusiveConflict,
    /// Se contabilizaron errores transitorios en los capturadores WASAPI.
    #[serde(rename = "audio_capture_errors")]
    CaptureErrors,
    /// El ring SPSC descartó frames estéreo por saturación del consumidor.
    #[serde(rename = "audio_frames_dropped")]
    FramesDropped,
    /// Se detectaron discontinuidades temporales en el flujo WASAPI.
    #[serde(rename = "audio_discontinuities")]
    Discontinuities,
    /// La sesión de audio no pudo iniciar (encoders o capturadores).
    #[serde(rename = "audio_session_start_failed")]
    SessionStartFailed,
}

impl AudioHealthWarningCode {
    /// Lista exhaustiva de códigos en cable, en el mismo orden que el enum.
    pub const ALL_CODES: &'static [&'static str] = &[
        "audio_device_invalidated",
        "audio_exclusive_conflict",
        "audio_capture_errors",
        "audio_frames_dropped",
        "audio_discontinuities",
        "audio_session_start_failed",
    ];

    /// Devuelve el código canónico en cable de la advertencia.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DeviceInvalidated => "audio_device_invalidated",
            Self::ExclusiveConflict => "audio_exclusive_conflict",
            Self::CaptureErrors => "audio_capture_errors",
            Self::FramesDropped => "audio_frames_dropped",
            Self::Discontinuities => "audio_discontinuities",
            Self::SessionStartFailed => "audio_session_start_failed",
        }
    }
}

/// Aviso de salud de captura de audio listo para mostrar como aviso no intrusivo en la UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioCaptureWarning {
    /// Código estable de la advertencia.
    pub code: AudioHealthWarningCode,
    /// Mensaje legible en español rioplatense (`es-AR`) con la acción sugerida incluida.
    pub message: String,
}

/// Instantánea de salud de captura de audio con contadores y avisos accionables.
///
/// Un valor `Default` representa una captura sana (sin sesión activa y sin incidencias).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AudioCaptureHealth {
    /// Hay una sesión de grabación de audio en curso.
    #[serde(default)]
    pub session_active: bool,
    /// La última sesión de audio no pudo iniciar o terminó con error de arranque.
    #[serde(default)]
    pub session_failed: bool,
    /// El endpoint fue invalidado por hot-swap y WASAPI reinicializó el capturador.
    #[serde(default)]
    pub device_invalidated: bool,
    /// Se detectó un conflicto de Modo Exclusivo en algún dispositivo de audio.
    #[serde(default)]
    pub exclusive_conflict: bool,
    /// Errores transitorios acumulados en los capturadores (máximo entre capturadores activos).
    #[serde(default)]
    pub capture_errors: u64,
    /// Frames estéreo descartados por ring SPSC lleno.
    #[serde(default)]
    pub frames_dropped: u64,
    /// Paquetes WASAPI con discontinuidad temporal.
    #[serde(default)]
    pub discontinuities: u64,
    /// Avisos accionables derivados de los contadores (vacío si la captura está sana).
    #[serde(default)]
    pub warnings: Vec<AudioCaptureWarning>,
}

impl AudioCaptureHealth {
    /// Indica si la captura registró alguna incidencia o aviso que mostrar al usuario.
    #[must_use]
    pub fn hay_incidencias(&self) -> bool {
        self.session_failed
            || self.device_invalidated
            || self.exclusive_conflict
            || self.capture_errors > 0
            || self.frames_dropped > 0
            || self.discontinuities > 0
            || !self.warnings.is_empty()
    }
}

/// Respuesta del comando `audio.list_sessions`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListAudioSessionsResult {
    /// Sesiones de audio activas enumeradas por WASAPI con su familia y estado en vivo.
    pub sessions: Vec<AudioSessionInfo>,
    /// Modo actual del grupo inteligente FiveM (`unified` o `pro_split`).
    pub fivem_mode: FivemAudioMode,
    /// Indica si el sistema soporta WASAPI Process Loopback (Windows 10 Build 20348+ / Win11).
    pub process_loopback_supported: bool,
    /// Estado actual de los canales configurados en el mezclador.
    pub channels: Vec<AudioChannelConfig>,
    /// Avisos no intrusivos (ej. degradación en Windows antiguo o conflicto Exclusive Mode).
    #[serde(default)]
    pub warnings: Vec<String>,
    /// Salud de captura de audio (hot-swap, Modo Exclusivo, descartes) y avisos accionables.
    #[serde(default)]
    pub health: AudioCaptureHealth,
}

/// Parámetros del comando `audio.set_channel`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetAudioChannelParams {
    /// Identificador del canal a configurar (ej. `"fivem"`, `"fivem-game"`, `"fivem-nui"`, `"mic"`, `"discord"`).
    pub channel_id: String,
    /// Nombre visible opcional (requerido al crear un canal personalizado nuevo).
    #[serde(default)]
    pub display_name: Option<String>,
    /// Ganancia del canal en decibeles (`-96.0..=+12.0 dB`).
    pub volume_db: Decibels,
    /// Silencia el canal en todas sus pistas.
    pub muted: bool,
    /// Pistas asignadas (`1..=6`).
    pub tracks: Vec<u8>,
    /// Modo de captura opcional (por defecto preserva el modo actual del canal).
    #[serde(default)]
    pub mode: Option<AudioCaptureMode>,
    /// Configuración DSP opcional (aplicable al micrófono).
    #[serde(default)]
    pub dsp: Option<AudioDspConfig>,
    /// Ejecutable/proceso vinculado al canal (cadena vacía desvincula).
    #[serde(default)]
    pub source_exe: Option<String>,
    /// Identificador de endpoint WASAPI vinculado (cadena vacía desvincula).
    #[serde(default)]
    pub device_id: Option<String>,
}

/// Información de un dispositivo de audio enumerado por WASAPI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    /// Identificador único del endpoint (`{0.0.0.00000000}.{...}`).
    pub id: String,
    /// Nombre legible del dispositivo (ej. `USB Gaming Headset`).
    pub name: String,
    /// Indica si es el endpoint predeterminado actual para su dirección.
    #[serde(default)]
    pub is_default: bool,
}

/// Respuesta de `audio.list_devices`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDevicesResult {
    /// Dispositivos de salida (render) activos.
    pub outputs: Vec<AudioDeviceInfo>,
    /// Dispositivos de entrada (micrófonos) activos.
    pub inputs: Vec<AudioDeviceInfo>,
}

/// Parámetros de `audio.remove_channel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveChannelParams {
    /// Identificador del canal a eliminar.
    pub channel_id: String,
}

/// Respuesta de `audio.remove_channel`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoveChannelResult {
    /// Confirma que el canal fue eliminado.
    pub ok: bool,
    /// Canales restantes del mezclador.
    pub channels: Vec<AudioChannelConfig>,
}

/// Respuesta del comando `audio.set_channel`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetAudioChannelResult {
    /// Confirma que el ajuste fue aplicado al motor de audio.
    pub ok: bool,
    /// Estado consolidado del canal tras aplicar los cambios.
    pub channel: AudioChannelConfig,
}

/// Parámetros del comando `audio.set_fivem_mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetFivemModeParams {
    /// Modo deseado del grupo inteligente FiveM.
    pub mode: FivemAudioMode,
}

/// Respuesta del comando `audio.set_fivem_mode`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetFivemModeResult {
    /// Confirma que el modo fue aplicado y persistido en `config.toml`.
    pub ok: bool,
    /// Modo activo resultante (`unified` o `pro_split`).
    pub mode: FivemAudioMode,
    /// Canales actualizados tras el cambio de modo.
    pub channels: Vec<AudioChannelConfig>,
}

/// Metadatos de un clip indexado en SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipMeta {
    /// Identificador único del clip en SQLite.
    pub id: i64,
    /// Identificador del perfil de juego asociado (si existe).
    pub profile_id: Option<i64>,
    /// Nombre visible del juego (ej. `FiveM`).
    pub game_name: String,
    /// Ruta absoluta del archivo `.mp4`/`.mkv`.
    pub file_path: String,
    /// Tipo de captura (`replay` o `recording`).
    pub capture_kind: String,
    /// Duración exacta en milisegundos.
    pub duration_ms: Milliseconds,
    /// Tamaño del archivo en bytes.
    pub size_bytes: u64,
    /// Marca si está protegido contra Auto-Prune.
    pub is_favorite: bool,
    /// Marca temporal ISO-8601 UTC de creación.
    pub created_at: String,
    /// Ancho del clip en píxeles.
    #[serde(default = "default_clip_width")]
    pub width: u32,
    /// Alto del clip en píxeles.
    #[serde(default = "default_clip_height")]
    pub height: u32,
    /// Cuadros por segundo del clip.
    #[serde(default = "default_clip_fps")]
    pub fps: u32,
    /// Codec de video del clip (`"h264"`, `"hevc"`, `"av1"`).
    #[serde(default = "default_clip_codec")]
    pub codec: String,
    /// Ruta local al thumbnail generado en disco (si existe).
    #[serde(default)]
    pub thumbnail_path: Option<String>,
    /// Miniatura ligera codificada en Data URL (PNG/SVG) lista para renderizado instantáneo.
    #[serde(default)]
    pub thumbnail_data_url: Option<String>,
    /// Cantidad total de marcadores (Bookmarks) vinculados al clip.
    #[serde(default)]
    pub bookmark_count: u32,
    /// Cantidad de pistas de audio embebidas (`1..=6`).
    #[serde(default = "default_clip_tracks")]
    pub audio_tracks_count: u8,
}

const fn default_clip_width() -> u32 {
    1920
}

const fn default_clip_height() -> u32 {
    1080
}

const fn default_clip_fps() -> u32 {
    60
}

fn default_clip_codec() -> String {
    "h264".to_owned()
}

const fn default_clip_tracks() -> u8 {
    1
}

/// Respuesta del comando `library.list_clips`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListClipsResult {
    /// Clips encontrados para el filtro y paginación solicitados.
    pub items: Vec<ClipMeta>,
    /// Total de registros coincidentes.
    pub total: u32,
    /// Total de bytes ocupados por la biblioteca completa.
    #[serde(default)]
    pub quota_used_bytes: u64,
    /// Cuota máxima configurada en bytes (`max_quota_gb * 10^9`).
    #[serde(default)]
    pub quota_max_bytes: u64,
    /// Juegos distintos disponibles para filtros rápidos.
    #[serde(default)]
    pub games: Vec<String>,
}

/// Información de sesión activa escrita por `mamba-daemon` en `mamba.lock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonSessionInfo {
    /// PID del daemon activo.
    pub pid: Pid,
    /// Versión del protocolo IPC.
    pub protocol_version: u32,
    /// Nombre exacto del Named Pipe (`\\.\pipe\mamba-control-v1-<SID_HASH>`).
    pub pipe_name: String,
    /// Nombre exacto del bloque de memoria compartida VU.
    pub vu_shm_name: String,
}

impl DaemonSessionInfo {
    /// Valida que los nombres de IPC publicados respeten los prefijos oficiales de protocolo.
    pub fn validar(&self) -> Result<(), MambaError> {
        if self.protocol_version != IPC_PROTOCOL_VERSION {
            return Err(MambaError::Ipc {
                detalle: format!(
                    "versión de protocolo IPC incompatible: esperada {IPC_PROTOCOL_VERSION}, encontrada {}",
                    self.protocol_version
                ),
            });
        }
        if !self.pipe_name.starts_with(IPC_PIPE_PREFIX) {
            return Err(MambaError::Ipc {
                detalle: "la ruta del Named Pipe no coincide con el prefijo oficial de Mamba"
                    .to_owned(),
            });
        }
        if !self.vu_shm_name.starts_with(VU_SHM_PREFIX) {
            return Err(MambaError::Ipc {
                detalle: "el nombre de memoria compartida VU no coincide con el prefijo oficial"
                    .to_owned(),
            });
        }
        Ok(())
    }
}

/// Construye el nombre canónico del Named Pipe para un hash de SID de usuario.
#[must_use]
pub fn pipe_name_para_sid_hash(sid_hash: &str) -> String {
    format!("{IPC_PIPE_PREFIX}{sid_hash}")
}

/// Construye el nombre canónico del bloque Shared Memory VU para un hash de SID de usuario.
#[must_use]
pub fn vu_shm_name_para_sid_hash(sid_hash: &str) -> String {
    format!("{VU_SHM_PREFIX}{sid_hash}")
}

/// Calcula un hash FNV-1a de 64 bits en hexadecimal minúsculo (16 dígitos) para derivar `<SID_HASH>`.
#[must_use]
pub fn fnv1a_hex_64(entrada: &str) -> String {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut hash = OFFSET_BASIS;
    for byte in entrada.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:016x}")
}

/// Codifica un payload binario con prefijo de longitud `u32` little-endian.
pub fn encode_frame(payload: &[u8]) -> Result<Vec<u8>, MambaError> {
    if payload.len() > IPC_MAX_FRAME_BYTES {
        return Err(MambaError::Ipc {
            detalle: format!(
                "el frame IPC de {} bytes excede el máximo permitido de {IPC_MAX_FRAME_BYTES} bytes",
                payload.len()
            ),
        });
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| MambaError::Ipc {
        detalle: "longitud de frame IPC fuera de rango u32".to_owned(),
    })?;
    let mut framed = Vec::with_capacity(4 + payload.len());
    framed.extend_from_slice(&len_u32.to_le_bytes());
    framed.extend_from_slice(payload);
    Ok(framed)
}

/// Decodifica la cabecera de longitud de 4 bytes little-endian validando el límite máximo.
pub fn decode_frame_header(header: [u8; 4]) -> Result<usize, MambaError> {
    let len = u32::from_le_bytes(header) as usize;
    if len == 0 || len > IPC_MAX_FRAME_BYTES {
        return Err(MambaError::Ipc {
            detalle: format!(
                "longitud de frame IPC inválida: {len} bytes (rango permitido: 1..={IPC_MAX_FRAME_BYTES})"
            ),
        });
    }
    Ok(len)
}

fn valor_objeto_vacio() -> Value {
    Value::Object(serde_json::Map::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_ipc_codifica_y_decodifica_header_le() {
        let payload = br#"{"id":1,"method":"daemon.ping","params":{}}"#;
        let frame = encode_frame(payload);
        assert!(frame.is_ok());
        if let Ok(bytes) = frame {
            let header = [bytes[0], bytes[1], bytes[2], bytes[3]];
            let decoded = decode_frame_header(header);
            assert_eq!(decoded.ok(), Some(payload.len()));
            assert_eq!(&bytes[4..], payload);
        }
    }

    #[test]
    fn rechaza_header_vacio_o_excedido() {
        assert!(decode_frame_header([0, 0, 0, 0]).is_err());
        let demasiado = u32::try_from(IPC_MAX_FRAME_BYTES + 1).unwrap_or(u32::MAX);
        assert!(decode_frame_header(demasiado.to_le_bytes()).is_err());
    }

    #[test]
    fn codigos_de_salud_audio_mapean_serde_y_all_codes() {
        let variantes = [
            AudioHealthWarningCode::DeviceInvalidated,
            AudioHealthWarningCode::ExclusiveConflict,
            AudioHealthWarningCode::CaptureErrors,
            AudioHealthWarningCode::FramesDropped,
            AudioHealthWarningCode::Discontinuities,
            AudioHealthWarningCode::SessionStartFailed,
        ];
        assert_eq!(variantes.len(), AudioHealthWarningCode::ALL_CODES.len());
        for (indice, variante) in variantes.iter().enumerate() {
            assert_eq!(variante.as_str(), AudioHealthWarningCode::ALL_CODES[indice]);
            let serializado = serde_json::to_value(variante).unwrap_or(Value::Null);
            assert_eq!(serializado, Value::String(variante.as_str().to_owned()));
            let parseado = serde_json::from_str::<AudioHealthWarningCode>(&format!(
                "\"{}\"",
                variante.as_str()
            ));
            assert_eq!(parseado.ok(), Some(*variante));
        }
    }

    #[test]
    fn salud_captura_default_es_sana_y_tolera_json_legacy() {
        let sana = AudioCaptureHealth::default();
        assert!(!sana.hay_incidencias());
        assert!(sana.warnings.is_empty());
        assert!(!sana.session_active);

        let desde_vacio = serde_json::from_str::<AudioCaptureHealth>("{}");
        assert_eq!(desde_vacio.ok(), Some(sana.clone()));

        // Un ListAudioSessionsResult de una versión previa (sin `health`) sigue deserializando.
        let legacy = r#"{"sessions":[],"fivem_mode":"pro_split",
            "process_loopback_supported":true,"channels":[]}"#;
        let resultado = serde_json::from_str::<ListAudioSessionsResult>(legacy);
        assert!(resultado.is_ok());
        if let Ok(res) = resultado {
            assert_eq!(res.health, sana);
        }

        let aviso = AudioCaptureWarning {
            code: AudioHealthWarningCode::ExclusiveConflict,
            message: "Otra aplicación está usando el dispositivo en Modo Exclusivo.".to_owned(),
        };
        let serializado = serde_json::to_value(&aviso).unwrap_or(Value::Null);
        assert_eq!(
            serializado.get("code"),
            Some(&Value::String("audio_exclusive_conflict".to_owned()))
        );

        let con_incidencia = AudioCaptureHealth {
            exclusive_conflict: true,
            warnings: vec![aviso],
            ..AudioCaptureHealth::default()
        };
        assert!(con_incidencia.hay_incidencias());
        let payload = serde_json::to_value(ListAudioSessionsResult {
            sessions: Vec::new(),
            fivem_mode: FivemAudioMode::ProSplit,
            process_loopback_supported: true,
            channels: Vec::new(),
            warnings: Vec::new(),
            health: con_incidencia.clone(),
        })
        .unwrap_or(Value::Null);
        assert_eq!(
            payload.pointer("/health/exclusive_conflict"),
            Some(&Value::Bool(true))
        );
        assert_eq!(
            payload.pointer("/health/warnings/0/code"),
            Some(&Value::String("audio_exclusive_conflict".to_owned()))
        );
    }
}
