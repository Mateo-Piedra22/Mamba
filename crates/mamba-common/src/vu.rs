//! Layout binario `#[repr(C)]` del bloque de memoria compartida VU (publicación real 50 Hz lock-free).
//!
//! El hilo de audio publica cada 2 bloques de 10 ms (20 ms = 50 Hz) usando un protocolo
//! seqlock (secuencia impar durante escritura, par al finalizar) sin mutex ni asignaciones.
//! La UI mapea este bloque solo mientras la ventana está abierta.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::constants::{VU_MAX_CHANNELS, VU_SHM_MAGIC, VU_SHM_VERSION};

/// Ranura atómica de telemetría VU estéreo para un canal de audio.
#[repr(C)]
pub struct VuChannelSlot {
    /// Hash estable del identificador de canal (escrito atómicamente con `Ordering::Relaxed`).
    pub channel_hash: AtomicU64,
    /// Nivel RMS del canal izquierdo codificado con `f32::to_bits()`.
    pub rms_left_bits: AtomicU32,
    /// Nivel RMS del canal derecho codificado con `f32::to_bits()`.
    pub rms_right_bits: AtomicU32,
    /// Nivel pico del canal izquierdo codificado con `f32::to_bits()`.
    pub peak_left_bits: AtomicU32,
    /// Nivel pico del canal derecho codificado con `f32::to_bits()`.
    pub peak_right_bits: AtomicU32,
    /// Indicador de saturación (`0` = normal, `1` = clipping >= 0 dBFS).
    pub clipped_flag: AtomicU32,
    /// Cantidad de PIDs actualmente enlazados al canal (ej. FiveM GTAProcess + ChromeBrowser).
    pub active_pids_count: AtomicU32,
}

impl VuChannelSlot {
    /// Crea una ranura inicializada en silencio (`0.0`).
    #[must_use]
    pub const fn nuevo_vacio() -> Self {
        Self {
            channel_hash: AtomicU64::new(0),
            rms_left_bits: AtomicU32::new(0),
            rms_right_bits: AtomicU32::new(0),
            peak_left_bits: AtomicU32::new(0),
            peak_right_bits: AtomicU32::new(0),
            clipped_flag: AtomicU32::new(0),
            active_pids_count: AtomicU32::new(0),
        }
    }

    /// Actualiza los niveles del canal sin bloqueos (`Ordering::Relaxed`).
    pub fn escribir_niveles(
        &self,
        rms_left: f32,
        rms_right: f32,
        peak_left: f32,
        peak_right: f32,
        clipped: bool,
        active_pids: u32,
    ) {
        self.rms_left_bits
            .store(rms_left.to_bits(), Ordering::Relaxed);
        self.rms_right_bits
            .store(rms_right.to_bits(), Ordering::Relaxed);
        self.peak_left_bits
            .store(peak_left.to_bits(), Ordering::Relaxed);
        self.peak_right_bits
            .store(peak_right.to_bits(), Ordering::Relaxed);
        self.clipped_flag
            .store(u32::from(clipped), Ordering::Relaxed);
        self.active_pids_count.store(active_pids, Ordering::Relaxed);
    }

    /// Registra el hash FNV-1a del canal de forma atómica (`Ordering::Relaxed`).
    pub fn escribir_hash(&self, channel_hash: u64) {
        self.channel_hash.store(channel_hash, Ordering::Relaxed);
    }
}

/// Bloque raíz de memoria compartida VU (< 2 KB totales).
#[repr(C)]
pub struct VuSharedBlock {
    /// Firma mágica (`0x4D41_4D42` = `"MAMB"`).
    pub magic: u32,
    /// Versión del layout binario.
    pub version: u32,
    /// Contador monotónico incrementado en cada actualización del mezclador.
    pub sequence: AtomicU64,
    /// Cantidad de canales activos dentro de `slots`.
    pub channel_count: AtomicU32,
    /// Ranuras fijas para hasta 32 canales simultáneos.
    pub slots: [VuChannelSlot; VU_MAX_CHANNELS],
}

impl VuSharedBlock {
    /// Crea un bloque VU vacío con cabecera válida listo para escribir en memoria compartida.
    #[must_use]
    pub const fn nuevo_vacio() -> Self {
        Self {
            magic: VU_SHM_MAGIC,
            version: VU_SHM_VERSION,
            sequence: AtomicU64::new(0),
            channel_count: AtomicU32::new(0),
            slots: [const { VuChannelSlot::nuevo_vacio() }; VU_MAX_CHANNELS],
        }
    }

    /// Verifica que la firma mágica y la versión del bloque coincidan con el protocolo.
    #[must_use]
    pub const fn cabecera_valida(&self) -> bool {
        self.magic == VU_SHM_MAGIC && self.version == VU_SHM_VERSION
    }

    /// Inicia una sección de escritura seqlock (secuencia impar con Release).
    pub fn iniciar_escritura(&self) -> u64 {
        let actual = self.sequence.load(Ordering::Relaxed);
        let impar = (actual & !1).wrapping_add(1);
        self.sequence.store(impar, Ordering::Release);
        impar
    }

    /// Cierra la sección de escritura seqlock marcando la secuencia como par.
    pub fn finalizar_escritura(&self, seq_impar: u64) {
        self.sequence
            .store(seq_impar.wrapping_add(1), Ordering::Release);
    }

    /// Lee una secuencia consistente (par) para el protocolo seqlock del lector.
    #[must_use]
    pub fn inicio_lectura(&self) -> u64 {
        loop {
            let seq = self.sequence.load(Ordering::Acquire);
            if seq & 1 == 0 {
                return seq;
            }
            core::hint::spin_loop();
        }
    }

    /// Verifica que la secuencia no cambió desde `inicio_lectura` (lectura consistente).
    #[must_use]
    pub fn lectura_valida(&self, seq_inicial: u64) -> bool {
        self.sequence.load(Ordering::Acquire) == seq_inicial
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tamano_del_bloque_vu_es_menor_a_dos_kilobytes() {
        let size = core::mem::size_of::<VuSharedBlock>();
        assert!(size < 2048, "el bloque VU ocupa {size} bytes y supera 2 KB");
    }

    #[test]
    fn bloque_vacio_tiene_cabecera_valida() {
        let bloque = VuSharedBlock::nuevo_vacio();
        assert!(bloque.cabecera_valida());
        assert_eq!(bloque.channel_count.load(Ordering::Relaxed), 0);
    }
}
