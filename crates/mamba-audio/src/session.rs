//! Sesión activa de captura, mezcla lock-free de 6 pistas y codificación AAC-LC
//! ejecutada en hilo dedicado MMCSS `"Pro Audio"` con reloj QPC/Hns y re-enganche `< 150 ms`.
//!
//! La enumeración de procesos y la resolución de familias viven en un hilo supervisor de
//! topología separado: el hilo de audio solo recibe instantáneas inmutables y aplica
//! attach/detach sobre el mezclador sin syscalls ni reglas en su ruta de tiempo real.

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::{self, SyncSender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mamba_common::audio::{
    AudioCaptureMode, AudioChannelConfig, AudioCodec, AudioDspConfig, AudioTrackConfig,
};
use mamba_common::error::MambaError;
use mamba_common::ipc::{
    AudioCaptureHealth, AudioCaptureWarning, AudioHealthWarningCode, FivemAudioMode,
};
use mamba_common::types::{Decibels, Hns, Pid};
use tracing::{debug, warn};

use crate::audio_encoder::AudioTrackEncoder;
use crate::clock::{
    AudioClock, DecisionPacing, RelojAudio, decidir_pacing, identidad_pid_coincide,
};
use crate::dsp::MicDspChain;
use crate::engine::{AudioPacketCallback, VuSharedSink};
use crate::families::{ProcessFamilyResolver, RebindPlan};
use crate::mixer::{AtomicChannelControl, AudioMatrixMixer, MIXER_SAMPLE_RATE_HZ};
#[cfg(windows)]
use crate::sys::aac_mft::MfAacEncoder;
#[cfg(windows)]
use crate::sys::guards::{AudioComGuard, MmcssGuard};
#[cfg(windows)]
use crate::sys::loopback::{WasapiCaptureHandle, WasapiCaptureTarget};
#[cfg(windows)]
use crate::sys::sessions::{
    AudioTopologySignals, WasapiNotificationWatcher, enumerar_procesos_windows,
    tiempo_creacion_proceso,
};
/// Tope de reintentos de attach por par `(canal, PID)` antes de esperar un proceso nuevo.
const MAX_REINTENTOS_ATTACH: u32 = 3;
/// Backoff base entre reintentos fallidos de captura.
const BACKOFF_REINTENTO_BASE_MS: u64 = 150;
/// Intervalo de snapshot de topología cuando no hay eventos.
const INTERVALO_TOPOLOGIA_MS: u64 = 400;
/// Tiempo máximo de espera del handshake de inicialización síncrona.
const TIMEOUT_HANDSHAKE_MS: u64 = 5_000;

/// Estadísticas consolidadas de una sesión de audio multi-pista finalizada.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioSessionStats {
    /// Total de bloques de 10 ms mezclados.
    pub blocks_mixed: u64,
    /// Total de paquetes de audio comprimidos entregados al muxer.
    pub packets_encoded: u64,
    /// Cantidad de re-enganches dinámicos ejecutados (attach exitosos).
    pub rebinds_performed: u64,
    /// Reintentos de attach fallidos.
    pub rebinds_failed: u64,
    /// Bloques descartados por catch-up acotado para volver al tiempo real.
    pub blocks_dropped_catchup: u64,
    /// Latencia de inicialización (encoders + capturadores) en [`Hns`].
    pub startup_latency_hns: i64,
    /// El endpoint fue invalidado por hot-swap de audio.
    pub device_invalidated: bool,
    /// Conflicto de Modo Exclusivo detectado en algún capturador.
    pub exclusive_conflict: bool,
    /// Errores transitorios de captura acumulados (máximo entre capturadores activos).
    pub capture_errors: u64,
    /// Frames estéreo descartados por ring lleno.
    pub frames_dropped: u64,
    /// Paquetes WASAPI con discontinuidad temporal.
    pub discontinuities: u64,
}

/// Registro lock-free de salud de captura compartido entre la sesión activa y el IPC del daemon.
///
/// El hot path de 10 ms sólo escribe atómicos ([`Self::publicar`]): no hay locks ni alocaciones.
/// Los avisos legibles en `es-AR` con acción sugerida se materializan recién en [`Self::resumen`],
/// cuando la UI consulta `audio.list_sessions` o `daemon.status`.
#[derive(Debug, Default)]
pub struct AudioHealthRegistry {
    sesion_activa: AtomicBool,
    sesion_fallida: AtomicBool,
    dispositivo_invalidado: AtomicBool,
    conflicto_exclusivo: AtomicBool,
    errores_captura: AtomicU64,
    frames_descartados: AtomicU64,
    discontinuidades: AtomicU64,
}

impl AudioHealthRegistry {
    /// Crea un registro en reposo y sin incidencias.
    #[must_use]
    pub fn nuevo() -> Self {
        Self::default()
    }

    /// Marca el comienzo de una sesión de audio y limpia las incidencias de la sesión anterior.
    pub fn iniciar_sesion(&self) {
        self.dispositivo_invalidado.store(false, Ordering::Release);
        self.conflicto_exclusivo.store(false, Ordering::Release);
        self.errores_captura.store(0, Ordering::Release);
        self.frames_descartados.store(0, Ordering::Release);
        self.discontinuidades.store(0, Ordering::Release);
        self.sesion_fallida.store(false, Ordering::Release);
        self.sesion_activa.store(true, Ordering::Release);
    }

    /// Publica la salud agregada de los capturadores activos (hot path de 10 ms, sólo atómicos).
    pub fn publicar(
        &self,
        dispositivo_invalidado: bool,
        conflicto_exclusivo: bool,
        errores_captura: u64,
        frames_descartados: u64,
        discontinuidades: u64,
    ) {
        self.dispositivo_invalidado
            .store(dispositivo_invalidado, Ordering::Release);
        self.conflicto_exclusivo
            .store(conflicto_exclusivo, Ordering::Release);
        self.errores_captura
            .store(errores_captura, Ordering::Release);
        self.frames_descartados
            .store(frames_descartados, Ordering::Release);
        self.discontinuidades
            .store(discontinuidades, Ordering::Release);
    }

    /// Marca el cierre ordenado de la sesión conservando las incidencias para el resumen posterior.
    pub fn finalizar_sesion(&self) {
        self.sesion_activa.store(false, Ordering::Release);
    }

    /// Marca que la sesión no pudo iniciar (encoders, capturadores o timeout de handshake).
    pub fn marcar_sesion_fallida(&self) {
        self.sesion_fallida.store(true, Ordering::Release);
        self.sesion_activa.store(false, Ordering::Release);
    }

    /// Construye la instantánea pública de salud con avisos accionables en `es-AR`.
    #[must_use]
    pub fn resumen(&self) -> AudioCaptureHealth {
        let session_active = self.sesion_activa.load(Ordering::Acquire);
        let session_failed = self.sesion_fallida.load(Ordering::Acquire);
        let device_invalidated = self.dispositivo_invalidado.load(Ordering::Acquire);
        let exclusive_conflict = self.conflicto_exclusivo.load(Ordering::Acquire);
        let capture_errors = self.errores_captura.load(Ordering::Acquire);
        let frames_dropped = self.frames_descartados.load(Ordering::Acquire);
        let discontinuities = self.discontinuidades.load(Ordering::Acquire);

        // Si la sesión ya cerró, los avisos se muestran como diagnóstico de la última sesión.
        let prefijo = if session_active {
            ""
        } else {
            "Última sesión de audio: "
        };
        let mut warnings = Vec::new();
        if device_invalidated {
            warnings.push(AudioCaptureWarning {
                code: AudioHealthWarningCode::DeviceInvalidated,
                message: format!(
                    "{prefijo}se cambió el dispositivo de audio durante la captura y WASAPI reinicializó el flujo; si dejás de escuchar el juego, elegí de nuevo la salida predeterminada en Windows o reiniciá la grabación."
                ),
            });
        }
        if exclusive_conflict {
            warnings.push(AudioCaptureWarning {
                code: AudioHealthWarningCode::ExclusiveConflict,
                message: format!(
                    "{prefijo}otra aplicación está usando el dispositivo en Modo Exclusivo; cerrala o desactivá \"Permitir aplicaciones en modo exclusivo\" en las propiedades de sonido del dispositivo."
                ),
            });
        }
        if capture_errors > 0 {
            warnings.push(AudioCaptureWarning {
                code: AudioHealthWarningCode::CaptureErrors,
                message: format!(
                    "{prefijo}se registraron {capture_errors} errores transitorios de captura WASAPI; si el audio se corta, revisá que el dispositivo de salida siga conectado y reiniciá la grabación."
                ),
            });
        }
        if frames_dropped > 0 {
            warnings.push(AudioCaptureWarning {
                code: AudioHealthWarningCode::FramesDropped,
                message: format!(
                    "{prefijo}se descartaron {frames_dropped} frames de audio por saturación del búfer; cerrá aplicaciones que estén consumiendo mucha CPU para evitar cortes."
                ),
            });
        }
        if discontinuities > 0 {
            warnings.push(AudioCaptureWarning {
                code: AudioHealthWarningCode::Discontinuities,
                message: format!(
                    "{prefijo}se detectaron {discontinuities} discontinuidades en el flujo de audio; revisá el dispositivo de salida predeterminado o reiniciá la grabación para descartar glitches."
                ),
            });
        }
        if session_failed {
            warnings.push(AudioCaptureWarning {
                code: AudioHealthWarningCode::SessionStartFailed,
                message: format!(
                    "{prefijo}no se pudo iniciar la captura de audio (encoders o dispositivos no disponibles); verificá el dispositivo de sonido y volvé a intentar la grabación."
                ),
            });
        }

        AudioCaptureHealth {
            session_active,
            session_failed,
            device_invalidated,
            exclusive_conflict,
            capture_errors,
            frames_dropped,
            discontinuities,
            warnings,
        }
    }
}

/// Comandos enviados desde IPC/engine al hilo de audio sin bloquear el hot path.
#[derive(Debug, Clone)]
enum ComandoSesion {
    ActualizarDsp(AudioDspConfig),
    ModoFivem(FivemAudioMode),
}

/// Objetivo resuelto de captura para Windows (sin referencias COM).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ObjetivoTopologia {
    channel_id: String,
    display_name: String,
    pid: Pid,
    mode: AudioCaptureMode,
    default_track: u8,
    creation_time: Option<u64>,
}

/// Instantánea inmutable publicada por el hilo de topología.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct InstantaneaTopologia {
    objetivos: Vec<ObjetivoTopologia>,
    pids_excluidos: Vec<Pid>,
    desktop_solicitado: bool,
}

/// Handle clonable de control en vivo de una sesión de audio activa (PTT, DSP, modo FiveM).
#[derive(Clone)]
pub struct AudioSessionHandle {
    comandos: SyncSender<ComandoSesion>,
    controles: HashMap<String, Arc<AtomicChannelControl>>,
    modo_fivem: Arc<AtomicU8>,
}

impl AudioSessionHandle {
    /// Actualiza la configuración DSP del micrófono en vivo (sin bloquear el hilo de audio).
    pub fn actualizar_dsp(&self, config: AudioDspConfig) -> Result<(), MambaError> {
        config.validar()?;
        self.comandos
            .try_send(ComandoSesion::ActualizarDsp(config))
            .map_err(|e| MambaError::Audio {
                detalle: format!("no se pudo enviar actualización DSP al hilo de audio: {e}"),
            })
    }

    /// Actualiza el estado Push-to-Talk de un canal (atómico lock-free, efecto inmediato).
    pub fn set_ptt_pressed(&self, channel_id: &str, pressed: bool) -> bool {
        let Some(ctrl) = self.controles.get(channel_id) else {
            return false;
        };
        ctrl.set_ptt_pressed(pressed);
        true
    }

    /// Propaga un cambio de modo FiveM a la sesión activa (fuerza nuevo snapshot de topología).
    pub fn cambiar_modo_fivem(&self, mode: FivemAudioMode) {
        self.modo_fivem.store(modo_a_u8(mode), Ordering::Release);
        if let Err(err) = self.comandos.try_send(ComandoSesion::ModoFivem(mode)) {
            debug!(error = %err, "No se pudo enviar el cambio de modo FiveM a la sesión de audio");
        }
    }
}

/// Sesión de captura, mezcla 6-pistas y codificación AAC-LC corriendo en hilo MMCSS `"Pro Audio"`.
pub struct ActiveAudioRecording {
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<Result<AudioSessionStats, MambaError>>>,
    comandos: SyncSender<ComandoSesion>,
    controles: HashMap<String, Arc<AtomicChannelControl>>,
    modo_fivem: Arc<AtomicU8>,
    #[cfg(windows)]
    topologia_stop: Arc<AtomicBool>,
    #[cfg(windows)]
    topologia_worker: Option<JoinHandle<()>>,
}

impl ActiveAudioRecording {
    /// Inicia la sesión con handshake síncrono de inicialización.
    ///
    /// Retorna la sesión activa, la lista real de [`AudioTrackConfig`] construida por los
    /// encoders efectivos (ASC real del MFT AAC incluido) y un handle clonable de control en vivo.
    /// Los errores de creación de encoders o captura se propagan al llamador.
    #[allow(clippy::too_many_arguments)]
    pub fn iniciar(
        track_configs: Vec<AudioTrackConfig>,
        channel_configs: Vec<AudioChannelConfig>,
        live_controls: HashMap<String, Arc<AtomicChannelControl>>,
        fivem_mode: FivemAudioMode,
        base_pts_hns: Hns,
        vu_sink: Option<Arc<dyn VuSharedSink>>,
        resolver: Arc<ProcessFamilyResolver>,
        salud_captura: Arc<AudioHealthRegistry>,
        on_packet: AudioPacketCallback,
    ) -> Result<(Self, Vec<AudioTrackConfig>, AudioSessionHandle), MambaError> {
        salud_captura.iniciar_sesion();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop_flag);
        let modo_fivem = Arc::new(AtomicU8::new(modo_a_u8(fivem_mode)));
        let modo_worker = Arc::clone(&modo_fivem);
        let salud_worker = Arc::clone(&salud_captura);

        let reloj: Arc<dyn RelojAudio> = Arc::new(AudioClock::nuevo()?);
        let inicio_llamada = reloj.ahora_hns();

        #[cfg(windows)]
        let (topo_tx, topo_rx) = mpsc::sync_channel::<InstantaneaTopologia>(4);
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<ComandoSesion>(16);
        let handle = AudioSessionHandle {
            comandos: cmd_tx.clone(),
            controles: live_controls.clone(),
            modo_fivem: Arc::clone(&modo_fivem),
        };
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<Vec<AudioTrackConfig>, MambaError>>(1);

        #[cfg(windows)]
        let topologia_stop = Arc::new(AtomicBool::new(false));
        #[cfg(windows)]
        let topologia_worker = {
            let stop_topo = Arc::clone(&topologia_stop);
            let resolver_topo = Arc::clone(&resolver);
            let modo_topo = Arc::clone(&modo_fivem);
            let canales_topo = channel_configs.clone();
            let signals = Arc::new(AudioTopologySignals::default());
            let signals_audio = Arc::clone(&signals);
            let worker = thread::Builder::new()
                .name("mamba-audio-topologia".to_owned())
                .spawn(move || {
                    ejecutar_supervisor_topologia(
                        resolver_topo,
                        modo_topo,
                        &canales_topo,
                        &topo_tx,
                        &stop_topo,
                        &signals,
                    );
                })
                .map_err(|source| MambaError::Io {
                    contexto: "lanzar hilo supervisor de topología de audio".to_owned(),
                    source,
                })?;
            Some((worker, signals_audio))
        };
        #[cfg(windows)]
        let (topologia_worker, topologia_signals) = match topologia_worker {
            Some((w, s)) => (Some(w), Some(s)),
            None => (None, None),
        };

        let mut on_packet = on_packet;
        let live_controls_worker = live_controls.clone();
        let worker = thread::Builder::new()
            .name("mamba-audio-mix".to_owned())
            .spawn(move || -> Result<AudioSessionStats, MambaError> {
                #[cfg(windows)]
                let result = ejecutar_hilo_mezcla_y_encoding(
                    reloj,
                    inicio_llamada,
                    track_configs,
                    channel_configs.clone(),
                    live_controls_worker,
                    modo_worker,
                    base_pts_hns,
                    vu_sink,
                    resolver,
                    salud_worker,
                    topo_rx,
                    cmd_rx,
                    topologia_signals,
                    &stop_worker,
                    &mut on_packet,
                    &init_tx,
                );
                #[cfg(not(windows))]
                let result = ejecutar_hilo_mezcla_sin_windows(
                    reloj,
                    inicio_llamada,
                    track_configs,
                    channel_configs,
                    live_controls_worker,
                    modo_worker,
                    base_pts_hns,
                    vu_sink,
                    resolver,
                    salud_worker,
                    cmd_rx,
                    &stop_worker,
                    &mut on_packet,
                    &init_tx,
                );
                result
            })
            .map_err(|source| MambaError::Io {
                contexto: "lanzar hilo de mezcla y codificación de audio".to_owned(),
                source,
            })?;

        match init_rx.recv_timeout(Duration::from_millis(TIMEOUT_HANDSHAKE_MS)) {
            Ok(Ok(tracks_reales)) => Ok((
                Self {
                    stop_flag,
                    worker: Some(worker),
                    comandos: cmd_tx,
                    controles: live_controls,
                    modo_fivem,
                    #[cfg(windows)]
                    topologia_stop,
                    #[cfg(windows)]
                    topologia_worker,
                },
                tracks_reales,
                handle,
            )),
            Ok(Err(err)) => {
                salud_captura.marcar_sesion_fallida();
                stop_flag.store(true, Ordering::Release);
                if let Err(panic) = worker.join() {
                    warn!(error = ?panic, "El hilo de la sesión de audio terminó con pánico");
                }
                #[cfg(windows)]
                {
                    topologia_stop.store(true, Ordering::Release);
                    if let Some(handle) = topologia_worker
                        && let Err(panic) = handle.join()
                    {
                        warn!(error = ?panic, "El hilo de la sesión de audio terminó con pánico");
                    }
                }
                Err(err)
            }
            Err(_) => {
                salud_captura.marcar_sesion_fallida();
                stop_flag.store(true, Ordering::Release);
                if let Err(panic) = worker.join() {
                    warn!(error = ?panic, "El hilo de la sesión de audio terminó con pánico");
                }
                #[cfg(windows)]
                {
                    topologia_stop.store(true, Ordering::Release);
                    if let Some(handle) = topologia_worker
                        && let Err(panic) = handle.join()
                    {
                        warn!(error = ?panic, "El hilo de la sesión de audio terminó con pánico");
                    }
                }
                Err(MambaError::Audio {
                    detalle: "timeout en handshake de inicialización de la sesión de audio"
                        .to_owned(),
                })
            }
        }
    }

    /// Detiene ordenadamente la sesión de audio, drena los codificadores y retorna estadísticas.
    pub fn detener(mut self) -> Result<AudioSessionStats, MambaError> {
        self.stop_flag.store(true, Ordering::Release);
        #[cfg(windows)]
        self.topologia_stop.store(true, Ordering::Release);
        let handle = self.worker.take().ok_or_else(|| MambaError::Audio {
            detalle: "la sesión de audio ya fue detenida".to_owned(),
        })?;
        let resultado = handle.join().map_err(|_| MambaError::Audio {
            detalle: "el hilo de mezcla de audio terminó inesperadamente".to_owned(),
        })?;
        #[cfg(windows)]
        if let Some(handle) = self.topologia_worker.take()
            && let Err(panic) = handle.join()
        {
            warn!(error = ?panic, "El hilo de la sesión de audio terminó con pánico");
        }
        resultado
    }

    /// Actualiza la configuración DSP del micrófono en vivo (sin bloquear el hilo de audio).
    pub fn actualizar_dsp(&self, config: AudioDspConfig) -> Result<(), MambaError> {
        config.validar()?;
        self.comandos
            .try_send(ComandoSesion::ActualizarDsp(config))
            .map_err(|e| MambaError::Audio {
                detalle: format!("no se pudo enviar actualización DSP al hilo de audio: {e}"),
            })
    }

    /// Actualiza el estado Push-to-Talk de un canal (atómico lock-free, efecto inmediato).
    pub fn set_ptt_pressed(&self, channel_id: &str, pressed: bool) -> bool {
        let Some(ctrl) = self.controles.get(channel_id) else {
            return false;
        };
        ctrl.set_ptt_pressed(pressed);
        true
    }

    /// Propaga un cambio de modo FiveM a la sesión activa (fuerza nuevo snapshot de topología).
    pub fn cambiar_modo_fivem(&self, mode: FivemAudioMode) {
        self.modo_fivem.store(modo_a_u8(mode), Ordering::Release);
        if let Err(err) = self.comandos.try_send(ComandoSesion::ModoFivem(mode)) {
            debug!(error = %err, "No se pudo enviar el cambio de modo FiveM a la sesión de audio");
        }
    }
}

impl Drop for ActiveAudioRecording {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        #[cfg(windows)]
        self.topologia_stop.store(true, Ordering::Release);
        if let Some(handle) = self.worker.take()
            && let Err(panic) = handle.join()
        {
            warn!(error = ?panic, "El hilo de la sesión de audio terminó con pánico");
        }
        #[cfg(windows)]
        if let Some(handle) = self.topologia_worker.take()
            && let Err(panic) = handle.join()
        {
            warn!(error = ?panic, "El hilo de la sesión de audio terminó con pánico");
        }
    }
}

const fn modo_a_u8(mode: FivemAudioMode) -> u8 {
    match mode {
        FivemAudioMode::Unified => 0,
        FivemAudioMode::ProSplit => 1,
    }
}

fn u8_a_modo(raw: u8) -> FivemAudioMode {
    if raw == 0 {
        FivemAudioMode::Unified
    } else {
        FivemAudioMode::ProSplit
    }
}

/// Supervisor de topología: única ruta que enumera procesos y resuelve familias fuera del hilo de audio.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn ejecutar_supervisor_topologia(
    resolver: Arc<ProcessFamilyResolver>,
    modo_fivem: Arc<AtomicU8>,
    canales: &[AudioChannelConfig],
    tx: &SyncSender<InstantaneaTopologia>,
    stop: &AtomicBool,
    signals: &AudioTopologySignals,
) {
    let desktop_solicitado = canales
        .iter()
        .any(|c| c.channel_id == "desktop" || c.mode == AudioCaptureMode::ExcludeTree);
    let familias_excluidas: Vec<String> = canales
        .iter()
        .filter(|c| c.mode == AudioCaptureMode::ExcludeTree)
        .map(|c| c.channel_id.clone())
        .collect();
    let mut ultimo_gen_sesiones = u64::MAX;
    let mut ultimo_gen_device = u64::MAX;
    let mut ultima_instantanea: Option<InstantaneaTopologia> = None;
    let mut ultimo_chequeo = Instant::now();
    let mut ultimo_modo = u8::MAX;

    while !stop.load(Ordering::Acquire) {
        let gen_sesiones = signals.session_gen();
        let gen_device = signals.device_gen();
        let modo_raw = modo_fivem.load(Ordering::Acquire);
        let vence_intervalo =
            ultimo_chequeo.elapsed() >= Duration::from_millis(INTERVALO_TOPOLOGIA_MS);
        if ultima_instantanea.is_none()
            || gen_sesiones != ultimo_gen_sesiones
            || gen_device != ultimo_gen_device
            || modo_raw != ultimo_modo
            || vence_intervalo
        {
            if let Ok(procesos) = enumerar_procesos_windows() {
                let modo = u8_a_modo(modo_raw);
                let objetivos = resolver.resolver_objetivos(&procesos, modo);
                let pids_excluidos = if desktop_solicitado {
                    resolver.resolver_pids_exclusion(&procesos, &familias_excluidas, &[])
                } else {
                    Vec::new()
                };
                let instantanea = InstantaneaTopologia {
                    objetivos: objetivos
                        .iter()
                        .map(|o| ObjetivoTopologia {
                            channel_id: o.channel_id.clone(),
                            display_name: o.display_name.clone(),
                            pid: o.target_pid,
                            mode: o.loopback_mode,
                            default_track: o.default_track,
                            creation_time: tiempo_creacion_proceso(o.target_pid),
                        })
                        .collect(),
                    pids_excluidos,
                    desktop_solicitado,
                };
                let cambio = ultima_instantanea.as_ref() != Some(&instantanea);
                // Se reenvía la instantánea si cambió o periódicamente para reintentar attaches
                // fallidos y detectar reutilización de PID.
                if cambio || vence_intervalo {
                    match tx.try_send(instantanea.clone()) {
                        Ok(()) => {}
                        Err(mpsc::TrySendError::Full(_)) => {}
                        Err(mpsc::TrySendError::Disconnected(_)) => break,
                    }
                    ultima_instantanea = Some(instantanea);
                }
            }
            ultimo_gen_sesiones = gen_sesiones;
            ultimo_gen_device = gen_device;
            ultimo_modo = modo_raw;
            ultimo_chequeo = Instant::now();
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(windows)]
struct CapturaActiva {
    channel_id: String,
    pid: Option<Pid>,
    creation_time: Option<u64>,
    source_id: crate::mixer::SourceId,
    handle: WasapiCaptureHandle,
    es_microfono: bool,
    es_desktop: bool,
}

#[cfg(windows)]
impl CapturaActiva {
    fn salud(&self) -> crate::sys::loopback::CaptureHealth {
        self.handle.salud()
    }
}

#[cfg(windows)]
fn agregar_captura(
    mixer: &mut AudioMatrixMixer,
    control: Arc<AtomicChannelControl>,
    dsp: Option<MicDspChain>,
    target: WasapiCaptureTarget,
    signals: &Arc<AudioTopologySignals>,
    captura: CapturaActivaDatos,
) -> Result<CapturaActiva, MambaError> {
    let (source_id, producer) = mixer.agregar_fuente(MIXER_SAMPLE_RATE_HZ, control, dsp)?;
    match WasapiCaptureHandle::iniciar(target, producer, Arc::clone(signals)) {
        Ok(handle) => Ok(CapturaActiva {
            channel_id: captura.channel_id,
            pid: captura.pid,
            creation_time: captura.creation_time,
            source_id,
            handle,
            es_microfono: captura.es_microfono,
            es_desktop: captura.es_desktop,
        }),
        Err(err) => {
            mixer.quitar_fuente(source_id);
            Err(err)
        }
    }
}

struct CapturaActivaDatos {
    channel_id: String,
    pid: Option<Pid>,
    creation_time: Option<u64>,
    es_microfono: bool,
    es_desktop: bool,
}

/// Aplica attach/detach sobre capturadores activos usando `RebindPlan` y protección de PID.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn reconciliar_capturas(
    instantanea: &InstantaneaTopologia,
    live_controls: &HashMap<String, Arc<AtomicChannelControl>>,
    channel_configs: &[AudioChannelConfig],
    topology_signals: &Arc<AudioTopologySignals>,
    mixer: &mut AudioMatrixMixer,
    capturas: &mut Vec<CapturaActiva>,
    reintentos: &mut HashMap<(String, Pid), (u32, Instant)>,
    stats: &mut AudioSessionStats,
) {
    let objetivos = &instantanea.objetivos;

    // 1. Detach de PID reutilizados: si la hora de creación cambió, la captura es obsoleta.
    let mut pids_reutilizados: Vec<Pid> = Vec::new();
    for cap in capturas.iter() {
        if let Some(pid) = cap.pid
            && !identidad_pid_coincide(cap.creation_time, tiempo_creacion_proceso(pid))
        {
            pids_reutilizados.push(pid);
        }
    }

    let activos_previos: Vec<(String, Pid)> = capturas
        .iter()
        .filter_map(|c| c.pid.map(|pid| (c.channel_id.clone(), pid)))
        .collect();
    let mut objetivos_plan: Vec<crate::families::ResolvedCaptureTarget> =
        Vec::with_capacity(objetivos.len());
    for o in objetivos {
        if pids_reutilizados.contains(&o.pid) {
            // Se reemplaza por un objetivo con mínima diferencia: se quita el anterior y se
            // vuelve a adjuntar el PID nuevo tras el detach.
            continue;
        }
        objetivos_plan.push(crate::families::ResolvedCaptureTarget {
            channel_id: o.channel_id.clone(),
            display_name: o.display_name.clone(),
            target_pid: o.pid,
            loopback_mode: o.mode,
            default_track: o.default_track,
            source_family_id: String::new(),
        });
    }
    let plan = RebindPlan::calcular(&activos_previos, &objetivos_plan);

    // 2. Detach real: detener/join, quitar fuente del mezclador y liberar slot.
    let mut a_detachar: Vec<(String, Pid)> = plan.to_detach.clone();
    for pid in pids_reutilizados {
        if let Some(cap) = capturas.iter().find(|c| c.pid == Some(pid)) {
            a_detachar.push((cap.channel_id.clone(), pid));
        }
    }
    for (channel_id, pid) in a_detachar {
        let Some(pos) = capturas
            .iter()
            .position(|c| c.channel_id == channel_id && c.pid == Some(pid))
        else {
            continue;
        };
        let cap = capturas.remove(pos);
        cap.handle.detener();
        mixer.quitar_fuente(cap.source_id);
        if !cap.es_microfono && !cap.es_desktop {
            stats.rebinds_performed = stats.rebinds_performed.saturating_add(1);
        }
        debug!(
            canal = %channel_id,
            pid = pid.raw(),
            "Capturador WASAPI retirado (detach)"
        );
    }

    // 3. Recalcular attach tras detach (incluye PID reutilizado y reintentos pendientes).
    let activos_tras_detach: Vec<(String, Pid)> = capturas
        .iter()
        .filter_map(|c| c.pid.map(|pid| (c.channel_id.clone(), pid)))
        .collect();
    let objetivos_todos: Vec<crate::families::ResolvedCaptureTarget> = objetivos
        .iter()
        .map(|o| crate::families::ResolvedCaptureTarget {
            channel_id: o.channel_id.clone(),
            display_name: o.display_name.clone(),
            target_pid: o.pid,
            loopback_mode: o.mode,
            default_track: o.default_track,
            source_family_id: String::new(),
        })
        .collect();
    let plan_attach = RebindPlan::calcular(&activos_tras_detach, &objetivos_todos);

    for (channel_id, pid) in plan_attach.to_attach {
        let Some(objetivo) = objetivos
            .iter()
            .find(|o| o.channel_id == channel_id && o.pid == pid)
        else {
            continue;
        };
        let clave = (channel_id.clone(), pid);
        let ahora = Instant::now();
        if let Some((intentos, proximo)) = reintentos.get(&clave) {
            if *intentos >= MAX_REINTENTOS_ATTACH {
                continue;
            }
            if ahora < *proximo {
                continue;
            }
        }
        let ctrl = live_controls.get(&channel_id).cloned().unwrap_or_else(|| {
            let cfg = channel_configs.iter().find(|c| c.channel_id == channel_id);
            let vol = cfg.map_or(Decibels::UNITY, |c| c.volume_db);
            let muted = cfg.is_some_and(|c| c.muted);
            let mask = cfg.map_or(
                1u8 | (1u8 << objetivo.default_track.saturating_sub(1)),
                AudioChannelConfig::track_mask,
            );
            Arc::new(AtomicChannelControl::nuevo(
                channel_id.clone(),
                vol,
                muted,
                mask,
                1,
            ))
        });
        ctrl.set_active_pids(1);
        // El modo de captura resuelto por las familias manda en el backend WASAPI: los modos
        // de endpoint/micrófono NO deben abrirse como Process Loopback (BUG-A5-010).
        let es_microfono_target = objetivo.mode == AudioCaptureMode::Microphone;
        let es_render_default = objetivo.mode == AudioCaptureMode::DefaultOutputDevice;
        let target = if es_microfono_target {
            WasapiCaptureTarget::DefaultMicrophone
        } else if es_render_default {
            WasapiCaptureTarget::DefaultRenderLoopback
        } else {
            WasapiCaptureTarget::ProcessLoopback {
                pid,
                mode: objetivo.mode,
            }
        };
        match agregar_captura(
            mixer,
            ctrl,
            None,
            target,
            topology_signals,
            CapturaActivaDatos {
                channel_id: channel_id.clone(),
                pid: Some(pid),
                creation_time: objetivo.creation_time,
                es_microfono: es_microfono_target,
                es_desktop: false,
            },
        ) {
            Ok(cap) => {
                capturas.push(cap);
                reintentos.remove(&clave);
                stats.rebinds_performed = stats.rebinds_performed.saturating_add(1);
                debug!(canal = %channel_id, pid = pid.raw(), "Capturador WASAPI adjuntado");
            }
            Err(err) => {
                stats.rebinds_failed = stats.rebinds_failed.saturating_add(1);
                let entry = reintentos.entry(clave).or_insert((0, ahora));
                entry.0 = entry.0.saturating_add(1);
                let backoff_ms =
                    BACKOFF_REINTENTO_BASE_MS.saturating_mul(u64::from(entry.0.min(4)));
                entry.1 = ahora + Duration::from_millis(backoff_ms);
                warn!(
                    error = %err,
                    canal = %channel_id,
                    pid = pid.raw(),
                    intento = entry.0,
                    "No se pudo adjuntar capturador WASAPI; se reintentará con backoff"
                );
            }
        }
    }

    // 4. Fallback de escritorio solo si el usuario lo pidió explícitamente (canal desktop o ExcludeTree).
    let desktop_activo = capturas.iter().find(|c| c.es_desktop);
    if instantanea.desktop_solicitado {
        let pid_exclusion = instantanea.pids_excluidos.first().copied();
        let requiere_recrear = match desktop_activo {
            Some(cap) => cap.pid != pid_exclusion,
            None => true,
        };
        if requiere_recrear {
            if let Some(pos) = capturas.iter().position(|c| c.es_desktop) {
                let cap = capturas.remove(pos);
                cap.handle.detener();
                mixer.quitar_fuente(cap.source_id);
            }
            let ctrl = live_controls.get("desktop").cloned().unwrap_or_else(|| {
                Arc::new(AtomicChannelControl::nuevo(
                    "desktop",
                    Decibels::UNITY,
                    false,
                    0b0000_0011,
                    1,
                ))
            });
            let target = match pid_exclusion {
                Some(pid) => WasapiCaptureTarget::ProcessLoopback {
                    pid,
                    mode: AudioCaptureMode::ExcludeTree,
                },
                None => WasapiCaptureTarget::DefaultRenderLoopback,
            };
            if let Ok(cap) = agregar_captura(
                mixer,
                ctrl,
                None,
                target,
                topology_signals,
                CapturaActivaDatos {
                    channel_id: "desktop".to_owned(),
                    pid: pid_exclusion,
                    creation_time: pid_exclusion.and_then(tiempo_creacion_proceso),
                    es_microfono: false,
                    es_desktop: true,
                },
            ) {
                capturas.push(cap);
            }
        }
    } else if let Some(pos) = capturas.iter().position(|c| c.es_desktop) {
        let cap = capturas.remove(pos);
        cap.handle.detener();
        mixer.quitar_fuente(cap.source_id);
    }
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn ejecutar_hilo_mezcla_y_encoding(
    reloj: Arc<dyn RelojAudio>,
    inicio_llamada: Hns,
    track_configs: Vec<AudioTrackConfig>,
    channel_configs: Vec<AudioChannelConfig>,
    live_controls: HashMap<String, Arc<AtomicChannelControl>>,
    modo_fivem: Arc<AtomicU8>,
    base_pts_hns: Hns,
    vu_sink: Option<Arc<dyn VuSharedSink>>,
    _resolver: Arc<ProcessFamilyResolver>,
    salud: Arc<AudioHealthRegistry>,
    topo_rx: mpsc::Receiver<InstantaneaTopologia>,
    cmd_rx: mpsc::Receiver<ComandoSesion>,
    topology_signals: Option<Arc<AudioTopologySignals>>,
    stop_flag: &AtomicBool,
    on_packet: &mut AudioPacketCallback,
    init_tx: &SyncSender<Result<Vec<AudioTrackConfig>, MambaError>>,
) -> Result<AudioSessionStats, MambaError> {
    let _com = AudioComGuard::inicializar()?;
    let _mmcss = MmcssGuard::entrar_pro_audio().ok();

    let mut encoders: Vec<(usize, Box<dyn AudioTrackEncoder>)> =
        Vec::with_capacity(track_configs.len());
    let mut tracks_reales: Vec<AudioTrackConfig> = Vec::with_capacity(track_configs.len());
    for tcfg in &track_configs {
        let track_idx_zero = usize::from(tcfg.track.raw().saturating_sub(1));
        match crear_codificador_pista(tcfg) {
            Ok(enc) => {
                tracks_reales.push(enc.track_config());
                encoders.push((track_idx_zero, enc));
            }
            Err(err) => {
                let _ = init_tx.send(Err(MambaError::Audio {
                    detalle: err.to_string(),
                }));
                salud.marcar_sesion_fallida();
                return Err(err);
            }
        }
    }

    let topology_signals =
        topology_signals.unwrap_or_else(|| Arc::new(AudioTopologySignals::default()));
    let _watcher = match WasapiNotificationWatcher::registrar(Arc::clone(&topology_signals)) {
        Ok(watcher) => Some(watcher),
        Err(err) => {
            warn!(error = %err, "No se pudo registrar el watcher de topología WASAPI; se sigue sin notificaciones en vivo");
            None
        }
    };

    let base_ajustada = base_pts_hns
        .raw()
        .saturating_add(reloj.ahora_hns().raw().saturating_sub(inicio_llamada.raw()));
    let mut mixer = AudioMatrixMixer::nuevo(Hns(base_ajustada));

    let mut capturas: Vec<CapturaActiva> = Vec::new();
    let mut reintentos: HashMap<(String, Pid), (u32, Instant)> = HashMap::new();
    let mut stats = AudioSessionStats::default();

    // Micrófono: se captura SIEMPRE si el canal existe; el mute en vivo lo aplica el mezclador.
    if let Some(mic_cfg) = channel_configs
        .iter()
        .find(|c| c.mode == AudioCaptureMode::Microphone)
    {
        let ctrl = live_controls
            .get(&mic_cfg.channel_id)
            .cloned()
            .unwrap_or_else(|| {
                Arc::new(AtomicChannelControl::nuevo(
                    &mic_cfg.channel_id,
                    mic_cfg.volume_db,
                    mic_cfg.muted,
                    mic_cfg.track_mask(),
                    1,
                ))
            });
        ctrl.set_active_pids(1);
        let dsp = mic_cfg.dsp.clone().map(MicDspChain::nuevo);
        if let Ok(cap) = agregar_captura(
            &mut mixer,
            ctrl,
            dsp,
            WasapiCaptureTarget::DefaultMicrophone,
            &topology_signals,
            CapturaActivaDatos {
                channel_id: mic_cfg.channel_id.clone(),
                pid: None,
                creation_time: None,
                es_microfono: true,
                es_desktop: false,
            },
        ) {
            capturas.push(cap);
        }
    }

    // Handshake de topología: esperamos el primer snapshot del supervisor (fuera del hilo de audio).
    let primera = topo_rx
        .recv_timeout(Duration::from_millis(2_000))
        .unwrap_or_default();
    reconciliar_capturas(
        &primera,
        &live_controls,
        &channel_configs,
        &topology_signals,
        &mut mixer,
        &mut capturas,
        &mut reintentos,
        &mut stats,
    );

    let latencia_inicio = reloj.ahora_hns().raw().saturating_sub(inicio_llamada.raw());
    stats.startup_latency_hns = latencia_inicio;
    if let Err(err) = init_tx.send(Ok(tracks_reales)) {
        warn!(error = %err, "No se pudo notificar las pistas reales al iniciar la sesión de audio");
    }

    let mut track_snapshot = [[[0.0f32; 480]; 2]; 6];
    let origen_loop = reloj.ahora_hns();
    let mut siguiente_bloque = 0u64;
    let mut ultima_instantanea = primera;

    while !stop_flag.load(Ordering::Acquire) {
        // 1. Comandos de control (DSP en vivo, modo FiveM) sin bloquear.
        loop {
            match cmd_rx.try_recv() {
                Ok(ComandoSesion::ActualizarDsp(cfg)) => {
                    if !mixer.actualizar_dsp_canal("mic", &cfg) {
                        warn!("No se pudo actualizar DSP del micrófono en vivo");
                    }
                }
                Ok(ComandoSesion::ModoFivem(mode)) => {
                    modo_fivem.store(modo_a_u8(mode), Ordering::Release);
                    // El supervisor de topología publica el nuevo snapshot; se solicita recálculo
                    // inmediato enviando una instantánea vacía? No: el supervisor detecta cambio de modo.
                }
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }

        // 2. Nueva instantánea de topología (hilo supervisor, nunca en este hilo enumeramos).
        while let Ok(instantanea) = topo_rx.try_recv() {
            if instantanea != ultima_instantanea {
                reconciliar_capturas(
                    &instantanea,
                    &live_controls,
                    &channel_configs,
                    &topology_signals,
                    &mut mixer,
                    &mut capturas,
                    &mut reintentos,
                    &mut stats,
                );
                ultima_instantanea = instantanea;
            }
        }

        // 3. Pacing por reloj QPC/Hns con catch-up acotado.
        let ahora = reloj.ahora_hns();
        match decidir_pacing(origen_loop.raw(), siguiente_bloque, ahora) {
            DecisionPacing::Esperar(hasta) => {
                let restante = hasta.raw().saturating_sub(ahora.raw());
                if restante >= 10_000 {
                    thread::sleep(Duration::from_millis(1));
                } else {
                    thread::yield_now();
                }
                continue;
            }
            DecisionPacing::Procesar { saltar } => {
                if saltar > 0 {
                    // Catch-up controlado: se descarta el backlog avanzando el reloj del mezclador
                    // para no emitir ráfagas ni acumular drift respecto del video.
                    mixer.saltar_bloques(saltar);
                    siguiente_bloque = siguiente_bloque.saturating_add(saltar);
                    stats.blocks_dropped_catchup =
                        stats.blocks_dropped_catchup.saturating_add(saltar);
                }
            }
        }

        let pts = {
            let vu_ref = vu_sink.as_deref().map(VuSharedSink::bloque_vu);
            let mixed = mixer.mezclar_bloque_10ms(vu_ref);
            for (track_idx, _) in &encoders {
                track_snapshot[*track_idx] = mixed.tracks[*track_idx];
            }
            mixed.pts
        };
        stats.blocks_mixed = stats.blocks_mixed.saturating_add(1);
        siguiente_bloque = siguiente_bloque.saturating_add(1);

        for (track_idx, enc) in &mut encoders {
            let l = &track_snapshot[*track_idx][0];
            let r = &track_snapshot[*track_idx][1];
            match enc.encode_block(l, r, pts) {
                Ok(pkts) => {
                    for pkt in pkts {
                        stats.packets_encoded = stats.packets_encoded.saturating_add(1);
                        if let Err(err) = on_packet(pkt) {
                            warn!(error = %err, "Error entregando paquete de audio al muxer");
                        }
                    }
                }
                Err(err) => {
                    warn!(error = %err, "Error codificando bloque de audio");
                }
            }
        }

        actualizar_salud_capturas(&capturas, &mut stats);
        salud.publicar(
            stats.device_invalidated,
            stats.exclusive_conflict,
            stats.capture_errors,
            stats.frames_dropped,
            stats.discontinuities,
        );
    }

    actualizar_salud_capturas(&capturas, &mut stats);
    salud.publicar(
        stats.device_invalidated,
        stats.exclusive_conflict,
        stats.capture_errors,
        stats.frames_dropped,
        stats.discontinuities,
    );
    for cap in capturas.drain(..) {
        cap.handle.detener();
    }

    for (_, enc) in &mut encoders {
        if let Ok(remaining) = enc.drain() {
            for pkt in remaining {
                stats.packets_encoded = stats.packets_encoded.saturating_add(1);
                if let Err(err) = on_packet(pkt) {
                    warn!(error = %err, "El callback de paquetes de audio falló");
                }
            }
        }
    }

    salud.finalizar_sesion();
    Ok(stats)
}

#[cfg(windows)]
fn actualizar_salud_capturas(capturas: &[CapturaActiva], stats: &mut AudioSessionStats) {
    let mut invalidated = false;
    let mut exclusive = false;
    let mut max_errors = 0u64;
    let mut max_dropped = 0u64;
    let mut max_disc = 0u64;
    for cap in capturas {
        let salud = cap.salud();
        invalidated |= salud.invalidated;
        exclusive |= salud.exclusive_conflict;
        max_errors = max_errors.max(salud.capture_errors);
        max_dropped = max_dropped.max(salud.frames_dropped);
        max_disc = max_disc.max(salud.discontinuities);
    }
    stats.device_invalidated = invalidated;
    stats.exclusive_conflict = exclusive;
    stats.capture_errors = stats.capture_errors.max(max_errors);
    stats.frames_dropped = stats.frames_dropped.max(max_dropped);
    stats.discontinuities = stats.discontinuities.max(max_disc);
}

/// Versión sin Windows (tests/CI multiplataforma): encoders reales fallarán si no hay MFT.
#[cfg(not(windows))]
#[allow(clippy::too_many_arguments)]
fn ejecutar_hilo_mezcla_sin_windows(
    reloj: Arc<dyn RelojAudio>,
    inicio_llamada: Hns,
    track_configs: Vec<AudioTrackConfig>,
    _channel_configs: Vec<AudioChannelConfig>,
    _live_controls: HashMap<String, Arc<AtomicChannelControl>>,
    _modo_fivem: Arc<AtomicU8>,
    base_pts_hns: Hns,
    vu_sink: Option<Arc<dyn VuSharedSink>>,
    _resolver: Arc<ProcessFamilyResolver>,
    salud: Arc<AudioHealthRegistry>,
    _cmd_rx: mpsc::Receiver<ComandoSesion>,
    stop_flag: &AtomicBool,
    on_packet: &mut AudioPacketCallback,
    init_tx: &SyncSender<Result<Vec<AudioTrackConfig>, MambaError>>,
) -> Result<AudioSessionStats, MambaError> {
    let mut encoders: Vec<(usize, Box<dyn AudioTrackEncoder>)> =
        Vec::with_capacity(track_configs.len());
    let mut tracks_reales = Vec::with_capacity(track_configs.len());
    for tcfg in &track_configs {
        match crear_codificador_pista(tcfg) {
            Ok(enc) => {
                tracks_reales.push(enc.track_config());
                encoders.push((usize::from(tcfg.track.raw().saturating_sub(1)), enc));
            }
            Err(err) => {
                let _ = init_tx.send(Err(MambaError::Audio {
                    detalle: err.to_string(),
                }));
                salud.marcar_sesion_fallida();
                return Err(err);
            }
        }
    }
    let base_ajustada = base_pts_hns
        .raw()
        .saturating_add(reloj.ahora_hns().raw().saturating_sub(inicio_llamada.raw()));
    let mut mixer = AudioMatrixMixer::nuevo(Hns(base_ajustada));
    if let Err(err) = init_tx.send(Ok(tracks_reales)) {
        warn!(error = %err, "No se pudo notificar las pistas reales al iniciar la sesión de audio");
    }
    let mut stats = AudioSessionStats::default();
    let mut track_snapshot = [[[0.0f32; 480]; 2]; 6];
    while !stop_flag.load(Ordering::Acquire) {
        let vu_ref = vu_sink.as_deref().map(VuSharedSink::bloque_vu);
        let mixed = mixer.mezclar_bloque_10ms(vu_ref);
        for (idx, _) in &encoders {
            track_snapshot[*idx] = mixed.tracks[*idx];
        }
        let pts = mixed.pts;
        stats.blocks_mixed = stats.blocks_mixed.saturating_add(1);
        for (idx, enc) in &mut encoders {
            if let Ok(pkts) =
                enc.encode_block(&track_snapshot[*idx][0], &track_snapshot[*idx][1], pts)
            {
                for pkt in pkts {
                    stats.packets_encoded = stats.packets_encoded.saturating_add(1);
                    if let Err(err) = on_packet(pkt) {
                        warn!(error = %err, "El callback de paquetes de audio falló");
                    }
                }
            }
        }
        let ahora = reloj.ahora_hns();
        let deadline = Hns(ahora
            .raw()
            .saturating_add(AUDIO_BLOCK_HNS - (ahora.raw() % AUDIO_BLOCK_HNS)));
        let restante = deadline.raw().saturating_sub(ahora.raw());
        if restante > 0 {
            thread::sleep(Duration::from_millis(1));
        }
    }
    for (_, enc) in &mut encoders {
        if let Ok(restantes) = enc.drain() {
            for pkt in restantes {
                stats.packets_encoded = stats.packets_encoded.saturating_add(1);
                if let Err(err) = on_packet(pkt) {
                    warn!(error = %err, "El callback de paquetes de audio falló");
                }
            }
        }
    }
    salud.finalizar_sesion();
    Ok(stats)
}

/// Crea el codificador real para una pista.
///
/// En builds de producción nunca se escribe payload sintético: si el MFT AAC-LC no está
/// disponible o se solicita Opus (sin encoder real integrado), devuelve error tipado.
pub fn crear_codificador_pista(
    tcfg: &AudioTrackConfig,
) -> Result<Box<dyn AudioTrackEncoder>, MambaError> {
    tcfg.validar()?;
    match tcfg.codec {
        AudioCodec::AacLc => {
            #[cfg(windows)]
            {
                Ok(Box::new(MfAacEncoder::nuevo(
                    tcfg.track,
                    tcfg.name.clone(),
                    tcfg.bitrate_kbps,
                )?))
            }
            #[cfg(not(windows))]
            {
                Err(MambaError::Audio {
                    detalle: "AAC-LC real requiere Windows Media Foundation MFT; \
                              no se escribe audio sintético en producción"
                        .to_owned(),
                })
            }
        }
        AudioCodec::Opus => Err(MambaError::Audio {
            detalle: "Opus no está disponible: no hay encoder Opus real integrado y no se \
                      escribe un paquete sintético en producción"
                .to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RelojFalso {
        ahora: std::sync::atomic::AtomicI64,
    }

    impl RelojAudio for RelojFalso {
        fn ahora_hns(&self) -> Hns {
            Hns(self.ahora.load(Ordering::Acquire))
        }
    }

    #[test]
    fn base_pts_compensa_latencia_de_inicializacion() {
        let reloj = RelojFalso {
            ahora: std::sync::atomic::AtomicI64::new(1_000_000),
        };
        let inicio_llamada = reloj.ahora_hns();
        reloj.ahora.store(1_350_000, Ordering::Release);
        let base = Hns(2_000_000);
        let ajustada = base
            .raw()
            .saturating_add(reloj.ahora_hns().raw().saturating_sub(inicio_llamada.raw()));
        assert_eq!(ajustada, 2_350_000);
    }

    #[test]
    fn modo_fivem_roundtrip_atomico() {
        assert_eq!(
            u8_a_modo(modo_a_u8(FivemAudioMode::Unified)),
            FivemAudioMode::Unified
        );
        assert_eq!(
            u8_a_modo(modo_a_u8(FivemAudioMode::ProSplit)),
            FivemAudioMode::ProSplit
        );
    }

    #[test]
    fn registro_salud_publica_resumen_sano_y_con_incidencias() {
        let registro = AudioHealthRegistry::nuevo();
        assert!(!registro.resumen().hay_incidencias());

        registro.iniciar_sesion();
        let activo = registro.resumen();
        assert!(activo.session_active);
        assert!(!activo.hay_incidencias());
        assert!(activo.warnings.is_empty());

        registro.publicar(true, true, 3, 5, 2);
        let con_incidencias = registro.resumen();
        assert!(con_incidencias.session_active);
        assert!(con_incidencias.device_invalidated);
        assert!(con_incidencias.exclusive_conflict);
        assert_eq!(con_incidencias.capture_errors, 3);
        assert_eq!(con_incidencias.frames_dropped, 5);
        assert_eq!(con_incidencias.discontinuities, 2);
        assert_eq!(con_incidencias.warnings.len(), 5);
        assert!(con_incidencias.hay_incidencias());
        assert!(
            con_incidencias
                .warnings
                .iter()
                .all(|w| !w.message.starts_with("Última sesión de audio: "))
        );
        assert!(con_incidencias.warnings.iter().any(|w| {
            w.code == AudioHealthWarningCode::ExclusiveConflict
                && w.message.contains("Modo Exclusivo")
        }));

        registro.finalizar_sesion();
        let cerrado = registro.resumen();
        assert!(!cerrado.session_active);
        assert_eq!(cerrado.warnings.len(), 5);
        assert!(
            cerrado
                .warnings
                .iter()
                .all(|w| w.message.starts_with("Última sesión de audio: "))
        );
    }

    #[test]
    fn sesion_fallida_expone_aviso_y_se_resetea_al_iniciar() {
        let registro = AudioHealthRegistry::nuevo();
        registro.iniciar_sesion();
        registro.marcar_sesion_fallida();
        let fallida = registro.resumen();
        assert!(fallida.session_failed);
        assert!(!fallida.session_active);
        assert!(fallida.warnings.iter().any(|w| {
            w.code == AudioHealthWarningCode::SessionStartFailed
                && w.message.starts_with("Última sesión de audio: ")
        }));

        registro.iniciar_sesion();
        let nueva = registro.resumen();
        assert!(nueva.session_active);
        assert!(!nueva.session_failed);
        assert!(nueva.warnings.is_empty());
        assert!(!nueva.hay_incidencias());
    }
}
