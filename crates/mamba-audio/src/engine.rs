//! Controlador principal del motor de audio (`AudioEngine`) y puertos hexagonales.
//!
//! Administra las reglas SSOT de `profiles/app_families.toml`, el caché de íconos `.exe`,
//! los canales del mezclador, los controles atómicos lock-free y los comandos IPC
//! (`audio.list_sessions`, `audio.set_channel`, `audio.set_fivem_mode`).

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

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
use tracing::info;

use crate::families::{
    FIVEM_GAME_FAMILY_ID, FIVEM_NUI_FAMILY_ID, FIVEM_UNIFIED_CHANNEL_ID, ProcessFamilyResolver,
    ProcessSnapshot,
};
use crate::mixer::AtomicChannelControl;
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
pub trait AudioSessionEnumerator {
    /// Enumera sesiones activas enriquecidas con familia y actividad sonora.
    fn listar_sesiones(
        &mut self,
        resolver: &ProcessFamilyResolver,
    ) -> Result<Vec<AudioSessionInfo>, MambaError>;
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
        for s in &self.sessions {
            let snap = ProcessSnapshot {
                pid: s.pid,
                parent_pid: s.parent_pid,
                exe_name: s.exe_name.clone(),
                exe_path: s.exe_path.clone(),
            };
            let matched = resolver.clasificar_proceso(&snap, &snaps);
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
    fivem_mode: FivemAudioMode,
    channels: BTreeMap<String, AudioChannelConfig>,
    live_controls: HashMap<String, Arc<AtomicChannelControl>>,
    process_loopback_supported: bool,
    #[cfg(windows)]
    icon_cache: ExeIconCache,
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

        #[cfg(windows)]
        let process_loopback_supported = soporta_process_loopback();
        #[cfg(not(windows))]
        let process_loopback_supported = false;

        let mut engine = Self {
            resolver: Arc::new(resolver),
            fivem_mode,
            channels: BTreeMap::new(),
            live_controls: HashMap::new(),
            process_loopback_supported,
            #[cfg(windows)]
            icon_cache: ExeIconCache::nuevo(),
        };
        engine.inicializar_canales_por_defecto(mic_rnnoise_enabled);
        Ok(engine)
    }

    /// Fallback infalible con resolvedor vacío si no pudo parsearse ningún archivo TOML.
    #[must_use]
    pub fn fallback_sin_reglas(fivem_mode: FivemAudioMode, mic_rnnoise_enabled: bool) -> Self {
        let mut engine = Self {
            resolver: Arc::new(ProcessFamilyResolver::vacio()),
            fivem_mode,
            channels: BTreeMap::new(),
            live_controls: HashMap::new(),
            process_loopback_supported: false,
            #[cfg(windows)]
            icon_cache: ExeIconCache::nuevo(),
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
        match mode {
            FivemAudioMode::Unified => {
                self.channels.remove(FIVEM_GAME_FAMILY_ID);
                self.channels.remove(FIVEM_NUI_FAMILY_ID);
                self.registrar_canal(AudioChannelConfig {
                    channel_id: FIVEM_UNIFIED_CHANNEL_ID.to_owned(),
                    display_name: "FiveM (Juego + NUI)".to_owned(),
                    volume_db: Decibels::UNITY,
                    muted: false,
                    tracks: vec![1, 2],
                    mode: AudioCaptureMode::IncludeTree,
                    dsp: None,
                    source_exe: None,
                    device_id: None,
                });
            }
            FivemAudioMode::ProSplit => {
                self.channels.remove(FIVEM_UNIFIED_CHANNEL_ID);
                self.registrar_canal(AudioChannelConfig {
                    channel_id: FIVEM_GAME_FAMILY_ID.to_owned(),
                    display_name: "FiveM · Juego y Voz".to_owned(),
                    volume_db: Decibels::UNITY,
                    muted: false,
                    tracks: vec![1, 2],
                    mode: AudioCaptureMode::IncludeTree,
                    dsp: None,
                    source_exe: None,
                    device_id: None,
                });
                self.registrar_canal(AudioChannelConfig {
                    channel_id: FIVEM_NUI_FAMILY_ID.to_owned(),
                    display_name: "FiveM · NUI / Radios".to_owned(),
                    volume_db: Decibels(-1.9),
                    muted: false,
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

    /// Enumera sesiones de audio activas de Windows vía WASAPI con actividad en vivo e íconos cacheados.
    pub fn listar_sesiones(&mut self) -> Result<ListAudioSessionsResult, MambaError> {
        let mut warnings = Vec::new();
        if !self.process_loopback_supported {
            warnings.push(
                "Windows 10 Build 20348+ o Windows 11 es requerido para captura por aplicación (Process Loopback); usando captura clásica del dispositivo de salida.".to_owned(),
            );
        }

        #[cfg(windows)]
        let sessions = {
            let (sesiones, _procs) =
                enumerar_sesiones_wasapi(&self.resolver, &mut self.icon_cache)?;
            sesiones
        };
        #[cfg(not(windows))]
        let sessions = Vec::new();

        Ok(ListAudioSessionsResult {
            sessions,
            fivem_mode: self.fivem_mode,
            process_loopback_supported: self.process_loopback_supported,
            channels: self.canales(),
            warnings,
        })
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

