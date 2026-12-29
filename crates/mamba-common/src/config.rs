//! Esquema versionado de `config.toml` (Única Fuente de Verdad de configuración).
//!
//! `mamba-daemon` es el único propietario autorizado a escribir este archivo en disco.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::audio::AudioCodec;
use crate::constants::CONFIG_SCHEMA_VERSION;
use crate::error::MambaError;
use crate::ipc::FivemAudioMode;
use crate::media::{DEFAULT_GOP_SECS, es_fps_soportado};
use crate::types::BitrateKbps;

/// Codec de video preferido para la codificación por hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    /// H.264 / AVC (máxima compatibilidad con Discord y editores).
    #[default]
    H264,
    /// HEVC / H.265 (mejor relación calidad/peso).
    Hevc,
    /// AV1 (disponible en RTX 40+, RX 7000+, Intel Arc).
    Av1,
}

/// Modo de control de tasa del encoder hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RateControlMode {
    /// Calidad constante basada en cuantización (recomendado para juegos).
    #[default]
    Cqp,
    /// Bitrate variable con techo configurado.
    Vbr,
    /// Bitrate constante.
    Cbr,
}

/// Modo de almacenamiento del buffer circular de Instant Replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReplayStorageMode {
    /// Ring buffer en memoria RAM (cero escrituras en SSD mientras jugás).
    #[default]
    Ram,
    /// Ring buffer híbrido en disco NVMe/SSD (mínimo consumo de RAM).
    Disk,
}

/// Canal de actualizaciones de Mamba.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UpdateChannel {
    /// Versiones estables verificadas.
    #[default]
    Stable,
    /// Pre-releases experimentales opt-in.
    Beta,
}

/// Preferencia de comportamiento del actualizador automático.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UpdateMode {
    /// Descarga automáticamente en segundo plano e instala al cerrar / terminar grabación.
    Auto,
    /// Solo notifica cuando hay nueva versión; el usuario decide cuándo descargar.
    #[default]
    Notify,
    /// Cero peticiones de red en segundo plano; solo consulta cuando el usuario hace click.
    Manual,
}

/// Configuración de captura y codificación de video.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoConfig {
    /// Ancho de salida en píxeles.
    pub width: u32,
    /// Alto de salida en píxeles.
    pub height: u32,
    /// Cuadros por segundo objetivo.
    pub fps: u32,
    /// Codec de video por hardware.
    pub codec: VideoCodec,
    /// Control de tasa (CQP / VBR / CBR).
    pub rate_control: RateControlMode,
    /// Nivel de cuantización CQP (`14..=32`, menor = mayor calidad).
    pub cqp_level: u8,
    /// Bitrate objetivo en kbps (usado en VBR/CBR y estimaciones).
    pub bitrate_kbps: BitrateKbps,
    /// Intervalo de Keyframe IDR / GOP en segundos (por defecto 2 s, alineado a fMP4).
    #[serde(default = "default_gop_secs")]
    pub gop_secs: u32,
    /// Estira automáticamente resoluciones 4:3 de FiveM PvP a 16:9 en GPU.
    pub stretch_4_3_to_16_9: bool,
    /// Aplica tone-mapping HDR→SDR automático en GPU.
    pub hdr_to_sdr: bool,
    /// Incluye el cursor del mouse en la captura.
    pub capture_cursor: bool,
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 60,
            codec: VideoCodec::H264,
            rate_control: RateControlMode::Cqp,
            cqp_level: 20,
            bitrate_kbps: BitrateKbps(20_000),
            gop_secs: DEFAULT_GOP_SECS,
            stretch_4_3_to_16_9: false,
            hdr_to_sdr: true,
            capture_cursor: true,
        }
    }
}

const fn default_gop_secs() -> u32 {
    DEFAULT_GOP_SECS
}

/// Configuración del motor de Instant Replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayConfig {
    /// Activa Instant Replay al iniciar el daemon.
    pub enabled_on_startup: bool,
    /// Duración del buffer circular en segundos (`15..=900`).
    pub duration_secs: u32,
    /// Almacenamiento del ring buffer (`ram` o `disk`).
    pub storage_mode: ReplayStorageMode,
    /// Antepone el buffer de Replay al iniciar una grabación completa (`Alt+F9`).
    pub prepend_on_record: bool,
}

impl Default for ReplayConfig {
    fn default() -> Self {
        Self {
            enabled_on_startup: false,
            duration_secs: 120,
            storage_mode: ReplayStorageMode::Ram,
            prepend_on_record: true,
        }
    }
}

/// Configuración general de audio y perfil FiveM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioConfig {
    /// Modo del grupo inteligente de FiveM (`unified` o `pro_split`).
    pub fivem_mode: FivemAudioMode,
    /// Codec de audio para pistas del contenedor `fMP4` (`aac_lc` u `opus`).
    #[serde(default)]
    pub codec: AudioCodec,
    /// Bitrate por pista de audio AAC/Opus en kbps.
    pub track_bitrate_kbps: BitrateKbps,
    /// Cantidad de pistas activas (`1..=6`, Track 1 siempre es Master Mix).
    pub active_tracks: u8,
    /// Habilita supresión de ruido RNNoise en el micrófono.
    pub mic_rnnoise_enabled: bool,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            fivem_mode: FivemAudioMode::ProSplit,
            codec: AudioCodec::AacLc,
            track_bitrate_kbps: BitrateKbps(192),
            active_tracks: 4,
            mic_rnnoise_enabled: true,
        }
    }
}

/// Esquina de pantalla donde se posiciona la cápsula HUD.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum HudCorner {
    /// Esquina superior izquierda.
    TopLeft,
    /// Esquina superior derecha (valor por defecto).
    #[default]
    TopRight,
    /// Esquina inferior izquierda.
    BottomLeft,
    /// Esquina inferior derecha.
    BottomRight,
}

/// Escala visual de la cápsula HUD cero-hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum HudScale {
    /// Compacta (`S`).
    Small,
    /// Estándar (`M`, por defecto).
    #[default]
    Medium,
    /// Grande (`L`).
    Large,
}

/// Atajos de teclado y mouse globales predeterminados.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeysConfig {
    /// Atajo para guardar Instant Replay.
    pub save_replay: String,
    /// Atajo para iniciar o detener grabación completa.
    pub toggle_recording: String,
    /// Atajo para insertar un marcador (Bookmark).
    pub add_bookmark: String,
    /// Atajo para tomar una captura de pantalla.
    pub screenshot: String,
    /// Atajo para abrir Mamba Studio UI.
    pub open_studio: String,
    /// Tecla o botón de mouse opcional para sincronizar Push-to-Talk (ej. `"Mouse4"`, `"N"`).
    #[serde(default)]
    pub push_to_talk: Option<String>,
}

impl Default for HotkeysConfig {
    fn default() -> Self {
        Self {
            save_replay: "F8".to_owned(),
            toggle_recording: "Alt+F9".to_owned(),
            add_bookmark: "F7".to_owned(),
            screenshot: "F11".to_owned(),
            open_studio: "Alt+M".to_owned(),
            push_to_talk: None,
        }
    }
}

/// Configuración de almacenamiento de clips y cuota automática.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageConfig {
    /// Carpeta de salida de grabaciones y clips (si está vacía, usa `Videos\Mamba`).
    pub recordings_dir: Option<String>,
    /// Cuota máxima de disco en GB antes de activar Auto-Prune.
    pub max_quota_gb: u32,
    /// Retención máxima en días (`0` desactiva la limpieza por antigüedad).
    pub max_age_days: u32,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            recordings_dir: None,
            max_quota_gb: 50,
            max_age_days: 30,
        }
    }
}

/// Configuración del HUD cero-hook y feedback sonoro.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HudConfig {
    /// Habilita la cápsula HUD click-through excluida de captura.
    pub enabled: bool,
    /// Opacidad del HUD en porcentaje (`20..=100`).
    pub opacity_pct: u8,
    /// Reproduce confirmaciones sonoras breves (excluidas de la grabación).
    pub sound_feedback: bool,
    /// Volumen del feedback sonoro en porcentaje (`0..=100`).
    #[serde(default = "default_hud_sound_volume_pct")]
    pub sound_volume_pct: u8,
    /// Esquina de pantalla donde se ubica la cápsula HUD.
    #[serde(default)]
    pub corner: HudCorner,
    /// Desplazamiento horizontal en píxeles desde el borde.
    #[serde(default = "default_hud_offset_px")]
    pub offset_x: i32,
    /// Desplazamiento vertical en píxeles desde el borde.
    #[serde(default = "default_hud_offset_px")]
    pub offset_y: i32,
    /// Escala visual de la cápsula (`small`, `medium`, `large`).
    #[serde(default)]
    pub scale: HudScale,
    /// Oculta la cápsula mientras el Replay está armado y solo aparece ante toasts o grabación.
    #[serde(default)]
    pub auto_hide_when_armed: bool,
}

impl Default for HudConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            opacity_pct: 85,
            sound_feedback: true,
            sound_volume_pct: default_hud_sound_volume_pct(),
            corner: HudCorner::TopRight,
            offset_x: default_hud_offset_px(),
            offset_y: default_hud_offset_px(),
            scale: HudScale::Medium,
            auto_hide_when_armed: false,
        }
    }
}

const fn default_hud_sound_volume_pct() -> u8 {
    60
}

const fn default_hud_offset_px() -> i32 {
    20
}

/// Configuración del Game Watcher, perfiles automáticos y privacidad en Alt-Tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatcherConfig {
    /// Habilita el cambio automático de perfiles al detectar un juego (FiveM prioritario).
    pub auto_switch_profiles: bool,
    /// Pausa/congela la captura cuando el juego objetivo pierde el foco (privacidad en Alt-Tab).
    pub privacy_pause_on_alt_tab: bool,
    /// Intervalo de sondeo del watcher en milisegundos (`100..=5000`).
    pub poll_interval_ms: u32,
}

impl Default for WatcherConfig {
    fn default() -> Self {
        Self {
            auto_switch_profiles: true,
            privacy_pause_on_alt_tab: true,
            poll_interval_ms: 500,
        }
    }
}

/// Configuración del actualizador nativo Ed25519.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdaterConfig {
    /// Canal de actualizaciones (`stable` o `beta`).
    pub channel: UpdateChannel,
    /// Verifica actualizaciones automáticamente al iniciar.
    pub auto_check: bool,
    /// Modo de comportamiento del actualizador (`auto`, `notify` o `manual`).
    #[serde(default)]
    pub mode: UpdateMode,
    /// Muestra automáticamente el modal "Qué hay de nuevo" la primera vez tras actualizar.
    #[serde(default = "default_show_whats_new")]
    pub show_whats_new: bool,
    /// Última versión cuyo modal de novedades ya fue visto por el usuario.
    #[serde(default)]
    pub last_seen_version: Option<String>,
}

impl Default for UpdaterConfig {
    fn default() -> Self {
        Self {
            channel: UpdateChannel::Stable,
            auto_check: true,
            mode: UpdateMode::Notify,
            show_whats_new: true,
            last_seen_version: None,
        }
    }
}

const fn default_show_whats_new() -> bool {
    true
}

/// Configuración raíz persistida en `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MambaConfig {
    /// Versión del esquema de configuración para migraciones seguras.
    pub schema_version: u32,
    /// Ajustes de captura y codificación de video.
    pub video: VideoConfig,
    /// Ajustes del motor de Instant Replay.
    pub replay: ReplayConfig,
    /// Ajustes del motor de audio y FiveM Smart Group.
    pub audio: AudioConfig,
    /// Atajos globales.
    pub hotkeys: HotkeysConfig,
    /// Carpeta de clips y cuotas de almacenamiento.
    pub storage: StorageConfig,
    /// Ajustes de HUD y notificaciones sonoras.
    pub hud: HudConfig,
    /// Ajustes del Game Watcher, perfiles automáticos y privacidad en Alt-Tab.
    #[serde(default)]
    pub watcher: WatcherConfig,
    /// Ajustes de actualizaciones in-app.
    pub updater: UpdaterConfig,
    /// Marca si el usuario completó el asistente inicial de 30 segundos (Onboarding).
    #[serde(default)]
    pub onboarding_completed: bool,
}

impl Default for MambaConfig {
    fn default() -> Self {
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            video: VideoConfig::default(),
            replay: ReplayConfig::default(),
            audio: AudioConfig::default(),
            hotkeys: HotkeysConfig::default(),
            storage: StorageConfig::default(),
            hud: HudConfig::default(),
            watcher: WatcherConfig::default(),
            updater: UpdaterConfig::default(),
            onboarding_completed: false,
        }
    }
}

impl MambaConfig {
    /// Valida las invariantes de negocio de la configuración.
    pub fn validar(&self) -> Result<(), MambaError> {
        if self.schema_version != CONFIG_SCHEMA_VERSION {
            return Err(MambaError::EsquemaIncompatible {
                esperada: CONFIG_SCHEMA_VERSION,
                encontrada: self.schema_version,
            });
        }
        if self.video.width == 0 || self.video.height == 0 || self.video.fps == 0 {
            return Err(MambaError::Validacion {
                campo: "video".to_owned(),
                detalle: "resolución y FPS deben ser mayores a 0".to_owned(),
            });
        }
        if !es_fps_soportado(self.video.fps) {
            return Err(MambaError::Validacion {
                campo: "video.fps".to_owned(),
                detalle: format!(
                    "FPS {} no soportado; usar 30, 60, 90, 120, 144 o 240",
                    self.video.fps
                ),
            });
        }
        if !(1..=10).contains(&self.video.gop_secs) {
            return Err(MambaError::Validacion {
                campo: "video.gop_secs".to_owned(),
                detalle: "el intervalo GOP debe estar entre 1 y 10 segundos".to_owned(),
            });
        }
        if !(15..=900).contains(&self.replay.duration_secs) {
            return Err(MambaError::Validacion {
                campo: "replay.duration_secs".to_owned(),
                detalle: "la duración del Replay debe estar entre 15 y 900 segundos".to_owned(),
            });
        }
        if !(1..=6).contains(&self.audio.active_tracks) {
            return Err(MambaError::Validacion {
                campo: "audio.active_tracks".to_owned(),
                detalle: "la cantidad de pistas activas debe estar entre 1 y 6".to_owned(),
            });
        }
        if !(20..=100).contains(&self.hud.opacity_pct) {
            return Err(MambaError::Validacion {
                campo: "hud.opacity_pct".to_owned(),
                detalle: "la opacidad del HUD debe estar entre 20 % y 100 %".to_owned(),
            });
        }
        if self.hud.sound_volume_pct > 100 {
            return Err(MambaError::Validacion {
                campo: "hud.sound_volume_pct".to_owned(),
                detalle: "el volumen del feedback sonoro debe estar entre 0 % y 100 %".to_owned(),
            });
        }
        if !(100..=5_000).contains(&self.watcher.poll_interval_ms) {
            return Err(MambaError::Validacion {
                campo: "watcher.poll_interval_ms".to_owned(),
                detalle: "el intervalo del watcher debe estar entre 100 y 5000 ms".to_owned(),
            });
        }
        Ok(())
    }

    /// Carga `config.toml` desde disco; si no existe, crea y guarda los valores por defecto.
    pub fn cargar_o_crear(path: &Path) -> Result<Self, MambaError> {
        if !path.exists() {
            let cfg = Self::default();
            cfg.guardar_atomico(path)?;
            return Ok(cfg);
        }

        let contenido = std::fs::read_to_string(path).map_err(|source| MambaError::Io {
            contexto: format!("leer configuración {}", path.display()),
            source,
        })?;

        let cfg: Self = toml::from_str(&contenido).map_err(|e| MambaError::Config {
            detalle: format!("formato TOML inválido en {}: {e}", path.display()),
        })?;
        cfg.validar()?;
        Ok(cfg)
    }

    /// Persiste la configuración de forma atómica (`archivo temporal + reemplazo`).
    pub fn guardar_atomico(&self, path: &Path) -> Result<(), MambaError> {
        self.validar()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| MambaError::Io {
                contexto: format!("crear carpeta para configuración {}", parent.display()),
                source,
            })?;
        }

        let serializado = toml::to_string_pretty(self).map_err(|e| MambaError::Serializacion {
            detalle: format!("no se pudo serializar config.toml: {e}"),
        })?;

        let tmp_path = path.with_extension("toml.tmp");
        {
            use std::io::Write;
            let mut archivo =
                std::fs::File::create(&tmp_path).map_err(|source| MambaError::Io {
                    contexto: format!("crear archivo temporal {}", tmp_path.display()),
                    source,
                })?;
            archivo
                .write_all(serializado.as_bytes())
                .map_err(|source| MambaError::Io {
                    contexto: format!("escribir archivo temporal {}", tmp_path.display()),
                    source,
                })?;
            archivo.sync_all().map_err(|source| MambaError::Io {
                contexto: format!("sincronizar archivo temporal {}", tmp_path.display()),
                source,
            })?;
        }

        // `std::fs::rename` en Windows usa MOVEFILE_REPLACE_EXISTING: reemplazo atómico sin
        // ventana en la que `config.toml` no exista.
        std::fs::rename(&tmp_path, path).map_err(|source| MambaError::Io {
            contexto: format!("mover configuración atómica a {}", path.display()),
            source,
        })?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuracion_por_defecto_es_valida_y_serializa_toml() {
        let cfg = MambaConfig::default();
        assert!(cfg.validar().is_ok());

        let texto = toml::to_string_pretty(&cfg);
        assert!(texto.is_ok());
        if let Ok(raw) = texto {
            let parsed: Result<MambaConfig, _> = toml::from_str(&raw);
            assert_eq!(parsed.ok(), Some(cfg));
        }
    }

    #[test]
    fn rechaza_version_de_esquema_invalida() {
        let cfg = MambaConfig {
            schema_version: 99,
            ..MambaConfig::default()
        };
        assert!(matches!(
            cfg.validar(),
            Err(MambaError::EsquemaIncompatible { .. })
        ));
    }
}
