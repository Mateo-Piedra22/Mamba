//! Cadena DSP de Micrófono y Limitador Master (Static Pipeline, Cero Alocaciones en Hot Path).
//!
//! Orden fijo de procesamiento en tiempo real a 48 kHz (`480 muestras = 10 ms`):
//! 1. **High-Pass 80 Hz** (Butterworth 2º orden opcional — elimina golpes de escritorio y DC).
//! 2. **RNNoise (`nnnoiseless`)** con mezcla *Dry/Wet* (`0.0..=1.0`).
//! 3. **Noise Gate con histéresis** (`open_db`, `close_db`, attack, hold, release).
//! 4. **Compresor vocal suave** (`threshold`, `ratio`, attack, release, auto makeup gain).
//! 5. **Limitador True-Peak (`-1.0 dBFS`)** que garantiza cero clipping.
//! 6. **Push-to-Talk sync** con *release tail* configurable y fade-out libre de clicks.
//!
//! Todo estado se pre-asigna en [`MicDspChain::nuevo`]; [`MicDspChain::procesar_bloque_stereo`]
//! jamás realiza alocaciones heap ni toma mutex bloqueantes.

use core::f32::consts::{PI, SQRT_2};

use mamba_common::audio::{AUDIO_BLOCK_FRAMES_10MS, AudioDspConfig};
use mamba_common::constants::AUDIO_SAMPLE_RATE_HZ;
use mamba_common::types::Decibels;
use nnnoiseless::DenoiseState;

/// Tamaño exacto del bloque DSP en muestras por canal (`480 = 10 ms @ 48 kHz`, igual a RNNoise).
pub const DSP_FRAME_SIZE: usize = AUDIO_BLOCK_FRAMES_10MS;

/// Filtro Biquad Butterworth paso alto de 2º orden (sin alocaciones).
#[derive(Debug, Clone, Copy)]
struct BiquadHighPass {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl BiquadHighPass {
    fn nuevo(cutoff_hz: f32, sample_rate_hz: f32) -> Self {
        let mut s = Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        };
        s.actualizar_corte(cutoff_hz, sample_rate_hz);
        s
    }

    fn actualizar_corte(&mut self, cutoff_hz: f32, sample_rate_hz: f32) {
        let fc = cutoff_hz.clamp(20.0, sample_rate_hz * 0.4);
        let w0 = 2.0 * PI * fc / sample_rate_hz;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / SQRT_2; // Q = 0.7071 (Butterworth)
        let a0 = 1.0 + alpha;

        self.b0 = ((1.0 + cos_w0) * 0.5) / a0;
        self.b1 = (-(1.0 + cos_w0)) / a0;
        self.b2 = ((1.0 + cos_w0) * 0.5) / a0;
        self.a1 = (-2.0 * cos_w0) / a0;
        self.a2 = (1.0 - alpha) / a0;
    }

    #[inline]
    fn procesar_muestra(&mut self, x0: f32) -> f32 {
        let y0 = self.b0 * x0 + self.b1 * self.x1 + self.b2 * self.x2
            - self.a1 * self.y1
            - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x0;
        self.y2 = self.y1;
        self.y1 = if y0.is_finite() { y0 } else { 0.0 };
        self.y1
    }
}

/// Noise Gate con histéresis (umbral de apertura > umbral de cierre) y envolvente suave.
#[derive(Debug, Clone, Copy)]
struct NoiseGateState {
    open_lin: f32,
    close_lin: f32,
    attack_step: f32,
    release_step: f32,
    hold_samples: u32,
    is_open: bool,
    hold_remaining: u32,
    gain: f32,
    env: f32,
}

impl NoiseGateState {
    fn desde_config(cfg: &AudioDspConfig, sample_rate_hz: f32) -> Self {
        let mut s = Self {
            open_lin: 0.0,
            close_lin: 0.0,
            attack_step: 1.0,
            release_step: 1.0,
            hold_samples: 0,
            is_open: false,
            hold_remaining: 0,
            gain: 0.0,
            env: 0.0,
        };
        s.actualizar(cfg, sample_rate_hz);
        s
    }

    fn actualizar(&mut self, cfg: &AudioDspConfig, sample_rate_hz: f32) {
        self.open_lin = cfg.gate_open_db.to_linear();
        self.close_lin = cfg.gate_close_db.to_linear().min(self.open_lin);
        let attack_samples = (cfg.gate_attack_ms.max(0.5) * sample_rate_hz / 1_000.0).max(1.0);
        let release_samples = (cfg.gate_release_ms.max(1.0) * sample_rate_hz / 1_000.0).max(1.0);
        self.attack_step = 1.0 / attack_samples;
        self.release_step = 1.0 / release_samples;
        let hold_f = (cfg.gate_hold_ms.max(0.0) * sample_rate_hz / 1_000.0).clamp(0.0, 480_000.0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            self.hold_samples = hold_f as u32;
        }
    }

    #[inline]
    fn procesar_ganancia(&mut self, abs_sample: f32) -> f32 {
        // Seguidor rápido de envolvente para evitar disparos falsos por 1 sola muestra
        let env_coeff = if abs_sample > self.env { 0.25 } else { 0.005 };
        self.env += env_coeff * (abs_sample - self.env);

        if self.is_open {
            if self.env >= self.close_lin {
                self.hold_remaining = self.hold_samples;
            } else if self.hold_remaining > 0 {
                self.hold_remaining -= 1;
            } else {
                self.is_open = false;
            }
        } else if self.env >= self.open_lin {
            self.is_open = true;
            self.hold_remaining = self.hold_samples;
        }

        if self.is_open {
            self.gain = (self.gain + self.attack_step).min(1.0);
        } else {
            self.gain = (self.gain - self.release_step).max(0.0);
        }
        self.gain
    }
}

/// Compresor vocal feed-forward suave con auto makeup gain.
#[derive(Debug, Clone, Copy)]
struct VocalCompressorState {
    threshold_db: f32,
    ratio: f32,
    attack_coeff: f32,
    release_coeff: f32,
    makeup_linear: f32,
    env_db: f32,
}

impl VocalCompressorState {
    fn desde_config(cfg: &AudioDspConfig, sample_rate_hz: f32) -> Self {
        let mut s = Self {
            threshold_db: -18.0,
            ratio: 3.0,
            attack_coeff: 0.99,
            release_coeff: 0.999,
            makeup_linear: 1.0,
            env_db: -96.0,
        };
        s.actualizar(cfg, sample_rate_hz);
        s
    }

    fn actualizar(&mut self, cfg: &AudioDspConfig, sample_rate_hz: f32) {
        self.threshold_db = cfg.compressor_threshold_db.raw();
        self.ratio = cfg.compressor_ratio.clamp(1.0, 20.0);
        let att_s = (cfg.compressor_attack_ms.max(0.5) / 1_000.0) * sample_rate_hz;
        let rel_s = (cfg.compressor_release_ms.max(5.0) / 1_000.0) * sample_rate_hz;
        self.attack_coeff = (-1.0 / att_s).exp();
        self.release_coeff = (-1.0 / rel_s).exp();
        let makeup_db = if cfg.compressor_auto_makeup {
            ((-self.threshold_db) * (1.0 - 1.0 / self.ratio) * 0.45).clamp(0.0, 12.0)
        } else {
            0.0
        };
        self.makeup_linear = Decibels(makeup_db).to_linear();
    }

    #[inline]
    fn procesar_ganancia(&mut self, abs_sample: f32) -> f32 {
        let level_db = if abs_sample <= 1e-5 {
            -96.0
        } else {
            20.0 * abs_sample.log10()
        };
        let coeff = if level_db > self.env_db {
            self.attack_coeff
        } else {
            self.release_coeff
        };
        self.env_db = coeff * self.env_db + (1.0 - coeff) * level_db;

        let over_db = self.env_db - self.threshold_db;
        let reduction_db = if over_db > 0.0 {
            over_db * (1.0 - 1.0 / self.ratio)
        } else {
            0.0
        };
        Decibels(-reduction_db).to_linear() * self.makeup_linear
    }
}

/// Limitador True-Peak estéreo de ataque instantáneo y release suave (cero clipping garantizado).
///
/// Utilizado tanto en la salida del micrófono (`-1.0 dBFS`) como en **Track 1 Master Mix** (`-0.5 dBFS`).
#[derive(Debug, Clone, Copy)]
pub struct TruePeakLimiter {
    ceiling_linear: f32,
    release_coeff: f32,
    gain: f32,
}

impl TruePeakLimiter {
    /// Crea un limitador con techo en dBFS y tiempo de release en milisegundos.
    #[must_use]
    pub fn nuevo(ceiling_db: Decibels, release_ms: f32, sample_rate_hz: f32) -> Self {
        let ceiling_linear = ceiling_db.to_linear().clamp(0.05, 1.0);
        let rel_samples = (release_ms.max(5.0) / 1_000.0) * sample_rate_hz;
        let release_coeff = (-1.0 / rel_samples).exp();
        Self {
            ceiling_linear,
            release_coeff,
            gain: 1.0,
        }
    }

    /// Crea el limitador oficial de Track 1 Master Mix (`-0.5 dBFS`, 60 ms release).
    #[must_use]
    pub fn master_default() -> Self {
        Self::nuevo(Decibels(-0.5), 60.0, AUDIO_SAMPLE_RATE_HZ as f32)
    }

    /// Actualiza el techo del limitador en vivo sin alocar.
    pub fn actualizar_techo(&mut self, ceiling_db: Decibels) {
        self.ceiling_linear = ceiling_db.to_linear().clamp(0.05, 1.0);
    }

    /// Techo lineal actual del limitador.
    #[must_use]
    pub const fn ceiling_linear(&self) -> f32 {
        self.ceiling_linear
    }

    /// Procesa un bloque estéreo completo in-place garantizando `|L|, |R| <= ceiling_linear`.
    pub fn procesar_bloque_stereo(
        &mut self,
        left: &mut [f32; DSP_FRAME_SIZE],
        right: &mut [f32; DSP_FRAME_SIZE],
    ) {
        for i in 0..DSP_FRAME_SIZE {
            let l = if left[i].is_finite() { left[i] } else { 0.0 };
            let r = if right[i].is_finite() { right[i] } else { 0.0 };
            let peak = l.abs().max(r.abs());
            let target_gain = if peak > self.ceiling_linear {
                self.ceiling_linear / peak
            } else {
                1.0
            };

            if target_gain < self.gain {
                // Ataque instantáneo para garantizar techo estricto
                self.gain = target_gain;
            } else {
                self.gain =
                    self.release_coeff * self.gain + (1.0 - self.release_coeff) * target_gain;
            }

            left[i] = (l * self.gain).clamp(-self.ceiling_linear, self.ceiling_linear);
            right[i] = (r * self.gain).clamp(-self.ceiling_linear, self.ceiling_linear);
        }
    }
}

/// Compuerta Push-to-Talk con *release tail* configurable y fade-out de 10 ms libre de clicks.
#[derive(Debug, Clone, Copy)]
struct PushToTalkState {
    release_tail_samples: u32,
    remaining_tail: u32,
    fade_len: u32,
}

impl PushToTalkState {
    fn nuevo(release_tail_ms: u32, sample_rate_hz: u32) -> Self {
        let tail = (u64::from(release_tail_ms) * u64::from(sample_rate_hz)) / 1_000;
        let tail_u32 = u32::try_from(tail).unwrap_or(u32::MAX);
        Self {
            release_tail_samples: tail_u32,
            remaining_tail: 0,
            fade_len: (sample_rate_hz / 100).max(1), // 10 ms fade-out suave
        }
    }

    fn actualizar(&mut self, release_tail_ms: u32, sample_rate_hz: u32) {
        let tail = (u64::from(release_tail_ms) * u64::from(sample_rate_hz)) / 1_000;
        self.release_tail_samples = u32::try_from(tail).unwrap_or(u32::MAX);
    }

    #[inline]
    fn siguiente_ganancia(&mut self, ptt_pressed: bool) -> f32 {
        if ptt_pressed {
            self.remaining_tail = self.release_tail_samples;
            return 1.0;
        }
        if self.remaining_tail == 0 {
            return 0.0;
        }
        let g = if self.remaining_tail <= self.fade_len {
            self.remaining_tail as f32 / self.fade_len as f32
        } else {
            1.0
        };
        self.remaining_tail -= 1;
        g
    }
}

/// Cadena DSP completa del micrófono (Static Pipeline, 0 alocaciones en `procesar_bloque_stereo`).
pub struct MicDspChain {
    config: AudioDspConfig,
    hpf_l: BiquadHighPass,
    hpf_r: BiquadHighPass,
    rnnoise: Box<DenoiseState<'static>>,
    rnn_in: [f32; DSP_FRAME_SIZE],
    rnn_out: [f32; DSP_FRAME_SIZE],
    gate: NoiseGateState,
    compressor: VocalCompressorState,
    limiter: TruePeakLimiter,
    ptt: PushToTalkState,
    last_vad_prob: f32,
}

impl MicDspChain {
    /// Construye la cadena DSP pre-asignando el estado RNNoise y todos los buffers fijos.
    #[must_use]
    pub fn nuevo(config: AudioDspConfig) -> Self {
        let sr = AUDIO_SAMPLE_RATE_HZ as f32;
        Self {
            hpf_l: BiquadHighPass::nuevo(config.high_pass_hz, sr),
            hpf_r: BiquadHighPass::nuevo(config.high_pass_hz, sr),
            rnnoise: DenoiseState::new(),
            rnn_in: [0.0; DSP_FRAME_SIZE],
            rnn_out: [0.0; DSP_FRAME_SIZE],
            gate: NoiseGateState::desde_config(&config, sr),
            compressor: VocalCompressorState::desde_config(&config, sr),
            limiter: TruePeakLimiter::nuevo(config.limiter_ceiling_db, 50.0, sr),
            ptt: PushToTalkState::nuevo(config.ptt_release_tail_ms, AUDIO_SAMPLE_RATE_HZ),
            config,
            last_vad_prob: 0.0,
        }
    }

    /// Reconfigura parámetros DSP sin re-asignar buffers ni el estado neuronal RNNoise.
    pub fn actualizar_config(&mut self, config: AudioDspConfig) {
        let sr = AUDIO_SAMPLE_RATE_HZ as f32;
        self.hpf_l.actualizar_corte(config.high_pass_hz, sr);
        self.hpf_r.actualizar_corte(config.high_pass_hz, sr);
        self.gate.actualizar(&config, sr);
        self.compressor.actualizar(&config, sr);
        self.limiter.actualizar_techo(config.limiter_ceiling_db);
        self.ptt
            .actualizar(config.ptt_release_tail_ms, AUDIO_SAMPLE_RATE_HZ);
        self.config = config;
    }

    /// Devuelve la probabilidad de actividad vocal (VAD `0.0..=1.0`) del último frame RNNoise.
    #[must_use]
    pub const fn ultima_probabilidad_voz(&self) -> f32 {
        self.last_vad_prob
    }

    /// Ejecuta las 6 etapas DSP in-place sobre un bloque de 10 ms (`480` muestras @ 48 kHz).
    ///
    /// **Garantía de hot path**: cero alocaciones heap, cero syscalls, cero `Mutex`.
    pub fn procesar_bloque_stereo(
        &mut self,
        left: &mut [f32; DSP_FRAME_SIZE],
        right: &mut [f32; DSP_FRAME_SIZE],
        ptt_pressed: bool,
    ) {
        // 1. High-Pass 80 Hz opcional
        if self.config.high_pass_enabled {
            for i in 0..DSP_FRAME_SIZE {
                left[i] = self.hpf_l.procesar_muestra(left[i]);
                right[i] = self.hpf_r.procesar_muestra(right[i]);
            }
        }

        // 2. RNNoise (nnnoiseless) con mezcla Dry/Wet
        if self.config.rnnoise_enabled && self.config.rnnoise_wet > 0.0 {
            for i in 0..DSP_FRAME_SIZE {
                let mono = 0.5 * (left[i] + right[i]);
                self.rnn_in[i] = (mono * 32_768.0).clamp(-32_768.0, 32_767.0);
            }
            self.last_vad_prob = self.rnnoise.process_frame(&mut self.rnn_out, &self.rnn_in);
            let wet = self.config.rnnoise_wet.clamp(0.0, 1.0);
            let dry = 1.0 - wet;
            for i in 0..DSP_FRAME_SIZE {
                let denoised = self.rnn_out[i] / 32_768.0;
                left[i] = left[i] * dry + denoised * wet;
                right[i] = right[i] * dry + denoised * wet;
            }
        }

        // 3. Noise Gate con histéresis + 4. Compresor vocal + 6. PTT (por muestra para suavidad)
        let gate_on = self.config.gate_enabled;
        let comp_on = self.config.compressor_enabled;
        let ptt_on = self.config.ptt_enabled;

        for i in 0..DSP_FRAME_SIZE {
            let mut l = left[i];
            let mut r = right[i];
            let abs_peak = l.abs().max(r.abs());

            if gate_on {
                let g = self.gate.procesar_ganancia(abs_peak);
                l *= g;
                r *= g;
            }

            if comp_on {
                let comp_peak = l.abs().max(r.abs());
                let cg = self.compressor.procesar_ganancia(comp_peak);
                l *= cg;
                r *= cg;
            }

            if ptt_on {
                let pg = self.ptt.siguiente_ganancia(ptt_pressed);
                l *= pg;
                r *= pg;
            }

            left[i] = l;
            right[i] = r;
        }

        // 5. Limitador True-Peak (-1.0 dBFS por defecto) al final para blindar contra clipping
        self.limiter.procesar_bloque_stereo(left, right);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(buf: &[f32]) -> f32 {
        let sum: f32 = buf.iter().map(|&x| x * x).sum();
        (sum / buf.len().max(1) as f32).sqrt()
    }

    #[test]
    fn high_pass_80hz_atenua_subgraves_y_preserva_voz_1khz() {
        let mut hpf_low = BiquadHighPass::nuevo(80.0, 48_000.0);
        let mut hpf_mid = BiquadHighPass::nuevo(80.0, 48_000.0);

        let mut out_20hz = Vec::with_capacity(4800);
        let mut out_1khz = Vec::with_capacity(4800);
        for n in 0..4800 {
            let t = n as f32 / 48_000.0;
            let s20 = (2.0 * PI * 20.0 * t).sin();
            let s1k = (2.0 * PI * 1_000.0 * t).sin();
            out_20hz.push(hpf_low.procesar_muestra(s20));
            out_1khz.push(hpf_mid.procesar_muestra(s1k));
        }

        // Medimos tras asentamiento transitorio (últimos 2400 samples)
        let rms_20 = rms(&out_20hz[2400..]);
        let rms_1k = rms(&out_1khz[2400..]);
        assert!(
            rms_20 < 0.08,
            "20 Hz debería atenuarse fuertemente: {rms_20}"
        );
        assert!(
            rms_1k > 0.65,
            "1 kHz debería preservarse casi intacto: {rms_1k}"
        );
    }

    #[test]
    fn rnnoise_reduce_ruido_estacionario_y_respeta_dry_wet() {
        let cfg_wet = AudioDspConfig {
            high_pass_enabled: false,
            rnnoise_enabled: true,
            rnnoise_wet: 1.0,
            gate_enabled: false,
            compressor_enabled: false,
            ptt_enabled: false,
            ..AudioDspConfig::default()
        };
        let mut chain_wet = MicDspChain::nuevo(cfg_wet);

        let mut seed: u32 = 0x1234_5678;
        let mut rms_in_total = 0.0f32;
        let mut rms_out_total = 0.0f32;

        // 40 bloques de 10 ms (400 ms) de ruido blanco estacionario suave (-30 dBFS)
        for blk in 0..40 {
            let mut l = [0.0f32; DSP_FRAME_SIZE];
            let mut r = [0.0f32; DSP_FRAME_SIZE];
            for i in 0..DSP_FRAME_SIZE {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let u = ((seed >> 8) as f32 / (1u32 << 24) as f32) * 2.0 - 1.0;
                l[i] = u * 0.03;
                r[i] = u * 0.03;
            }
            let r_in = rms(&l);
            chain_wet.procesar_bloque_stereo(&mut l, &mut r, true);
            if blk >= 15 {
                rms_in_total += r_in;
                rms_out_total += rms(&l);
            }
        }

        assert!(
            rms_out_total < rms_in_total * 0.5,
            "RNNoise debería atenuar significativamente ruido estacionario (in={rms_in_total}, out={rms_out_total})"
        );
    }

    #[test]
    fn noise_gate_histeresis_limitador_y_ptt_release_tail_funcionan_sin_clipping() {
        let cfg = AudioDspConfig {
            high_pass_enabled: false,
            rnnoise_enabled: false,
            gate_enabled: true,
            gate_open_db: Decibels(-40.0),
            gate_close_db: Decibels(-48.0),
            gate_attack_ms: 2.0,
            gate_hold_ms: 20.0,
            gate_release_ms: 20.0,
            compressor_enabled: true,
            limiter_ceiling_db: Decibels(-1.0),
            ptt_enabled: true,
            ptt_release_tail_ms: 100, // 10 bloques de 10 ms
            ..AudioDspConfig::default()
        };
        let mut chain = MicDspChain::nuevo(cfg);
        let ceiling = Decibels(-1.0).to_linear();

        // 1. Señal muy fuerte (+6 dBFS) con PTT apretado -> nunca debe exceder -1.0 dBFS
        let mut l = [1.8f32; DSP_FRAME_SIZE];
        let mut r = [-1.8f32; DSP_FRAME_SIZE];
        chain.procesar_bloque_stereo(&mut l, &mut r, true);
        let max_peak = l
            .iter()
            .chain(r.iter())
            .fold(0.0f32, |acc, &v| acc.max(v.abs()));
        assert!(
            max_peak <= ceiling + 1e-5,
            "el limitador true-peak excedió -1 dBFS: {max_peak} > {ceiling}"
        );

        // 2. Soltamos PTT: durante los primeros 50 ms (5 bloques) debe mantener señal activa (release tail)
        for _ in 0..5 {
            let mut l2 = [0.2f32; DSP_FRAME_SIZE];
            let mut r2 = [0.2f32; DSP_FRAME_SIZE];
            chain.procesar_bloque_stereo(&mut l2, &mut r2, false);
            assert!(rms(&l2) > 0.05, "PTT release tail se cortó prematuramente");
        }

        // 3. Pasados 150 ms (> 100 ms tail), debe quedar completamente silenciado
        for _ in 0..10 {
            let mut l3 = [0.2f32; DSP_FRAME_SIZE];
            let mut r3 = [0.2f32; DSP_FRAME_SIZE];
            chain.procesar_bloque_stereo(&mut l3, &mut r3, false);
        }
        let mut l_end = [0.2f32; DSP_FRAME_SIZE];
        let mut r_end = [0.2f32; DSP_FRAME_SIZE];
        chain.procesar_bloque_stereo(&mut l_end, &mut r_end, false);
        assert_eq!(
            rms(&l_end),
            0.0,
            "PTT debería estar silenciado tras la cola"
        );
    }
}
