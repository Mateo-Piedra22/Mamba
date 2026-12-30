//! Controlador principal del motor de audio (`AudioEngine`) y puertos hexagonales.
//!
//! Administra las reglas SSOT de `profiles/app_families.toml`, el caché de íconos `.exe`,
//! los canales del mezclador, los controles atómicos lock-free y los comandos IPC
//! (`audio.list_sessions`, `audio.set_channel`, `audio.set_fivem_mode`).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use mamba_common::audio::{
    AudioCaptureMode, AudioChannelConfig, AudioCodec, AudioDspConfig, AudioSessionInfo,
    AudioTrackConfig, EncodedAudioPacket,
};
use mamba_common::constants::MAX_AUDIO_TRACK;
use mamba_common::error::MambaError;
use mamba_common::ipc::AudioDevicesResult;
use mamba_common::ipc::{
    FivemAudioMode, ListAudioSessionsResult, SetAudioChannelParams, SetAudioChannelResult,
    SetFivemModeResult,
};
use mamba_common::types::{BitrateKbps, Decibels, TrackIndex};
use mamba_common::vu::VuSharedBlock;
use tracing::{info, warn};

use crate::families::{
    FIVEM_GAME_FAMILY_ID, FIVEM_NUI_FAMILY_ID, FIVEM_UNIFIED_CHANNEL_ID, ProcessFamilyResolver,
    ProcessSnapshot,
};
use crate::mixer::AtomicChannelControl;
use crate::session::AudioHealthRegistry;
#[cfg(windows)]
use crate::sys::icons::ExeIconCache;
#[cfg(windows)]
use crate::sys::sessions::enumerar_sesiones_wasapi;
#[cfg(windows)]
use crate::sys::soporta_process_loopback;

/// Nombres canónicos de las 6 pistas de audio multipista en el contenedor `fMP4`.
pub const DEFAULT_TRACK_NAMES: [&str; 6] = [
    "Master Mix",
    "FiveM Juego",
    "FiveM NUI / Radios",
    "Micrófono",
    "Comms / Discord",
    "Extra Apps",
];

/// Puerto hexagonal que expone el bloque [`VuSharedBlock`] para escritura atómica 60 Hz.
pub trait VuSharedSink: Send + Sync {
    /// Devuelve referencia inmutable al bloque compartido VU mapeado en memoria.
    fn bloque_vu(&self) -> &VuSharedBlock;
}

/// Puerto hexagonal para enumerar sesiones de audio activas (adaptador real WASAPI o Fake en CI).
pub trait AudioSessionEnumerator: Send {
    /// Enumera sesiones activas enriquecidas con familia y actividad sonora.
    fn listar_sesiones(
        &mut self,
        resolver: &ProcessFamilyResolver,
    ) -> Result<Vec<AudioSessionInfo>, MambaError>;
}

/// Adaptador real que enumera sesiones WASAPI vivas con su propio caché de íconos `.exe`.
#[cfg(windows)]
#[derive(Debug, Default)]
pub struct WasapiAudioSessionEnumerator {
    icon_cache: ExeIconCache,
}

#[cfg(windows)]
impl WasapiAudioSessionEnumerator {
    /// Crea el adaptador con un caché de íconos vacío.
    #[must_use]
    pub fn nuevo() -> Self {
        Self {
            icon_cache: ExeIconCache::nuevo(),
        }
    }
}

#[cfg(windows)]
impl AudioSessionEnumerator for WasapiAudioSessionEnumerator {
    fn listar_sesiones(
        &mut self,
        resolver: &ProcessFamilyResolver,
    ) -> Result<Vec<AudioSessionInfo>, MambaError> {
        let (sesiones, _procesos) = enumerar_sesiones_wasapi(resolver, &mut self.icon_cache)?;
        Ok(sesiones)
    }
}

/// Crea el enumerador por defecto: WASAPI real en Windows y un fake vacío en el resto de plataformas.
#[must_use]
pub fn enumerador_por_defecto() -> Box<dyn AudioSessionEnumerator + Send> {
    #[cfg(windows)]
    {
        Box::new(WasapiAudioSessionEnumerator::nuevo())
    }
    #[cfg(not(windows))]
    {
        Box::new(FakeAudioSessionEnumerator::default())
    }
}

/// Adaptador determinista en memoria para pruebas unitarias e integración sin hardware WASAPI.
#[derive(Debug, Default)]
pub struct FakeAudioSessionEnumerator {
    /// Sesiones sintéticas devueltas al listar.
    pub sessions: Vec<AudioSessionInfo>,
}

impl AudioSessionEnumerator for FakeAudioSessionEnumerator {
    fn listar_sesiones(
        &mut self,
        resolver: &ProcessFamilyResolver,
    ) -> Result<Vec<AudioSessionInfo>, MambaError> {
        let snaps: Vec<ProcessSnapshot> = self
            .sessions
            .iter()
            .map(|s| ProcessSnapshot {
                pid: s.pid,
                parent_pid: s.parent_pid,
                exe_name: s.exe_name.clone(),
                exe_path: s.exe_path.clone(),
            })
            .collect();

        let mut out = Vec::with_capacity(self.sessions.len());
        let clasificaciones = resolver.clasificar_procesos(&snaps);
        for s in &self.sessions {
            let snap = ProcessSnapshot {
                pid: s.pid,
                parent_pid: s.parent_pid,
                exe_name: s.exe_name.clone(),
                exe_path: s.exe_path.clone(),
            };
            let matched = match clasificaciones.get(&snap.pid) {
                Some(cached) => cached.clone(),
                None => resolver.clasificar_proceso(&snap, &snaps),
            };
            let mut copy = s.clone();
            copy.is_internal_excluded = resolver.es_exclusion_interna(&s.exe_name);
            copy.matched_family = matched.as_ref().map(|m| m.family_id.clone());
            copy.matched_group = matched.map(|m| m.group);
            out.push(copy);
        }
        Ok(out)
    }
}

/// Callback invocado por el hilo codificador de audio por cada paquete comprimido generado.
pub type AudioPacketCallback = Box<dyn FnMut(EncodedAudioPacket) -> Result<(), MambaError> + Send>;

/// Estado vivo y controlador principal del motor de audio dentro de `mamba-daemon`.
pub struct AudioEngine {
    resolver: Arc<ProcessFamilyResolver>,
    base_families_path: Option<PathBuf>,
    user_families_path: Option<PathBuf>,
    familias_mtime: Option<SystemTime>,
    fivem_mode: FivemAudioMode,
    channels: BTreeMap<String, AudioChannelConfig>,
    live_controls: HashMap<String, Arc<AtomicChannelControl>>,
    fivem_params: BTreeMap<String, (Decibels, bool)>,
    process_loopback_supported: bool,
    salud_captura: Arc<AudioHealthRegistry>,
    enumerador: Box<dyn AudioSessionEnumerator + Send>,
}

impl AudioEngine {
    /// Inicializa el motor de audio cargando `profiles/app_families.toml` (+ overrides del usuario).
    pub fn nuevo(
        fivem_mode: FivemAudioMode,
        mic_rnnoise_enabled: bool,
        base_families_path: Option<&Path>,
        user_families_path: Option<&Path>,
    ) -> Result<Self, MambaError> {
        let resolver = ProcessFamilyResolver::cargar_con_personalizadas(
            base_families_path,
            user_families_path,
        )?;
        let familias_mtime =
            user_families_path.and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());

        #[cfg(windows)]
        let process_loopback_supported = soporta_process_loopback();
        #[cfg(not(windows))]
        let process_loopback_supported = false;

        let mut engine = Self {
            resolver: Arc::new(resolver),
            base_families_path: base_families_path.map(Path::to_path_buf),
            user_families_path: user_families_path.map(Path::to_path_buf),
            familias_mtime,
            fivem_mode,
            channels: BTreeMap::new(),
            live_controls: HashMap::new(),
            fivem_params: BTreeMap::new(),
            process_loopback_supported,
            salud_captura: Arc::new(AudioHealthRegistry::nuevo()),
            enumerador: enumerador_por_defecto(),
        };
        engine.inicializar_canales_por_defecto(mic_rnnoise_enabled);
        Ok(engine)
    }

    /// Fallback infalible con resolvedor vacío si no pudo parsearse ningún archivo TOML.
    #[must_use]
    pub fn fallback_sin_reglas(fivem_mode: FivemAudioMode, mic_rnnoise_enabled: bool) -> Self {
        let mut engine = Self {
            resolver: Arc::new(ProcessFamilyResolver::vacio()),
            base_families_path: None,
            user_families_path: None,
            familias_mtime: None,
            fivem_mode,
            channels: BTreeMap::new(),
            live_controls: HashMap::new(),
            fivem_params: BTreeMap::new(),
            process_loopback_supported: false,
            salud_captura: Arc::new(AudioHealthRegistry::nuevo()),
            enumerador: enumerador_por_defecto(),
        };
        engine.inicializar_canales_por_defecto(mic_rnnoise_enabled);
        engine
    }

    fn inicializar_canales_por_defecto(&mut self, mic_rnnoise_enabled: bool) {
        let mic_dsp = AudioDspConfig {
            rnnoise_enabled: mic_rnnoise_enabled,
            ..AudioDspConfig::default()
        };

        self.registrar_canal(AudioChannelConfig {
            channel_id: "mic".to_owned(),
            display_name: "Micrófono".to_owned(),
            volume_db: Decibels::UNITY,
            muted: false,
            tracks: vec![1, 4],
            mode: AudioCaptureMode::Microphone,
            dsp: Some(mic_dsp),
            source_exe: None,
            device_id: None,
        });
        self.registrar_canal(AudioChannelConfig {
            channel_id: "discord".to_owned(),
            display_name: "Discord".to_owned(),
            volume_db: Decibels(-0.9),
            muted: false,
            tracks: vec![1, 5],
            mode: AudioCaptureMode::IncludeTreeRoot,
            dsp: None,
            source_exe: None,
            device_id: None,
        });
        self.registrar_canal(AudioChannelConfig {
            channel_id: "spotify".to_owned(),
            display_name: "Spotify".to_owned(),
            volume_db: Decibels(-6.0),
            muted: false,
            tracks: vec![1, 6],
            mode: AudioCaptureMode::IncludeTreeRoot,
            dsp: None,
            source_exe: None,
            device_id: None,
        });

        self.aplicar_canales_fivem(self.fivem_mode);
    }

    fn registrar_canal(&mut self, cfg: AudioChannelConfig) {
        let mask = cfg.track_mask();
        let ctrl = self
            .live_controls
            .entry(cfg.channel_id.clone())
            .or_insert_with(|| {
                Arc::new(AtomicChannelControl::nuevo(
                    cfg.channel_id.clone(),
                    cfg.volume_db,
                    cfg.muted,
                    mask,
                    0,
                ))
            });
        ctrl.actualizar_parametros(cfg.volume_db, cfg.muted, mask);
        self.channels.insert(cfg.channel_id.clone(), cfg);
    }

    fn aplicar_canales_fivem(&mut self, mode: FivemAudioMode) {
        self.fivem_mode = mode;
        // Al cambiar de modo retiramos canales Y sus controles atómicos lock-free, guardando los
        // parámetros configurados por el usuario para restaurarlos al volver al modo previo.
        for id in [
            FIVEM_UNIFIED_CHANNEL_ID,
            FIVEM_GAME_FAMILY_ID,
            FIVEM_NUI_FAMILY_ID,
        ] {
            if let Some(cfg) = self.channels.remove(id) {
                self.fivem_params
                    .insert(id.to_owned(), (cfg.volume_db, cfg.muted));
            }
            self.live_controls.remove(id);
        }
        let params =
            |mapa: &BTreeMap<String, (Decibels, bool)>,
             id: &str,
             vol_def: Decibels|
             -> (Decibels, bool) { mapa.get(id).copied().unwrap_or((vol_def, false)) };

        match mode {
            FivemAudioMode::Unified => {
                let (volume_db, muted) = params(
                    &self.fivem_params,
                    FIVEM_UNIFIED_CHANNEL_ID,
                    Decibels::UNITY,
                );
                self.registrar_canal(AudioChannelConfig {
                    channel_id: FIVEM_UNIFIED_CHANNEL_ID.to_owned(),
                    display_name: "FiveM (Juego + NUI)".to_owned(),
                    volume_db,
                    muted,
                    tracks: vec![1, 2],
                    mode: AudioCaptureMode::IncludeTree,
                    dsp: None,
                    source_exe: None,
                    device_id: None,
                });
            }
            FivemAudioMode::ProSplit => {
                let (game_vol, game_muted) =
                    params(&self.fivem_params, FIVEM_GAME_FAMILY_ID, Decibels::UNITY);
                self.registrar_canal(AudioChannelConfig {
                    channel_id: FIVEM_GAME_FAMILY_ID.to_owned(),
                    display_name: "FiveM · Juego y Voz".to_owned(),
                    volume_db: game_vol,
                    muted: game_muted,
                    tracks: vec![1, 2],
                    mode: AudioCaptureMode::IncludeTree,
                    dsp: None,
                    source_exe: None,
                    device_id: None,
                });
                let (nui_vol, nui_muted) =
                    params(&self.fivem_params, FIVEM_NUI_FAMILY_ID, Decibels(-1.9));
                self.registrar_canal(AudioChannelConfig {
                    channel_id: FIVEM_NUI_FAMILY_ID.to_owned(),
                    display_name: "FiveM · NUI / Radios".to_owned(),
                    volume_db: nui_vol,
                    muted: nui_muted,
                    tracks: vec![1, 3],
                    mode: AudioCaptureMode::IncludeTree,
                    dsp: None,
                    source_exe: None,
                    device_id: None,
                });
            }
        }
    }

    /// Devuelve el resolvedor de familias de procesos SSOT.
    #[must_use]
    pub fn resolver(&self) -> &ProcessFamilyResolver {
        self.resolver.as_ref()
    }

    /// Clona el resolvedor compartido para la sesión de captura de audio.
    #[must_use]
    pub fn clonar_resolver(&self) -> Arc<ProcessFamilyResolver> {
        Arc::clone(&self.resolver)
    }

    /// Recarga desde disco las familias personalizadas del usuario si el archivo cambió (`mtime`).
    /// Devuelve `true` si efectivamente se reemplazó el resolvedor.
    pub fn recargar_familias_si_cambio(&mut self) -> bool {
        let Some(user_path) = self.user_families_path.clone() else {
            return false;
        };
        let mtime = std::fs::metadata(&user_path)
            .and_then(|m| m.modified())
            .ok();
        if mtime == self.familias_mtime {
            return false;
        }
        match ProcessFamilyResolver::cargar_con_personalizadas(
            self.base_families_path.as_deref(),
            Some(user_path.as_path()),
        ) {
            Ok(resolver) => {
                self.resolver = Arc::new(resolver);
                self.familias_mtime = mtime;
                info!(
                    archivo = %user_path.display(),
                    "Familias personalizadas del usuario recargadas en caliente"
                );
                true
            }
            Err(err) => {
                warn!(
                    archivo = %user_path.display(),
                    error = %err,
                    "No se pudieron recargar las familias personalizadas; se conserva el resolvedor vigente"
                );
                false
            }
        }
    }

    /// Fuerza una recarga completa del resolvedor de familias (base + overrides del usuario).
    pub fn recargar_familias_usuario(&mut self) -> Result<(), MambaError> {
        let resolver = ProcessFamilyResolver::cargar_con_personalizadas(
            self.base_families_path.as_deref(),
            self.user_families_path.as_deref(),
        )?;
        self.familias_mtime = self
            .user_families_path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
        self.resolver = Arc::new(resolver);
        Ok(())
    }

    /// Devuelve el modo actual de FiveM (`Unified` o `ProSplit`).
    #[must_use]
    pub const fn fivem_mode(&self) -> FivemAudioMode {
        self.fivem_mode
    }

    /// Devuelve una copia ordenada de los canales del mezclador configurados.
    #[must_use]
    pub fn canales(&self) -> Vec<AudioChannelConfig> {
        self.channels.values().cloned().collect()
    }

    /// Enumera sesiones de audio activas a través del puerto [`AudioSessionEnumerator`] (WASAPI
    /// real o fake inyectado) y publica la salud de captura vigente con sus avisos accionables.
    pub fn listar_sesiones(&mut self) -> Result<ListAudioSessionsResult, MambaError> {
        let _recargado = self.recargar_familias_si_cambio();
        let mut warnings = Vec::new();
        if !self.process_loopback_supported {
            warnings.push(
                "Windows 10 Build 20348+ o Windows 11 es requerido para captura por aplicación (Process Loopback); usando captura clásica del dispositivo de salida.".to_owned(),
            );
        }

        let sessions = self.enumerador.listar_sesiones(&self.resolver)?;
        let health = self.salud_captura.resumen();
        for aviso in &health.warnings {
            if !warnings.iter().any(|existente| existente == &aviso.message) {
                warnings.push(aviso.message.clone());
            }
        }

        Ok(ListAudioSessionsResult {
            sessions,
            fivem_mode: self.fivem_mode,
            process_loopback_supported: self.process_loopback_supported,
            channels: self.canales(),
            warnings,
            health,
        })
    }

    /// Devuelve el registro lock-free de salud de captura compartido con la sesión de audio.
    #[must_use]
    pub fn salud_captura(&self) -> Arc<AudioHealthRegistry> {
        Arc::clone(&self.salud_captura)
    }

    /// Reemplaza el enumerador de sesiones (permite inyectar un fake determinista en tests).
    pub fn establecer_enumerador(&mut self, enumerador: Box<dyn AudioSessionEnumerator + Send>) {
        self.enumerador = enumerador;
    }

    /// Actualiza o registra un canal del mezclador y aplica los parámetros lock-free en vivo.
    pub fn configurar_canal(
        &mut self,
        params: &SetAudioChannelParams,
    ) -> Result<SetAudioChannelResult, MambaError> {
        let prev = self.channels.get(&params.channel_id);
        let display_name = params
            .display_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| prev.map(|c| c.display_name.clone()))
            .unwrap_or_else(|| params.channel_id.clone());

        let mode = params
            .mode
            .or_else(|| prev.map(|c| c.mode))
            .unwrap_or(AudioCaptureMode::IncludeTree);
        let dsp = params
            .dsp
            .clone()
            .or_else(|| prev.and_then(|c| c.dsp.clone()));
        let source_exe = match &params.source_exe {
            Some(s) => {
                let t = s.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_owned())
                }
            }
            None => prev.and_then(|c| c.source_exe.clone()),
        };
        let device_id = match &params.device_id {
            Some(s) => {
                let t = s.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_owned())
                }
            }
            None => prev.and_then(|c| c.device_id.clone()),
        };

        let mut tracks = params.tracks.clone();
        tracks.sort_unstable();
        tracks.dedup();

        let cfg = AudioChannelConfig {
            channel_id: params.channel_id.clone(),
            display_name,
            volume_db: params.volume_db,
            muted: params.muted,
            tracks,
            mode,
            dsp,
            source_exe,
            device_id,
        };
        cfg.validar()?;

        self.registrar_canal(cfg.clone());

        Ok(SetAudioChannelResult {
            ok: true,
            channel: cfg,
        })
    }

    /// Cambia 1-click el grupo inteligente FiveM entre `Unified` y `ProSplit`.
    pub fn cambiar_modo_fivem(&mut self, mode: FivemAudioMode) -> SetFivemModeResult {
        self.aplicar_canales_fivem(mode);
        info!(?mode, "Modo de audio FiveM actualizado");
        SetFivemModeResult {
            ok: true,
            mode,
            channels: self.canales(),
        }
    }

    /// Construye la lista ordenada de pistas (`1..=active_tracks`, siempre incluyendo Track 1 Master Mix)
    /// para declarar en el segmento inicial `moov` de `mamba-mux`.
    ///
    /// API histórica: para respetar los canales configurados usar [`Self::pistas_para_muxer_activas`].
    pub fn pistas_para_muxer(
        &self,
        codec: AudioCodec,
        bitrate_kbps: BitrateKbps,
        active_tracks: u8,
    ) -> Result<Vec<AudioTrackConfig>, MambaError> {
        let count = active_tracks.clamp(1, MAX_AUDIO_TRACK);
        let mut tracks = Vec::with_capacity(usize::from(count));
        for num in 1..=count {
            let idx = TrackIndex::new(num)?;
            let name = DEFAULT_TRACK_NAMES
                .get(usize::from(num - 1))
                .copied()
                .unwrap_or("Audio");
            tracks.push(AudioTrackConfig::estandar(idx, name, codec, bitrate_kbps));
        }
        Ok(tracks)
    }

    /// Deriva el conjunto real de pistas a declarar en `mamba-mux` desde los canales activos del
    /// mezclador (unión de sus `tracks`) garantizando siempre Track 1 Master Mix, en vez de asumir
    /// una secuencia `1..=N` que podía declarar pistas sin canal o omitir stems configurados.
    pub fn pistas_para_muxer_activas(
        &self,
        codec: AudioCodec,
        bitrate_kbps: BitrateKbps,
    ) -> Result<Vec<AudioTrackConfig>, MambaError> {
        let mut mascara: u32 = 1; // Track 1 (Master Mix) siempre presente
        for canal in self.channels.values() {
            for &track in &canal.tracks {
                if (1..=MAX_AUDIO_TRACK).contains(&track) {
                    mascara |= 1u32 << (track - 1);
                }
            }
        }
        let mut tracks = Vec::new();
        for num in 1..=MAX_AUDIO_TRACK {
            if (mascara & (1u32 << (num - 1))) != 0 {
                let idx = TrackIndex::new(num)?;
                let name = DEFAULT_TRACK_NAMES
                    .get(usize::from(num - 1))
                    .copied()
                    .unwrap_or("Audio");
                tracks.push(AudioTrackConfig::estandar(idx, name, codec, bitrate_kbps));
            }
        }
        Ok(tracks)
    }

    /// Elimina un canal del mezclador (no permite quitar el micrófono base).
    pub fn eliminar_canal(&mut self, channel_id: &str) -> bool {
        if channel_id == "mic" {
            return false;
        }
        self.live_controls.remove(channel_id);
        self.channels.remove(channel_id).is_some()
    }

    /// Carga canales persistidos (personalizados) sobrescribiendo los existentes por id.
    pub fn cargar_canales(&mut self, canales: Vec<AudioChannelConfig>) {
        for canal in canales {
            if canal.validar().is_ok() {
                self.registrar_canal(canal);
            }
        }
    }

    /// Enumera dispositivos de salida y entrada activos del sistema vía WASAPI.
    pub fn listar_dispositivos(&self) -> Result<AudioDevicesResult, MambaError> {
        #[cfg(windows)]
        {
            crate::sys::devices::enumerar_dispositivos_audio()
        }
        #[cfg(not(windows))]
        {
            Ok(AudioDevicesResult {
                outputs: Vec::new(),
                inputs: Vec::new(),
            })
        }
    }

    /// Obtiene o crea el controlador atómico lock-free de un canal para pasar al mezclador.
    #[must_use]
    pub fn control_canal(&mut self, channel_id: &str) -> Arc<AtomicChannelControl> {
        if let Some(ctrl) = self.live_controls.get(channel_id) {
            return Arc::clone(ctrl);
        }
        let cfg = self.channels.get(channel_id);
        let vol = cfg.map_or(Decibels::UNITY, |c| c.volume_db);
        let muted = cfg.is_some_and(|c| c.muted);
        let mask = cfg.map_or(0b0000_0001, AudioChannelConfig::track_mask);
        let ctrl = Arc::new(AtomicChannelControl::nuevo(channel_id, vol, muted, mask, 0));
        self.live_controls
            .insert(channel_id.to_owned(), Arc::clone(&ctrl));
        ctrl
    }

    /// Clona el mapa de controles atómicos lock-free de todos los canales activos.
    #[must_use]
    pub fn clonar_controles_vivos(&self) -> HashMap<String, Arc<AtomicChannelControl>> {
        self.live_controls.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pistas_activas_derivan_de_canales_y_respetan_eliminacion() -> Result<(), MambaError> {
        let mut engine = AudioEngine::fallback_sin_reglas(FivemAudioMode::ProSplit, false);
        let activas = engine.pistas_para_muxer_activas(AudioCodec::AacLc, BitrateKbps(128))?;
        let numeros: Vec<u8> = activas.iter().map(|t| t.track.raw()).collect();
        assert_eq!(numeros, vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(activas[0].name, "Master Mix");

        assert!(engine.eliminar_canal("discord"));
        let sin_discord = engine.pistas_para_muxer_activas(AudioCodec::AacLc, BitrateKbps(128))?;
        let numeros_sin: Vec<u8> = sin_discord.iter().map(|t| t.track.raw()).collect();
        assert_eq!(numeros_sin, vec![1, 2, 3, 4, 6]);
        Ok(())
    }

    #[test]
    fn cambio_modo_fivem_limpia_controles_y_preserva_parametros_configurados()
    -> Result<(), MambaError> {
        let mut engine = AudioEngine::fallback_sin_reglas(FivemAudioMode::ProSplit, false);
        if let Some(canal) = engine.channels.get_mut(FIVEM_GAME_FAMILY_ID) {
            canal.volume_db = Decibels(-10.0);
            canal.muted = true;
        }
        let _control = engine.control_canal(FIVEM_GAME_FAMILY_ID);
        assert!(engine.live_controls.contains_key(FIVEM_GAME_FAMILY_ID));

        engine.cambiar_modo_fivem(FivemAudioMode::Unified);

        assert!(!engine.live_controls.contains_key(FIVEM_GAME_FAMILY_ID));
        assert!(!engine.live_controls.contains_key(FIVEM_NUI_FAMILY_ID));
        assert!(engine.channels.contains_key(FIVEM_UNIFIED_CHANNEL_ID));

        engine.cambiar_modo_fivem(FivemAudioMode::ProSplit);
        let game = engine
            .channels
            .get(FIVEM_GAME_FAMILY_ID)
            .ok_or_else(|| MambaError::Audio {
                detalle: "canal fivem-game ausente tras restaurar ProSplit".to_owned(),
            })?;
        assert!((game.volume_db.raw() + 10.0).abs() < f32::EPSILON);
        assert!(game.muted);
        Ok(())
    }

    fn sesiones_fake(cantidad: usize) -> Vec<AudioSessionInfo> {
        (0..cantidad)
            .map(|i| AudioSessionInfo {
                pid: mamba_common::types::Pid(1000 + u32::try_from(i).unwrap_or(0)),
                parent_pid: None,
                exe_name: format!("app{i}.exe"),
                exe_path: None,
                display_name: format!("App {i}"),
                icon_b64: None,
                is_emitting_audio: i % 2 == 0,
                peak_level: 0.25,
                matched_family: None,
                matched_group: None,
                is_internal_excluded: false,
            })
            .collect()
    }

    #[test]
    fn listar_sesiones_con_10_apps_cumple_presupuesto_50ms_y_payload_real() -> Result<(), MambaError>
    {
        let mut engine = AudioEngine::fallback_sin_reglas(FivemAudioMode::ProSplit, false);
        engine.establecer_enumerador(Box::new(FakeAudioSessionEnumerator {
            sessions: sesiones_fake(10),
        }));

        // Calentamiento para excluir la inicialización de estructuras del primer listado.
        let _ = engine.listar_sesiones()?;

        let repeticiones = 10u32;
        let inicio = std::time::Instant::now();
        let mut ultimo: Option<ListAudioSessionsResult> = None;
        for _ in 0..repeticiones {
            ultimo = Some(engine.listar_sesiones()?);
        }
        let promedio_ms = inicio.elapsed().as_secs_f64() * 1000.0 / f64::from(repeticiones);
        eprintln!(
            "audio.list_sessions con 10 apps fake: promedio {promedio_ms:.3} ms por llamada (presupuesto 50 ms)"
        );
        assert!(
            promedio_ms < 50.0,
            "promedio {promedio_ms:.3} ms supera el presupuesto de 50 ms con 10 apps"
        );

        let res = ultimo.ok_or_else(|| MambaError::Audio {
            detalle: "listar_sesiones no devolvió resultado".to_owned(),
        })?;
        assert_eq!(res.sessions.len(), 10);
        let payload = serde_json::to_string(&res).unwrap_or_default();
        assert!(payload.len() > 100);
        let valor =
            serde_json::from_str::<serde_json::Value>(&payload).unwrap_or(serde_json::Value::Null);
        assert_eq!(
            valor
                .pointer("/sessions/0/exe_name")
                .and_then(|v| v.as_str()),
            Some("app0.exe")
        );
        assert_eq!(
            valor.pointer("/health/session_active"),
            Some(&serde_json::Value::Bool(false))
        );
        assert!(valor.get("health").is_some());
        Ok(())
    }

    #[test]
    fn salud_captura_se_propaga_a_listar_sesiones_y_a_warnings() -> Result<(), MambaError> {
        let mut engine = AudioEngine::fallback_sin_reglas(FivemAudioMode::Unified, false);
        engine.establecer_enumerador(Box::new(FakeAudioSessionEnumerator {
            sessions: sesiones_fake(1),
        }));
        let salud = engine.salud_captura();
        salud.iniciar_sesion();
        salud.publicar(true, true, 2, 0, 1);

        let res = engine.listar_sesiones()?;
        assert!(res.health.session_active);
        assert!(res.health.device_invalidated);
        assert!(res.health.exclusive_conflict);
        assert_eq!(res.health.capture_errors, 2);
        assert_eq!(res.health.discontinuities, 1);
        assert_eq!(res.health.frames_dropped, 0);
        assert_eq!(res.health.warnings.len(), 4);
        assert!(res.health.hay_incidencias());
        assert!(
            res.warnings
                .iter()
                .any(|w| w.contains("dispositivo de audio durante la captura"))
        );
        assert!(res.warnings.iter().any(|w| w.contains("Modo Exclusivo")));

        salud.finalizar_sesion();
        let tras = engine.listar_sesiones()?;
        assert!(!tras.health.session_active);
        assert_eq!(tras.health.warnings.len(), 4);
        assert!(
            tras.health
                .warnings
                .iter()
                .all(|w| w.message.starts_with("Última sesión de audio: "))
        );
        Ok(())
    }
}
