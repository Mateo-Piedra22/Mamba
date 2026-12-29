//! Shell nativo mínimo Tauri v2 para `mamba-ui.exe`.
//!
//! Reglas arquitectónicas estrictas:
//! - `#![forbid(unsafe_code)]`: cero código inseguro en la capa UI.
//! - Nunca lee ni escribe `config.toml` ni `mamba.db` directamente; toda operación
//!   pasa por Named Pipe hacia `mamba-daemon.exe`.
//! - Al cerrar la ventana principal (`CloseRequested`), el proceso finaliza por
//!   completo (`app.exit(0)`) devolviendo el 100 % de la RAM de WebView2 a Windows.

#![forbid(unsafe_code)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![warn(missing_docs)]

mod ipc_client;

use mamba_common::ipc::{IpcRequest, IpcResponse};
use tauri::{Emitter, Manager, WindowEvent};

/// Nombre del evento Tauri donde se reenvían los eventos push del daemon.
const EVENTO_PUSH: &str = "mamba://event";

/// Comando puente Tauri que reenvía una solicitud IPC tipada hacia `mamba-daemon`
/// y emite a la UI los eventos push recibidos por el Named Pipe antes de la respuesta.
#[tauri::command]
fn ipc_call(app: tauri::AppHandle, request: IpcRequest) -> IpcResponse {
    let req_id = request.id;
    match ipc_client::ejecutar_comando_daemon(&request) {
        Ok((respuesta, eventos)) => {
            for evento in eventos {
                if let Err(err) = app.emit(EVENTO_PUSH, evento) {
                    eprintln!("No se pudo emitir evento push a la UI: {err}");
                }
            }
            respuesta
        }
        Err(err) => IpcResponse::desde_error(req_id, &err),
    }
}

/// Finaliza explícitamente el proceso `mamba-ui.exe` desde la Titlebar custom (0 MB WebView2).
#[tauri::command]
fn exit_app(app: tauri::AppHandle) {
    app.exit(0);
}

fn main() {
    // Si el daemon no está corriendo, la UI lo inicia y espera a que publique mamba.lock.
    if let Err(err) = ipc_client::asegurar_daemon_en_ejecucion() {
        eprintln!("Aviso: no se pudo garantizar mamba-daemon al iniciar: {err}");
    }

    let builder = tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![ipc_call, exit_app])
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { .. } = event {
                // Garantía Dual-Process: destruir completamente mamba-ui.exe al cerrar
                // para mantener 0 MB de WebView2 mientras el usuario juega.
                window.app_handle().exit(0);
            }
        });

    if let Err(err) = builder.run(tauri::generate_context!()) {
        eprintln!("Error fatal iniciando Mamba Studio UI: {err}");
        std::process::exit(1);
    }
}
