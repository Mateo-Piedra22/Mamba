//! Mezclador Lock-Free Float32 Stereo 48 kHz con matriz de 6 pistas y telemetría VU 50 Hz.
//!
//! Diseñado para ejecutarse dentro de un hilo MMCSS `"Pro Audio"`:
//! - **Cero alocaciones** y **cero mutex bloqueantes** en [`AudioMatrixMixer::mezclar_bloque_10ms`].
//! - Reloj exacto basado en [`Samples`] → [`Hns`] (sin acumulación de flotantes, cero drift).
//! - **Track 1 siempre es Master Mix** y **Tracks 2..6** stems aislados (Juego, NUI, Mic,
//!   Discord, Extra); **todas las pistas** pasan por su limitador de pico de muestra `-0.5 dBFS`.
//! - Publicación VU con protocolo seqlock cada 2 bloques de 10 ms (`50 Hz`) en [`VuSharedBlock`].

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::Arc;

use mamba_common::audio::{AUDIO_BLOCK_FRAMES_10MS, AudioDspConfig};
use mamba_common::constants::{AUDIO_SAMPLE_RATE_HZ, MAX_AUDIO_TRACK, VU_MAX_CHANNELS};
use mamba_common::error::MambaError;
use mamba_common::ipc::fnv1a_hex_64;
use mamba_common::types::{Decibels, Hns, Samples};
use mamba_common::vu::VuSharedBlock;
use rtrb::{Consumer, Producer, RingBuffer};

use crate::dsp::{MicDspChain, SamplePeakLimiter};
use crate::resampler::AntiDriftResampler;

/// Frecuencia de muestreo universal del mezclador (`48_000 Hz`).
pub const MIXER_SAMPLE_RATE_HZ: u32 = AUDIO_SAMPLE_RATE_HZ;

/// Cantidad de frames estéreo por ciclo del mezclador (`480` = 10 ms exactos = `100_000 HNS`).
pub const MIXER_BLOCK_FRAMES: usize = AUDIO_BLOCK_FRAMES_10MS;

/// Cantidad total de pistas en la matriz de salida (`Track 1 Master` + `Tracks 2..6 Stems`).
pub const MIXER_TRACK_COUNT: usize = MAX_AUDIO_TRACK as usize;

/// Capacidad por defecto de cada ring buffer SPSC de fuente (~250 ms estéreo @ 48 kHz).
pub const DEFAULT_SPSC_RING_SAMPLES: usize = (MIXER_SAMPLE_RATE_HZ as usize / 4) * 2;

/// Cadencia real de publicación VU: cada 2 bloques de 10 ms (20 ms = 50 Hz).
pub const VU_RATE_HZ: u32 = 50;
const VU_PUBLISH_INTERVAL_BLOCKS: u32 = 2;

/// Identificador estable de una fuente registrada en el mezclador.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SourceId(u64);

/// Tope duro de fuentes simultáneas (coincide con las ranuras VU disponibles: 31).
pub const MIXER_MAX_SOURCES: usize = VU_MAX_CHANNELS.saturating_sub(1);

/// Controles atómicos lock-free de un canal de audio manipulables desde IPC en vivo.
#[derive(Debug)]
pub struct AtomicChannelControl {
    /// Identificador estable del canal (ej. `"fivem-game"`, `"mic"`).
    channel_id: String,
    /// Hash FNV-1a de 64 bits del `channel_id` escrito en `VuChannelSlot.channel_hash`.
    channel_hash: u64,
    /// Ganancia lineal (`f32::to_bits()`) leída con `Ordering::Relaxed`.
    volume_linear_bits: AtomicU32,
    /// Muteo inmediato del canal.
    muted: AtomicBool,
    /// Máscara de pistas `1..=6` (`bit 0 = Track 1 Master Mix`, `bit 1 = Track 2`, ...).
    track_mask: AtomicU8,
    /// Cantidad de PIDs vivos actualmente vinculados a este canal (visible en VU SHM).
    active_pids_count: AtomicU32,
    /// Estado actual de la tecla Push-to-Talk (solo relevante para el canal micrófono).
    ptt_pressed: AtomicBool,
}

impl AtomicChannelControl {
    /// Crea un bloque de control atómico inicializado con ganancia en dB y máscara de pistas.
    #[must_use]
    pub fn nuevo(
        channel_id: impl Into<String>,
        volume_db: Decibels,
        muted: bool,
        track_mask: u8,
        active_pids_count: u32,
    ) -> Self {
        let id = channel_id.into();
        let hash = fnv1a_u64(&id);
        Self {
            channel_id: id,
            channel_hash: hash,
            volume_linear_bits: AtomicU32::new(volume_db.to_linear().to_bits()),
            muted: AtomicBool::new(muted),
            track_mask: AtomicU8::new(track_mask),
            active_pids_count: AtomicU32::new(active_pids_count),
            // PTT arranca liberado (false): sin tecla presionada el micrófono queda gateado.
            ptt_pressed: AtomicBool::new(false),
        }
    }

    /// Estado actual de la tecla Push-to-Talk (lectura atómica para el mezclador).
    #[must_use]
    pub fn ptt_pressed(&self) -> bool {
        self.ptt_pressed.load(Ordering::Relaxed)
    }

    /// Identificador textual del canal.
    #[must_use]
    pub fn channel_id(&self) -> &str {
        &self.channel_id
    }

    /// Hash estable de 64 bits usado en `VuChannelSlot`.
    #[must_use]
    pub const fn channel_hash(&self) -> u64 {
        self.channel_hash
    }

    /// Actualiza volumen (dB), muteo y máscara de pistas sin bloquear el hilo de audio.
    pub fn actualizar_parametros(&self, volume_db: Decibels, muted: bool, track_mask: u8) {
        self.volume_linear_bits
            .store(volume_db.to_linear().to_bits(), Ordering::Relaxed);
        self.muted.store(muted, Ordering::Relaxed);
        self.track_mask.store(track_mask, Ordering::Relaxed);
    }

    /// Actualiza la cantidad de PIDs activos asociados al canal (ej. 2 en FiveM Unificado).
    pub fn set_active_pids(&self, count: u32) {
        self.active_pids_count.store(count, Ordering::Relaxed);
    }

    /// Actualiza el estado de la tecla Push-to-Talk en tiempo real.
    pub fn set_ptt_pressed(&self, pressed: bool) {
        self.ptt_pressed.store(pressed, Ordering::Relaxed);
    }

    #[inline]
    fn volume_linear(&self) -> f32 {
        f32::from_bits(self.volume_linear_bits.load(Ordering::Relaxed))
    }

    #[inline]
    fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    #[inline]
    fn track_mask(&self) -> u8 {
        self.track_mask.load(Ordering::Relaxed)
    }

    #[inline]
    fn active_pids(&self) -> u32 {
        self.active_pids_count.load(Ordering::Relaxed)
    }
}

/// Acumulador de estadísticas VU por canal entre publicaciones de 60 Hz.
#[derive(Debug, Default)]
struct VuAccumulator {
    sum_sq_l: f32,
    sum_sq_r: f32,
    peak_l: f32,
    peak_r: f32,
    clipped: bool,
    samples_acc: u32,
}

impl VuAccumulator {
    #[inline]
    fn acumular(&mut self, left: &[f32; MIXER_BLOCK_FRAMES], right: &[f32; MIXER_BLOCK_FRAMES]) {
        for i in 0..MIXER_BLOCK_FRAMES {
            let l = left[i];
            let r = right[i];
            let al = l.abs();
            let ar = r.abs();
            self.sum_sq_l += l * l;
            self.sum_sq_r += r * r;
            if al > self.peak_l {
                self.peak_l = al;
            }
            if ar > self.peak_r {
                self.peak_r = ar;
            }
            if al >= 0.999 || ar >= 0.999 {
                self.clipped = true;
            }
        }
        #[allow(clippy::cast_possible_truncation)]
        {
            self.samples_acc = self.samples_acc.saturating_add(MIXER_BLOCK_FRAMES as u32);
        }
    }

    #[inline]
    fn extraer_y_reiniciar(&mut self) -> (f32, f32, f32, f32, bool) {
        let n = self.samples_acc.max(1) as f32;
        let rms_l = (self.sum_sq_l / n).sqrt();
        let rms_r = (self.sum_sq_r / n).sqrt();
        let peak_l = self.peak_l;
        let peak_r = self.peak_r;
        let clipped = self.clipped;

        self.reiniciar();

        (rms_l, rms_r, peak_l, peak_r, clipped)
    }

    /// Descarta la ventana acumulada sin publicar (evita acumulación indefinida sin sink VU).
    #[inline]
    fn reiniciar(&mut self) {
        self.sum_sq_l = 0.0;
        self.sum_sq_r = 0.0;
        self.peak_l = 0.0;
        self.peak_r = 0.0;
        self.clipped = false;
        self.samples_acc = 0;
    }
}

/// Fuente de entrada registrada en el mezclador lock-free.
struct MixerSourceSlot {
    id: SourceId,
    consumer: Consumer<f32>,
    resampler: AntiDriftResampler,
    dsp: Option<MicDspChain>,
    control: Arc<AtomicChannelControl>,
    vu: VuAccumulator,
}

/// Resultado de un ciclo de mezcla de 10 ms (`480` frames estéreo @ 48 kHz) para las 6 pistas.
pub struct MixedAudioBlock<'a> {
    /// Marca temporal exacta en [`Hns`] calculada desde [`Samples`] acumulados (cero drift).
    pub pts: Hns,
    /// Duración exacta del bloque (`100_000 HNS` = 10 ms).
    pub duration: Hns,
    /// Buffers de salida `[track_0_to_5][0=left, 1=right][0..480]`.
    pub tracks: &'a [[[f32; MIXER_BLOCK_FRAMES]; 2]; MIXER_TRACK_COUNT],
    /// Indica si se publicó una actualización de VU al `VuSharedBlock` en este ciclo.
    pub vu_published: bool,
}

/// Mezclador lock-free Float32 Stereo 48 kHz de 6 pistas simultáneas.
pub struct AudioMatrixMixer {
    slots: Vec<Option<MixerSourceSlot>>,
    next_source_id: u64,
    fuentes_rechazadas: u64,
    scratch_left: [f32; MIXER_BLOCK_FRAMES],
    scratch_right: [f32; MIXER_BLOCK_FRAMES],
    track_buffers: [[[f32; MIXER_BLOCK_FRAMES]; 2]; MIXER_TRACK_COUNT],
    limiters: [SamplePeakLimiter; MIXER_TRACK_COUNT],
    master_vu: VuAccumulator,
    master_hash: u64,
    samples_produced: Samples,
    base_pts_hns: Hns,
    vu_blocks_since_publish: u32,
}

impl AudioMatrixMixer {
    /// Crea un mezclador vacío con todos los buffers de mezcla pre-asignados.
    #[must_use]
    pub fn nuevo(base_pts_hns: Hns) -> Self {
        Self {
            slots: Vec::with_capacity(MIXER_MAX_SOURCES),
            next_source_id: 1,
            fuentes_rechazadas: 0,
            scratch_left: [0.0; MIXER_BLOCK_FRAMES],
            scratch_right: [0.0; MIXER_BLOCK_FRAMES],
            track_buffers: [[[0.0; MIXER_BLOCK_FRAMES]; 2]; MIXER_TRACK_COUNT],
            limiters: [SamplePeakLimiter::master_default(); MIXER_TRACK_COUNT],
            master_vu: VuAccumulator::default(),
            master_hash: fnv1a_u64("master"),
            samples_produced: Samples::ZERO,
            base_pts_hns,
            vu_blocks_since_publish: 0,
        }
    }

    /// Registra una nueva fuente de audio antes del ciclo real-time y devuelve su
    /// identificador y el productor SPSC lock-free (`rtrb::Producer<f32>`).
    ///
    /// Reutiliza slots libres y rechaza con error tipado si se alcanza [`MIXER_MAX_SOURCES`]
    /// o si la tasa de muestreo de entrada es inválida.
    pub fn agregar_fuente(
        &mut self,
        source_sample_rate_hz: u32,
        control: Arc<AtomicChannelControl>,
        dsp: Option<MicDspChain>,
    ) -> Result<(SourceId, Producer<f32>), MambaError> {
        let resampler = AntiDriftResampler::nuevo(source_sample_rate_hz)?;
        let libres = self.slots.iter().position(Option::is_none);
        if libres.is_none() && self.slots.len() >= MIXER_MAX_SOURCES {
            self.fuentes_rechazadas = self.fuentes_rechazadas.saturating_add(1);
            return Err(MambaError::Audio {
                detalle: format!(
                    "límite de fuentes del mezclador alcanzado ({MIXER_MAX_SOURCES}); retire una fuente antes de agregar otra"
                ),
            });
        }
        let (producer, consumer) = RingBuffer::<f32>::new(DEFAULT_SPSC_RING_SAMPLES);
        let id = SourceId(self.next_source_id);
        self.next_source_id = self.next_source_id.saturating_add(1);
        let slot = Some(MixerSourceSlot {
            id,
            consumer,
            resampler,
            dsp,
            control,
            vu: VuAccumulator::default(),
        });
        if let Some(idx) = libres {
            self.slots[idx] = slot;
        } else {
            self.slots.push(slot);
        }
        Ok((id, producer))
    }

    /// Retira una fuente del mezclador y libera su slot para reutilización.
    ///
    /// Devuelve `true` si la fuente existía; el `Producer` del capturador debe descartarse
    /// para que el consumidor spsc detecte el cierre.
    pub fn quitar_fuente(&mut self, id: SourceId) -> bool {
        let Some(pos) = self
            .slots
            .iter()
            .position(|slot| slot.as_ref().is_some_and(|s| s.id == id))
        else {
            return false;
        };
        let _ = self.slots[pos].take();
        true
    }

    /// Cantidad total de muestras por canal producidas hasta el momento.
    #[must_use]
    pub const fn samples_produced(&self) -> Samples {
        self.samples_produced
    }

    /// Avanza el reloj interno del mezclador `bloques` de 10 ms sin mezclar audio
    /// (catch-up acotado tras un atraso del hilo, manteniendo PTS alineado al reloj maestro).
    pub fn saltar_bloques(&mut self, bloques: u64) {
        let muestras = bloques.saturating_mul(MIXER_BLOCK_FRAMES as u64);
        self.samples_produced = Samples(self.samples_produced.raw().saturating_add(muestras));
    }

    /// Actualiza en vivo la configuración DSP de la fuente asociada a un canal (sin bloquear audio).
    pub fn actualizar_dsp_canal(&mut self, channel_id: &str, config: &AudioDspConfig) -> bool {
        for slot in self.slots.iter_mut().flatten() {
            if slot.control.channel_id() == channel_id
                && let Some(dsp) = slot.dsp.as_mut()
            {
                dsp.actualizar_config(config.clone());
                return true;
            }
        }
        false
    }

    /// Cantidad de fuentes registradas actualmente en el mezclador.
    #[must_use]
    pub fn cantidad_fuentes(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    /// Fuentes rechazadas por límite de capacidad (diagnóstico).
    #[must_use]
    pub const fn fuentes_rechazadas(&self) -> u64 {
        self.fuentes_rechazadas
    }

    /// Ejecuta un ciclo exacto de `10 ms` (`480` frames estéreo @ `48 kHz`) sobre las 6 pistas.
    ///
    /// **Garantía de hot path**: CERO alocaciones heap y CERO mutex bloqueantes.
    pub fn mezclar_bloque_10ms(&mut self, vu_block: Option<&VuSharedBlock>) -> MixedAudioBlock<'_> {
        // 1. Limpiamos los 6 buffers de pistas pre-asignados
        for track in &mut self.track_buffers {
            track[0].fill(0.0);
            track[1].fill(0.0);
        }

        // 2. Mezclamos cada fuente activa desde su SPSC lock-free
        for src in self.slots.iter_mut().flatten() {
            src.resampler.leer_bloque_10ms(
                &mut src.consumer,
                &mut self.scratch_left,
                &mut self.scratch_right,
            );

            // Cadena DSP de micrófono (si aplica)
            if let Some(dsp) = &mut src.dsp {
                let ptt = src.control.ptt_pressed();
                dsp.procesar_bloque_stereo(&mut self.scratch_left, &mut self.scratch_right, ptt);
            }

            let muted = src.control.is_muted();
            let gain = if muted {
                0.0
            } else {
                src.control.volume_linear()
            };
            let mask = src.control.track_mask();

            // Aplicamos ganancia del fader in-place sobre el scratch para medir VU post-fader
            if gain == 0.0 {
                self.scratch_left.fill(0.0);
                self.scratch_right.fill(0.0);
            } else if (gain - 1.0).abs() > 1e-6 {
                for i in 0..MIXER_BLOCK_FRAMES {
                    self.scratch_left[i] *= gain;
                    self.scratch_right[i] *= gain;
                }
            }

            src.vu.acumular(&self.scratch_left, &self.scratch_right);

            if !muted && gain > 0.0 && mask != 0 {
                for track_idx in 0..MIXER_TRACK_COUNT {
                    if (mask & (1u8 << track_idx)) != 0 {
                        let [dst_l, dst_r] = &mut self.track_buffers[track_idx];
                        for i in 0..MIXER_BLOCK_FRAMES {
                            dst_l[i] += self.scratch_left[i];
                            dst_r[i] += self.scratch_right[i];
                        }
                    }
                }
            }
        }

        // 3. VU del Master se mide ANTES del limitador para detectar clipping real de la suma.
        let [master_left, master_right] = &mut self.track_buffers[0];
        self.master_vu.acumular(master_left, master_right);

        // 4. Todas las pistas (Master y stems 2..6) pasan por su limitador de pico de muestra.
        for track_idx in 0..MIXER_TRACK_COUNT {
            let [left, right] = &mut self.track_buffers[track_idx];
            self.limiters[track_idx].procesar_bloque_stereo(left, right);
        }

        // 5. Publicación VU cada 2 bloques (50 Hz) con seqlock; sin sink VU igual se resetean
        //    los acumuladores para evitar ventanas acumuladas indefinidamente.
        self.vu_blocks_since_publish = self
            .vu_blocks_since_publish
            .saturating_add(1)
            .min(VU_PUBLISH_INTERVAL_BLOCKS);
        let mut vu_published = false;
        if self.vu_blocks_since_publish >= VU_PUBLISH_INTERVAL_BLOCKS {
            self.vu_blocks_since_publish = 0;
            if let Some(shm) = vu_block {
                self.publicar_vu_lock_free(shm);
                vu_published = true;
            } else {
                self.reiniciar_acumuladores_vu();
            }
        }

        // 5. Timestamps exactos sin acumulación flotante (Samples -> Hns)
        let offset_hns = self
            .samples_produced
            .to_hns(MIXER_SAMPLE_RATE_HZ)
            .unwrap_or(Hns::ZERO);
        let pts = self
            .base_pts_hns
            .checked_add(offset_hns)
            .unwrap_or(offset_hns);
        self.samples_produced = self
            .samples_produced
            .checked_add(Samples(MIXER_BLOCK_FRAMES as u64))
            .unwrap_or(self.samples_produced);

        MixedAudioBlock {
            pts,
            duration: Hns(100_000), // 10 ms exactos
            tracks: &self.track_buffers,
            vu_published,
        }
    }

    fn reiniciar_acumuladores_vu(&mut self) {
        self.master_vu.reiniciar();
        for src in self.slots.iter_mut().flatten() {
            src.vu.reiniciar();
        }
    }

    fn publicar_vu_lock_free(&mut self, shm: &VuSharedBlock) {
        // Protocolo seqlock: secuencia impar durante toda la escritura, par al finalizar.
        let seq = shm.iniciar_escritura();

        // Slot 0 reservado para Master Mix
        let (m_rl, m_rr, m_pl, m_pr, m_clip) = self.master_vu.extraer_y_reiniciar();
        let active_sources = u32::try_from(self.cantidad_fuentes()).unwrap_or(0);
        shm.slots[0].escribir_hash(self.master_hash);
        shm.slots[0].escribir_niveles(m_rl, m_rr, m_pl, m_pr, m_clip, active_sources);

        let max_sources = VU_MAX_CHANNELS.saturating_sub(1);
        let mut count = 1u32;
        for (idx, src) in self.slots.iter_mut().flatten().enumerate() {
            if idx >= max_sources {
                src.vu.reiniciar();
                continue;
            }
            let (rl, rr, pl, pr, clip) = src.vu.extraer_y_reiniciar();
            let pids = src.control.active_pids();
            let hash = src.control.channel_hash();
            shm.slots[idx + 1].escribir_hash(hash);
            shm.slots[idx + 1].escribir_niveles(rl, rr, pl, pr, clip, pids);
            count = count.saturating_add(1);
        }

        // Limpiar slots sobrantes para que la UI no muestre fuentes retiradas.
        let count_usize = usize::try_from(count).unwrap_or(VU_MAX_CHANNELS);
        for slot in shm.slots.iter().skip(count_usize).take(VU_MAX_CHANNELS) {
            slot.escribir_hash(0);
            slot.escribir_niveles(0.0, 0.0, 0.0, 0.0, false, 0);
        }

        shm.channel_count.store(count, Ordering::Relaxed);
        shm.finalizar_escritura(seq);
    }
}

/// Convierte un identificador de canal a hash FNV-1a de 64 bits numérico (consistente con `mamba-common`).
#[must_use]
pub fn fnv1a_u64(entrada: &str) -> u64 {
    let hex = fnv1a_hex_64(entrada);
    u64::from_str_radix(&hex, 16).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use mamba_common::audio::AudioDspConfig;

    use super::*;

    #[test]
    fn matriz_6_pistas_enruta_master_y_stems_con_limitador_y_publica_vu_60hz() {
        let mut mixer = AudioMatrixMixer::nuevo(Hns(1_000_000));

        // 5 fuentes: Juego (T1+T2), NUI (T1+T3), Mic (T1+T4), Discord (T1+T5), Extra (T1+T6)
        let ctrl_game = Arc::new(AtomicChannelControl::nuevo(
            "fivem-game",
            Decibels(0.0),
            false,
            0b0000_0011,
            1,
        ));
        let ctrl_nui = Arc::new(AtomicChannelControl::nuevo(
            "fivem-nui",
            Decibels(0.0),
            false,
            0b0000_0101,
            1,
        ));
        let ctrl_mic = Arc::new(AtomicChannelControl::nuevo(
            "mic",
            Decibels(0.0),
            false,
            0b0000_1001,
            1,
        ));
        let ctrl_discord = Arc::new(AtomicChannelControl::nuevo(
            "discord",
            Decibels(0.0),
            false,
            0b0001_0001,
            1,
        ));
        let ctrl_extra = Arc::new(AtomicChannelControl::nuevo(
            "spotify",
            Decibels(0.0),
            false,
            0b0010_0001,
            1,
        ));

        let Ok((_, mut p_game)) = mixer.agregar_fuente(48_000, Arc::clone(&ctrl_game), None) else {
            return;
        };
        let Ok((_, mut p_nui)) = mixer.agregar_fuente(48_000, Arc::clone(&ctrl_nui), None) else {
            return;
        };
        let Ok((_, mut p_mic)) = mixer.agregar_fuente(
            48_000,
            Arc::clone(&ctrl_mic),
            Some(MicDspChain::nuevo(AudioDspConfig {
                high_pass_enabled: false,
                rnnoise_enabled: false,
                gate_enabled: false,
                compressor_enabled: false,
                ptt_enabled: false,
                ..AudioDspConfig::default()
            })),
        ) else {
            return;
        };
        let Ok((_, mut p_discord)) = mixer.agregar_fuente(48_000, Arc::clone(&ctrl_discord), None)
        else {
            return;
        };
        let Ok((_, mut p_extra)) = mixer.agregar_fuente(48_000, Arc::clone(&ctrl_extra), None)
        else {
            return;
        };

        // Inyectamos niveles distintos en cada canal (suma > 1.0 para probar limitador -0.5 dBFS en Track 1)
        for _ in 0..(MIXER_BLOCK_FRAMES * 4) {
            let _ = p_game.push(0.45);
            let _ = p_game.push(0.45);
            let _ = p_nui.push(0.35);
            let _ = p_nui.push(0.35);
            let _ = p_mic.push(0.30);
            let _ = p_mic.push(0.30);
            let _ = p_discord.push(0.25);
            let _ = p_discord.push(0.25);
            let _ = p_extra.push(0.20);
            let _ = p_extra.push(0.20);
        }

        let shm = VuSharedBlock::nuevo_vacio();
        let mut publicado = false;
        let master_ceiling = Decibels(-0.5).to_linear();

        for step in 0..3 {
            let block = mixer.mezclar_bloque_10ms(Some(&shm));
            assert_eq!(block.pts, Hns(1_000_000 + step * 100_000));
            assert_eq!(block.duration, Hns(100_000));
            if block.vu_published {
                publicado = true;
            }
            // Track 1 (Master) jamás debe exceder -0.5 dBFS
            for &s in &block.tracks[0][0] {
                assert!(
                    s.abs() <= master_ceiling + 1e-4,
                    "Track 1 Master Mix superó -0.5 dBFS: {s}"
                );
            }
            // Cada stem 2..6 tiene energía aislada correspondiente a su fuente
            if step == 2 {
                let peak_t2 = block.tracks[1][0]
                    .iter()
                    .fold(0.0f32, |a, &b| a.max(b.abs()));
                let peak_t3 = block.tracks[2][0]
                    .iter()
                    .fold(0.0f32, |a, &b| a.max(b.abs()));
                let peak_t4 = block.tracks[3][0]
                    .iter()
                    .fold(0.0f32, |a, &b| a.max(b.abs()));
                let peak_t5 = block.tracks[4][0]
                    .iter()
                    .fold(0.0f32, |a, &b| a.max(b.abs()));
                let peak_t6 = block.tracks[5][0]
                    .iter()
                    .fold(0.0f32, |a, &b| a.max(b.abs()));
                assert!((peak_t2 - 0.45).abs() < 0.05);
                assert!((peak_t3 - 0.35).abs() < 0.05);
                assert!((peak_t4 - 0.30).abs() < 0.05);
                assert!((peak_t5 - 0.25).abs() < 0.05);
                assert!((peak_t6 - 0.20).abs() < 0.05);
            }
        }

        assert!(
            publicado,
            "debió publicarse telemetría VU al bloque compartido"
        );
        assert!(shm.sequence.load(Ordering::Acquire) >= 1);
        assert_eq!(shm.channel_count.load(Ordering::Relaxed), 6); // Master + 5 fuentes
        let master_peak_l = f32::from_bits(shm.slots[0].peak_left_bits.load(Ordering::Relaxed));
        assert!(master_peak_l > 0.5);
    }
}
