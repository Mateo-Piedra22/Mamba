//! Resampler estéreo anti-drift de cero alocaciones con controlador PI.
//!
//! Convierte cualquier frecuencia de muestreo de entrada (ej. Mic USB `44_100 Hz`, `96_000 Hz`
//! o `48_000 Hz` con deriva de cristal `±100..500 ppm`) a `48_000 Hz` exactos del reloj maestro QPC,
//! manteniendo el desfase acumulado **< 10 ms incluso en sesiones continuas de 60+ minutos**
//! e inyectando silencio digital cuando la fuente está muda.

use mamba_common::audio::AUDIO_BLOCK_FRAMES_10MS;
use mamba_common::constants::AUDIO_SAMPLE_RATE_HZ;
use mamba_common::error::MambaError;
use rtrb::Consumer;

/// Bloque estéreo de salida del resampler (480 frames = 10 ms @ 48 kHz).
pub const RESAMPLER_BLOCK_FRAMES: usize = AUDIO_BLOCK_FRAMES_10MS;

/// Duración objetivo del colchón anti-jitter en milisegundos (independiente de la tasa).
pub const DEFAULT_TARGET_FILL_MS: u32 = 30;

/// Rango soportado de frecuencia de muestreo de entrada (Hz).
pub const MIN_SOURCE_RATE_HZ: u32 = 8_000;
/// Rango máximo soportado de frecuencia de muestreo de entrada (Hz).
pub const MAX_SOURCE_RATE_HZ: u32 = 192_000;

/// Nivel objetivo de relleno en frames de fuente para una tasa dada (`DEFAULT_TARGET_FILL_MS`).
#[must_use]
pub fn target_fill_frames_for(source_rate_hz: u32) -> usize {
    let frames = (u64::from(source_rate_hz) * u64::from(DEFAULT_TARGET_FILL_MS) / 1_000) as usize;
    frames.max(RESAMPLER_BLOCK_FRAMES)
}

/// Objetivo de relleno expresado en frames de fuente a 48 kHz (compatibilidad con benchmarks).
pub const DEFAULT_TARGET_FILL_FRAMES: usize = RESAMPLER_BLOCK_FRAMES * 3;

/// Resampler Hermite cúbico de 4 puntos con lazo PI anti-drift (cero alocaciones en hot path).
#[derive(Debug, Clone)]
pub struct AntiDriftResampler {
    base_ratio: f64,
    effective_ratio: f64,
    max_deviation: f64,
    phase: f64,
    target_fill_frames: f64,
    integral_err: f64,
    kp: f64,
    ki: f64,
    hist_l: [f32; 4],
    hist_r: [f32; 4],
    primed: bool,
    silence_blocks_injected: u64,
    underrun_samples: u64,
}

impl AntiDriftResampler {
    /// Crea un resampler desde `source_rate_hz` hacia `48_000 Hz` con objetivo de 30 ms
    /// convertido a frames de fuente y lazo PI acotado a `±0.2 %`.
    pub fn nuevo(source_rate_hz: u32) -> Result<Self, MambaError> {
        Self::nuevo_con_objetivo(source_rate_hz, target_fill_frames_for(source_rate_hz))
    }

    /// Crea un resampler con objetivo de relleno explícito en frames de fuente.
    pub fn nuevo_con_objetivo(
        source_rate_hz: u32,
        target_fill_frames: usize,
    ) -> Result<Self, MambaError> {
        if !(MIN_SOURCE_RATE_HZ..=MAX_SOURCE_RATE_HZ).contains(&source_rate_hz) {
            return Err(MambaError::Validacion {
                campo: "source_rate_hz".to_owned(),
                detalle: format!(
                    "tasa de entrada fuera de rango {MIN_SOURCE_RATE_HZ}..={MAX_SOURCE_RATE_HZ} Hz: {source_rate_hz}"
                ),
            });
        }
        let src = f64::from(source_rate_hz);
        let dst = f64::from(AUDIO_SAMPLE_RATE_HZ);
        let base_ratio = src / dst;
        Ok(Self {
            base_ratio,
            effective_ratio: base_ratio,
            max_deviation: base_ratio * 0.002, // ±2000 ppm (absorbe cualquier cristal USB/PCIe)
            phase: 0.0,
            target_fill_frames: target_fill_frames.max(1) as f64,
            integral_err: 0.0,
            kp: 2.0e-6,
            ki: 5.0e-8,
            hist_l: [0.0; 4],
            hist_r: [0.0; 4],
            primed: false,
            silence_blocks_injected: 0,
            underrun_samples: 0,
        })
    }

    /// Objetivo de relleno efectivo en frames de fuente.
    #[must_use]
    pub fn target_fill_frames(&self) -> usize {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            self.target_fill_frames as usize
        }
    }

    /// Reinicia fase, historia, priming e integrador tras silencio prolongado o reconexión.
    fn reiniciar_estado(&mut self) {
        self.phase = 0.0;
        self.hist_l = [0.0; 4];
        self.hist_r = [0.0; 4];
        self.primed = false;
        self.integral_err = 0.0;
        self.effective_ratio = self.base_ratio;
    }

    /// Devuelve la razón actual de remuestreo ajustada por el controlador PI.
    #[must_use]
    pub const fn effective_ratio(&self) -> f64 {
        self.effective_ratio
    }

    /// Total de bloques de 10 ms donde se inyectó silencio digital por ausencia de audio de la app.
    #[must_use]
    pub const fn silence_blocks_injected(&self) -> u64 {
        self.silence_blocks_injected
    }

    /// Total de muestras de relleno por micro-underrun.
    #[must_use]
    pub const fn underrun_samples(&self) -> u64 {
        self.underrun_samples
    }

    /// Actualiza el micro-ajuste de velocidad según la ocupación actual del ring buffer SPSC.
    fn actualizar_pi(&mut self, current_fill_frames: usize) {
        let error = (current_fill_frames as f64) - self.target_fill_frames;
        // Zona muerta fina de ±8 frames (< 0.17 ms) para mantener estabilidad de fase
        let err_efectivo = if error.abs() < 8.0 { 0.0 } else { error };
        // Anti-windup: el integrador nunca puede pedir más que el ajuste máximo permitido.
        let max_integral = self.max_deviation / self.ki;
        self.integral_err = (self.integral_err + err_efectivo).clamp(-max_integral, max_integral);
        let ajuste = (self.kp * err_efectivo + self.ki * self.integral_err)
            .clamp(-self.max_deviation, self.max_deviation);
        self.effective_ratio = self.base_ratio + ajuste;
    }

    #[inline]
    fn empujar_muestra(&mut self, l: f32, r: f32) {
        self.hist_l[0] = self.hist_l[1];
        self.hist_l[1] = self.hist_l[2];
        self.hist_l[2] = self.hist_l[3];
        self.hist_l[3] = if l.is_finite() { l } else { 0.0 };

        self.hist_r[0] = self.hist_r[1];
        self.hist_r[1] = self.hist_r[2];
        self.hist_r[2] = self.hist_r[3];
        self.hist_r[3] = if r.is_finite() { r } else { 0.0 };
    }

    #[inline]
    fn leer_frame_spsc(consumer: &mut Consumer<f32>) -> Option<(f32, f32)> {
        if consumer.slots() < 2 {
            return None;
        }
        let l = consumer.pop().ok()?;
        let r = consumer.pop().ok()?;
        Some((l, r))
    }

    /// Genera exactamente `480` frames estéreo (`10 ms @ 48 kHz`) leyendo del ring buffer SPSC.
    ///
    /// Si el buffer de origen está vacío (por ejemplo, una app en silencio que no emite paquetes
    /// WASAPI Process Loopback), inyecta silencio digital puro `0.0` alineado al reloj maestro QPC
    /// sin perder sincronización ni desestabilizar el integrador PI.
    ///
    /// **Garantía de hot path**: cero alocaciones heap, cero bloqueos.
    pub fn leer_bloque_10ms(
        &mut self,
        consumer: &mut Consumer<f32>,
        out_left: &mut [f32; RESAMPLER_BLOCK_FRAMES],
        out_right: &mut [f32; RESAMPLER_BLOCK_FRAMES],
    ) {
        let available_frames = consumer.slots() / 2;

        // Si la fuente no entregó audio, inyectamos silencio digital y reiniciamos el estado
        // (fase, historia, priming e integrador) para no reanudar con samples viejos.
        if available_frames == 0 {
            out_left.fill(0.0);
            out_right.fill(0.0);
            self.reiniciar_estado();
            self.silence_blocks_injected = self.silence_blocks_injected.saturating_add(1);
            return;
        }

        // Si el buffer acumuló demasiado atraso (> 6x objetivo, ej. reconexión tras pausa),
        // descartamos excedente antiguo para mantener latencia acotada y cero drift.
        let max_fill = (self.target_fill_frames as usize).saturating_mul(6);
        if available_frames > max_fill {
            let to_drop_frames = available_frames - (self.target_fill_frames as usize);
            for _ in 0..to_drop_frames {
                let _ = Self::leer_frame_spsc(consumer);
            }
        }

        if !self.primed {
            for _ in 0..4 {
                if let Some((l, r)) = Self::leer_frame_spsc(consumer) {
                    self.empujar_muestra(l, r);
                } else {
                    self.empujar_muestra(0.0, 0.0);
                }
            }
            self.primed = true;
        }

        for i in 0..RESAMPLER_BLOCK_FRAMES {
            let frac = self.phase as f32;
            out_left[i] = hermite4(
                self.hist_l[0],
                self.hist_l[1],
                self.hist_l[2],
                self.hist_l[3],
                frac,
            );
            out_right[i] = hermite4(
                self.hist_r[0],
                self.hist_r[1],
                self.hist_r[2],
                self.hist_r[3],
                frac,
            );

            self.phase += self.effective_ratio;
            while self.phase >= 1.0 {
                self.phase -= 1.0;
                if let Some((l, r)) = Self::leer_frame_spsc(consumer) {
                    self.empujar_muestra(l, r);
                } else {
                    self.empujar_muestra(0.0, 0.0);
                    self.underrun_samples = self.underrun_samples.saturating_add(1);
                }
            }
        }

        // Evaluamos el lazo PI sobre la reserva remanente post-consumo para eliminar el sesgo de 1 bloque (10 ms)
        let fill_post_consumo = consumer.slots() / 2;
        self.actualizar_pi(fill_post_consumo);
    }
}

/// Interpolación Hermite cúbica de 4 puntos (Catmull-Rom) suave y sin overshoot excesivo.
#[inline]
fn hermite4(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let c0 = y1;
    let c1 = 0.5 * (y2 - y0);
    let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
    ((c3 * t + c2) * t + c1) * t + c0
}

#[cfg(test)]
mod tests {
    use rtrb::RingBuffer;

    use super::*;

    #[test]
    fn simulacion_60_minutos_con_deriva_de_reloj_mantiene_drift_menor_a_10_ms() {
        // Simulamos un micrófono USB a 44_100 Hz nominales con deriva real de +150 ppm
        // durante 60 minutos exactos (360_000 bloques de 10 ms = 172_800_000 muestras a 48 kHz).
        let (mut producer, mut consumer) = RingBuffer::<f32>::new(48_000 * 2);
        let objetivo_frames = target_fill_frames_for(44_100);
        let mut resampler = match AntiDriftResampler::nuevo(44_100) {
            Ok(r) => r,
            Err(e) => {
                assert!(false, "no se pudo crear resampler: {e}");
                return;
            }
        };

        // Pre-llenado inicial al objetivo (30 ms @ 44.1 kHz = 1323 frames)
        for _ in 0..objetivo_frames {
            let _ = producer.push(0.0);
            let _ = producer.push(0.0);
        }

        let tasa_real_por_bloque = (44_100.0 * 1.00015) / 100.0; // +150 ppm por cada 10 ms
        let mut acumulador_entrada = 0.0f64;
        let mut out_l = [0.0f32; RESAMPLER_BLOCK_FRAMES];
        let mut out_r = [0.0f32; RESAMPLER_BLOCK_FRAMES];
        let mut max_desvio_frames: f64 = 0.0;

        let bloques_60_min = 60 * 60 * 100; // 360_000 bloques de 10 ms
        for bloque in 0..bloques_60_min {
            acumulador_entrada += tasa_real_por_bloque;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let producir = acumulador_entrada.floor() as usize;
            acumulador_entrada -= producir as f64;

            for _ in 0..producir {
                let _ = producer.push(0.1);
                let _ = producer.push(-0.1);
            }

            resampler.leer_bloque_10ms(&mut consumer, &mut out_l, &mut out_r);

            // Medimos el desvío en régimen estacionario (después de los primeros 5 segundos)
            if bloque >= 500 {
                let fill_actual = consumer.slots() / 2;
                let desvio = (fill_actual as f64 - objetivo_frames as f64).abs();
                if desvio > max_desvio_frames {
                    max_desvio_frames = desvio;
                }
            }
        }

        let max_drift_ms = (max_desvio_frames / 44_100.0) * 1_000.0;
        assert!(
            max_drift_ms < 10.0,
            "drift máximo tras 60 min fue {max_drift_ms:.3} ms (presupuesto < 10 ms)"
        );
        assert_eq!(resampler.underrun_samples(), 0);
    }

    #[test]
    fn inyecta_silencio_digital_cuando_la_app_esta_muda() {
        let (_producer, mut consumer) = RingBuffer::<f32>::new(4096);
        let Ok(mut resampler) = AntiDriftResampler::nuevo(48_000) else {
            return;
        };
        let mut out_l = [1.0f32; RESAMPLER_BLOCK_FRAMES];
        let mut out_r = [1.0f32; RESAMPLER_BLOCK_FRAMES];

        resampler.leer_bloque_10ms(&mut consumer, &mut out_l, &mut out_r);
        assert!(out_l.iter().all(|&x| x == 0.0));
        assert!(out_r.iter().all(|&x| x == 0.0));
        assert_eq!(resampler.silence_blocks_injected(), 1);
    }

    #[test]
    fn objetivo_en_ms_escalado_por_tasa_y_rango_validado() {
        assert_eq!(target_fill_frames_for(44_100), 1_323);
        assert_eq!(target_fill_frames_for(48_000), 1_440);
        assert_eq!(target_fill_frames_for(96_000), 2_880);
        assert_eq!(target_fill_frames_for(8_000), 480);

        assert!(AntiDriftResampler::nuevo(7_999).is_err());
        assert!(AntiDriftResampler::nuevo(192_001).is_err());
        assert!(AntiDriftResampler::nuevo(192_000).is_ok());
    }
}
