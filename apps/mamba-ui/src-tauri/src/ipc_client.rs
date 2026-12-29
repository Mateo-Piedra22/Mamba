//! Cliente IPC Named Pipe 100 % Rust seguro (`#![forbid(unsafe_code)]`) para `mamba-ui`.
//!
//! Descubre el Named Pipe activo leyendo `mamba.lock` en la carpeta de datos de Mamba,
//! valida su prefijo oficial (`\\.\pipe\mamba-control-v1-`) y envía solicitudes JSON
//! con framing `[u32 little-endian len][payload UTF-8]`.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::Command;

use mamba_common::error::MambaError;
use mamba_common::ipc::{
    DaemonSessionInfo, IpcPushEvent, IpcRequest, IpcResponse, ServerFrame, decode_frame_header,
    encode_frame,
};
use mamba_common::paths::MambaPaths;

/// Resuelve y valida la sesión activa publicada por `mamba-daemon` en `mamba.lock`.
pub fn leer_sesion_daemon() -> Result<DaemonSessionInfo, MambaError> {
    let paths = MambaPaths::resolver_sistema()?;
    let lock_path = paths.lock_file_path();

    let contenido = std::fs::read_to_string(&lock_path).map_err(|_| MambaError::Ipc {
        detalle: "mamba-daemon no parece estar en ejecución (no se encontró mamba.lock). Iniciá mamba-daemon.exe primero.".to_owned(),
    })?;

    let sesion: DaemonSessionInfo =
        serde_json::from_str(&contenido).map_err(|e| MambaError::Serializacion {
            detalle: format!("archivo mamba.lock corrupto o incompatible: {e}"),
        })?;
    sesion.validar()?;
    Ok(sesion)
}

/// Garantiza que `mamba-daemon.exe` esté corriendo: si no existe `mamba.lock`, lo inicia
/// y espera activamente a que publique la sesión (con backoff acotado).
pub fn asegurar_daemon_en_ejecucion() -> Result<(), MambaError> {
    let paths = MambaPaths::resolver_sistema()?;
    let lock_path = paths.lock_file_path();
    if lock_path.is_file() {
        return Ok(());
    }

    let daemon_exe = resolver_daemon_exe()?;
    Command::new(&daemon_exe)
        .spawn()
        .map_err(|source| MambaError::Io {
            contexto: format!("iniciar mamba-daemon desde {}", daemon_exe.display()),
            source,
        })?;

    // Espera activa hasta 8 s a que el daemon publique mamba.lock
    for _ in 0..80 {
        if lock_path.is_file() {
            std::thread::sleep(std::time::Duration::from_millis(60));
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    Err(MambaError::Ipc {
        detalle: "mamba-daemon no publicó mamba.lock a tiempo; revisá %LOCALAPPDATA%\\Mamba\\logs"
            .to_owned(),
    })
}

fn resolver_daemon_exe() -> Result<PathBuf, MambaError> {
    let actual = std::env::current_exe().map_err(|source| MambaError::Io {
        contexto: "obtener ruta de mamba-ui.exe".to_owned(),
        source,
    })?;
    if let Some(dir) = actual.parent() {
        let vecino = dir.join("mamba-daemon.exe");
        if vecino.is_file() {
            return Ok(vecino);
        }
    }
    if let Ok(env_path) = std::env::var("MAMBA_DAEMON_PATH") {
        let p = PathBuf::from(env_path);
        if p.is_file() {
            return Ok(p);
        }
    }
    // Fallback de desarrollo: buscar `target/debug` o `target/release` en ancestros.
    let mut cursor = actual.parent();
    while let Some(dir) = cursor {
        for perfil in ["debug", "release"] {
            let candidato = dir.join("target").join(perfil).join("mamba-daemon.exe");
            if candidato.is_file() {
                return Ok(candidato);
            }
        }
        cursor = dir.parent();
    }
    Err(MambaError::RutaInvalida {
        detalle: "no se encontró mamba-daemon.exe junto a mamba-ui.exe".to_owned(),
    })
}

/// Envía una [`IpcRequest`] al Named Pipe de `mamba-daemon`, recolecta los eventos push
/// recibidos antes de la respuesta y devuelve ambos.
pub fn enviar_solicitud_pipe(
    pipe_name: &str,
    request: &IpcRequest,
) -> Result<(IpcResponse, Vec<IpcPushEvent>), MambaError> {
    let mut pipe = abrir_pipe_con_reintento(pipe_name)?;

    let payload = serde_json::to_vec(request).map_err(|e| MambaError::Serializacion {
        detalle: format!("error serializando solicitud IPC: {e}"),
    })?;
    let frame = encode_frame(&payload)?;

    pipe.write_all(&frame).map_err(|source| MambaError::Io {
        contexto: "escribir solicitud IPC en Named Pipe".to_owned(),
        source,
    })?;
    pipe.flush().map_err(|source| MambaError::Io {
        contexto: "vaciar buffer del Named Pipe".to_owned(),
        source,
    })?;

    let mut eventos = Vec::new();
    loop {
        let mut header = [0u8; 4];
        pipe.read_exact(&mut header)
            .map_err(|source| MambaError::Io {
                contexto: "leer cabecera de respuesta IPC".to_owned(),
                source,
            })?;

        let resp_len = decode_frame_header(header)?;
        let mut resp_bytes = vec![0u8; resp_len];
        pipe.read_exact(&mut resp_bytes)
            .map_err(|source| MambaError::Io {
                contexto: "leer cuerpo de respuesta IPC".to_owned(),
                source,
            })?;

        let marco: ServerFrame =
            serde_json::from_slice(&resp_bytes).map_err(|e| MambaError::Serializacion {
                detalle: format!("respuesta IPC inválida desde mamba-daemon: {e}"),
            })?;
        match marco {
            ServerFrame::Event(ev) => eventos.push(ev),
            ServerFrame::Response(resp) => return Ok((resp, eventos)),
        }
    }
}

/// Descubrimiento de sesión + envío de comando IPC en un solo paso.
pub fn ejecutar_comando_daemon(
    request: &IpcRequest,
) -> Result<(IpcResponse, Vec<IpcPushEvent>), MambaError> {
    let sesion = leer_sesion_daemon()?;
    enviar_solicitud_pipe(&sesion.pipe_name, request)
}

fn abrir_pipe_con_reintento(pipe_name: &str) -> Result<std::fs::File, MambaError> {
    // 5 intentos con backoff de 100 ms cubren tanto ERROR_PIPE_BUSY (231) como
    // ERROR_FILE_NOT_FOUND (2) durante la ventana de arranque del daemon.
    const MAX_INTENTOS: usize = 5;
    const ERROR_PIPE_BUSY: i32 = 231;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    let mut ultimo_error: Option<std::io::Error> = None;

    for intento in 0..MAX_INTENTOS {
        match OpenOptions::new().read(true).write(true).open(pipe_name) {
            Ok(file) => return Ok(file),
            Err(err) => {
                let code = err.raw_os_error();
                let es_transitorio =
                    code == Some(ERROR_PIPE_BUSY) || code == Some(ERROR_FILE_NOT_FOUND);
                ultimo_error = Some(err);
                if es_transitorio && intento + 1 < MAX_INTENTOS {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    continue;
                }
                break;
            }
        }
    }

    Err(MambaError::Ipc {
        detalle: match ultimo_error {
            Some(err) => {
                format!("no se pudo conectar al Named Pipe de mamba-daemon ({pipe_name}): {err}")
            }
            None => format!("no se pudo conectar al Named Pipe de mamba-daemon ({pipe_name})"),
        },
    })
}
