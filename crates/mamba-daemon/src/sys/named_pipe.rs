//! Servidor Win32 Named Pipe con E/S superpuesta (Overlapped) y pre-creación continua
//! de instancias para garantizar cero ventanas `ENOENT` entre clientes consecutivos.
//!
//! Protocolo en cable: `[u32 little-endian payload_len][JSON-UTF8]`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

use mamba_common::constants::IPC_MAX_FRAME_BYTES;
use mamba_common::error::MambaError;
use mamba_common::ipc::{IpcRequest, IpcResponse, decode_frame_header, encode_frame};
use tracing::{debug, error, info, warn};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_OVERLAPPED, FlushFileBuffers, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects};
use windows::core::PCWSTR;

use crate::sys::to_wide_null;

/// Callback manejador de solicitudes IPC.
pub type IpcHandler = Arc<dyn Fn(IpcRequest) -> IpcResponse + Send + Sync>;

/// Guarda RAII para un handle Win32 genérico.
struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` es un handle Win32 válido propiedad de este guard.
            if let Err(err) = unsafe { CloseHandle(self.0) } {
                warn!(error = %err, "Error cerrando handle Win32");
            }
        }
    }
}

/// Servidor Named Pipe en hilo dedicado con parada cooperativa inmediata.
pub struct NamedPipeServer {
    pipe_name: String,
    shutdown_flag: Arc<AtomicBool>,
    shutdown_event: usize,
    worker: Option<JoinHandle<()>>,
}

impl NamedPipeServer {
    /// Inicia el servidor Named Pipe en un hilo en segundo plano.
    pub fn iniciar(pipe_name: String, handler: IpcHandler) -> Result<Self, MambaError> {
        // SAFETY: Crea un evento manual-reset sin nombre para despertar `WaitForMultipleObjects`.
        let shutdown_event =
            unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(|e| {
                MambaError::Ipc {
                    detalle: format!("no se pudo crear evento de apagado IPC: {e}"),
                }
            })?;

        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let flag_clon = Arc::clone(&shutdown_flag);
        let pipe_clon = pipe_name.clone();
        let event_raw = shutdown_event.0 as usize;

        let worker = thread::Builder::new()
            .name("mamba-ipc-pipe".to_owned())
            .spawn(move || {
                let stop_ev = HANDLE(event_raw as *mut core::ffi::c_void);
                bucle_servidor(&pipe_clon, &flag_clon, stop_ev, &handler);
            })
            .map_err(|source| MambaError::Io {
                contexto: "crear hilo del servidor Named Pipe".to_owned(),
                source,
            })?;

        info!(pipe = %pipe_name, "Servidor IPC Named Pipe escuchando");
        Ok(Self {
            pipe_name,
            shutdown_flag,
            shutdown_event: event_raw,
            worker: Some(worker),
        })
    }

    /// Devuelve la ruta del Named Pipe atendido por este servidor.
    #[must_use]
    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    /// Detiene limpiamente el hilo servidor y libera los handles Win32.
    pub fn detener(&mut self) {
        self.shutdown_flag.store(true, Ordering::SeqCst);
        let ev = HANDLE(self.shutdown_event as *mut core::ffi::c_void);
        if !ev.is_invalid() {
            // SAFETY: `ev` es el evento válido creado en `iniciar`.
            if let Err(err) = unsafe { SetEvent(ev) } {
                warn!(error = %err, "Error señalizando apagado del servidor Named Pipe");
            }
        }
        if let Some(handle) = self.worker.take()
            && let Err(err) = handle.join()
        {
            error!(
                ?err,
                "El hilo del servidor Named Pipe terminó inesperadamente"
            );
        }
        if !ev.is_invalid() {
            // SAFETY: El hilo trabajador ya finalizó; cerramos el evento una sola vez.
            if let Err(err) = unsafe { CloseHandle(ev) } {
                warn!(error = %err, "Error cerrando evento de apagado Named Pipe");
            }
            self.shutdown_event = 0;
        }
    }
}

impl Drop for NamedPipeServer {
    fn drop(&mut self) {
        self.detener();
    }
}

fn crear_instancia_pipe(wide: &[u16]) -> Option<HandleGuard> {
    let buffer_size = 64 * 1024_u32;
    // SAFETY: `wide` es una cadena UTF-16 terminada en nulo válida durante toda la llamada.
    let pipe = unsafe {
        CreateNamedPipeW(
            PCWSTR(wide.as_ptr()),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            buffer_size,
            buffer_size,
            0,
            None,
        )
    };
    if pipe == INVALID_HANDLE_VALUE || pipe.is_invalid() {
        None
    } else {
        Some(HandleGuard(pipe))
    }
}

fn bucle_servidor(
    pipe_name: &str,
    shutdown_flag: &AtomicBool,
    shutdown_event: HANDLE,
    handler: &IpcHandler,
) {
    let wide = to_wide_null(pipe_name);

    // Mantenemos siempre una instancia escuchando viva para que el nombre del Named Pipe
    // nunca desaparezca entre clientes consecutivos (cero errores transitorios ENOENT).
    let mut instancia_actual = match crear_instancia_pipe(&wide) {
        Some(guard) => guard,
        None => {
            error!(pipe = pipe_name, "Fallo en CreateNamedPipeW inicial");
            return;
        }
    };

    while !shutdown_flag.load(Ordering::SeqCst) {
        // SAFETY: Crea un evento manual-reset para la operación overlapped de conexión.
        let connect_event = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
            Ok(ev) => HandleGuard(ev),
            Err(err) => {
                error!(error = %err, "No se pudo crear evento overlapped de Named Pipe");
                break;
            }
        };

        let mut overlapped = OVERLAPPED {
            hEvent: connect_event.0,
            ..OVERLAPPED::default()
        };

        // SAFETY: `instancia_actual.0` es un Named Pipe overlapped válido; `overlapped` vive en stack
        // hasta que se completa o se cancela con `CancelIoEx`.
        let conn_res = unsafe { ConnectNamedPipe(instancia_actual.0, Some(&mut overlapped)) };
        let conectado = match conn_res {
            Ok(()) => true,
            Err(_) => {
                // SAFETY: `GetLastError` se consulta inmediatamente tras `ConnectNamedPipe`.
                let last_err = unsafe { GetLastError() };
                if last_err == ERROR_PIPE_CONNECTED {
                    true
                } else if last_err == ERROR_IO_PENDING {
                    let handles = [connect_event.0, shutdown_event];
                    // SAFETY: Ambos handles son eventos Win32 válidos durante la espera.
                    let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
                    if wait == WAIT_OBJECT_0 {
                        let mut transferred: u32 = 0;
                        // SAFETY: El evento overlapped se señalizó; consultamos su resultado.
                        unsafe {
                            GetOverlappedResult(
                                instancia_actual.0,
                                &overlapped,
                                &mut transferred,
                                false,
                            )
                        }
                        .is_ok()
                    } else {
                        // SAFETY: Cancelamos la E/S pendiente antes de liberar `overlapped` del stack.
                        if let Err(err) =
                            unsafe { CancelIoEx(instancia_actual.0, Some(&overlapped)) }
                        {
                            debug!(error = %err, "CancelIoEx al detener espera de Named Pipe");
                        }
                        let mut transferred: u32 = 0;
                        if let Err(err) = unsafe {
                            GetOverlappedResult(
                                instancia_actual.0,
                                &overlapped,
                                &mut transferred,
                                true,
                            )
                        } {
                            debug!(error = %err, "GetOverlappedResult tras cancelar conexión Named Pipe");
                        }
                        false
                    }
                } else {
                    warn!(codigo = last_err.0, "Error esperando cliente en Named Pipe");
                    false
                }
            }
        };

        if !conectado || shutdown_flag.load(Ordering::SeqCst) {
            break;
        }

        // Creamos la siguiente instancia escuchando ANTES de cerrar la actual,
        // eliminando cualquier ventana sin pipe registrado en el kernel de Windows.
        let siguiente = crear_instancia_pipe(&wide);

        if let Err(err) = atender_cliente(instancia_actual.0, shutdown_event, handler) {
            debug!(error = %err, "Sesión cliente Named Pipe finalizada");
        }

        // SAFETY: `instancia_actual.0` es un handle válido conectado; volcamos buffers y desconectamos.
        if let Err(err) = unsafe { FlushFileBuffers(instancia_actual.0) } {
            debug!(error = %err, "FlushFileBuffers al cerrar sesión Named Pipe");
        }
        // SAFETY: Desconectamos el extremo servidor antes de cerrar el handle.
        if let Err(err) = unsafe { DisconnectNamedPipe(instancia_actual.0) } {
            debug!(error = %err, "DisconnectNamedPipe al cerrar sesión Named Pipe");
        }

        match siguiente {
            Some(nueva) => {
                instancia_actual = nueva;
            }
            None => {
                error!(
                    pipe = pipe_name,
                    "No se pudo pre-crear la siguiente instancia Named Pipe"
                );
                break;
            }
        }
    }

    info!(pipe = pipe_name, "Servidor IPC Named Pipe detenido");
}

fn atender_cliente(
    pipe: HANDLE,
    shutdown_event: HANDLE,
    handler: &IpcHandler,
) -> Result<(), MambaError> {
    loop {
        let mut header = [0u8; 4];
        if !leer_exacto(pipe, shutdown_event, &mut header)? {
            return Ok(());
        }

        let payload_len = decode_frame_header(header)?;
        if payload_len > IPC_MAX_FRAME_BYTES {
            return Err(MambaError::Ipc {
                detalle: "frame IPC supera tamaño máximo".to_owned(),
            });
        }

        let mut payload = vec![0u8; payload_len];
        if !leer_exacto(pipe, shutdown_event, &mut payload)? {
            return Ok(());
        }

        let respuesta = match serde_json::from_slice::<IpcRequest>(&payload) {
            Ok(req) => handler(req),
            Err(err) => {
                let parse_err = MambaError::Serializacion {
                    detalle: format!("solicitud IPC JSON inválida: {err}"),
                };
                IpcResponse::desde_error(0, &parse_err)
            }
        };

        let resp_json = serde_json::to_vec(&respuesta).map_err(|e| MambaError::Serializacion {
            detalle: format!("no se pudo serializar respuesta IPC: {e}"),
        })?;
        let frame = encode_frame(&resp_json)?;
        escribir_todo(pipe, shutdown_event, &frame)?;
    }
}

fn leer_exacto(pipe: HANDLE, shutdown_event: HANDLE, dest: &mut [u8]) -> Result<bool, MambaError> {
    let mut offset = 0;
    while offset < dest.len() {
        // SAFETY: Evento temporal por operación overlapped de lectura.
        let io_event = HandleGuard(
            unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(|e| {
                MambaError::Ipc {
                    detalle: format!("error creando evento de lectura IPC: {e}"),
                }
            })?,
        );
        let mut overlapped = OVERLAPPED {
            hEvent: io_event.0,
            ..OVERLAPPED::default()
        };

        let slice = &mut dest[offset..];
        let mut leidos: u32 = 0;
        // SAFETY: `slice` es un buffer mutable válido que sobrevive hasta completar/cancelar `overlapped`.
        let res = unsafe { ReadFile(pipe, Some(slice), Some(&mut leidos), Some(&mut overlapped)) };
        let bytes = match res {
            Ok(()) => leidos as usize,
            Err(_) => {
                // SAFETY: Se consulta `GetLastError` inmediatamente tras `ReadFile`.
                let err = unsafe { GetLastError() };
                if err == ERROR_IO_PENDING {
                    let handles = [io_event.0, shutdown_event];
                    // SAFETY: Ambos handles son válidos durante la espera.
                    let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
                    if wait != WAIT_OBJECT_0 {
                        // SAFETY: Cancelamos lectura pendiente antes de retornar.
                        if let Err(cancel_err) = unsafe { CancelIoEx(pipe, Some(&overlapped)) } {
                            debug!(error = %cancel_err, "CancelIoEx en lectura IPC");
                        }
                        let mut dummy = 0u32;
                        if let Err(res_err) =
                            unsafe { GetOverlappedResult(pipe, &overlapped, &mut dummy, true) }
                        {
                            debug!(error = %res_err, "GetOverlappedResult tras cancelar lectura IPC");
                        }
                        return Ok(false);
                    }
                    let mut transferred = 0u32;
                    // SAFETY: Operación completada; recogemos los bytes transferidos.
                    if unsafe { GetOverlappedResult(pipe, &overlapped, &mut transferred, false) }
                        .is_err()
                    {
                        return Ok(false);
                    }
                    transferred as usize
                } else {
                    return Ok(false);
                }
            }
        };

        if bytes == 0 {
            return Ok(false);
        }
        offset += bytes;
    }
    Ok(true)
}

fn escribir_todo(pipe: HANDLE, shutdown_event: HANDLE, data: &[u8]) -> Result<(), MambaError> {
    let mut offset = 0;
    while offset < data.len() {
        // SAFETY: Evento temporal por operación overlapped de escritura.
        let io_event = HandleGuard(
            unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(|e| {
                MambaError::Ipc {
                    detalle: format!("error creando evento de escritura IPC: {e}"),
                }
            })?,
        );
        let mut overlapped = OVERLAPPED {
            hEvent: io_event.0,
            ..OVERLAPPED::default()
        };

        let slice = &data[offset..];
        let mut escritos: u32 = 0;
        // SAFETY: `slice` es un buffer inmutable válido hasta completar/cancelar `overlapped`.
        let res = unsafe {
            WriteFile(
                pipe,
                Some(slice),
                Some(&mut escritos),
                Some(&mut overlapped),
            )
        };
        let bytes = match res {
            Ok(()) => escritos as usize,
            Err(_) => {
                // SAFETY: Se consulta `GetLastError` inmediatamente tras `WriteFile`.
                let err = unsafe { GetLastError() };
                if err == ERROR_IO_PENDING {
                    let handles = [io_event.0, shutdown_event];
                    // SAFETY: Ambos handles son válidos durante la espera.
                    let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
                    if wait != WAIT_OBJECT_0 {
                        // SAFETY: Cancelamos escritura pendiente antes de retornar.
                        if let Err(cancel_err) = unsafe { CancelIoEx(pipe, Some(&overlapped)) } {
                            debug!(error = %cancel_err, "CancelIoEx en escritura IPC");
                        }
                        let mut dummy = 0u32;
                        if let Err(res_err) =
                            unsafe { GetOverlappedResult(pipe, &overlapped, &mut dummy, true) }
                        {
                            debug!(error = %res_err, "GetOverlappedResult tras cancelar escritura IPC");
                        }
                        return Err(MambaError::Ipc {
                            detalle: "escritura IPC cancelada por apagado del daemon".to_owned(),
                        });
                    }
                    let mut transferred = 0u32;
                    // SAFETY: Operación completada; recogemos los bytes transferidos.
                    unsafe { GetOverlappedResult(pipe, &overlapped, &mut transferred, false) }
                        .map_err(|e| MambaError::Ipc {
                            detalle: format!("fallo en GetOverlappedResult al escribir IPC: {e}"),
                        })?;
                    transferred as usize
                } else {
                    return Err(MambaError::Ipc {
                        detalle: format!("error Win32 {} escribiendo respuesta IPC", err.0),
                    });
                }
            }
        };

        if bytes == 0 {
            return Err(MambaError::Ipc {
                detalle: "el cliente cerró el Named Pipe durante la escritura".to_owned(),
            });
        }
        offset += bytes;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use mamba_common::ipc::{IpcMethod, PingResult};
    use mamba_common::types::{Milliseconds, Pid};

    use super::*;

    fn enviar_ping(pipe_name: &str, id: u64) -> Result<IpcResponse, String> {
        let mut client = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(pipe_name)
            .map_err(|e| format!("cliente #{id} no pudo conectar al Named Pipe: {e}"))?;

        let req = IpcRequest {
            id,
            method: IpcMethod::DaemonPing,
            params: serde_json::json!({}),
        };
        let bytes = serde_json::to_vec(&req).map_err(|e| e.to_string())?;
        let frame = encode_frame(&bytes).map_err(|e| e.to_string())?;

        client
            .write_all(&frame)
            .map_err(|e| format!("error escribiendo al pipe: {e}"))?;
        client
            .flush()
            .map_err(|e| format!("error en flush del pipe: {e}"))?;

        let mut header = [0u8; 4];
        client
            .read_exact(&mut header)
            .map_err(|e| format!("error leyendo header de respuesta: {e}"))?;
        let len = decode_frame_header(header).map_err(|e| e.to_string())?;
        let mut resp_buf = vec![0u8; len];
        client
            .read_exact(&mut resp_buf)
            .map_err(|e| format!("error leyendo respuesta: {e}"))?;

        serde_json::from_slice(&resp_buf).map_err(|e| format!("JSON inválido: {e}"))
    }

    #[test]
    fn servidor_named_pipe_atiende_multiples_clientes_consecutivos_sin_enoent() -> Result<(), String>
    {
        let pipe_name = format!(r"\\.\pipe\mamba-test-pipe-{}", std::process::id());
        let handler: IpcHandler = Arc::new(|req| {
            let res = PingResult {
                pong: true,
                protocol_version: 1,
                daemon_version: "0.1.0".to_owned(),
                daemon_pid: Pid(std::process::id()),
                uptime_ms: Milliseconds(123),
            };
            let val = serde_json::to_value(res).unwrap_or(serde_json::Value::Null);
            IpcResponse::exito(req.id, val)
        });

        let mut server = NamedPipeServer::iniciar(pipe_name.clone(), handler)
            .map_err(|e| format!("no se pudo iniciar servidor: {e}"))?;

        thread::sleep(std::time::Duration::from_millis(60));

        // 5 clientes consecutivos inmediatos verificando cero ventana ENOENT
        for seq in 1..=5 {
            let resp = enviar_ping(&pipe_name, seq)?;
            assert_eq!(resp.id, seq);
            assert!(resp.ok);
        }

        server.detener();
        Ok(())
    }
}
