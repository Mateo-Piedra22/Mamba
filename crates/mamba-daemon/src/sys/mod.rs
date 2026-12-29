//! Adaptadores Win32 nativos encapsulados detrás de guardas RAII.
//!
//! Todo uso de `unsafe` dentro de `mamba-daemon` vive estrictamente confinado a este
//! sub-módulo `sys/` con justificaciones `// SAFETY:` explícitas y liberación determinista
//! mediante `Drop`.

pub mod clipboard;
pub mod metrics;
pub mod named_pipe;
pub mod screenshot_gdi;
pub mod sid;
pub mod single_instance;
pub mod thread_prio;
pub mod tray;
pub mod vu_shm;

/// Convierte una cadena Rust a UTF-16 terminada en nulo para APIs Win32 (`PCWSTR`).
#[must_use]
pub fn to_wide_null(texto: &str) -> Vec<u16> {
    texto.encode_utf16().chain(core::iter::once(0)).collect()
}

/// Crea un `SECURITY_ATTRIBUTES` con una DACL restringida al SID indicado
/// (`D:P(A;;GA;;;<SID>)`) para Named Pipes y Shared Memory del usuario actual.
///
/// Devuelve el descriptor de seguridad (a liberar con `LocalFree`) junto a la estructura.
#[cfg(windows)]
pub fn crear_security_attributes_usuario(
    sid: &str,
) -> Result<
    (
        windows::Win32::Security::SECURITY_ATTRIBUTES,
        *mut core::ffi::c_void,
    ),
    mamba_common::error::MambaError,
> {
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::SECURITY_ATTRIBUTES;
    use windows::core::PCWSTR;

    if sid.is_empty() || sid.contains(';') || sid.contains('(') || sid.contains(')') {
        return Err(mamba_common::error::MambaError::Validacion {
            campo: "sid".to_owned(),
            detalle: "SID inválido para construir la DACL del usuario".to_owned(),
        });
    }
    let sddl = to_wide_null(&format!("D:P(A;;GA;;;{sid})"));
    let mut descriptor = windows::Win32::Security::PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl` es UTF-16 terminado en nulo y `descriptor` recibe un descriptor
    // de seguridad asignado con `LocalAlloc` que liberamos en el guard del llamador.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }
    .map_err(|e| mamba_common::error::MambaError::Ipc {
        detalle: format!("no se pudo construir la DACL del usuario: {e}"),
    })?;

    let attrs = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(core::mem::size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    Ok((attrs, descriptor.0))
}

/// Libera un descriptor de seguridad creado con [`crear_security_attributes_usuario`].
#[cfg(windows)]
pub fn liberar_security_descriptor(ptr: *mut core::ffi::c_void) {
    if !ptr.is_null() {
        // SAFETY: `ptr` fue asignado por `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
        let res = unsafe {
            windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(ptr)))
        };
        if !res.0.is_null() {
            tracing::warn!("LocalFree no pudo liberar el descriptor de seguridad temporal");
        }
    }
}
