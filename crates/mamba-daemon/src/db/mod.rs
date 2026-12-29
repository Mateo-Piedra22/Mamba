//! Capa de persistencia local SQLite en modo WAL (`rusqlite` bundled).
//!
//! Aplica siempre `journal_mode = WAL`, `foreign_keys = ON`, `busy_timeout = 5000`
//! y migraciones versionadas secuenciales ejecutadas dentro de transacciones atómicas.

pub mod repositories;

use std::path::Path;

use mamba_common::error::MambaError;
use rusqlite::Connection;
use tracing::info;

const MIGRACION_001_INICIAL: &str = include_str!("../../migrations/001_inicial.sql");
const MIGRACION_002_STUDIO: &str = include_str!("../../migrations/002_studio_library.sql");

/// Conexión administrada a `mamba.db` con configuración WAL garantizada.
pub struct Database {
    conn: Connection,
}

impl Database {
    /// Abre (o crea) la base de datos en `db_path`, aplica PRAGMAs obligatorios y corre migraciones.
    pub fn abrir(db_path: &Path) -> Result<Self, MambaError> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| MambaError::Io {
                contexto: format!("crear carpeta para SQLite {}", parent.display()),
                source,
            })?;
        }

        let conn = Connection::open(db_path).map_err(|e| MambaError::BaseDeDatos {
            detalle: format!("no se pudo abrir {}: {e}", db_path.display()),
        })?;

        let mut db = Self { conn };
        db.configurar_pragmas(true)?;
        db.ejecutar_migraciones()?;
        info!(ruta = %db_path.display(), "Base de datos SQLite inicializada en modo WAL");
        Ok(db)
    }

    /// Abre una base SQLite en memoria (para pruebas deterministas en CI).
    #[cfg(test)]
    pub fn abrir_en_memoria() -> Result<Self, MambaError> {
        let conn = Connection::open_in_memory().map_err(|e| MambaError::BaseDeDatos {
            detalle: format!("no se pudo abrir SQLite en memoria: {e}"),
        })?;
        let mut db = Self { conn };
        db.configurar_pragmas(false)?;
        db.ejecutar_migraciones()?;
        Ok(db)
    }

    /// Devuelve una referencia a la conexión SQLite interna para los repositorios.
    #[must_use]
    pub fn conexion(&self) -> &Connection {
        &self.conn
    }

    /// Devuelve una referencia mutable para transacciones Unit of Work.
    pub fn conexion_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Consulta el `journal_mode` activo en SQLite.
    pub fn journal_mode(&self) -> Result<String, MambaError> {
        self.conn
            .query_row("PRAGMA journal_mode;", [], |row| row.get::<_, String>(0))
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("no se pudo consultar journal_mode: {e}"),
            })
    }

    /// Consulta si `foreign_keys` está habilitado.
    pub fn foreign_keys_activas(&self) -> Result<bool, MambaError> {
        let valor: i64 = self
            .conn
            .query_row("PRAGMA foreign_keys;", [], |row| row.get(0))
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("no se pudo consultar foreign_keys: {e}"),
            })?;
        Ok(valor == 1)
    }

    fn configurar_pragmas(&self, activar_wal: bool) -> Result<(), MambaError> {
        self.conn
            .execute_batch(
                "PRAGMA foreign_keys = ON;
                 PRAGMA busy_timeout = 5000;
                 PRAGMA synchronous = NORMAL;",
            )
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("fallo aplicando PRAGMAs de SQLite: {e}"),
            })?;

        if activar_wal {
            let modo = self
                .conn
                .query_row("PRAGMA journal_mode = WAL;", [], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(|e| MambaError::BaseDeDatos {
                    detalle: format!("no se pudo activar journal_mode = WAL: {e}"),
                })?;

            if !modo.eq_ignore_ascii_case("wal") {
                return Err(MambaError::BaseDeDatos {
                    detalle: format!("SQLite no activó modo WAL (modo devuelto: {modo})"),
                });
            }
        }

        Ok(())
    }

    fn ejecutar_migraciones(&mut self) -> Result<(), MambaError> {
        self.conn
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS schema_migrations (
                    version INTEGER PRIMARY KEY,
                    name TEXT NOT NULL,
                    applied_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
                );",
            )
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("no se pudo crear tabla schema_migrations: {e}"),
            })?;

        let migraciones: &[(i64, &str, &str)] = &[
            (1, "001_inicial", MIGRACION_001_INICIAL),
            (2, "002_studio_library", MIGRACION_002_STUDIO),
        ];

        for (version, nombre, sql) in migraciones {
            let ya_aplicada: i64 = self
                .conn
                .query_row(
                    "SELECT COUNT(1) FROM schema_migrations WHERE version = ?1",
                    [version],
                    |row| row.get(0),
                )
                .map_err(|e| MambaError::BaseDeDatos {
                    detalle: format!("error verificando migración {nombre}: {e}"),
                })?;

            if ya_aplicada == 0 {
                let tx = self
                    .conn
                    .transaction()
                    .map_err(|e| MambaError::BaseDeDatos {
                        detalle: format!("error iniciando transacción de migración {nombre}: {e}"),
                    })?;

                tx.execute_batch(sql).map_err(|e| MambaError::BaseDeDatos {
                    detalle: format!("error ejecutando migración {nombre}: {e}"),
                })?;

                tx.execute(
                    "INSERT INTO schema_migrations (version, name) VALUES (?1, ?2)",
                    rusqlite::params![version, nombre],
                )
                .map_err(|e| MambaError::BaseDeDatos {
                    detalle: format!("error registrando migración {nombre}: {e}"),
                })?;

                tx.commit().map_err(|e| MambaError::BaseDeDatos {
                    detalle: format!("error confirmando migración {nombre}: {e}"),
                })?;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abre_sqlite_en_archivo_con_wal_y_foreign_keys() {
        let dir = std::env::temp_dir().join(format!("mamba_test_db_{}", std::process::id()));
        let db_path = dir.join("mamba.db");

        let db_res = Database::abrir(&db_path);
        assert!(db_res.is_ok());

        if let Ok(db) = db_res {
            assert_eq!(
                db.journal_mode().ok().map(|s| s.to_ascii_lowercase()),
                Some("wal".to_owned())
            );
            assert_eq!(db.foreign_keys_activas().ok(), Some(true));
        }

        if let Err(err) = std::fs::remove_dir_all(&dir) {
            eprintln!("Aviso limpiando carpeta temporal de test: {err}");
        }
    }
}
