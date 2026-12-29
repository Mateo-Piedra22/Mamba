//! Respaldo automático pre-actualización (`backup-vX.Y.Z/`) y rollback atómico.
//!
//! Antes de aplicar una actualización o migrar el esquema de `config.toml` / `mamba.db`,
//! guarda copias verificadas por SHA-256 en `%LOCALAPPDATA%\Mamba\backups\backup-vX.Y.Z\`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use mamba_common::constants::{CONFIG_FILE_NAME, DB_FILE_NAME};
use mamba_common::error::MambaError;
use serde::{Deserialize, Serialize};

use crate::crypto::calcular_sha256_archivo;

const BACKUP_META_FILE: &str = "backup-meta.json";

/// Metadatos verificables de un respaldo pre-actualización.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupMetadata {
    /// Versión de Mamba respaldada antes de actualizar.
    pub from_version: String,
    /// Marca temporal aproximada en segundos Unix UTC.
    pub created_unix_secs: u64,
    /// Mapa `nombre_archivo -> sha256_hex` de cada archivo respaldado.
    pub files_sha256: BTreeMap<String, String>,
}

/// Crea el respaldo automático `backups/backup-v{version_actual}/` copiando `config.toml`
/// y `mamba.db` (más `-wal` y `-shm` si existen).
pub fn crear_respaldo_pre_actualizacion(
    data_dir: &Path,
    version_actual: &str,
) -> Result<PathBuf, MambaError> {
    let limpia = sanitizar_etiqueta_version(version_actual);
    let backup_dir = data_dir.join("backups").join(format!("backup-v{limpia}"));
    fs::create_dir_all(&backup_dir).map_err(|source| MambaError::Io {
        contexto: format!("crear carpeta de respaldo {}", backup_dir.display()),
        source,
    })?;

    let candidatos = [
        CONFIG_FILE_NAME.to_owned(),
        DB_FILE_NAME.to_owned(),
        format!("{DB_FILE_NAME}-wal"),
        format!("{DB_FILE_NAME}-shm"),
    ];

    let mut files_sha256 = BTreeMap::new();
    for nombre in &candidatos {
        let origen = data_dir.join(nombre);
        if origen.is_file() {
            let destino = backup_dir.join(nombre);
            fs::copy(&origen, &destino).map_err(|source| MambaError::Io {
                contexto: format!("respaldar {} hacia {}", origen.display(), destino.display()),
                source,
            })?;
            let (sha, _) = calcular_sha256_archivo(&destino)?;
            files_sha256.insert(nombre.clone(), sha);
        }
    }

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());

    let meta = BackupMetadata {
        from_version: version_actual.to_owned(),
        created_unix_secs: now_secs,
        files_sha256,
    };

    let meta_json = serde_json::to_string_pretty(&meta).map_err(|e| MambaError::Serializacion {
        detalle: format!("serializar backup-meta.json: {e}"),
    })?;

    let meta_path = backup_dir.join(BACKUP_META_FILE);
    fs::write(&meta_path, meta_json).map_err(|source| MambaError::Io {
        contexto: format!("escribir {}", meta_path.display()),
        source,
    })?;

    Ok(backup_dir)
}

/// Restaura `config.toml` y `mamba.db` desde un respaldo `backup-vX.Y.Z/` verificando
/// primero la integridad SHA-256 de cada archivo respaldado (rollback seguro).
pub fn restaurar_respaldo(
    backup_dir: &Path,
    data_dir: &Path,
) -> Result<BackupMetadata, MambaError> {
    let meta_path = backup_dir.join(BACKUP_META_FILE);
    let raw = fs::read_to_string(&meta_path).map_err(|source| MambaError::Io {
        contexto: format!("leer metadatos de respaldo {}", meta_path.display()),
        source,
    })?;
    let meta: BackupMetadata = serde_json::from_str(&raw).map_err(|e| MambaError::Updater {
        detalle: format!("backup-meta.json inválido: {e}"),
    })?;

    // Paso 1: verificar integridad completa antes de tocar ningún archivo vivo
    for (nombre, expected_sha) in &meta.files_sha256 {
        validar_nombre_archivo_seguro(nombre)?;
        let ruta_respaldo = backup_dir.join(nombre);
        let (actual_sha, _) = calcular_sha256_archivo(&ruta_respaldo)?;
        if actual_sha != *expected_sha {
            return Err(MambaError::Updater {
                detalle: format!(
                    "el archivo de respaldo '{nombre}' está corrupto (SHA-256 no coincide); rollback abortado"
                ),
            });
        }
    }

    // Paso 2: restaurar cada archivo vía temporal + reemplazo
    fs::create_dir_all(data_dir).map_err(|source| MambaError::Io {
        contexto: format!("asegurar carpeta de destino {}", data_dir.display()),
        source,
    })?;

    for nombre in meta.files_sha256.keys() {
        let origen = backup_dir.join(nombre);
        let destino = data_dir.join(nombre);
        let temporal = data_dir.join(format!("{nombre}.rollback.tmp"));
        fs::copy(&origen, &temporal).map_err(|source| MambaError::Io {
            contexto: format!("preparar restauración de {nombre}"),
            source,
        })?;
        if destino.exists() {
            fs::remove_file(&destino).map_err(|source| MambaError::Io {
                contexto: format!("reemplazar archivo previo {}", destino.display()),
                source,
            })?;
        }
        fs::rename(&temporal, &destino).map_err(|source| MambaError::Io {
            contexto: format!("aplicar rollback de {}", destino.display()),
            source,
        })?;
    }

    Ok(meta)
}

fn validar_nombre_archivo_seguro(nombre: &str) -> Result<(), MambaError> {
    if nombre.is_empty() || nombre.contains("..") || nombre.contains('/') || nombre.contains('\\') {
        return Err(MambaError::Updater {
            detalle: format!("nombre de archivo inseguro en respaldo: '{nombre}'"),
        });
    }
    Ok(())
}

fn sanitizar_etiqueta_version(version: &str) -> String {
    let cleaned: String = version
        .trim()
        .trim_start_matches('v')
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "0.0.0".to_owned()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_y_rollback_restauran_config_y_db_intactos() {
        let base = std::env::temp_dir().join("mamba_updater_backup_test");
        let _ = fs::remove_dir_all(&base);
        assert!(fs::create_dir_all(&base).is_ok());

        let cfg = base.join(CONFIG_FILE_NAME);
        let db = base.join(DB_FILE_NAME);
        assert!(fs::write(&cfg, "schema_version = 1\n# original").is_ok());
        assert!(fs::write(&db, b"SQLite format 3\0original").is_ok());

        let backup_res = crear_respaldo_pre_actualizacion(&base, "1.0.0-rc1");
        assert!(backup_res.is_ok());
        if let Ok(backup_dir) = backup_res {
            assert!(backup_dir.ends_with("backup-v1.0.0-rc1"));
            assert!(backup_dir.join(CONFIG_FILE_NAME).is_file());
            assert!(backup_dir.join(DB_FILE_NAME).is_file());

            // Simular migración fallida que corrompe los archivos vivos
            assert!(fs::write(&cfg, "corrupto = true").is_ok());
            assert!(fs::write(&db, b"corrupto").is_ok());

            let restored = restaurar_respaldo(&backup_dir, &base);
            assert!(restored.is_ok());
            assert_eq!(
                fs::read_to_string(&cfg).ok().as_deref(),
                Some("schema_version = 1\n# original")
            );
            assert_eq!(
                fs::read(&db).ok().as_deref(),
                Some(b"SQLite format 3\0original".as_slice())
            );
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rollback_rechaza_respaldo_corrupto_sin_tocar_archivos_vivos() {
        let base = std::env::temp_dir().join("mamba_updater_backup_corrupt_test");
        let _ = fs::remove_dir_all(&base);
        assert!(fs::create_dir_all(&base).is_ok());

        let cfg = base.join(CONFIG_FILE_NAME);
        assert!(fs::write(&cfg, "vivo = true").is_ok());

        if let Ok(backup_dir) = crear_respaldo_pre_actualizacion(&base, "1.0.0") {
            assert!(fs::write(backup_dir.join(CONFIG_FILE_NAME), "alterado").is_ok());
            let res = restaurar_respaldo(&backup_dir, &base);
            assert!(res.is_err());
            assert_eq!(
                fs::read_to_string(&cfg).ok().as_deref(),
                Some("vivo = true")
            );
        }

        let _ = fs::remove_dir_all(&base);
    }
}
