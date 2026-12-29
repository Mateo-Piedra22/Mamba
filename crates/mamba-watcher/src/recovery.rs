//! Recuperador automático de grabaciones interrumpidas (`*.mamba.part`) al iniciar `mamba-daemon`.
//!
//! Cuando una grabación activa sufre un corte de luz, BSOD o `taskkill /F`, queda en disco
//! un archivo `*.mamba.part` en formato `fMP4` crash-safe. Al volver a arrancar el daemon:
//! 1. Escanea las carpetas configuradas en busca de archivos `*.mamba.part`.
//! 2. Valida los boxes ISO-BMFF completos (`ftyp` + `moov` + pares `moof`/`mdat` íntegros)
//!    vía el puerto [`Fmp4PrefixValidator`] (inyectado con `mamba_mux::inspeccionar_fmp4` en el daemon).
//! 3. Trunca limpiamente cualquier fragmento final incompleto y renombra a `.mp4`.
//! 4. Devuelve los metadatos para indexar el clip en SQLite y emitir notificación al usuario.

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};

use mamba_common::error::MambaError;
use mamba_common::types::Milliseconds;
use tracing::{info, warn};

/// Sufijo utilizado mientras una grabación `fMP4` se encuentra abierta y activa en disco.
pub const PARTIAL_RECORDING_SUFFIX: &str = ".mamba.part";

/// Construye la ruta temporal `*.mamba.part` correspondiente a un destino final `.mp4`.
#[must_use]
pub fn ruta_temporal_grabacion(final_mp4_path: &Path) -> PathBuf {
    let mut os = final_mp4_path.as_os_str().to_os_string();
    os.push(PARTIAL_RECORDING_SUFFIX);
    PathBuf::from(os)
}

/// Resultado de validar el prefijo 100 % reproducible de un archivo `fMP4` parcial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidFmp4Prefix {
    /// Cantidad total de bytes desde el inicio que conforman boxes completos reproducibles.
    pub playable_prefix_bytes: usize,
    /// Cantidad de fragmentos `moof`+`mdat` completos recuperables.
    pub complete_fragments: u32,
    /// Duración reproducible acumulada en milisegundos.
    pub playable_duration_ms: Milliseconds,
}

/// Puerto hexagonal para validar un buffer `fMP4` sin acoplar `mamba-watcher` a `mamba-mux`.
pub trait Fmp4PrefixValidator: Send + Sync {
    /// Inspecciona `data` y devuelve el prefijo reproducible completo tras un corte abrupto.
    fn validate(&self, data: &[u8]) -> Result<ValidFmp4Prefix, MambaError>;
}

/// Validador ISO-BMFF autónomo liviano (por defecto cuando no se inyecta uno externo).
#[derive(Debug, Default, Clone, Copy)]
pub struct BasicIsoBmffValidator;

impl Fmp4PrefixValidator for BasicIsoBmffValidator {
    fn validate(&self, data: &[u8]) -> Result<ValidFmp4Prefix, MambaError> {
        let mut pos = 0usize;
        let mut has_ftyp = false;
        let mut has_moov = false;
        let mut pending_moof = false;
        let mut complete_fragments = 0u32;
        let mut playable_prefix_bytes = 0usize;

        while pos + 8 <= data.len() {
            let size = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
                as usize;
            let fourcc = &data[pos + 4..pos + 8];
            if size < 8 {
                break;
            }
            let Some(end) = pos.checked_add(size) else {
                break;
            };
            if end > data.len() {
                break;
            }

            match fourcc {
                b"ftyp" => {
                    has_ftyp = true;
                    playable_prefix_bytes = end;
                }
                b"moov" => {
                    has_moov = true;
                    playable_prefix_bytes = end;
                }
                b"moof" => {
                    pending_moof = true;
                }
                b"mdat" => {
                    if pending_moof {
                        pending_moof = false;
                        complete_fragments = complete_fragments.saturating_add(1);
                        playable_prefix_bytes = end;
                    }
                }
                _ => {
                    if !pending_moof {
                        playable_prefix_bytes = end;
                    }
                }
            }
            pos = end;
        }

        if !has_ftyp || !has_moov || complete_fragments == 0 {
            return Ok(ValidFmp4Prefix {
                playable_prefix_bytes: 0,
                complete_fragments: 0,
                playable_duration_ms: Milliseconds::ZERO,
            });
        }

        // Estimación conservadora (2 s por fragmento IDR) cuando no se inyecta el parser completo de mamba-mux
        let approx_ms = u64::from(complete_fragments).saturating_mul(2_000);
        Ok(ValidFmp4Prefix {
            playable_prefix_bytes,
            complete_fragments,
            playable_duration_ms: Milliseconds(approx_ms),
        })
    }
}

/// Metadatos de una grabación interrumpida recuperada exitosamente.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredRecording {
    /// Ruta original del archivo `*.mamba.part`.
    pub original_part_path: PathBuf,
    /// Ruta final del `.mp4` reparado y listo para reproducir.
    pub final_mp4_path: PathBuf,
    /// Nombre del juego inferido desde el nombre de archivo.
    pub game_name: String,
    /// Duración reproducible en milisegundos.
    pub duration_ms: Milliseconds,
    /// Tamaño final en bytes tras truncar el fragmento final corrupto.
    pub size_bytes: u64,
    /// Cantidad de fragmentos `fMP4` íntegros conservados.
    pub fragments_recovered: u32,
    /// Cantidad de bytes truncados del final incompleto.
    pub truncated_bytes: usize,
}

/// Reporte consolidado del escaneo de recuperación al iniciar el daemon.
#[derive(Debug, Clone, Default)]
pub struct RecoveryReport {
    /// Grabaciones reparadas y listas para indexar en SQLite.
    pub recovered: Vec<RecoveredRecording>,
    /// Archivos `*.mamba.part` sin fragmentos completos válidos (irrecuperables).
    pub unrecoverable: Vec<PathBuf>,
}

/// Escanea `scan_dirs` buscando grabaciones interrumpidas (`*.mamba.part`), repara el fragmento
/// final válido y renombra cada archivo recuperado a `.mp4`.
pub fn recuperar_grabaciones_interrumpidas(
    scan_dirs: &[&Path],
    validator: &dyn Fmp4PrefixValidator,
) -> Result<RecoveryReport, MambaError> {
    let mut report = RecoveryReport::default();

    for dir in scan_dirs {
        if !dir.is_dir() {
            continue;
        }
        let entries = std::fs::read_dir(dir).map_err(|source| MambaError::Io {
            contexto: format!("escanear grabaciones parciales en {}", dir.display()),
            source,
        })?;

        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.ends_with(PARTIAL_RECORDING_SUFFIX) {
                continue;
            }

            match reparar_archivo_parcial(&path, validator) {
                Ok(Some(rec)) => {
                    info!(
                        archivo = %rec.final_mp4_path.display(),
                        fragmentos = rec.fragments_recovered,
                        truncados = rec.truncated_bytes,
                        "Grabación interrumpida recuperada exitosamente"
                    );
                    report.recovered.push(rec);
                }
                Ok(None) => {
                    warn!(
                        archivo = %path.display(),
                        "Archivo .mamba.part sin fragmentos completos recuperables; omitido"
                    );
                    report.unrecoverable.push(path);
                }
                Err(err) => {
                    warn!(
                        archivo = %path.display(),
                        error = %err,
                        "No se pudo recuperar archivo .mamba.part"
                    );
                    report.unrecoverable.push(path);
                }
            }
        }
    }

    Ok(report)
}

fn reparar_archivo_parcial(
    part_path: &Path,
    validator: &dyn Fmp4PrefixValidator,
) -> Result<Option<RecoveredRecording>, MambaError> {
    let raw = std::fs::read(part_path).map_err(|source| MambaError::Io {
        contexto: format!("leer grabación parcial {}", part_path.display()),
        source,
    })?;
    if raw.is_empty() {
        return Ok(None);
    }

    let valid = validator.validate(&raw)?;
    if valid.playable_prefix_bytes == 0 || valid.complete_fragments == 0 {
        return Ok(None);
    }

    let truncated_bytes = raw.len().saturating_sub(valid.playable_prefix_bytes);
    if truncated_bytes > 0 {
        let file = OpenOptions::new()
            .write(true)
            .open(part_path)
            .map_err(|source| MambaError::Io {
                contexto: format!("abrir para truncar {}", part_path.display()),
                source,
            })?;
        file.set_len(valid.playable_prefix_bytes as u64)
            .map_err(|source| MambaError::Io {
                contexto: format!("truncar fragmento incompleto en {}", part_path.display()),
                source,
            })?;
        file.sync_all().map_err(|source| MambaError::Io {
            contexto: format!("sincronizar recuperación en {}", part_path.display()),
            source,
        })?;
    }

    let final_path = derivar_ruta_mp4_recuperada(part_path);
    std::fs::rename(part_path, &final_path).map_err(|source| MambaError::Io {
        contexto: format!(
            "renombrar grabación recuperada {} -> {}",
            part_path.display(),
            final_path.display()
        ),
        source,
    })?;

    let game_name = inferir_nombre_juego_desde_archivo(&final_path);

    Ok(Some(RecoveredRecording {
        original_part_path: part_path.to_path_buf(),
        final_mp4_path: final_path,
        game_name,
        duration_ms: valid.playable_duration_ms,
        size_bytes: valid.playable_prefix_bytes as u64,
        fragments_recovered: valid.complete_fragments,
        truncated_bytes,
    }))
}

fn derivar_ruta_mp4_recuperada(part_path: &Path) -> PathBuf {
    let parent = part_path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = part_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Mamba_Recuperado.mp4.mamba.part");
    let stripped = file_name
        .strip_suffix(PARTIAL_RECORDING_SUFFIX)
        .unwrap_or(file_name);

    let base_name = if stripped.ends_with(".mp4") {
        stripped.to_owned()
    } else {
        format!("{stripped}.mp4")
    };

    let candidate = parent.join(&base_name);
    if !candidate.exists() {
        return candidate;
    }

    let stem = base_name.trim_end_matches(".mp4");
    for idx in 1..=999u32 {
        let alt = parent.join(format!("{stem}_recuperado_{idx}.mp4"));
        if !alt.exists() {
            return alt;
        }
    }
    parent.join(format!("{stem}_recuperado.mp4"))
}

fn inferir_nombre_juego_desde_archivo(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Captura");
    if let Some(rest) = stem.strip_prefix("Mamba_") {
        let partes: Vec<&str> = rest.split('_').collect();
        if partes.len() >= 2 && !partes[0].is_empty() {
            return partes[0].to_owned();
        }
    }
    "Captura recuperada".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn box_bytes(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = u32::try_from(8 + payload.len()).unwrap_or(8);
        let mut v = Vec::with_capacity(size as usize);
        v.extend_from_slice(&size.to_be_bytes());
        v.extend_from_slice(fourcc);
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn recupera_mamba_part_truncando_fragmento_final_corrupto() -> Result<(), MambaError> {
        let dir = std::env::temp_dir().join(format!("mamba_recovery_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|source| MambaError::Io {
            contexto: "crear temp recovery".to_owned(),
            source,
        })?;

        let target_mp4 = dir.join("Mamba_FiveM_20261229_140000.mp4");
        let part = ruta_temporal_grabacion(&target_mp4);

        // Construimos un fMP4 válido con 2 fragmentos completos + un tercer moof truncado por crash
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&box_bytes(b"ftyp", b"isom\0\0\x02\0"));
        bytes.extend_from_slice(&box_bytes(b"moov", b"moov_data"));
        bytes.extend_from_slice(&box_bytes(b"moof", b"mfhd_1"));
        bytes.extend_from_slice(&box_bytes(b"mdat", b"payload_1_valido"));
        bytes.extend_from_slice(&box_bytes(b"moof", b"mfhd_2"));
        bytes.extend_from_slice(&box_bytes(b"mdat", b"payload_2_valido"));
        let valid_len = bytes.len();

        // Simulamos un tercer fragmento cortado a la mitad
        bytes.extend_from_slice(&box_bytes(b"moof", b"mfhd_3"));
        bytes.extend_from_slice(&[0x00, 0x00, 0x01, 0x00, b'm', b'd', b'a', b't', 1, 2, 3]);

        std::fs::write(&part, &bytes).map_err(|source| MambaError::Io {
            contexto: "escribir .mamba.part".to_owned(),
            source,
        })?;

        let report = recuperar_grabaciones_interrumpidas(&[dir.as_path()], &BasicIsoBmffValidator)?;
        assert_eq!(report.recovered.len(), 1);
        assert!(report.unrecoverable.is_empty());

        let rec = &report.recovered[0];
        assert_eq!(rec.game_name, "FiveM");
        assert_eq!(rec.fragments_recovered, 2);
        assert_eq!(rec.size_bytes, valid_len as u64);
        assert_eq!(rec.truncated_bytes, bytes.len() - valid_len);
        assert!(rec.final_mp4_path.exists());
        assert!(!part.exists());

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
