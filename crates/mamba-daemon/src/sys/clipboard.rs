//! Adaptador Win32 para copiar archivos de clips al portapapeles de Windows (`CF_HDROP`)
//! listos para pegar con `Ctrl+V` en Discord, y revelar archivos en el Explorador.
//!
//! Todo código `unsafe` está estrictamente encapsulado aquí con guardas RAII (`Drop`)
//! y comentarios `// SAFETY:` explícitos.

use std::path::Path;

use mamba_common::error::MambaError;
use tracing::{info, warn};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, POINT};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock,
};
use windows::Win32::System::Ole::CF_HDROP;
use windows::Win32::UI::Shell::{DROPFILES, ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems};
use windows::core::PCWSTR;

struct ClipboardGuard;

impl ClipboardGuard {
    fn abrir() -> Result<Self, MambaError> {
        // Reintento breve por contención con otros procesos en Windows
        for intento in 0..5 {
            // SAFETY: `OpenClipboard(None)` abre el portapapeles para la tarea actual sin HWND.
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Ok(Self);
            }
            if intento < 4 {
                std::thread::sleep(std::time::Duration::from_millis(12));
            }
        }
        Err(MambaError::Ipc {
            detalle: "no se pudo abrir el portapapeles de Windows (ocupado por otra aplicación)"
                .to_owned(),
        })
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: `ClipboardGuard` solo existe cuando `OpenClipboard` tuvo éxito.
        if let Err(err) = unsafe { CloseClipboard() } {
            warn!(error = %err, "Error cerrando el portapapeles de Windows");
        }
    }
}

/// Construye el bloque binario `DROPFILES` + rutas UTF-16 doblemente terminadas en nulo.
#[must_use]
pub fn construir_payload_hdrop(paths: &[&Path]) -> Vec<u8> {
    let header_size = core::mem::size_of::<DROPFILES>();
    let mut wide_chars: Vec<u16> = Vec::new();
    for p in paths {
        let s = p.to_string_lossy();
        wide_chars.extend(s.encode_utf16());
        wide_chars.push(0);
    }
    // Doble terminador nulo exigido por `CF_HDROP`
    wide_chars.push(0);

    let total_bytes = header_size + wide_chars.len() * 2;
    let mut buf = vec![0u8; total_bytes];

    let dropfiles = DROPFILES {
        pFiles: u32::try_from(header_size).unwrap_or(20),
        pt: POINT { x: 0, y: 0 },
        fNC: false.into(),
        fWide: true.into(),
    };

    // SAFETY: `DROPFILES` es POD `#[repr(C)]` sin punteros y `buf` tiene al menos `header_size` bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(
            (&raw const dropfiles).cast::<u8>(),
            buf.as_mut_ptr(),
            header_size,
        );
    }

    let mut offset = header_size;
    for unit in wide_chars {
        let le = unit.to_le_bytes();
        buf[offset] = le[0];
        buf[offset + 1] = le[1];
        offset += 2;
    }

    buf
}

/// Copia una o más rutas absolutas de archivos al portapapeles de Windows en formato `CF_HDROP`
/// (listo para pegar directamente con `Ctrl+V` en Discord, Slack o Explorador).
pub fn copiar_archivo_al_portapapeles(path: &Path) -> Result<(), MambaError> {
    if !path.is_file() {
        return Err(MambaError::Validacion {
            campo: "file_path".to_owned(),
            detalle: format!("la ruta '{}' no es un archivo existente", path.display()),
        });
    }
    let abs = std::fs::canonicalize(path).map_err(|source| MambaError::Io {
        contexto: format!("canonicalizar ruta {} para CF_HDROP", path.display()),
        source,
    })?;
    // Quitar prefijo extendido `\\?\` porque Discord/Electron espera rutas Win32 estándar
    let clean_str = abs
        .to_string_lossy()
        .strip_prefix(r"\\?\")
        .map_or_else(|| abs.to_string_lossy().into_owned(), ToOwned::to_owned);
    let clean_path = Path::new(&clean_str);
    let payload = construir_payload_hdrop(&[clean_path]);

    let _clip = ClipboardGuard::abrir()?;

    // 1. Reservar y llenar el HGLOBAL ANTES de vaciar el portapapeles: si falla,
    // el contenido previo del usuario queda intacto.
    // SAFETY: `GlobalAlloc` con `GMEM_MOVEABLE | GMEM_ZEROINIT` es el asignador exigido por `SetClipboardData`.
    let hglobal: HGLOBAL = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, payload.len()) }
        .map_err(|e| MambaError::Ipc {
            detalle: format!("no se pudo reservar memoria global para CF_HDROP: {e}"),
        })?;

    // SAFETY: `hglobal` es un bloque móvil válido de `payload.len()` bytes.
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        // SAFETY: Liberamos `hglobal` ya que no fue transferido al sistema.
        let _ = unsafe { GlobalFree(Some(hglobal)) };
        return Err(MambaError::Ipc {
            detalle: "GlobalLock devolvió puntero nulo al copiar CF_HDROP".to_owned(),
        });
    }

    // SAFETY: `ptr` apunta a `payload.len()` bytes válidos y no solapados con `payload`.
    unsafe {
        core::ptr::copy_nonoverlapping(payload.as_ptr(), ptr.cast::<u8>(), payload.len());
    }
    // SAFETY: `hglobal` sigue bloqueado por `GlobalLock`; `GlobalUnlock` devuelve true si
    // el conteo de locks llega a cero, y false con `GetLastError()==NO_ERROR` si quedan locks.
    if let Err(err) = unsafe { GlobalUnlock(hglobal) } {
        // SAFETY: Se consulta GetLastError inmediatamente tras GlobalUnlock.
        let code = unsafe { windows::Win32::Foundation::GetLastError() };
        // GlobalUnlock devuelve false con GetLastError()==NO_ERROR cuando el lock count llega a 0.
        if code.0 != 0 {
            // SAFETY: Liberamos `hglobal` porque no se transferirá al portapapeles.
            let _ = unsafe { GlobalFree(Some(hglobal)) };
            return Err(MambaError::Ipc {
                detalle: format!(
                    "GlobalUnlock falló al preparar CF_HDROP ({err}; código {})",
                    code.0
                ),
            });
        }
    }

    // SAFETY: El portapapeles está abierto en este hilo gracias a `ClipboardGuard`.
    unsafe { EmptyClipboard() }.map_err(|e| {
        // SAFETY: Liberamos `hglobal` porque no se transferirá al portapapeles.
        let _ = unsafe { GlobalFree(Some(hglobal)) };
        MambaError::Ipc {
            detalle: format!("no se pudo limpiar el portapapeles de Windows: {e}"),
        }
    })?;

    // SAFETY: Transferimos propiedad de `hglobal` a Windows vía `SetClipboardData(CF_HDROP, ...)`.
    // Si falla, liberamos `hglobal` manualmente; si tiene éxito, Windows es dueño de la memoria.
    let res = unsafe { SetClipboardData(u32::from(CF_HDROP.0), Some(HANDLE(hglobal.0))) };
    if let Err(err) = res {
        // SAFETY: Al fallar `SetClipboardData`, debemos liberar el bloque asignado.
        let _ = unsafe { GlobalFree(Some(hglobal)) };
        return Err(MambaError::Ipc {
            detalle: format!("SetClipboardData(CF_HDROP) falló: {err}"),
        });
    }

    info!(ruta = %clean_path.display(), "Archivo copiado al portapapeles de Windows (CF_HDROP)");
    Ok(())
}

/// Abre el Explorador de Windows resaltando el archivo del clip indicado mediante
/// `SHOpenFolderAndSelectItems` (sin parseo de línea de comandos de `explorer.exe`).
pub fn revelar_en_explorador(path: &Path) -> Result<(), MambaError> {
    if !path.exists() {
        warn!(ruta = %path.display(), "No se puede revelar en el Explorador: la ruta no existe");
        return Err(MambaError::Validacion {
            campo: "file_path".to_owned(),
            detalle: format!("la ruta '{}' no existe en disco", path.display()),
        });
    }
    let ruta = path.to_string_lossy();
    if ruta.chars().any(char::is_control) {
        warn!(ruta = %ruta, "No se puede revelar en el Explorador: caracteres de control en la ruta");
        return Err(MambaError::Validacion {
            campo: "file_path".to_owned(),
            detalle: "la ruta contiene caracteres de control no permitidos".to_owned(),
        });
    }
    // Las comillas no son válidas en nombres de archivo de Windows; se escapan por defensa
    // en profundidad antes de pasar la ruta a la API de Shell.
    let ruta_escapada = ruta.replace('"', "\\\"");
    let wide = crate::sys::to_wide_null(&ruta_escapada);
    // SAFETY: `wide` es UTF-16 terminado en nulo; `ILCreateFromPathW` devuelve un PIDL o nulo.
    let pidl = unsafe { ILCreateFromPathW(PCWSTR(wide.as_ptr())) };
    if pidl.is_null() {
        warn!(ruta = %ruta, "ILCreateFromPathW devolvió un PIDL nulo");
        return Err(MambaError::Ipc {
            detalle: format!(
                "no se pudo crear el identificador de shell para '{}'",
                path.display()
            ),
        });
    }
    // SAFETY: `pidl` es un ITEMIDLIST válido; se pasa un array de un elemento.
    let res = unsafe { SHOpenFolderAndSelectItems(pidl, None, 0) };
    // SAFETY: `pidl` fue asignado por `ILCreateFromPathW` y se libera una única vez.
    unsafe { ILFree(Some(pidl)) };
    if let Err(err) = res {
        warn!(ruta = %ruta, error = %err, "No se pudo abrir el Explorador");
        return Err(MambaError::Ipc {
            detalle: format!(
                "no se pudo abrir el Explorador para '{}': {err}",
                path.display()
            ),
        });
    }
    info!(ruta = %ruta, "Archivo revelado en el Explorador de Windows");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_hdrop_codifica_header_dropfiles_y_doble_nulo_utf16() {
        let p = Path::new(r"C:\Videos\Mamba\FiveM_clip.mp4");
        let bytes = construir_payload_hdrop(&[p]);
        let hdr = core::mem::size_of::<DROPFILES>();
        assert!(bytes.len() > hdr + 8);
        // pFiles == size_of::<DROPFILES>()
        let p_files = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        assert_eq!(p_files, hdr);
        // Termina en doble nulo UTF-16 (4 ceros)
        assert_eq!(&bytes[bytes.len() - 4..], &[0, 0, 0, 0]);
    }

    #[test]
    fn revelar_ruta_inexistente_devuelve_error() {
        let res = revelar_en_explorador(Path::new(r"C:\ruta\que\no\existe_12345.mp4"));
        assert!(res.is_err());
    }
}
