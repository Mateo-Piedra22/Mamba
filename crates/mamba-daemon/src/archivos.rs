//! Utilidades compartidas de archivos para Studio y Pipeline del daemon.
//!
//! Centraliza la generación de nombres únicos, la publicación atómica sin sobrescritura,
//! los topes de lectura y el escape XML para que todas las rutas de escritura cumplan
//! las mismas invariantes de integridad y presupuesto de memoria.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use mamba_common::error::MambaError;
use tracing::warn;

/// Tope máximo de lectura para extraer pistas y waveforms del detalle de un clip.
pub const LIMITE_DETALLE_BYTES: u64 = 256 * 1024 * 1024;
/// Tope máximo de tamaño total de origen para exportación y unión de clips.
pub const LIMITE_EDICION_BYTES: u64 = 512 * 1024 * 1024;
/// Cantidad máxima de clips permitidos en un stitch.
pub const MAX_CLIPS_STITCH: usize = 16;

static CONTADOR_UNICO: AtomicU64 = AtomicU64::new(0);

/// Devuelve un sufijo único basado en milisegundos epoch, PID y contador atómico.
#[must_use]
pub fn sufijo_unico() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let seq = CONTADOR_UNICO.fetch_add(1, Ordering::Relaxed);
    format!("{ms}_{}_{seq:06}", std::process::id())
}

/// Genera un nombre de archivo único en `dir` sin crear el archivo y sin sobrescribir nada.
pub fn nombre_unico(
    dir: &Path,
    prefijo: &str,
    juego: &str,
    extension: &str,
) -> Result<PathBuf, MambaError> {
    for _ in 0..64 {
        let candidato = dir.join(format!("{prefijo}_{juego}_{}.{extension}", sufijo_unico()));
        if !candidato.exists() {
            return Ok(candidato);
        }
    }
    Err(MambaError::Io {
        contexto: format!("generar nombre único en {}", dir.display()),
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "no se pudo generar un nombre libre tras 64 intentos",
        ),
    })
}

/// Guarda RAII de escritura atómica: elimina el archivo temporal si no se publica.
pub struct EscrituraAtomica {
    destino: PathBuf,
    temporal: Option<PathBuf>,
}

impl EscrituraAtomica {
    /// Crea un archivo temporal hermano de `destino` con `create_new` para evitar colisiones.
    pub fn nuevo(destino: &Path) -> Result<(File, Self), MambaError> {
        let stem = destino
            .file_stem()
            .map_or_else(|| "clip".to_owned(), |s| s.to_string_lossy().into_owned());
        let temporal = destino.with_file_name(format!(".{stem}.mamba-tmp-{}", sufijo_unico()));
        let archivo = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporal)
            .map_err(|source| MambaError::Io {
                contexto: format!("crear archivo temporal en {}", destino.display()),
                source,
            })?;
        Ok((
            archivo,
            Self {
                destino: destino.to_path_buf(),
                temporal: Some(temporal),
            },
        ))
    }

    /// Sincroniza y publica el temporal en `destino` mediante `rename` sin sobrescribir.
    pub fn publicar(mut self, archivo: File) -> Result<PathBuf, MambaError> {
        archivo.sync_all().map_err(|source| MambaError::Io {
            contexto: "sincronizar archivo temporal antes de publicarlo".to_owned(),
            source,
        })?;
        drop(archivo);
        let Some(temporal) = self.temporal.take() else {
            return Err(MambaError::Io {
                contexto: "la guarda de escritura atómica ya fue publicada".to_owned(),
                source: std::io::Error::other("guarda publicada dos veces"),
            });
        };
        if self.destino.exists() {
            return Err(MambaError::Io {
                contexto: format!("publicar sin sobrescribir {}", self.destino.display()),
                source: std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "el archivo destino ya existe",
                ),
            });
        }
        std::fs::rename(&temporal, &self.destino).map_err(|source| MambaError::Io {
            contexto: format!(
                "renombrar {} -> {}",
                temporal.display(),
                self.destino.display()
            ),
            source,
        })?;
        Ok(self.destino.clone())
    }

    /// Ruta final prevista para esta escritura.
    #[must_use]
    pub fn ruta_destino(&self) -> &Path {
        &self.destino
    }
}

impl Drop for EscrituraAtomica {
    fn drop(&mut self) {
        if let Some(temporal) = self.temporal.take()
            && let Err(err) = std::fs::remove_file(&temporal)
        {
            warn!(
                ruta = %temporal.display(),
                error = %err,
                "No se pudo limpiar archivo temporal de escritura atómica"
            );
        }
    }
}

/// Escribe `bytes` en `destino` de forma atómica sin sobrescribir un archivo existente.
pub fn escribir_atomico(destino: &Path, bytes: &[u8]) -> Result<PathBuf, MambaError> {
    let (mut archivo, guarda) = EscrituraAtomica::nuevo(destino)?;
    archivo.write_all(bytes).map_err(|source| MambaError::Io {
        contexto: format!("escribir contenido en {}", destino.display()),
        source,
    })?;
    guarda.publicar(archivo)
}

/// Publica `part` en `destino_deseado` sin borrar jamás un archivo destino existente.
///
/// Si el destino ya existe, genera un nombre alternativo único en el mismo directorio.
/// Ante fallo de `rename`, conserva `part` intacto para recuperación posterior.
pub fn publicar_sin_sobrescribir(
    part: &Path,
    destino_deseado: &Path,
) -> Result<PathBuf, MambaError> {
    if !part.exists() {
        return Err(MambaError::Io {
            contexto: format!("publicar archivo inexistente {}", part.display()),
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no existe el archivo temporal a publicar",
            ),
        });
    }

    let destino_final = if destino_deseado.exists() {
        let parent = destino_deseado.parent().unwrap_or_else(|| Path::new("."));
        let stem = destino_deseado
            .file_stem()
            .map_or_else(|| "Mamba".to_owned(), |s| s.to_string_lossy().into_owned());
        let ext = destino_deseado
            .extension()
            .map_or_else(|| "mp4".to_owned(), |s| s.to_string_lossy().into_owned());
        nombre_unico(parent, &stem, "libre", &ext)?
    } else {
        destino_deseado.to_path_buf()
    };

    std::fs::rename(part, &destino_final).map_err(|source| MambaError::Io {
        contexto: format!(
            "publicar {} -> {} sin sobrescribir",
            part.display(),
            destino_final.display()
        ),
        source,
    })?;
    Ok(destino_final)
}

/// Lee un archivo de clip con un tope explícito de bytes para proteger el presupuesto de RAM.
pub fn leer_clip_acotado(path: &Path, limite: u64) -> Result<Vec<u8>, MambaError> {
    let meta = std::fs::metadata(path).map_err(|source| MambaError::Io {
        contexto: format!("estadear clip {}", path.display()),
        source,
    })?;
    if meta.len() > limite {
        return Err(MambaError::Validacion {
            campo: "size_bytes".to_owned(),
            detalle: format!(
                "el clip supera el límite seguro de {} MB ({} bytes)",
                limite / (1024 * 1024),
                meta.len()
            ),
        });
    }
    let archivo = File::open(path).map_err(|source| MambaError::Io {
        contexto: format!("abrir clip {}", path.display()),
        source,
    })?;
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    archivo
        .take(limite.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|source| MambaError::Io {
            contexto: format!("leer clip {}", path.display()),
            source,
        })?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > limite {
        return Err(MambaError::Validacion {
            campo: "size_bytes".to_owned(),
            detalle: format!("el clip superó el límite seguro de {limite} bytes al leerlo"),
        });
    }
    Ok(buf)
}

/// Escapa texto para XML 1.0 eliminando caracteres de control inválidos.
#[must_use]
pub fn escapar_xml(texto: &str) -> String {
    let mut out = String::with_capacity(texto.len());
    for c in texto.chars() {
        if !es_caracter_xml_valido(c) {
            continue;
        }
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

fn es_caracter_xml_valido(c: char) -> bool {
    let u = u32::from(c);
    u == 0x09
        || u == 0x0A
        || u == 0x0D
        || (0x20..=0xD7FF).contains(&u)
        || (0xE000..=0xFFFD).contains(&u)
        || (0x1_0000..=0x10_FFFF).contains(&u)
}

/// Valida que una ruta de salida sea absoluta y no contenga traversal ni OneDrive.
pub fn validar_ruta_salida(ruta: &Path) -> Result<(), MambaError> {
    if !ruta.is_absolute() {
        return Err(MambaError::RutaInvalida {
            detalle: format!("la ruta de salida debe ser absoluta: {}", ruta.display()),
        });
    }
    for comp in ruta.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(MambaError::RutaInvalida {
                detalle: format!("la ruta no puede contener '..': {}", ruta.display()),
            });
        }
    }
    mamba_common::paths::validar_fuera_de_onedrive(ruta, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nombres_unicos_y_escritura_atomica_no_sobrescriben() -> Result<(), MambaError> {
        let dir = std::env::temp_dir().join(format!("mamba_archivos_{}", sufijo_unico()));
        std::fs::create_dir_all(&dir).map_err(|source| MambaError::Io {
            contexto: "crear temp".to_owned(),
            source,
        })?;
        let a = nombre_unico(&dir, "Mamba_Trim", "FiveM", "mp4")?;
        let b = nombre_unico(&dir, "Mamba_Trim", "FiveM", "mp4")?;
        assert_ne!(a, b);
        assert!(escribir_atomico(&a, b"contenido-a")?.exists());
        // Escritura atómica al mismo destino falla sin tocar el archivo previo
        assert!(escribir_atomico(&a, b"otro").is_err());
        assert_eq!(
            std::fs::read(&a).map_err(|source| MambaError::Io {
                contexto: "leer a".to_owned(),
                source,
            })?,
            b"contenido-a"
        );
        let part = dir.join("origen.mamba.part");
        std::fs::write(&part, b"clip").map_err(|source| MambaError::Io {
            contexto: "crear part".to_owned(),
            source,
        })?;
        let publicado = publicar_sin_sobrescribir(&part, &a)?;
        assert_ne!(publicado, a);
        assert_eq!(
            std::fs::read(&publicado).map_err(|source| MambaError::Io {
                contexto: "leer publicado".to_owned(),
                source,
            })?,
            b"clip"
        );
        assert!(!part.exists());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn lectura_acotada_y_escape_xml() -> Result<(), MambaError> {
        let dir = std::env::temp_dir().join(format!("mamba_archivos_{}", sufijo_unico()));
        std::fs::create_dir_all(&dir).map_err(|source| MambaError::Io {
            contexto: "crear temp".to_owned(),
            source,
        })?;
        let path = dir.join("grande.bin");
        std::fs::write(&path, vec![7u8; 128]).map_err(|source| MambaError::Io {
            contexto: "escribir grande".to_owned(),
            source,
        })?;
        assert!(leer_clip_acotado(&path, 64).is_err());
        assert_eq!(leer_clip_acotado(&path, 128)?.len(), 128);
        assert_eq!(
            escapar_xml("a<b>&\"'\x00\n"),
            "a&lt;b&gt;&amp;&quot;&apos;\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
