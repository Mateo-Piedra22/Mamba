//! Recuperador automático de grabaciones interrumpidas (`*.mamba.part`) al iniciar `mamba-daemon`.
//!
//! Cuando una grabación activa sufre un corte de luz, BSOD o `taskkill /F`, queda en disco
//! un archivo `*.mamba.part` en formato `fMP4` crash-safe. Al volver a arrancar el daemon:
//! 1. Escanea las carpetas configuradas en busca de archivos `*.mamba.part`.
//! 2. Valida los boxes ISO-BMFF completos **en streaming** (`ftyp` + `moov` + pares
//!    `moof`/`mdat` íntegros) vía el puerto [`Fmp4PrefixValidator`] (inyectado con
//!    `mamba_mux::inspeccionar_fmp4` en el daemon, sin leer el archivo completo a memoria).
//! 3. Trunca limpiamente cualquier fragmento final incompleto y renombra a `.mp4`.
//! 4. Mueve a `cuarentena/` los archivos irrecuperables para no re-escandearlos indefinidamente.
//! 5. Devuelve los metadatos para indexar el clip en SQLite y emitir notificación al usuario.

use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use mamba_common::error::MambaError;
use mamba_common::types::Milliseconds;
use tracing::{info, warn};

/// Sufijo utilizado mientras una grabación `fMP4` se encuentra abierta y activa en disco.
pub const PARTIAL_RECORDING_SUFFIX: &str = ".mamba.part";

/// Cantidad máxima de cajas de nivel superior que el validador básico recorre por archivo.
const MAX_CAJAS_BASIC: u64 = 1_000_000;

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

/// Puerto hexagonal para validar un `fMP4` sin acoplar `mamba-watcher` a `mamba-mux`.
pub trait Fmp4PrefixValidator: Send + Sync {
    /// Inspecciona `data` en memoria y devuelve el prefijo reproducible completo.
    fn validate(&self, data: &[u8]) -> Result<ValidFmp4Prefix, MambaError>;

    /// Inspecciona el archivo en disco **en streaming** (sin leerlo completo en RAM) y devuelve
    /// el prefijo reproducible tras un corte abrupto.
    fn validar_archivo(&self, path: &Path) -> Result<ValidFmp4Prefix, MambaError>;
}

/// Validador ISO-BMFF autónomo liviano (fallback cuando no se inyecta el de `mamba-mux`).
///
/// Soporta cajas de 32 bits, `largesize` (64 bits) y `size == 0` (hasta EOF) sin cargar el
/// archivo completo en memoria. La duración sólo se estima (2 s por fragmento) porque el
/// validador de producción (`mamba-mux`) calcula la duración exacta parseando `tfdt/trun`.
#[derive(Debug, Default, Clone, Copy)]
pub struct BasicIsoBmffValidator;

impl Fmp4PrefixValidator for BasicIsoBmffValidator {
    fn validate(&self, data: &[u8]) -> Result<ValidFmp4Prefix, MambaError> {
        let mut cursor = std::io::Cursor::new(data);
        validar_stream_basico(&mut cursor, data.len() as u64)
    }

    fn validar_archivo(&self, path: &Path) -> Result<ValidFmp4Prefix, MambaError> {
        let archivo = File::open(path).map_err(|source| MambaError::Io {
            contexto: format!(
                "abrir grabación parcial {} para validación streaming",
                path.display()
            ),
            source,
        })?;
        let total_len = archivo
            .metadata()
            .map_err(|source| MambaError::Io {
                contexto: format!("obtener tamaño de grabación parcial {}", path.display()),
                source,
            })?
            .len();
        let mut lector = BufReader::new(archivo);
        validar_stream_basico(&mut lector, total_len)
    }
}

fn validar_stream_basico<R: Read + Seek>(
    lector: &mut R,
    total_len: u64,
) -> Result<ValidFmp4Prefix, MambaError> {
    let mut pos = 0u64;
    let mut iteraciones = 0u64;
    let mut has_ftyp = false;
    let mut has_moov = false;
    let mut pending_moof = false;
    let mut complete_fragments = 0u32;
    let mut playable_prefix_bytes = 0u64;

    while pos.saturating_add(8) <= total_len && iteraciones < MAX_CAJAS_BASIC {
        iteraciones = iteraciones.saturating_add(1);
        lector
            .seek(SeekFrom::Start(pos))
            .map_err(|source| MambaError::Io {
                contexto: "buscar caja fMP4 en validación streaming".to_owned(),
                source,
            })?;
        let mut header = [0u8; 8];
        if lector.read_exact(&mut header).is_err() {
            break;
        }
        let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let fourcc = [header[4], header[5], header[6], header[7]];
        let mut header_len = 8u64;
        let size = match size32 {
            1 => {
                let mut ext = [0u8; 8];
                if lector.read_exact(&mut ext).is_err() {
                    break;
                }
                header_len = 16;
                u64::from_be_bytes(ext)
            }
            0 => total_len.saturating_sub(pos),
            n if n >= 8 => u64::from(n),
            _ => break,
        };
        if size < header_len {
            break;
        }
        let Some(end) = pos.checked_add(size) else {
            break;
        };
        if end > total_len {
            break;
        }

        match &fourcc {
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

    let prefix = usize::try_from(playable_prefix_bytes).map_err(|_| MambaError::Replay {
        detalle: "el prefijo fMP4 recuperable excede el espacio de direcciones".to_owned(),
    })?;
    let approx_ms = u64::from(complete_fragments).saturating_mul(2_000);
    Ok(ValidFmp4Prefix {
        playable_prefix_bytes: prefix,
        complete_fragments,
        playable_duration_ms: Milliseconds(approx_ms),
    })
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
///
/// La indexación en SQLite y el escaneo de `.mp4` sin índice se realizan en el daemon
/// (`reconciliar_grabaciones_huerfanas`), por lo que este reporte es la fuente transaccional de
/// recuperación al arranque.
#[derive(Debug, Clone, Default)]
pub struct RecoveryReport {
    /// Grabaciones reparadas y listas para indexar en SQLite.
    pub recovered: Vec<RecoveredRecording>,
    /// Archivos `*.mamba.part` sin fragmentos completos válidos (irrecuperables).
    pub unrecoverable: Vec<PathBuf>,
    /// Archivos movidos a `cuarentena/` para no volver a escanearse.
    pub quarantined: Vec<PathBuf>,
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
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) => {
                warn!(
                    carpeta = %dir.display(),
                    error = %err,
                    "No se pudo leer carpeta de recuperación; se continúa con las demás"
                );
                continue;
            }
        };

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
                        "Archivo .mamba.part sin fragmentos completos recuperables; se mueve a cuarentena"
                    );
                    if let Some(destino) = mover_a_cuarentena(&path) {
                        report.quarantined.push(destino);
                    }
                    report.unrecoverable.push(path);
                }
                Err(err) => {
                    warn!(
                        archivo = %path.display(),
                        error = %err,
                        "No se pudo recuperar archivo .mamba.part; se mueve a cuarentena"
                    );
                    if let Some(destino) = mover_a_cuarentena(&path) {
                        report.quarantined.push(destino);
                    }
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
    let file_len = std::fs::metadata(part_path)
        .map_err(|source| MambaError::Io {
            contexto: format!(
                "leer metadatos de grabación parcial {}",
                part_path.display()
            ),
            source,
        })?
        .len();
    if file_len == 0 {
        return Ok(None);
    }

    let valid = validator.validar_archivo(part_path)?;
    if valid.playable_prefix_bytes == 0 || valid.complete_fragments == 0 {
        return Ok(None);
    }
    let prefix_u64 = u64::try_from(valid.playable_prefix_bytes).unwrap_or(file_len);
    if prefix_u64 > file_len {
        return Err(MambaError::Replay {
            detalle: format!(
                "el validador reportó un prefijo de {prefix_u64} bytes mayor al archivo de {file_len} bytes"
            ),
        });
    }

    let truncated_bytes = usize::try_from(file_len.saturating_sub(prefix_u64)).unwrap_or(0);
    if truncated_bytes > 0 {
        let file = OpenOptions::new()
            .write(true)
            .open(part_path)
            .map_err(|source| MambaError::Io {
                contexto: format!("abrir para truncar {}", part_path.display()),
                source,
            })?;
        file.set_len(prefix_u64).map_err(|source| MambaError::Io {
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
        size_bytes: prefix_u64,
        fragments_recovered: valid.complete_fragments,
        truncated_bytes,
    }))
}

fn mover_a_cuarentena(path: &Path) -> Option<PathBuf> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let cuarentena = parent.join("cuarentena");
    if let Err(err) = std::fs::create_dir_all(&cuarentena) {
        warn!(
            carpeta = %cuarentena.display(),
            error = %err,
            "No se pudo crear carpeta de cuarentena para grabaciones irrecuperables"
        );
        return None;
    }
    let base = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("grabacion_fallida");
    let mut destino = cuarentena.join(format!("{base}.bad"));
    if destino.exists() {
        for idx in 1..=999u32 {
            let alt = cuarentena.join(format!("{base}.{idx}.bad"));
            if !alt.exists() {
                destino = alt;
                break;
            }
        }
    }
    match std::fs::rename(path, &destino) {
        Ok(()) => Some(destino),
        Err(err) => {
            warn!(
                origen = %path.display(),
                destino = %destino.display(),
                error = %err,
                "No se pudo mover archivo irrecuperable a cuarentena"
            );
            None
        }
    }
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

    fn box_largesize(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let total = 16u64 + payload.len() as u64;
        let mut v = Vec::with_capacity(total as usize);
        v.extend_from_slice(&1u32.to_be_bytes());
        v.extend_from_slice(fourcc);
        v.extend_from_slice(&total.to_be_bytes());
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

    #[test]
    fn soporta_largesize_y_size_cero_hasta_eof() -> Result<(), MambaError> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&box_bytes(b"ftyp", b"isom\0\0\x02\0"));
        bytes.extend_from_slice(&box_largesize(b"moov", b"moov_data"));
        bytes.extend_from_slice(&box_largesize(b"moof", b"mfhd_1"));
        // mdat con size == 0 (hasta EOF) tras moof pendiente
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(b"mdat");
        bytes.extend_from_slice(b"payload_hasta_eof");

        let valid = BasicIsoBmffValidator.validate(&bytes)?;
        assert_eq!(valid.complete_fragments, 1);
        assert_eq!(valid.playable_prefix_bytes, bytes.len());
        Ok(())
    }

    #[test]
    fn irrecuperable_se_mueve_a_cuarentena_y_no_se_reescanea() -> Result<(), MambaError> {
        let dir = std::env::temp_dir().join(format!("mamba_recovery_bad_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|source| MambaError::Io {
            contexto: "crear temp recovery bad".to_owned(),
            source,
        })?;
        let part = dir.join("rota.mp4.mamba.part");
        std::fs::write(&part, b"no es un fmp4 valido").map_err(|source| MambaError::Io {
            contexto: "escribir partial inválido".to_owned(),
            source,
        })?;

        let report1 =
            recuperar_grabaciones_interrumpidas(&[dir.as_path()], &BasicIsoBmffValidator)?;
        assert_eq!(report1.unrecoverable.len(), 1);
        assert_eq!(report1.quarantined.len(), 1);
        assert!(report1.quarantined[0].exists());
        assert!(!part.exists());

        let report2 =
            recuperar_grabaciones_interrumpidas(&[dir.as_path()], &BasicIsoBmffValidator)?;
        assert!(report2.unrecoverable.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
