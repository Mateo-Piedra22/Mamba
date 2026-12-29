//! Medición real de consumo de RAM (Working Set + Private Usage), CPU % y espacio libre en disco.

use std::path::Path;
use std::time::Instant;

use tracing::{debug, warn};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::ProcessStatus::{
    EmptyWorkingSet, GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
use windows::core::PCWSTR;

use crate::sys::to_wide_null;

/// Recorta páginas frías del Working Set del proceso (transición a reposo/idle).
pub fn compactar_working_set_inicial() {
    // SAFETY: `GetCurrentProcess` retorna el pseudo-handle válido del proceso actual.
    if let Err(err) = unsafe { EmptyWorkingSet(GetCurrentProcess()) } {
        debug!(error = %err, "Aviso al compactar Working Set");
    }
}

/// Muestreador ligero de telemetría local del proceso `mamba-daemon.exe`.
pub struct ProcessMetricsSampler {
    ultimo_instante: Instant,
    ultimo_cpu_hns: u64,
    ultimo_pct: f64,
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
            ultimo_pct: 0.0,
            cpu_cores: cores.max(1.0),
        }
    }

    fn leer_memoria(&self) -> Option<(f64, f64)> {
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
        if ok.is_err() {
            return None;
        }
        let mb = 1024.0 * 1024.0;
        let working_set = counters.WorkingSetSize as f64 / mb;
        let private = counters.PrivateUsage as f64 / mb;
        Some((
            (working_set * 100.0).round() / 100.0,
            (private * 100.0).round() / 100.0,
        ))
    }

    /// Working Set del proceso en MB (misma métrica que `tasklist`).
    #[must_use]
    pub fn ram_mb(&self) -> f64 {
        self.leer_memoria().map_or(0.0, |(ws, _)| ws)
    }

    /// Memoria privada asignada (`PrivateUsage`) del proceso en MB.
    #[must_use]
    pub fn private_mb(&self) -> f64 {
        self.leer_memoria().map_or(0.0, |(_, priv_mb)| priv_mb)
    }

    /// Calcula el porcentaje promedio de CPU consumido desde la última muestra.
    ///
    /// Si se consulta antes de 50 ms, devuelve el último porcentaje válido sin mover la línea base.
    pub fn cpu_pct(&mut self) -> f64 {
        let ahora = Instant::now();
        let elapsed_secs = ahora.duration_since(self.ultimo_instante).as_secs_f64();
        if elapsed_secs < 0.05 {
            return self.ultimo_pct;
        }
        let cpu_actual_hns = leer_tiempo_cpu_hns();

        let delta_hns = cpu_actual_hns.saturating_sub(self.ultimo_cpu_hns);
        let delta_cpu_secs = delta_hns as f64 / 10_000_000.0;

        self.ultimo_instante = ahora;
        self.ultimo_cpu_hns = cpu_actual_hns;

        let pct = (delta_cpu_secs / (elapsed_secs * self.cpu_cores)) * 100.0;
        self.ultimo_pct = ((pct.clamp(0.0, 100.0)) * 100.0).round() / 100.0;
        self.ultimo_pct
    }

    /// Consulta el espacio libre en GB (`10^9` bytes) de la unidad donde reside `ruta`.
    #[must_use]
    pub fn disco_libre_gb(ruta: &Path) -> f64 {
        Self::disco_libre_gb_opcional(ruta).unwrap_or_else(|| {
            warn!(ruta = %ruta.display(), "No se pudo consultar el espacio libre en disco");
            0.0
        })
    }

    /// Variante que distingue el fallo de Win32 devolviendo `None`.
    #[must_use]
    pub fn disco_libre_gb_opcional(ruta: &Path) -> Option<f64> {
        // Si la carpeta aún no existe, subimos al ancestro existente más cercano.
        let mut candidata = ruta.to_path_buf();
        while !candidata.exists() {
            if !candidata.pop() {
                return None;
            }
        }
        let wide = to_wide_null(&candidata.to_string_lossy());
        let mut free_bytes: u64 = 0;

        // SAFETY: `wide` es UTF-16 terminado en nulo y `free_bytes` es un puntero válido en stack.
        let ok = unsafe {
            GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut free_bytes), None, None)
        };
        if ok.is_err() {
            return None;
        }
        let gb = free_bytes as f64 / 1_000_000_000.0;
        Some((gb * 10.0).round() / 10.0)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_pct_no_devuelve_cero_en_polls_rapidos() {
        let mut sampler = ProcessMetricsSampler::nuevo();
        // Consume algo de CPU para generar delta
        let mut acc = 0u64;
        for i in 0..2_000_000u64 {
            acc = acc.wrapping_add(i.wrapping_mul(31));
        }
        std::hint::black_box(acc);
        std::thread::sleep(std::time::Duration::from_millis(60));
        let primera = sampler.cpu_pct();
        let segunda = sampler.cpu_pct();
        assert!(primera >= 0.0);
        // Poll inmediato debe devolver el último valor calculado, no 0 forzado
        assert_eq!(segunda, primera);
    }

    #[test]
    fn ram_mb_y_private_mb_son_positivos() {
        let sampler = ProcessMetricsSampler::nuevo();
        assert!(sampler.ram_mb() > 0.0);
        assert!(sampler.private_mb() > 0.0);
    }
}
