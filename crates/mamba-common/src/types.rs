//! Tipos Newtype de dominio y aritmética temporal exacta sin drift.
//!
//! Prohibido acumular `f32`/`f64` para timestamps o duraciones de video/audio:
//! todo tiempo se expresa con [`Hns`], [`Samples`] o [`Milliseconds`].

use core::fmt;
use serde::{Deserialize, Serialize};

use crate::constants::{HNS_PER_MILLISECOND, HNS_PER_SECOND, MAX_AUDIO_TRACK, MIN_AUDIO_TRACK};
use crate::error::MambaError;

/// Marca temporal o duración exacta en unidades de 100 nanosegundos (HNS),
/// alineada a `QueryPerformanceCounter` (QPC) y Media Foundation.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Hns(pub i64);

impl Hns {
    /// Cero unidades HNS.
    pub const ZERO: Self = Self(0);

    /// Construye una duración en HNS a partir de milisegundos exactos.
    #[must_use]
    pub fn from_millis(ms: Milliseconds) -> Option<Self> {
        let ms_i64 = i64::try_from(ms.0).ok()?;
        ms_i64.checked_mul(HNS_PER_MILLISECOND).map(Self)
    }

    /// Construye una duración en HNS a partir de segundos exactos.
    #[must_use]
    pub fn from_secs(secs: i64) -> Option<Self> {
        secs.checked_mul(HNS_PER_SECOND).map(Self)
    }

    /// Convierte esta marca temporal a milisegundos truncados hacia cero.
    #[must_use]
    pub const fn to_millis_i64(self) -> i64 {
        self.0 / HNS_PER_MILLISECOND
    }

    /// Suma controlada que evita desbordamientos silenciosos.
    #[must_use]
    pub const fn checked_add(self, rhs: Self) -> Option<Self> {
        match self.0.checked_add(rhs.0) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    /// Resta controlada que evita desbordamientos silenciosos.
    #[must_use]
    pub const fn checked_sub(self, rhs: Self) -> Option<Self> {
        match self.0.checked_sub(rhs.0) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    /// Devuelve el valor entero interno en unidades de 100 ns.
    #[must_use]
    pub const fn raw(self) -> i64 {
        self.0
    }
}

impl fmt::Display for Hns {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} hns", self.0)
    }
}

/// Cantidad exacta de muestras de audio PCM por canal.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Samples(pub u64);

impl Samples {
    /// Cero muestras.
    pub const ZERO: Self = Self(0);

    /// Suma controlada de muestras.
    #[must_use]
    pub const fn checked_add(self, rhs: Self) -> Option<Self> {
        match self.0.checked_add(rhs.0) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    /// Convierte las muestras a unidades [`Hns`] exactas usando aritmética entera de 128 bits.
    #[must_use]
    pub fn to_hns(self, sample_rate_hz: u32) -> Option<Hns> {
        if sample_rate_hz == 0 {
            return None;
        }
        let num = u128::from(self.0).checked_mul(u128::try_from(HNS_PER_SECOND).ok()?)?;
        let hns_u128 = num / u128::from(sample_rate_hz);
        i64::try_from(hns_u128).ok().map(Hns)
    }

    /// Devuelve la cantidad cruda de muestras.
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

impl fmt::Display for Samples {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} muestras", self.0)
    }
}

/// Duración exacta expresada en milisegundos.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Milliseconds(pub u64);

impl Milliseconds {
    /// Cero milisegundos.
    pub const ZERO: Self = Self(0);

    /// Construye milisegundos a partir de segundos.
    #[must_use]
    pub const fn from_secs(secs: u64) -> Option<Self> {
        match secs.checked_mul(1_000) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    /// Devuelve el valor interno en milisegundos.
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

impl fmt::Display for Milliseconds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ms", self.0)
    }
}

/// Tasa de bits en kilobits por segundo (kbps decimales: `1 kbps = 1000 bits/s`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct BitrateKbps(pub u32);

impl BitrateKbps {
    /// Devuelve el valor interno en kbps.
    #[must_use]
    pub const fn raw(self) -> u32 {
        self.0
    }
}

impl fmt::Display for BitrateKbps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} kbps", self.0)
    }
}

/// Nivel o ganancia de audio en decibeles (`dBFS` o `dB`).
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Decibels(pub f32);

impl Decibels {
    /// Ganancia unitaria (`0.0 dB`).
    pub const UNITY: Self = Self(0.0);

    /// Convierte ganancia en decibeles a factor lineal (`10^(dB/20)`).
    #[must_use]
    pub fn to_linear(self) -> f32 {
        if !self.0.is_finite() || self.0 <= -96.0 {
            return 0.0;
        }
        10.0_f32.powf(self.0 / 20.0)
    }

    /// Devuelve el valor interno en decibeles.
    #[must_use]
    pub const fn raw(self) -> f32 {
        self.0
    }
}

impl fmt::Display for Decibels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:.1} dB", self.0)
    }
}

/// Identificador de proceso de Windows (PID).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Pid(pub u32);

impl Pid {
    /// Devuelve el identificador entero del proceso.
    #[must_use]
    pub const fn raw(self) -> u32 {
        self.0
    }
}

impl fmt::Display for Pid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PID {}", self.0)
    }
}

/// Índice de pista de audio multipista (`1..=6`), donde `1` es siempre Master Mix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TrackIndex(u8);

impl TrackIndex {
    /// Pista 1: mezcla maestra obligatoria (compatible con VLC, WMP y Discord).
    pub const MASTER: Self = Self(1);

    /// Crea un índice de pista validando que pertenezca al rango `1..=6`.
    pub fn new(index: u8) -> Result<Self, MambaError> {
        if (MIN_AUDIO_TRACK..=MAX_AUDIO_TRACK).contains(&index) {
            Ok(Self(index))
        } else {
            Err(MambaError::Validacion {
                campo: "track_index".to_owned(),
                detalle: format!(
                    "el índice de pista debe estar entre {MIN_AUDIO_TRACK} y {MAX_AUDIO_TRACK}, recibido {index}"
                ),
            })
        }
    }

    /// Devuelve el número de pista (`1..=6`).
    #[must_use]
    pub const fn raw(self) -> u8 {
        self.0
    }

    /// Indica si esta pista corresponde al Master Mix obligatorio (`Track 1`).
    #[must_use]
    pub const fn is_master(self) -> bool {
        self.0 == 1
    }
}

impl fmt::Display for TrackIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "T{}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aritmetica_temporal_exacta_sin_drift() {
        let un_segundo = Samples(48_000).to_hns(48_000);
        assert_eq!(un_segundo, Some(Hns(10_000_000)));

        let medio_segundo = Hns::from_millis(Milliseconds(500));
        assert_eq!(medio_segundo, Some(Hns(5_000_000)));

        if let (Some(a), Some(b)) = (un_segundo, medio_segundo) {
            assert_eq!(a.checked_add(b), Some(Hns(15_000_000)));
            assert_eq!(a.checked_sub(b), Some(Hns(5_000_000)));
        } else {
            assert_eq!(un_segundo, Some(Hns(10_000_000)));
        }
    }

    #[test]
    fn track_index_valida_rango_permitido() {
        assert!(TrackIndex::new(0).is_err());
        assert!(TrackIndex::new(7).is_err());
        let master = TrackIndex::new(1);
        assert!(master.is_ok());
        if let Ok(t) = master {
            assert!(t.is_master());
            assert_eq!(t.raw(), 1);
        }
    }

    #[test]
    fn decibeles_a_lineal_respeta_silencio_y_unidad() {
        assert!((Decibels::UNITY.to_linear() - 1.0).abs() < 1e-6);
        assert_eq!(Decibels(-96.0).to_linear(), 0.0);
        assert_eq!(Decibels(f32::NAN).to_linear(), 0.0);
    }
}
