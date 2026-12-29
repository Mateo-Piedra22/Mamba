//! Contratos IPC SSOT de Fase M4 (Studio UI, Biblioteca SQLite, Trimmer, Remix,
//! Compresor 1-Click Discord, Auto-Prune, Perfiles por Juego y Telemetría VU).
//!
//! Todos los tipos aquí definidos tienen espejo tipado 1:1 en `apps/mamba-ui/src/lib/ipc.ts`
//! y son validados automáticamente por `scripts/verificar-ipc.mjs`.

use serde::{Deserialize, Serialize};

use crate::config::MambaConfig;
use crate::ipc::{ClipMeta, FivemAudioMode};
use crate::types::{BitrateKbps, Decibels, Milliseconds};

/// Lectura instantánea de un canal VU desde el bloque Shared Memory lock-free.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VuMeterSample {
    /// Identificador estable del canal (ej. `"fivem"`, `"fivem-game"`, `"fivem-nui"`, `"mic"`, `"discord"`).
    pub channel_id: String,
    /// Nivel RMS canal izquierdo (`0.0..=1.0`).
    pub rms_left: f32,
    /// Nivel RMS canal derecho (`0.0..=1.0`).
    pub rms_right: f32,
    /// Nivel pico canal izquierdo (`0.0..=1.0`).
    pub peak_left: f32,
    /// Nivel pico canal derecho (`0.0..=1.0`).
    pub peak_right: f32,
    /// Indica saturación (`>= 0 dBFS`).
    pub clipped: bool,
    /// Cantidad de PIDs activos asociados al canal.
    pub active_pids: u32,
}

/// Respuesta de `audio.vu_snapshot` leída desde Shared Memory VU lock-free (`Ordering::Relaxed`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VuSnapshotResult {
    /// Secuencia monotónica del bloque Shared Memory VU.
    pub sequence: u64,
    /// Nombre del bloque Shared Memory mapeado por el daemon.
    pub shm_name: String,
    /// Muestras VU estéreo por canal activo.
    pub channels: Vec<VuMeterSample>,
}

/// Parámetros de `audio.test_monitor` para escuchar el micrófono calibrado con DSP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestMonitorParams {
    /// Activa (`true`) o detiene (`false`) la prueba de monitoreo.
    pub enabled: bool,
    /// Duración automática de la prueba en segundos (por defecto 5 s).
    #[serde(default = "default_monitor_duration_secs")]
    pub duration_secs: u8,
}

const fn default_monitor_duration_secs() -> u8 {
    5
}

/// Respuesta de `audio.test_monitor`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestMonitorResult {
    /// Indica si el monitoreo está activo tras el comando.
    pub active: bool,
    /// Segundos restantes de prueba automática.
    pub remaining_secs: u8,
    /// Reducción de ganancia estimada por RNNoise/Compresor en dB para vista previa.
    pub gain_reduction_db: f32,
}

/// Perfil por juego persistido en SQLite (`game_profiles`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameProfileItem {
    /// Identificador único en SQLite.
    pub id: i64,
    /// Nombre visible del perfil (ej. `"FiveM RP"`).
    pub name: String,
    /// Patrón de ejecutable (`FiveM_*GTAProcess.exe`, `cs2.exe`, etc.).
    pub exe_pattern: String,
    /// Codec preferido (`"h264"`, `"hevc"`, `"av1"`).
    pub video_codec: String,
    /// Nivel CQP objetivo (`14..=32`).
    pub cqp_level: u8,
    /// Modo de audio FiveM (`unified` o `pro_split`).
    pub fivem_mode: FivemAudioMode,
    /// Duración de Instant Replay en segundos (`15..=900`).
    pub replay_duration_secs: u32,
}

/// Resumen en tiempo real de uso de disco y cuota de Auto-Prune.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageUsageSummary {
    /// Carpeta efectiva donde se guardan clips y capturas.
    pub recordings_dir: String,
    /// Total de bytes ocupados por clips indexados en la biblioteca.
    pub used_bytes: u64,
    /// Cuota máxima configurada en bytes (`max_quota_gb * 10^9`).
    pub quota_bytes: u64,
    /// Cantidad total de clips indexados.
    pub total_clips: u32,
    /// Cantidad de clips marcados como favoritos (protegidos contra Auto-Prune).
    pub protected_clips: u32,
}

/// Respuesta de `config.get`: única fuente de verdad para Ajustes, Onboarding y Captura.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetConfigResult {
    /// Configuración vigente persistida en `config.toml`.
    pub config: MambaConfig,
    /// Perfiles por juego persistidos en SQLite.
    pub profiles: Vec<GameProfileItem>,
    /// Resumen de almacenamiento y cuota actual.
    pub storage_usage: StorageUsageSummary,
    /// Carpeta de datos local del daemon (`%LOCALAPPDATA%\Mamba` o portable).
    pub data_dir: String,
}

/// Acción permitida en `profiles.save`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SaveProfileAction {
    /// Crea un nuevo perfil o actualiza uno existente si incluye `id`.
    Upsert,
    /// Elimina un perfil existente por `id`.
    Delete,
}

/// Parámetros de `profiles.save`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveProfileParams {
    /// Operación solicitada (`upsert` o `delete`).
    pub action: SaveProfileAction,
    /// Identificador del perfil (obligatorio para `delete`, opcional para `upsert`).
    #[serde(default)]
    pub id: Option<i64>,
    /// Nombre visible del perfil.
    #[serde(default)]
    pub name: String,
    /// Patrón de ejecutable.
    #[serde(default)]
    pub exe_pattern: String,
    /// Codec preferido (`"h264"`, `"hevc"`, `"av1"`).
    #[serde(default = "default_codec_str")]
    pub video_codec: String,
    /// Nivel CQP (`14..=32`).
    #[serde(default = "default_cqp")]
    pub cqp_level: u8,
    /// Modo de audio FiveM.
    #[serde(default)]
    pub fivem_mode: FivemAudioMode,
    /// Duración de Instant Replay en segundos.
    #[serde(default = "default_replay_secs")]
    pub replay_duration_secs: u32,
}

fn default_codec_str() -> String {
    "h264".to_owned()
}

const fn default_cqp() -> u8 {
    20
}

const fn default_replay_secs() -> u32 {
    120
}

/// Respuesta de `profiles.save`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveProfileResult {
    /// Lista actualizada de todos los perfiles en SQLite.
    pub profiles: Vec<GameProfileItem>,
    /// Perfil afectado (presente en `upsert`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved: Option<GameProfileItem>,
}

/// Parámetros de consulta de `library.list_clips`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListClipsParams {
    /// Filtro rápido (`all`, `fivem`, `other`, `favorites`, `replay`, `recording`).
    #[serde(default)]
    pub filter: Option<String>,
    /// Nombre exacto de juego opcional.
    #[serde(default)]
    pub game: Option<String>,
    /// Texto de búsqueda libre sobre juego o nombre de archivo.
    #[serde(default)]
    pub search: Option<String>,
    /// Criterio de orden (`newest`, `oldest`, `largest`, `longest`).
    #[serde(default)]
    pub sort: Option<String>,
    /// Límite de ítems por página (máximo 500).
    #[serde(default)]
    pub limit: Option<u32>,
    /// Desplazamiento de paginación.
    #[serde(default)]
    pub offset: Option<u32>,
}

/// Marcador temporal de un clip serializado para el Trimmer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookmarkItem {
    /// Identificador único en SQLite.
    pub id: i64,
    /// Clip al que pertenece.
    pub clip_id: i64,
    /// Instante exacto desde el inicio del clip en milisegundos.
    pub timestamp_ms: Milliseconds,
    /// Etiqueta descriptiva en español (`es-AR`).
    pub label: String,
}

/// Información de una pista de audio embebida en un archivo `fMP4`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipAudioTrackInfo {
    /// Índice de pista Mamba (`1..=6`, donde `1` es Master Mix).
    pub track_index: u8,
    /// Etiqueta descriptiva leída del contenedor `hdlr` (ej. `"Track 1 — Master Mix"`).
    pub name: String,
    /// FourCC del codec (`"mp4a"` o `"Opus"`).
    pub codec: String,
    /// Indica si la pista está habilitada por defecto (`tkhd`).
    pub enabled: bool,
    /// Marca si es la pista Master Mix protegida.
    pub is_master: bool,
}

/// Envolvente de forma de onda normalizada (`0.0..=1.0`) para una pista de audio del Trimmer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackWaveform {
    /// Índice de pista Mamba (`1..=6`).
    pub track_index: u8,
    /// Etiqueta de la pista.
    pub label: String,
    /// Picos normalizados en el rango `0.0..=1.0`.
    pub peaks: Vec<f32>,
}

/// Parámetros de `library.get_clip_detail`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetClipDetailParams {
    /// Identificador único del clip en SQLite.
    pub clip_id: i64,
    /// Cantidad deseada de barras de waveform por pista (por defecto 96).
    #[serde(default = "default_waveform_bins")]
    pub waveform_bins: u16,
}

const fn default_waveform_bins() -> u16 {
    96
}

/// Respuesta de `library.get_clip_detail` con metadatos, bookmarks, pistas y waveforms.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GetClipDetailResult {
    /// Metadatos completos del clip.
    pub clip: ClipMeta,
    /// Marcadores temporales asociados ordenados cronológicamente.
    pub bookmarks: Vec<BookmarkItem>,
    /// Pistas de audio detectadas dentro del contenedor `fMP4`.
    pub audio_tracks: Vec<ClipAudioTrackInfo>,
    /// Formas de onda precalculadas por pista para el `<canvas>` del Trimmer.
    pub waveforms: Vec<TrackWaveform>,
    /// Indica si el archivo físico existe actualmente en disco.
    pub file_exists: bool,
    /// Indica si se pudieron extraer waveforms reales del archivo `fMP4` (sin fabricar picos sintéticos).
    pub waveforms_available: bool,
}

/// Acciones sobre un clip en la biblioteca (`library.update_clip`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipAction {
    /// Alterna el estado Favorito / Protegido contra Auto-Prune.
    ToggleFavorite,
    /// Elimina el clip de SQLite y del disco.
    Delete,
    /// Abre el Explorador de Windows seleccionando el archivo.
    OpenExplorer,
    /// Duplica el clip como una nueva entrada indexada.
    Duplicate,
    /// Inserta un marcador (Bookmark) en una marca temporal del clip.
    AddBookmark,
}

/// Parámetros de `library.update_clip`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateClipParams {
    /// Identificador del clip objetivo.
    pub clip_id: i64,
    /// Acción solicitada.
    pub action: ClipAction,
    /// Marca temporal opcional (requerida para `add_bookmark`).
    #[serde(default)]
    pub timestamp_ms: Option<Milliseconds>,
    /// Etiqueta opcional para `add_bookmark`.
    #[serde(default)]
    pub label: Option<String>,
}

/// Respuesta de `library.update_clip`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateClipResult {
    /// Confirma la ejecución de la acción.
    pub ok: bool,
    /// Clip actualizado (o duplicado); `None` si fue eliminado.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clip: Option<ClipMeta>,
    /// Marcador creado cuando `action == add_bookmark`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bookmark: Option<BookmarkItem>,
    /// Mensaje de confirmación legible en español (`es-AR`).
    pub message: String,
}

/// Parámetros de `library.run_prune`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunPruneParams {
    /// Si es `true`, solo simula y calcula cuántos clips/bytes se liberarían sin borrar.
    #[serde(default)]
    pub dry_run: bool,
}

/// Respuesta de `library.run_prune` (gestor Auto-Prune respetando favoritos).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunPruneResult {
    /// Cantidad de clips eliminados (o candidatos en `dry_run`).
    pub pruned_count: u32,
    /// Bytes liberados (o estimados en `dry_run`).
    pub freed_bytes: u64,
    /// Cantidad de clips protegidos (favoritos) que nunca se tocaron.
    pub protected_skipped: u32,
    /// Estado de cuota resultante tras la operación.
    pub storage_usage: StorageUsageSummary,
}

/// Modo de exportación en el Estudio Trimmer (`studio.export_clip`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportMode {
    /// Recorte sin pérdida por stream-copy alineado a keyframes (`< 0.5 s`).
    Lossless,
    /// Exportación frame-exact por GPU con remix de pistas de audio (`T2..T6 → T1`).
    Reencode,
    /// Compresor 1-Click para Discord (`8 / 10 / 25 / 50 / 100 MB`) con cálculo exacto de bitrate.
    DiscordTarget,
}

/// Ajuste de ganancia/muteo por pista para Remix de Audio Post-Grabación.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackRemixGain {
    /// Índice de pista Mamba (`1..=6`).
    pub track_index: u8,
    /// Ganancia relativa en decibeles (`-96.0..=+12.0 dB`).
    pub gain_db: Decibels,
    /// Silencia completamente la pista en el nuevo Master Mix.
    pub muted: bool,
}

/// Parámetros de `studio.export_clip`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportClipParams {
    /// Identificador del clip origen en SQLite.
    pub clip_id: i64,
    /// Marca de inicio del recorte en milisegundos.
    pub in_ms: Milliseconds,
    /// Marca de fin del recorte en milisegundos.
    pub out_ms: Milliseconds,
    /// Modo de exportación (`lossless`, `reencode`, `discord_target`).
    pub mode: ExportMode,
    /// Tamaño objetivo en MB para modo `discord_target` (`8`, `10`, `25`, `50`, `100`).
    #[serde(default)]
    pub target_mb: Option<f64>,
    /// Ganancias/muteos por pista para generar un nuevo Track 1 Master Mix.
    #[serde(default)]
    pub track_gains: Vec<TrackRemixGain>,
    /// Copia automáticamente el archivo resultante al portapapeles de Windows (`CF_HDROP`).
    #[serde(default)]
    pub copy_clipboard: bool,
}

/// Respuesta de `studio.export_clip`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportClipResult {
    /// Identificador único del trabajo de exportación.
    pub job_id: String,
    /// Identificador del nuevo clip indexado en SQLite.
    pub output_clip_id: i64,
    /// Ruta absoluta del archivo `.mp4` exportado.
    pub output_path: String,
    /// Modo efectivamente ejecutado.
    pub mode: ExportMode,
    /// Duración resultante en milisegundos.
    pub duration_ms: Milliseconds,
    /// Tamaño final en bytes del archivo exportado.
    pub size_bytes: u64,
    /// Tiempo real que tardó la exportación en milisegundos.
    pub elapsed_ms: u64,
    /// Bitrate objetivo de video calculado (presente en `discord_target`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_video_kbps: Option<BitrateKbps>,
    /// Indica si el archivo quedó copiado al portapapeles de Windows (`CF_HDROP`).
    pub copied_to_clipboard: bool,
    /// Indica si se regeneró Track 1 Master Mix con el remix de pistas.
    pub audio_remixed: bool,
}

/// Payload del evento push `event.export_progress`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportProgressEvent {
    /// Identificador del trabajo de exportación.
    pub job_id: String,
    /// Porcentaje de avance (`0.0..=100.0`).
    pub pct: f32,
    /// Velocidad relativa de procesamiento (ej. `42.5x`).
    pub speed_x: f32,
    /// Marca finalización del trabajo.
    pub done: bool,
    /// Ruta de salida cuando `done == true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_path: Option<String>,
}

/// Parámetros de `studio.stitch_clips` para unir 2 o más clips en secuencia.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StitchClipsParams {
    /// Identificadores de clips ordenados a concatenar (mínimo 2).
    pub clip_ids: Vec<i64>,
    /// Nombre opcional del juego/título para el clip resultante.
    #[serde(default)]
    pub output_title: Option<String>,
    /// Copia el clip unido al portapapeles (`CF_HDROP`) al terminar.
    #[serde(default)]
    pub copy_clipboard: bool,
}

/// Respuesta de `studio.stitch_clips`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StitchClipsResult {
    /// Identificador del nuevo clip unido en SQLite.
    pub output_clip_id: i64,
    /// Ruta absoluta del archivo `.mp4` resultante.
    pub output_path: String,
    /// Cantidad de clips concatenados.
    pub clips_merged: u32,
    /// Duración total exacta del clip unido en milisegundos.
    pub duration_ms: Milliseconds,
    /// Tamaño final en bytes.
    pub size_bytes: u64,
    /// Tiempo de unión en milisegundos.
    pub elapsed_ms: u64,
    /// Indica si se copió al portapapeles (`CF_HDROP`).
    pub copied_to_clipboard: bool,
}

/// Parámetros de `studio.copy_to_clipboard`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyClipboardParams {
    /// Ruta absoluta del archivo a colocar en `CF_HDROP`.
    pub file_path: String,
}

/// Respuesta de `studio.copy_to_clipboard`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyClipboardResult {
    /// Confirma la copia al portapapeles de Windows (`CF_HDROP`).
    pub copied: bool,
    /// Ruta colocada en el portapapeles.
    pub file_path: String,
}
