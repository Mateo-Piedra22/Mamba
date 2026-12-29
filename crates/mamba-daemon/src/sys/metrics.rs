//! Medición real de consumo de RAM (Private Usage), CPU % y espacio libre en disco vía Win32.

use std::path::Path;
use std::time::Instant;

use tracing::debug;
use windows::Win32::Foundation::FILETIME;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::ProcessStatus::{
    EmptyWorkingSet, GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
use windows::core::PCWSTR;

use crate::sys::to_wide_null;

/// Recorta páginas frías de inicialización del Working Set tras completar el arranque del daemon.
///
/// Reduce el impacto en RAM residente en reposo manteniendo activas únicamente las páginas en uso.
pub fn compactar_working_set_inicial() {
    // SAFETY: `GetCurrentProcess` retorna el pseudo-handle válido del proceso actual.
    if let Err(err) = unsafe { EmptyWorkingSet(GetCurrentProcess()) } {
        debug!(error = %err, "Aviso al compactar Working Set inicial");
    }
}

/// Muestreador ligero de telemetría local del proceso `mamba-daemon.exe`.
pub struct ProcessMetricsSampler {
    ultimo_instante: Instant,
    ultimo_cpu_hns: u64,
    cpu_cores: f64,
}

impl Default for ProcessMetricsSampler {
    fn default() -> Self {
        Self::nuevo()
    }
}

impl ProcessMetricsSampler {
    /// Inicializa el muestreador tomando una línea base de tiempos de CPU del proceso.
    #[must_use]
    pub fn nuevo() -> Self {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get() as f64)
            .unwrap_or(1.0);
        Self {
            ultimo_instante: Instant::now(),
            ultimo_cpu_hns: leer_tiempo_cpu_hns(),
            cpu_cores: cores.max(1.0),
        }
    }

    /// Devuelve la memoria privada asignada (`PrivateUsage`) del proceso en MB (`1 MB = 1_048_576 bytes`).
    #[must_use]
    pub fn ram_mb(&self) -> f64 {
        let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
        let cb = core::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>();
        let cb_u32 = u32::try_from(cb).unwrap_or(0);
        counters.cb = cb_u32;

        // SAFETY: `PROCESS_MEMORY_COUNTERS_EX` comparte prefijo ABI con `PROCESS_MEMORY_COUNTERS`
        // según la documentación oficial de `GetProcessMemoryInfo` cuando `cb` es su tamaño exacto.
        let ok = unsafe {
            GetProcessMemoryInfo(
                GetCurrentProcess(),
                (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
                cb_u32,
            )
        };
        if ok.is_ok() {
            let mb = counters.PrivateUsage as f64 / (1024.0 * 1024.0);
            (mb * 100.0).round() / 100.0
        } else {
            0.0
        }
    }

    /// Calcula el porcentaje promedio de CPU consumido desde la última muestra.
    pub fn cpu_pct(&mut self) -> f64 {
        let ahora = Instant::now();
        let elapsed_secs = ahora.duration_since(self.ultimo_instante).as_secs_f64();
        let cpu_actual_hns = leer_tiempo_cpu_hns();

        if elapsed_secs < 0.05 {
            return 0.0;
        }

        let delta_hns = cpu_actual_hns.saturating_sub(self.ultimo_cpu_hns);
        let delta_cpu_secs = delta_hns as f64 / 10_000_000.0;

        self.ultimo_instante = ahora;
        self.ultimo_cpu_hns = cpu_actual_hns;

        let pct = (delta_cpu_secs / (elapsed_secs * self.cpu_cores)) * 100.0;
        ((pct.clamp(0.0, 100.0)) * 100.0).round() / 100.0
    }

    /// Consulta el espacio libre en GB (`10^9` bytes) de la unidad donde reside `ruta`.
    #[must_use]
    pub fn disco_libre_gb(ruta: &Path) -> f64 {
        let wide = to_wide_null(&ruta.to_string_lossy());
        let mut free_bytes: u64 = 0;

        // SAFETY: `wide` es UTF-16 terminado en nulo y `free_bytes` es un puntero válido en stack.
        let ok = unsafe {
            GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut free_bytes), None, None)
        };
        if ok.is_ok() {
            let gb = free_bytes as f64 / 1_000_000_000.0;
            (gb * 10.0).round() / 10.0
        } else {
            0.0
        }
    }
}

fn leer_tiempo_cpu_hns() -> u64 {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();

    // SAFETY: Todos los punteros `FILETIME` son variables válidas en el stack del hilo actual.
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    };
    if ok.is_err() {
        return 0;
    }

    let k = (u64::from(kernel.dwHighDateTime) << 32) | u64::from(kernel.dwLowDateTime);
    let u = (u64::from(user.dwHighDateTime) << 32) | u64::from(user.dwLowDateTime);
    k.saturating_add(u)
}
