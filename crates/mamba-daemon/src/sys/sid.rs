//! Obtención segura del SID del usuario Windows actual para aislar IPC y Shared Memory.

use core::ffi::c_void;

use mamba_common::error::MambaError;
use mamba_common::ipc::fnv1a_hex_64;
use tracing::warn;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::PWSTR;

/// Guarda RAII para un `HANDLE` de token Win32.
struct TokenHandleGuard(HANDLE);

impl Drop for TokenHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` es un handle válido retornado por `OpenProcessToken`.
            if let Err(err) = unsafe { CloseHandle(self.0) } {
                warn!(error = %err, "Error cerrando handle de token de usuario");
            }
        }
    }
}

/// Obtiene el SID textual (`S-1-5-21-...`) del usuario Windows actual.
///
/// Si falla la consulta Win32, registra un `warn!` explícito y devuelve un fallback
/// determinista derivado de `USERDOMAIN`/`USERNAME` para no bloquear el arranque.
pub fn obtener_sid_string_actual() -> Result<String, MambaError> {
    if let Some(sid) = consultar_sid_win32() {
        return Ok(sid);
    }
    let dominio = std::env::var("USERDOMAIN").unwrap_or_else(|_| "LOCAL".to_owned());
    let usuario = std::env::var("USERNAME").unwrap_or_else(|_| "MAMBA".to_owned());
    let fallback = format!("{dominio}\\{usuario}");
    warn!(
        fallback = %fallback,
        "No se pudo consultar el SID Win32 del usuario; usando identificador degradado por entorno"
    );
    Ok(fallback)
}

/// Obtiene el hash hexadecimal (16 dígitos) del SID del usuario Windows actual.
pub fn obtener_sid_hash_actual() -> Result<String, MambaError> {
    Ok(fnv1a_hex_64(&obtener_sid_string_actual()?))
}

fn consultar_sid_win32() -> Option<String> {
    let mut raw_token = HANDLE::default();
    // SAFETY: `GetCurrentProcess` devuelve el pseudo-handle actual; `raw_token` recibe un handle válido.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) }.is_err() {
        return None;
    }
    let token = TokenHandleGuard(raw_token);

    let mut needed: u32 = 0;
    // SAFETY: Consulta inicial de tamaño con buffer nulo; `needed` recibe los bytes requeridos
    // aunque la llamada falle con `ERROR_INSUFFICIENT_BUFFER` por diseño de Win32.
    if unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut needed) }.is_ok()
        && needed == 0
    {
        return None;
    }
    if needed == 0 {
        return None;
    }

    let mut buffer = vec![0u8; needed as usize];
    // SAFETY: `buffer` tiene exactamente `needed` bytes disponibles y alineación suficiente para `TOKEN_USER`.
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buffer.as_mut_ptr().cast::<c_void>()),
            needed,
            &mut needed,
        )
    }
    .is_err()
    {
        return None;
    }

    if buffer.len() < core::mem::size_of::<TOKEN_USER>() {
        return None;
    }

    // SAFETY: `GetTokenInformation` escribió una estructura `TOKEN_USER` válida al inicio de `buffer`.
    let token_user = unsafe { &*(buffer.as_ptr().cast::<TOKEN_USER>()) };
    let mut sid_pwstr = PWSTR::null();

    // SAFETY: `token_user.User.Sid` apunta a un SID válido contenido dentro de `buffer`.
    if unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid_pwstr) }.is_err() {
        return None;
    }

    // SAFETY: `sid_pwstr` fue asignado por `ConvertSidToStringSidW` como cadena UTF-16 terminada en nulo.
    let resultado = unsafe { sid_pwstr.to_string() }.ok();

    // SAFETY: `ConvertSidToStringSidW` asigna la memoria con `LocalAlloc` y exige liberarla con `LocalFree`.
    let freed = unsafe { LocalFree(Some(HLOCAL(sid_pwstr.0.cast::<c_void>()))) };
    if !freed.0.is_null() {
        warn!("LocalFree no pudo liberar el buffer de SID temporal");
    }

    resultado
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sid_actual_no_esta_vacio() {
        let sid = obtener_sid_hash_actual();
        assert!(sid.is_ok());
        if let Ok(hash) = sid {
            assert_eq!(hash.len(), 16);
        }
    }
}
