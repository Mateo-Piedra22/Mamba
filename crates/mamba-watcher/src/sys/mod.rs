//! Adaptadores Win32 encapsulados para `mamba-watcher` (100 % Anti-Cheat Safe).
//!
//! Usa exclusivamente APIs públicas de lectura del sistema operativo:
//! - `CreateToolhelp32Snapshot` (`TH32CS_SNAPPROCESS`) para enumerar ejecutables y PIDs padre.
//! - `GetForegroundWindow` + `GetWindowThreadProcessId` + `GetWindowTextW` para privacidad Alt-Tab.
//! - `RegisterHotKey` + `RegisterRawInputDevices` (`RIDEV_INPUTSINK`) para atajos globales y mouse/PTT.

pub mod raw_input;

use mamba_common::error::MambaError;
use mamba_common::types::Pid;
use tracing::warn;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
};

use crate::profiles::{ForegroundWindowInfo, ProcessInspector, ProcessSnapshot};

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
                let exe_name = String::from_utf16_lossy(&entry.szExeFile[..nul_pos]);
                list.push(ProcessSnapshot {
                    pid: Pid(entry.th32ProcessID),
                    parent_pid: if entry.th32ParentProcessID != 0 {
                        Some(Pid(entry.th32ParentProcessID))
                    } else {
                        None
                    },
                    exe_name,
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

        let mut buf = [0u16; 256];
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
            exe_name: None,
        }))
    }
}
