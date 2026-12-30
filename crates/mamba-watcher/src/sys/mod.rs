//! Adaptadores Win32 encapsulados para `mamba-watcher` (100 % Anti-Cheat Safe).
//!
//! Usa exclusivamente APIs públicas de lectura del sistema operativo:
//! - `CreateToolhelp32Snapshot` (`TH32CS_SNAPPROCESS`) para enumerar ejecutables y PIDs padre.
//! - `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` + `QueryFullProcessImageNameW` para resolver
//!   la ruta del ejecutable (necesaria para reglas `path_contains`) y el foco actual.
//! - `GetForegroundWindow` + `GetWindowThreadProcessId` + `GetWindowTextW` para privacidad Alt-Tab.
//! - `RegisterHotKey` + `RegisterRawInputDevices` (`RIDEV_INPUTSINK`) para atajos globales y mouse/PTT.

pub mod raw_input;

use std::path::Path;

use mamba_common::error::MambaError;
use mamba_common::types::Pid;
use tracing::warn;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
};
use windows::core::PWSTR;

use crate::profiles::{ForegroundWindowInfo, ProcessInspector, ProcessSnapshot};

/// Patrones ASCII (en minúsculas) de los ejecutables cuya ruta completa se resuelve en cada
/// enumeración: familia FiveM/CEF, navegadores embebidos y el propio Mamba (PRB-A7-018).
const PATRONES_RUTA_RELEVANTES: [&str; 4] = ["fivem", "chrome", "gta", "mamba"];

/// Compara un carácter UTF-16 con un byte ASCII en minúsculas ignorando mayúsculas/minúsculas.
///
/// Sólo pliega el rango ASCII `A-Z`; cualquier otro carácter (incluidos los no ASCII) se compara
/// tal cual, por lo que nunca produce falsos positivos con nombres UTF-16 arbitrarios.
fn coincide_ascii(caracter: u16, byte_minuscula: u8) -> bool {
    let plegado = if (u16::from(b'A')..=u16::from(b'Z')).contains(&caracter) {
        caracter + 0x20
    } else {
        caracter
    };
    plegado == u16::from(byte_minuscula)
}

/// Indica si `aguja` (ASCII en minúsculas) aparece dentro de `pajar` (UTF-16) sin distinguir
/// mayúsculas de minúsculas y sin asignar memoria (evita un `String` en minúsculas por proceso).
fn contiene_ascii_insensible(pajar: &[u16], aguja: &str) -> bool {
    let aguja = aguja.as_bytes();
    if aguja.is_empty() {
        return true;
    }
    if pajar.len() < aguja.len() {
        return false;
    }
    pajar.windows(aguja.len()).any(|ventana| {
        ventana
            .iter()
            .zip(aguja)
            .all(|(caracter, byte)| coincide_ascii(*caracter, *byte))
    })
}

/// Decide si un nombre de ejecutable (UTF-16, sin NUL final) es candidato para resolver su ruta
/// completa, insumo de las reglas `path_contains` y de la familia FiveM/CEF.
fn es_candidato_ruta(nombre_ejecutable: &[u16]) -> bool {
    PATRONES_RUTA_RELEVANTES
        .iter()
        .any(|patron| contiene_ascii_insensible(nombre_ejecutable, patron))
}

/// Resuelve la ruta completa de un ejecutable mediante APIs públicas (sin `ReadProcessMemory`).
/// Devuelve `None` si el proceso ya terminó, es protegido o del sistema.
fn resolver_ruta_ejecutable(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    // SAFETY: `OpenProcess` con `PROCESS_QUERY_LIMITED_INFORMATION` es una consulta pública de
    // solo lectura y el handle se libera inmediatamente mediante `HandleGuard`.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let guard = HandleGuard(handle);
    let mut buf = [0u16; 1024];
    let mut len = u32::try_from(buf.len()).unwrap_or(0);
    // SAFETY: `buf` es un arreglo UTF-16 válido y `len` indica su capacidad en caracteres.
    if unsafe {
        QueryFullProcessImageNameW(
            guard.0,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .is_err()
    {
        return None;
    }
    let len = usize::try_from(len).ok()?;
    if len == 0 || len > buf.len() {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// Guarda RAII para un handle Win32 (`HANDLE`).
struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` es un handle válido propiedad exclusiva de este guard.
            if let Err(err) = unsafe { CloseHandle(self.0) } {
                warn!(error = %err, "Error cerrando handle Win32 en mamba-watcher");
            }
        }
    }
}

/// Inspector real de procesos y ventana activa en Windows (sin hooks ni `ReadProcessMemory`).
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsProcessInspector;

impl ProcessInspector for WindowsProcessInspector {
    fn list_processes(&self) -> Result<Vec<ProcessSnapshot>, MambaError> {
        // SAFETY: `TH32CS_SNAPPROCESS` toma una fotografía de solo lectura de PIDs y nombres .exe.
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.map_err(|e| {
            MambaError::Watcher {
                detalle: format!("error creando snapshot de procesos Win32: {e}"),
            }
        })?;
        let _guard = HandleGuard(snap);

        let mut entry = PROCESSENTRY32W {
            dwSize: u32::try_from(core::mem::size_of::<PROCESSENTRY32W>()).unwrap_or(0),
            ..PROCESSENTRY32W::default()
        };

        let mut list = Vec::with_capacity(256);
        // SAFETY: `snap` es válido y `entry.dwSize` está correctamente inicializado.
        if unsafe { Process32FirstW(snap, &mut entry) }.is_ok() {
            loop {
                let nul_pos = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let nombre_utf16 = &entry.szExeFile[..nul_pos];
                let exe_name = String::from_utf16_lossy(nombre_utf16);
                // Resolvemos la ruta completa sólo para candidatos relevantes a `path_contains`
                // (FiveM/CEF y Mamba) para no abrir cientos de handles por ciclo de sondeo.
                // El filtro se evalúa sobre UTF-16 para no asignar un `String` en minúsculas por
                // cada proceso enumerado (PRB-A7-018).
                let exe_path = if es_candidato_ruta(nombre_utf16) {
                    resolver_ruta_ejecutable(entry.th32ProcessID)
                } else {
                    None
                };
                list.push(ProcessSnapshot {
                    pid: Pid(entry.th32ProcessID),
                    parent_pid: if entry.th32ParentProcessID != 0 {
                        Some(Pid(entry.th32ParentProcessID))
                    } else {
                        None
                    },
                    exe_name,
                    exe_path,
                    window_title: None,
                });

                // SAFETY: Continúa iterando sobre el mismo snapshot válido.
                if unsafe { Process32NextW(snap, &mut entry) }.is_err() {
                    break;
                }
            }
        }

        Ok(list)
    }

    fn foreground_window(&self) -> Result<Option<ForegroundWindowInfo>, MambaError> {
        // SAFETY: Consulta pública sin efectos colaterales de la ventana actualmente en foco.
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.0.is_null() {
            return Ok(None);
        }

        let mut pid_raw: u32 = 0;
        // SAFETY: `hwnd` es no nulo y `pid_raw` es una variable válida en pila.
        let _tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid_raw)) };
        if pid_raw == 0 {
            return Ok(None);
        }

        let exe_path = resolver_ruta_ejecutable(pid_raw);
        let exe_name = exe_path
            .as_deref()
            .and_then(|ruta| Path::new(ruta).file_name().and_then(|n| n.to_str()))
            .map(str::to_owned);

        let mut buf = [0u16; 512];
        // SAFETY: `buf` es un arreglo UTF-16 válido en pila; `GetWindowTextW` escribe a lo sumo `buf.len()`.
        let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
        let title = if len > 0 {
            let n = usize::try_from(len).unwrap_or(0).min(buf.len());
            String::from_utf16_lossy(&buf[..n])
        } else {
            String::new()
        };

        Ok(Some(ForegroundWindowInfo {
            pid: Pid(pid_raw),
            title,
            exe_name,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Convierte un nombre de ejecutable de prueba a su representación UTF-16 sin NUL final,
    /// equivalente a `PROCESSENTRY32W::szExeFile` recortado.
    fn utf16(nombre: &str) -> Vec<u16> {
        nombre.encode_utf16().collect()
    }

    #[test]
    fn es_candidato_ruta_detecta_la_familia_fivem_cef_y_mamba() {
        // Familia FiveM: juego, CEF y navegador embebido.
        assert!(es_candidato_ruta(&utf16("FiveM_b3258_GTAProcess.exe")));
        assert!(es_candidato_ruta(&utf16("FiveM_b3258_ChromeBrowser.exe")));
        assert!(es_candidato_ruta(&utf16("chrome.exe")));
        // El propio Mamba también necesita su ruta para `path_contains`.
        assert!(es_candidato_ruta(&utf16("mamba.exe")));
        assert!(es_candidato_ruta(&utf16("MAMBA_DAEMON.EXE")));
    }

    #[test]
    fn es_candidato_ruta_ignora_mayusculas_y_descarta_ajenos() {
        // Plegado ASCII insensible a mayúsculas/minúsculas.
        assert!(es_candidato_ruta(&utf16("FIVEM.EXE")));
        assert!(es_candidato_ruta(&utf16("fIvEm_b3258_gTaPrOcEsS.ExE")));
        assert!(es_candidato_ruta(&utf16("ChRoMe.EXE")));
        // Procesos ajenos: no se les abre handle ni se resuelve ruta.
        assert!(!es_candidato_ruta(&utf16("explorer.exe")));
        assert!(!es_candidato_ruta(&utf16("Discord.exe")));
        assert!(!es_candidato_ruta(&utf16("dwm.exe")));
        assert!(!es_candidato_ruta(&utf16("")));
        // Nombres más cortos que el patrón no deben entrar en pánico ni coincidir.
        assert!(!es_candidato_ruta(&utf16("gt")));
        assert!(es_candidato_ruta(&utf16("gta5.exe")));
        // Caracteres no ASCII: se comparan tal cual, sin falsos positivos.
        assert!(!es_candidato_ruta(&utf16("日本語.exe")));
        assert!(es_candidato_ruta(&utf16("juego-日本語-gta5.exe")));
    }

    #[test]
    fn contiene_ascii_insensible_no_asigna_y_maneja_bordes() {
        assert!(contiene_ascii_insensible(&utf16("FiveM.exe"), "fivem"));
        assert!(contiene_ascii_insensible(&utf16("Mamba"), "mamba"));
        assert!(!contiene_ascii_insensible(&utf16("Mamba"), "chrome"));
        // Aguja vacía: coincidencia trivial sin recorrer el pajar.
        assert!(contiene_ascii_insensible(&[], ""));
        // Pajar vacío con aguja no vacía.
        assert!(!contiene_ascii_insensible(&[], "fivem"));
        // Un carácter no ASCII con el mismo byte bajo no debe plegarse a ASCII (Ü != ü).
        assert!(!contiene_ascii_insensible(&[0x00DC], "u"));
    }
}
