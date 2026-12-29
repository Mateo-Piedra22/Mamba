//! Servidor Win32 Named Pipe con E/S superpuesta (Overlapped), pool de instancias,
//! atención concurrente de clientes con timeouts, DACL de usuario y entrega de eventos push.
//!
//! Protocolo en cable: `[u32 little-endian payload_len][JSON-UTF8]`.
//! El servidor escribe marcos de evento (`ServerFrame::Event`) pendientes antes de la
//! respuesta de cada solicitud; el cliente lee hasta encontrar su `IpcResponse`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use mamba_common::constants::IPC_MAX_FRAME_BYTES;
use mamba_common::error::MambaError;
use mamba_common::ipc::{IpcRequest, IpcResponse, ServerFrame, decode_frame_header, encode_frame};
use tracing::{debug, error, info, warn};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_OVERLAPPED, FlushFileBuffers, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
    PIPE_WAIT,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects};
use windows::core::PCWSTR;

use crate::event_bus::EventBus;
use crate::sys::{crear_security_attributes_usuario, liberar_security_descriptor, to_wide_null};

/// Callback manejador de solicitudes IPC.
pub type IpcHandler = Arc<dyn Fn(IpcRequest) -> IpcResponse + Send + Sync>;

/// Máximo de conexiones concurrentes atendidas simultáneamente.
const MAX_CONEXIONES_CONCURRENTES: usize = 8;
/// Timeout de lectura por operación (cierra clientes ociosos o slowloris).
const TIMEOUT_LECTURA_MS: u32 = 10_000;
/// Timeout de escritura por operación (cliente que no consume su respuesta).
const TIMEOUT_ESCRITURA_MS: u32 = 10_000;

/// Guarda RAII para un handle Win32 genérico.
struct HandleGuard(HANDLE);

// SAFETY: los handles Win32 de Named Pipe pueden cerrarse y usarse desde otro hilo
// (el kernel los refcountea); el guard transfiere la propiedad exclusiva al hilo cliente.
unsafe impl Send for HandleGuard {}

impl HandleGuard {
    fn handle(&self) -> HANDLE {
        self.0
    }
}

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

/// Servidor Named Pipe en hilo dedicado con pool de instancias y parada cooperativa.
pub struct NamedPipeServer {
    pipe_name: String,
    shutdown_flag: Arc<AtomicBool>,
    shutdown_event: usize,
    worker: Option<JoinHandle<()>>,
}

impl NamedPipeServer {
    /// Inicia el servidor Named Pipe sin bus de eventos push.
    pub fn iniciar(pipe_name: String, handler: IpcHandler) -> Result<Self, MambaError> {
        Self::iniciar_con_bus(pipe_name, handler, Arc::new(EventBus::nuevo()))
    }

    /// Inicia el servidor Named Pipe con un bus de eventos push compartido.
    ///
    /// Crea la primera instancia de forma síncrona: si falla, devuelve `Err` (no hay
    /// servidor fantasma reportando "escuchando").
    pub fn iniciar_con_bus(
        pipe_name: String,
        handler: IpcHandler,
        bus: Arc<EventBus>,
    ) -> Result<Self, MambaError> {
        // SAFETY: Crea un evento manual-reset sin nombre para despertar `WaitForMultipleObjects`.
        let shutdown_event =
            unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(|e| {
                MambaError::Ipc {
                    detalle: format!("no se pudo crear evento de apagado IPC: {e}"),
                }
            })?;

        let wide = to_wide_null(&pipe_name);
        let sid = crate::sys::sid::obtener_sid_string_actual().ok();
        let primera = crear_instancia_pipe(&wide, sid.as_deref()).ok_or_else(|| MambaError::Ipc {
            detalle: format!(
                "no se pudo crear la instancia inicial del Named Pipe '{pipe_name}' (código Win32 {})",
                // SAFETY: `GetLastError` se consulta inmediatamente tras el fallo de `CreateNamedPipeW`.
                unsafe { GetLastError() }.0
            ),
        })?;

        // Segunda instancia ya escuchando antes de devolver Ok: dos clientes pueden
        // conectar en el mismo instante sin ERROR_PIPE_BUSY.
        let reserva_inicial = crear_instancia_pipe(&wide, sid.as_deref());

        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let flag_clon = Arc::clone(&shutdown_flag);
        let pipe_clon = pipe_name.clone();
        let event_raw = shutdown_event.0 as usize;
        let conexiones = Arc::new(AtomicUsize::new(0));
        let clientes: Arc<std::sync::Mutex<Vec<JoinHandle<()>>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let clientes_clon = Arc::clone(&clientes);

        let worker = thread::Builder::new()
            .name("mamba-ipc-pipe".to_owned())
            .spawn(move || {
                let stop_ev = HANDLE(event_raw as *mut core::ffi::c_void);
                bucle_servidor(
                    &pipe_clon,
                    flag_clon,
                    stop_ev,
                    handler,
                    bus,
                    conexiones,
                    clientes_clon,
                    primera,
                    reserva_inicial,
                    sid,
                );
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

    /// Detiene limpiamente el hilo aceptador y los clientes activos, y libera los handles Win32.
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
            // SAFETY: El hilo trabajador y los clientes ya finalizaron; cerramos el evento una sola vez.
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

fn crear_instancia_pipe(wide: &[u16], sid: Option<&str>) -> Option<HandleGuard> {
    let buffer_size = 64 * 1024_u32;
    let mut descriptor_ptr: *mut core::ffi::c_void = core::ptr::null_mut();
    let mut attrs = None;
    if let Some(sid) = sid {
        match crear_security_attributes_usuario(sid) {
            Ok((sa, ptr)) => {
                descriptor_ptr = ptr;
                attrs = Some(sa);
            }
            Err(err) => {
                warn!(error = %err, "No se pudo construir DACL del usuario para el Named Pipe; usando DACL por defecto");
            }
        }
    }

    let attrs_ptr = attrs
        .as_ref()
        .map_or(core::ptr::null(), |sa| (&raw const *sa).cast());

    // SAFETY: `wide` es UTF-16 terminado en nulo; `attrs_ptr` es nulo o apunta a una
    // `SECURITY_ATTRIBUTES` válida con descriptor vivo durante la llamada.
    let pipe = unsafe {
        CreateNamedPipeW(
            PCWSTR(wide.as_ptr()),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            buffer_size,
            buffer_size,
            0,
            Some(attrs_ptr),
        )
    };
    liberar_security_descriptor(descriptor_ptr);

    if pipe == INVALID_HANDLE_VALUE || pipe.is_invalid() {
        None
    } else {
        Some(HandleGuard(pipe))
    }
}

#[allow(clippy::too_many_arguments)]
fn bucle_servidor(
    pipe_name: &str,
    shutdown_flag: Arc<AtomicBool>,
    shutdown_event: HANDLE,
    handler: IpcHandler,
    bus: Arc<EventBus>,
    conexiones: Arc<AtomicUsize>,
    clientes: Arc<std::sync::Mutex<Vec<JoinHandle<()>>>>,
    primera: HandleGuard,
    reserva_inicial: Option<HandleGuard>,
    sid: Option<String>,
) {
    let wide = to_wide_null(pipe_name);
    let mut instancia_actual: Option<HandleGuard> = Some(primera);
    // Instancia de reserva ya escuchando: garantiza que un segundo cliente concurrente
    // nunca reciba ERROR_PIPE_BUSY mientras el aceptador atiende al primero.
    let mut reserva: Option<HandleGuard> = reserva_inicial;

    while !shutdown_flag.load(Ordering::SeqCst) {
        let Some(actual) = instancia_actual.take() else {
            break;
        };
        // SAFETY: Crea un evento manual-reset para la operación overlapped de conexión.
        let connect_event = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
            Ok(ev) => HandleGuard(ev),
            Err(err) => {
                error!(error = %err, "No se pudo crear evento overlapped de Named Pipe");
                break;
            }
        };

        let mut overlapped = OVERLAPPED {
            hEvent: connect_event.handle(),
            ..OVERLAPPED::default()
        };

        // SAFETY: `instancia_actual` es un Named Pipe overlapped válido; `overlapped` vive en stack
        // hasta que se completa o se cancela con `CancelIoEx`.
        let conn_res = unsafe { ConnectNamedPipe(actual.handle(), Some(&mut overlapped)) };
        let conectado = match conn_res {
            Ok(()) => true,
            Err(_) => {
                // SAFETY: `GetLastError` se consulta inmediatamente tras `ConnectNamedPipe`.
                let last_err = unsafe { GetLastError() };
                if last_err == ERROR_PIPE_CONNECTED {
                    true
                } else if last_err == ERROR_IO_PENDING {
                    let handles = [connect_event.handle(), shutdown_event];
                    // SAFETY: Ambos handles son eventos Win32 válidos durante la espera.
                    let wait = unsafe { WaitForMultipleObjects(&handles, false, u32::MAX) };
                    if wait == WAIT_OBJECT_0 {
                        let mut transferred: u32 = 0;
                        // SAFETY: El evento overlapped se señalizó; consultamos su resultado.
                        unsafe {
                            GetOverlappedResult(
                                actual.handle(),
                                &overlapped,
                                &mut transferred,
                                false,
                            )
                        }
                        .is_ok()
                    } else {
                        // SAFETY: Cancelamos la E/S pendiente antes de liberar `overlapped` del stack.
                        if let Err(err) = unsafe { CancelIoEx(actual.handle(), Some(&overlapped)) }
                        {
                            debug!(error = %err, "CancelIoEx al detener espera de Named Pipe");
                        }
                        let mut transferred: u32 = 0;
                        if let Err(err) = unsafe {
                            GetOverlappedResult(
                                actual.handle(),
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
                    warn!(
                        codigo = last_err.0,
                        "Error esperando cliente en Named Pipe; recreando instancia"
                    );
                    // CAM-A3-007: recrear instancia con backoff ante error transitorio.
                    thread::sleep(Duration::from_millis(100));
                    match crear_instancia_pipe(&wide, sid.as_deref()) {
                        Some(nueva) => {
                            instancia_actual = Some(nueva);
                            continue;
                        }
                        None => {
                            instancia_actual = Some(actual);
                            thread::sleep(Duration::from_millis(500));
                            continue;
                        }
                    }
                }
            }
        };

        if shutdown_flag.load(Ordering::SeqCst) {
            break;
        }
        if !conectado {
            instancia_actual = Some(actual);
            continue;
        }

        // Tomamos la reserva ya escuchando y reponemos otra ANTES de delegar la actual,
        // eliminando cualquier ventana sin pipe disponible en el kernel de Windows.
        let siguiente = reserva
            .take()
            .or_else(|| crear_instancia_pipe(&wide, sid.as_deref()));
        reserva = crear_instancia_pipe(&wide, sid.as_deref());

        let activas = conexiones.fetch_add(1, Ordering::AcqRel);
        if activas >= MAX_CONEXIONES_CONCURRENTES {
            conexiones.fetch_sub(1, Ordering::AcqRel);
            warn!(
                limite = MAX_CONEXIONES_CONCURRENTES,
                "Límite de conexiones IPC alcanzado; cerrando cliente adicional"
            );
            // SAFETY: `instancia_actual` está conectada; desconectamos y cerramos al exceder el límite.
            unsafe {
                let _ = DisconnectNamedPipe(actual.handle());
            }
            drop(actual);
        } else {
            let pipe_cliente = actual;
            let handler_clon = Arc::clone(&handler);
            let bus_clon = Arc::clone(&bus);
            let flag_clon = Arc::clone(&shutdown_flag);
            let conexiones_clon = Arc::clone(&conexiones);
            let shutdown_raw = shutdown_event.0 as usize;
            let hilo = thread::Builder::new()
                .name("mamba-ipc-client".to_owned())
                .spawn(move || {
                    let shutdown_ev = HANDLE(shutdown_raw as *mut core::ffi::c_void);
                    // SAFETY: `pipe_cliente` es un handle conectado válido; `GetNamedPipeClientProcessId`
                    // escribe el PID del extremo cliente en una variable local.
                    let mut pid_cliente: u32 = 0;
                    if unsafe {
                        GetNamedPipeClientProcessId(pipe_cliente.handle(), &mut pid_cliente)
                    }
                    .is_err()
                    {
                        debug!("No se pudo obtener el PID del cliente IPC");
                    } else {
                        debug!(pid = pid_cliente, "Cliente IPC conectado");
                    }
                    if let Err(err) = atender_cliente(
                        pipe_cliente.handle(),
                        shutdown_ev,
                        &handler_clon,
                        &bus_clon,
                        &flag_clon,
                    ) {
                        debug!(error = %err, "Sesión cliente Named Pipe finalizada");
                    }
                    // SAFETY: `pipe_cliente` está conectado; volcamos buffers y desconectamos.
                    if let Err(err) = unsafe { FlushFileBuffers(pipe_cliente.handle()) } {
                        warn!(codigo = %err, "FlushFileBuffers al cerrar sesión Named Pipe");
                    }
                    // SAFETY: Desconectamos el extremo servidor antes de cerrar el handle.
                    if let Err(err) = unsafe { DisconnectNamedPipe(pipe_cliente.handle()) } {
                        warn!(codigo = %err, "DisconnectNamedPipe al cerrar sesión Named Pipe");
                    }
                    conexiones_clon.fetch_sub(1, Ordering::AcqRel);
                    // `pipe_cliente` se libera aquí (Drop) al salir del hilo.
                });
            match hilo {
                Ok(handle) => {
                    let mut guard = clientes
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.retain(|h| !h.is_finished());
                    guard.push(handle);
                }
                Err(err) => {
                    error!(error = %err, "No se pudo lanzar hilo de atención de cliente IPC");
                    conexiones.fetch_sub(1, Ordering::AcqRel);
                }
            }
        }

        match siguiente {
            Some(nueva) => {
                instancia_actual = Some(nueva);
            }
            None => {
                error!(
                    pipe = pipe_name,
                    "No se pudo pre-crear la siguiente instancia Named Pipe; reintentando"
                );
                thread::sleep(Duration::from_millis(200));
                instancia_actual = crear_instancia_pipe(&wide, sid.as_deref());
            }
        }
    }

    // Esperar a que los hilos cliente activos terminen (el evento de apagado los desbloquea).
    let pendientes: Vec<JoinHandle<()>> = {
        let mut guard = clientes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.drain(..).collect()
    };
    for handle in pendientes {
        if let Err(err) = handle.join() {
            debug!(?err, "Hilo cliente IPC finalizó con error");
        }
    }
    info!(pipe = pipe_name, "Servidor IPC Named Pipe detenido");
}

fn atender_cliente(
    pipe: HANDLE,
    shutdown_event: HANDLE,
    handler: &IpcHandler,
    bus: &EventBus,
    shutdown_flag: &AtomicBool,
) -> Result<(), MambaError> {
    loop {
        if shutdown_flag.load(Ordering::SeqCst) {
            return Ok(());
        }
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

        let mut payload = Vec::new();
        payload
            .try_reserve_exact(payload_len)
            .map_err(|_| MambaError::Ipc {
                detalle: "memoria insuficiente para recibir el frame IPC".to_owned(),
            })?;
        payload.resize(payload_len, 0);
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

        // Entrega real de eventos push: se escriben como marcos previos a la respuesta.
        let pendientes = bus.pendientes();
        for (seq, evento) in pendientes {
            let ev_json = serde_json::to_vec(&ServerFrame::Event(evento)).map_err(|e| {
                MambaError::Serializacion {
                    detalle: format!("no se pudo serializar evento push IPC: {e}"),
                }
            })?;
            let frame = encode_frame(&ev_json)?;
            escribir_todo(pipe, shutdown_event, &frame)?;
            bus.confirmar_hasta(seq);
        }

        let resp_json = serde_json::to_vec(&ServerFrame::Response(respuesta)).map_err(|e| {
            MambaError::Serializacion {
                detalle: format!("no se pudo serializar respuesta IPC: {e}"),
            }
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
            hEvent: io_event.handle(),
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
                    let handles = [io_event.handle(), shutdown_event];
                    // SAFETY: Ambos handles son válidos durante la espera acotada.
                    let wait =
                        unsafe { WaitForMultipleObjects(&handles, false, TIMEOUT_LECTURA_MS) };
                    if wait == WAIT_TIMEOUT {
                        // SAFETY: Cancelamos lectura pendiente por timeout antes de retornar.
                        if let Err(cancel_err) = unsafe { CancelIoEx(pipe, Some(&overlapped)) } {
                            debug!(error = %cancel_err, "CancelIoEx en lectura IPC por timeout");
                        }
                        let mut dummy = 0u32;
                        let _ = unsafe { GetOverlappedResult(pipe, &overlapped, &mut dummy, true) };
                        debug!("Cliente IPC ocioso cerrado por timeout de lectura");
                        return Ok(false);
                    }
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
            hEvent: io_event.handle(),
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
                    let handles = [io_event.handle(), shutdown_event];
                    // SAFETY: Ambos handles son válidos durante la espera acotada.
                    let wait =
                        unsafe { WaitForMultipleObjects(&handles, false, TIMEOUT_ESCRITURA_MS) };
                    if wait == WAIT_TIMEOUT {
                        // SAFETY: Cancelamos escritura pendiente antes de retornar.
                        if let Err(cancel_err) = unsafe { CancelIoEx(pipe, Some(&overlapped)) } {
                            debug!(error = %cancel_err, "CancelIoEx en escritura IPC por timeout");
                        }
                        let mut dummy = 0u32;
                        let _ = unsafe { GetOverlappedResult(pipe, &overlapped, &mut dummy, true) };
                        return Err(MambaError::Ipc {
                            detalle: "el cliente IPC no consumió la respuesta a tiempo".to_owned(),
                        });
                    }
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

    use mamba_common::ipc::{IpcEventName, IpcMethod, IpcPushEvent, PingResult};
    use mamba_common::types::{Milliseconds, Pid};

    use super::*;

    fn enviar_ping(pipe_name: &str, id: u64) -> Result<(IpcResponse, Vec<IpcPushEvent>), String> {
        // El servidor crea instancias nuevas bajo demanda; ante carrera de conexión
        // Windows devuelve ERROR_PIPE_BUSY (231). Reintentamos con backoff acotado.
        let mut client = None;
        for intento in 0..20 {
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(pipe_name)
            {
                Ok(handle) => {
                    client = Some(handle);
                    break;
                }
                Err(err) if err.raw_os_error() == Some(231) && intento < 19 => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(err) => {
                    return Err(format!(
                        "cliente #{id} no pudo conectar al Named Pipe: {err}"
                    ));
                }
            }
        }
        let mut client = client.ok_or_else(|| {
            format!("cliente #{id} no pudo conectar al Named Pipe tras 20 reintentos")
        })?;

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

        let mut eventos = Vec::new();
        loop {
            let mut header = [0u8; 4];
            client
                .read_exact(&mut header)
                .map_err(|e| format!("error leyendo header de respuesta: {e}"))?;
            let len = decode_frame_header(header).map_err(|e| e.to_string())?;
            let mut resp_buf = vec![0u8; len];
            client
                .read_exact(&mut resp_buf)
                .map_err(|e| format!("error leyendo respuesta: {e}"))?;
            let marco: ServerFrame =
                serde_json::from_slice(&resp_buf).map_err(|e| format!("JSON inválido: {e}"))?;
            match marco {
                ServerFrame::Event(ev) => eventos.push(ev),
                ServerFrame::Response(resp) => return Ok((resp, eventos)),
            }
        }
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

        // 5 clientes consecutivos inmediatos verificando cero ventana ENOENT
        for seq in 1..=5 {
            let (resp, _) = enviar_ping(&pipe_name, seq)?;
            assert_eq!(resp.id, seq);
            assert!(resp.ok);
        }

        server.detener();
        Ok(())
    }

    #[test]
    fn clientes_concurrentes_y_ocioso_no_bloquean_el_servidor() -> Result<(), String> {
        let pipe_name = format!(r"\\.\pipe\mamba-test-concurrente-{}", std::process::id());
        let handler: IpcHandler = Arc::new(|req| {
            let res = PingResult {
                pong: true,
                protocol_version: 1,
                daemon_version: "0.1.0".to_owned(),
                daemon_pid: Pid(std::process::id()),
                uptime_ms: Milliseconds(1),
            };
            let val = serde_json::to_value(res).unwrap_or(serde_json::Value::Null);
            IpcResponse::exito(req.id, val)
        });
        let mut server = NamedPipeServer::iniciar(pipe_name.clone(), handler)
            .map_err(|e| format!("no se pudo iniciar servidor: {e}"))?;

        // Cliente ocioso que envía sólo 2 bytes del header y no completa el frame.
        let mut lento = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pipe_name)
            .map_err(|e| e.to_string())?;
        lento.write_all(&[0x10, 0x00]).map_err(|e| e.to_string())?;
        lento.flush().map_err(|e| e.to_string())?;

        // Dos clientes concurrentes deben ser atendidos sin esperar al ocioso.
        let p1 = pipe_name.clone();
        let p2 = pipe_name.clone();
        let h1 = thread::spawn(move || enviar_ping(&p1, 10));
        let h2 = thread::spawn(move || enviar_ping(&p2, 11));
        let r1 = h1.join().map_err(|_| "hilo 1 en pánico".to_owned())??;
        let r2 = h2.join().map_err(|_| "hilo 2 en pánico".to_owned())??;
        assert_eq!(r1.0.id, 10);
        assert_eq!(r2.0.id, 11);

        // Al cerrar el cliente ocioso el servidor sigue sano y atiende otro ping.
        drop(lento);
        let (r3, _) = enviar_ping(&pipe_name, 12)?;
        assert_eq!(r3.id, 12);

        server.detener();
        Ok(())
    }

    #[test]
    fn entrega_eventos_push_antes_de_la_respuesta() -> Result<(), String> {
        let pipe_name = format!(r"\\.\pipe\mamba-test-events-{}", std::process::id());
        let bus = Arc::new(EventBus::nuevo());
        let handler: IpcHandler = Arc::new(|req| {
            let res = PingResult {
                pong: true,
                protocol_version: 1,
                daemon_version: "0.1.0".to_owned(),
                daemon_pid: Pid(std::process::id()),
                uptime_ms: Milliseconds(1),
            };
            let val = serde_json::to_value(res).unwrap_or(serde_json::Value::Null);
            IpcResponse::exito(req.id, val)
        });
        let mut server =
            NamedPipeServer::iniciar_con_bus(pipe_name.clone(), handler, Arc::clone(&bus))
                .map_err(|e| format!("no se pudo iniciar servidor: {e}"))?;

        bus.emitir(IpcPushEvent {
            event: IpcEventName::StateChanged,
            payload: serde_json::json!({"mode": "recording"}),
        });

        let (resp, eventos) = enviar_ping(&pipe_name, 1)?;
        assert!(resp.ok);
        assert_eq!(eventos.len(), 1);
        assert_eq!(eventos[0].event, IpcEventName::StateChanged);

        server.detener();
        Ok(())
    }
}
