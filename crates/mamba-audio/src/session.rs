//! Sesión activa de captura, mezcla lock-free de 6 pistas y codificación AAC-LC/Opus
//! ejecutada en hilo dedicado MMCSS `"Pro Audio"` con re-enganche rápido `< 150 ms`.

use core::sync::atomic::{AtomicBool, Ordering};
use std::collections::HashMap;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mamba_common::audio::{AudioCaptureMode, AudioChannelConfig, AudioCodec, AudioTrackConfig};
use mamba_common::error::MambaError;
use mamba_common::ipc::FivemAudioMode;
use mamba_common::types::{Decibels, Hns, Pid};
use tracing::{debug, warn};

use crate::audio_encoder::{AudioTrackEncoder, PortableAudioEncoder};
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
};
#[cfg(windows)]
use crate::sys::soporta_process_loopback;

/// Estadísticas consolidadas de una sesión de audio multi-pista finalizada.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioSessionStats {
    /// Total de bloques de 10 ms mezclados.
    pub blocks_mixed: u64,
    /// Total de paquetes de audio comprimidos entregados al muxer.
    pub packets_encoded: u64,
    /// Cantidad de re-enganches dinámicos ejecutados (ej. reinicio de `ChromeBrowser`).
    pub rebinds_performed: u64,
}

/// Sesión de captura, mezcla 6-pistas y codificación AAC-LC/Opus corriendo en hilo MMCSS `"Pro Audio"`.
pub struct ActiveAudioRecording {
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<Result<AudioSessionStats, MambaError>>>,
}

impl ActiveAudioRecording {
    /// Inicia el hilo real-time MMCSS `"Pro Audio"` de mezcla de 6 pistas, VU 60 Hz y codificación.
    pub fn iniciar(
        track_configs: Vec<AudioTrackConfig>,
        channel_configs: Vec<AudioChannelConfig>,
        live_controls: HashMap<String, Arc<AtomicChannelControl>>,
        fivem_mode: FivemAudioMode,
        base_pts_hns: Hns,
        vu_sink: Option<Arc<dyn VuSharedSink>>,
        mut on_packet: AudioPacketCallback,
    ) -> Result<Self, MambaError> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop_flag);

        let worker = thread::Builder::new()
            .name("mamba-audio-mix".to_owned())
            .spawn(move || -> Result<AudioSessionStats, MambaError> {
                ejecutar_hilo_mezcla_y_encoding(
                    track_configs,
                    channel_configs,
                    live_controls,
                    fivem_mode,
                    base_pts_hns,
                    vu_sink,
                    &stop_worker,
                    &mut on_packet,
                )
            })
            .map_err(|source| MambaError::Io {
                contexto: "lanzar hilo de mezcla y codificación de audio".to_owned(),
                source,
            })?;

        Ok(Self {
            stop_flag,
            worker: Some(worker),
        })
    }

    /// Detiene ordenadamente la sesión de audio, drena los codificadores AAC/Opus y retorna estadísticas.
    pub fn detener(mut self) -> Result<AudioSessionStats, MambaError> {
        self.stop_flag.store(true, Ordering::Release);
        let handle = self.worker.take().ok_or_else(|| MambaError::Audio {
            detalle: "la sesión de audio ya fue detenida".to_owned(),
        })?;
        handle.join().map_err(|_| MambaError::Audio {
            detalle: "el hilo de mezcla de audio terminó inesperadamente".to_owned(),
        })?
    }
}

impl Drop for ActiveAudioRecording {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn ejecutar_hilo_mezcla_y_encoding(
    track_configs: Vec<AudioTrackConfig>,
    channel_configs: Vec<AudioChannelConfig>,
    live_controls: HashMap<String, Arc<AtomicChannelControl>>,
    fivem_mode: FivemAudioMode,
    base_pts_hns: Hns,
    vu_sink: Option<Arc<dyn VuSharedSink>>,
    stop_flag: &AtomicBool,
    on_packet: &mut AudioPacketCallback,
) -> Result<AudioSessionStats, MambaError> {
    #[cfg(windows)]
    let _com = AudioComGuard::inicializar()?;
    #[cfg(windows)]
    let _mmcss = MmcssGuard::entrar_pro_audio().ok();

    let mut encoders: Vec<(usize, Box<dyn AudioTrackEncoder>)> =
        Vec::with_capacity(track_configs.len());
    for tcfg in &track_configs {
        let track_idx_zero = usize::from(tcfg.track.raw().saturating_sub(1));
        encoders.push((track_idx_zero, crear_codificador_pista(tcfg)?));
    }

    let mut mixer = AudioMatrixMixer::nuevo(base_pts_hns);

    #[cfg(windows)]
    let topology_signals = Arc::new(AudioTopologySignals::default());
    #[cfg(windows)]
    let _watcher = WasapiNotificationWatcher::registrar(Arc::clone(&topology_signals)).ok();

    #[cfg(windows)]
    let mut active_captures: Vec<WasapiCaptureHandle> = Vec::new();
    #[cfg(windows)]
    let mut attached_pids: Vec<(String, Pid)> = Vec::new();
    #[cfg(windows)]
    let resolver = ProcessFamilyResolver::desde_ssot_embebido()?;
    #[cfg(windows)]
    let loopback_ok = soporta_process_loopback();

    #[cfg(windows)]
    inicializar_capturadores_windows(
        &channel_configs,
        &live_controls,
        fivem_mode,
        loopback_ok,
        &resolver,
        &topology_signals,
        &mut mixer,
        &mut active_captures,
        &mut attached_pids,
    );

    let _ = (&channel_configs, &live_controls, fivem_mode);

    let mut stats = AudioSessionStats::default();
    let start_instant = Instant::now();
    // Buffer fijo pre-asignado en pila (6 pistas x 2 canales x 480 f32): cero alocaciones por tick
    let mut track_snapshot = [[[0.0f32; 480]; 2]; 6];
    #[cfg(windows)]
    let mut last_session_gen = topology_signals.session_gen();
    #[cfg(windows)]
    let mut last_rebind_check = Instant::now();

    while !stop_flag.load(Ordering::Acquire) {
        let target_elapsed = Duration::from_millis(stats.blocks_mixed.saturating_mul(10));
        let now_elapsed = start_instant.elapsed();
        if now_elapsed < target_elapsed {
            let wait = target_elapsed.saturating_sub(now_elapsed);
            if wait > Duration::from_millis(1) {
                thread::sleep(wait.min(Duration::from_millis(8)));
            } else {
                thread::yield_now();
            }
            continue;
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

        // Vigilancia rápida (< 150 ms) para re-enganche si reinicia FiveM ChromeBrowser
        #[cfg(windows)]
        if loopback_ok
            && (topology_signals.session_gen() != last_session_gen
                || last_rebind_check.elapsed() >= Duration::from_millis(120))
        {
            last_session_gen = topology_signals.session_gen();
            last_rebind_check = Instant::now();
            reenganchar_procesos_nuevos(
                &resolver,
                fivem_mode,
                &live_controls,
                &topology_signals,
                &mut mixer,
                &mut active_captures,
                &mut attached_pids,
                &mut stats,
            );
        }
    }

    #[cfg(windows)]
    for cap in active_captures {
        cap.detener();
    }

    for (_, enc) in &mut encoders {
        if let Ok(remaining) = enc.drain() {
            for pkt in remaining {
                stats.packets_encoded = stats.packets_encoded.saturating_add(1);
                let _ = on_packet(pkt);
            }
        }
    }

    Ok(stats)
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn inicializar_capturadores_windows(
    channel_configs: &[AudioChannelConfig],
    live_controls: &HashMap<String, Arc<AtomicChannelControl>>,
    fivem_mode: FivemAudioMode,
    loopback_ok: bool,
    resolver: &ProcessFamilyResolver,
    topology_signals: &Arc<AudioTopologySignals>,
    mixer: &mut AudioMatrixMixer,
    active_captures: &mut Vec<WasapiCaptureHandle>,
    attached_pids: &mut Vec<(String, Pid)>,
) {
    if let Some(mic_cfg) = channel_configs
        .iter()
        .find(|c| c.mode == AudioCaptureMode::Microphone)
        && !mic_cfg.muted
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
        let prod = mixer.agregar_fuente(MIXER_SAMPLE_RATE_HZ, ctrl, dsp);
        if let Ok(cap) = WasapiCaptureHandle::iniciar(
            WasapiCaptureTarget::DefaultMicrophone,
            prod,
            Arc::clone(topology_signals),
        ) {
            active_captures.push(cap);
        }
    }

    if loopback_ok && let Ok(procs) = enumerar_procesos_windows() {
        let objetivos = resolver.resolver_objetivos(&procs, fivem_mode);
        for obj in &objetivos {
            let ctrl = live_controls
                .get(&obj.channel_id)
                .cloned()
                .unwrap_or_else(|| {
                    Arc::new(AtomicChannelControl::nuevo(
                        &obj.channel_id,
                        Decibels::UNITY,
                        false,
                        1u8 | (1u8 << (obj.default_track.saturating_sub(1))),
                        1,
                    ))
                });
            ctrl.set_active_pids(1);
            let prod = mixer.agregar_fuente(MIXER_SAMPLE_RATE_HZ, ctrl, None);
            if let Ok(cap) = WasapiCaptureHandle::iniciar(
                WasapiCaptureTarget::ProcessLoopback {
                    pid: obj.target_pid,
                    mode: obj.loopback_mode,
                },
                prod,
                Arc::clone(topology_signals),
            ) {
                active_captures.push(cap);
                attached_pids.push((obj.channel_id.clone(), obj.target_pid));
            }
        }
    }

    if attached_pids.is_empty() {
        let desktop_ctrl = Arc::new(AtomicChannelControl::nuevo(
            "desktop",
            Decibels::UNITY,
            false,
            0b0000_0011,
            1,
        ));
        let prod = mixer.agregar_fuente(MIXER_SAMPLE_RATE_HZ, desktop_ctrl, None);
        let target = if loopback_ok {
            WasapiCaptureTarget::ProcessLoopback {
                pid: Pid(std::process::id()),
                mode: AudioCaptureMode::ExcludeTree,
            }
        } else {
            WasapiCaptureTarget::DefaultRenderLoopback
        };
        if let Ok(cap) = WasapiCaptureHandle::iniciar(target, prod, Arc::clone(topology_signals)) {
            active_captures.push(cap);
        }
    }
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn reenganchar_procesos_nuevos(
    resolver: &ProcessFamilyResolver,
    fivem_mode: FivemAudioMode,
    live_controls: &HashMap<String, Arc<AtomicChannelControl>>,
    topology_signals: &Arc<AudioTopologySignals>,
    mixer: &mut AudioMatrixMixer,
    active_captures: &mut Vec<WasapiCaptureHandle>,
    attached_pids: &mut Vec<(String, Pid)>,
    stats: &mut AudioSessionStats,
) {
    let Ok(procs) = enumerar_procesos_windows() else {
        return;
    };
    let objetivos = resolver.resolver_objetivos(&procs, fivem_mode);
    let plan = RebindPlan::calcular(attached_pids, &objetivos);
    if !plan.tiene_cambios() {
        return;
    }

    debug!(
        attach = plan.to_attach.len(),
        detach = plan.to_detach.len(),
        "Re-enganche dinámico de procesos FiveM/Audio detectado"
    );
    for (ch_id, new_pid) in plan.to_attach {
        let ctrl = live_controls.get(&ch_id).cloned().unwrap_or_else(|| {
            Arc::new(AtomicChannelControl::nuevo(
                &ch_id,
                Decibels::UNITY,
                false,
                0b0000_0011,
                1,
            ))
        });
        let prod = mixer.agregar_fuente(MIXER_SAMPLE_RATE_HZ, ctrl, None);
        if let Ok(cap) = WasapiCaptureHandle::iniciar(
            WasapiCaptureTarget::ProcessLoopback {
                pid: new_pid,
                mode: AudioCaptureMode::IncludeTree,
            },
            prod,
            Arc::clone(topology_signals),
        ) {
            active_captures.push(cap);
            attached_pids.push((ch_id, new_pid));
            stats.rebinds_performed = stats.rebinds_performed.saturating_add(1);
        }
    }
}

/// Crea el codificador apropiado para una pista (AAC-LC MFT nativo en Windows u Opus portable).
pub fn crear_codificador_pista(
    tcfg: &AudioTrackConfig,
) -> Result<Box<dyn AudioTrackEncoder>, MambaError> {
    match tcfg.codec {
        AudioCodec::AacLc => {
            #[cfg(windows)]
            {
                match MfAacEncoder::nuevo(tcfg.track, tcfg.name.clone(), tcfg.bitrate_kbps) {
                    Ok(enc) => Ok(Box::new(enc)),
                    Err(err) => {
                        warn!(
                            error = %err,
                            track = tcfg.track.raw(),
                            "AAC MFT no disponible; usando fallback portable para pista"
                        );
                        Ok(Box::new(PortableAudioEncoder::nuevo(
                            tcfg.track,
                            tcfg.name.clone(),
                            tcfg.codec,
                            tcfg.bitrate_kbps,
                        )?))
                    }
                }
            }
            #[cfg(not(windows))]
            {
                Ok(Box::new(PortableAudioEncoder::nuevo(
                    tcfg.track,
                    tcfg.name.clone(),
                    tcfg.codec,
                    tcfg.bitrate_kbps,
                )?))
            }
        }
        AudioCodec::Opus => Ok(Box::new(PortableAudioEncoder::nuevo(
            tcfg.track,
            tcfg.name.clone(),
            AudioCodec::Opus,
            tcfg.bitrate_kbps,
        )?)),
    }
}
