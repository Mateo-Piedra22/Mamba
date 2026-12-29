//! Capa de persistencia local SQLite en modo WAL (`rusqlite` bundled).
//!
//! Aplica `journal_mode = WAL`, `synchronous = FULL`, `foreign_keys = ON`,
//! `busy_timeout = 5000` y `journal_size_limit = 16777216`. Las migraciones se
//! ejecutan en transacciones atómicas con `PRAGMA user_version` sincronizado y
//! checksum SHA-256 del SQL aplicado en `schema_migrations`.

pub mod repositories;

use std::path::Path;

use mamba_common::error::MambaError;
use repositories::{error_sqlite, normalizar_busqueda};
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use tracing::info;

/// Versión de esquema soportada por esta compilación.
const VERSION_ACTUAL: i64 = 3;
/// Tope de tamaño del WAL en bytes (16 MiB) antes del checkpoint automático.
const JOURNAL_SIZE_LIMIT: i64 = 16_777_216;

const MIGRACION_001_INICIAL: &str = include_str!("../../migrations/001_inicial.sql");
const MIGRACION_002_STUDIO: &str = include_str!("../../migrations/002_studio_library.sql");
const MIGRACION_003_INDICES: &str = include_str!("../../migrations/003_integridad_indices.sql");

/// Lista inmutable de migraciones: `(versión, nombre, sql)`.
fn migraciones() -> &'static [(i64, &'static str, &'static str)] {
    &[
        (1, "001_inicial", MIGRACION_001_INICIAL),
        (2, "002_studio_library", MIGRACION_002_STUDIO),
        (3, "003_integridad_indices", MIGRACION_003_INDICES),
    ]
}

/// Calcula el checksum SHA-256 en hexadecimal del SQL de una migración.
fn checksum_sql(sql: &str) -> String {
    format!("{:x}", Sha256::digest(sql.as_bytes()))
}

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

        let conn = Connection::open(db_path)
            .map_err(|e| error_sqlite(&e, &format!("no se pudo abrir {}", db_path.display())))?;

        let version_inicial = Self::leer_user_version(&conn)?;
        if version_inicial > VERSION_ACTUAL {
            return Err(MambaError::EsquemaIncompatible {
                esperada: u32::try_from(VERSION_ACTUAL).unwrap_or(u32::MAX),
                encontrada: u32::try_from(version_inicial).unwrap_or(u32::MAX),
            });
        }

        let mut db = Self { conn };
        db.configurar_pragmas(true)?;
        db.ejecutar_migraciones()?;
        db.verificar_foreign_keys()?;
        info!(ruta = %db_path.display(), "Base de datos SQLite inicializada en modo WAL");
        Ok(db)
    }

    /// Abre una base SQLite en memoria (para pruebas deterministas en CI).
    #[cfg(test)]
    pub fn abrir_en_memoria() -> Result<Self, MambaError> {
        let conn = Connection::open_in_memory()
            .map_err(|e| error_sqlite(&e, "no se pudo abrir SQLite en memoria"))?;
        let mut db = Self { conn };
        db.configurar_pragmas(false)?;
        db.ejecutar_migraciones()?;
        db.verificar_foreign_keys()?;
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
            .map_err(|e| error_sqlite(&e, "no se pudo consultar journal_mode"))
    }

    /// Consulta si `foreign_keys` está habilitado.
    pub fn foreign_keys_activas(&self) -> Result<bool, MambaError> {
        let valor: i64 = self
            .conn
            .query_row("PRAGMA foreign_keys;", [], |row| row.get(0))
            .map_err(|e| error_sqlite(&e, "no se pudo consultar foreign_keys"))?;
        Ok(valor == 1)
    }

    /// Devuelve la versión de esquema SQLite (`PRAGMA user_version`).
    pub fn user_version(&self) -> Result<i64, MambaError> {
        Self::leer_user_version(&self.conn)
    }

    /// Ejecuta `PRAGMA wal_checkpoint(TRUNCATE)` para vaciar y truncar el WAL.
    pub fn checkpoint_wal(&self) -> Result<(), MambaError> {
        let (busy, _log, _checkpointed): (i64, i64, i64) = self
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(|e| error_sqlite(&e, "ejecutando checkpoint TRUNCATE del WAL"))?;
        if busy != 0 {
            return Err(MambaError::BaseDeDatos {
                detalle: format!("no se pudo completar el checkpoint del WAL (bloqueos: {busy})"),
            });
        }
        Ok(())
    }

    /// Hace checkpoint del WAL y cierra la conexión de forma ordenada.
    pub fn cerrar(self) -> Result<(), MambaError> {
        self.checkpoint_wal()?;
        self.conn
            .close()
            .map_err(|(_conn, e)| error_sqlite(&e, "cerrando conexión SQLite"))
    }

    fn leer_user_version(conn: &Connection) -> Result<i64, MambaError> {
        conn.query_row("PRAGMA user_version;", [], |row| row.get(0))
            .map_err(|e| error_sqlite(&e, "no se pudo consultar user_version"))
    }

    fn verificar_foreign_keys(&self) -> Result<(), MambaError> {
        if !self.foreign_keys_activas()? {
            return Err(MambaError::BaseDeDatos {
                detalle: "foreign_keys quedó desactivado tras ejecutar las migraciones".to_owned(),
            });
        }
        Ok(())
    }

    fn configurar_pragmas(&mut self, activar_wal: bool) -> Result<(), MambaError> {
        let pragmas = format!(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = FULL;
             PRAGMA journal_size_limit = {JOURNAL_SIZE_LIMIT};"
        );
        self.conn
            .execute_batch(&pragmas)
            .map_err(|e| error_sqlite(&e, "aplicando PRAGMAs de SQLite"))?;

        if activar_wal {
            let modo = self
                .conn
                .query_row("PRAGMA journal_mode = WAL;", [], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(|e| error_sqlite(&e, "no se pudo activar journal_mode = WAL"))?;

            if !modo.eq_ignore_ascii_case("wal") {
                return Err(MambaError::BaseDeDatos {
                    detalle: format!("SQLite no activó modo WAL (modo devuelto: {modo})"),
                });
            }
        }

        self.registrar_norm_busqueda()
    }

    /// Registra `norm_busqueda(texto)` como función escalar determinista de SQLite.
    ///
    /// Permite búsquedas insensibles a mayúsculas/acentos latinos sin dependencias
    /// externas y habilita el índice de expresión `idx_clips_norm_game_name`.
    fn registrar_norm_busqueda(&mut self) -> Result<(), MambaError> {
        self.conn
            .create_scalar_function(
                "norm_busqueda",
                1,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8
                    | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
                |ctx| {
                    let texto: Option<String> = ctx.get(0)?;
                    Ok(texto.map(|valor| normalizar_busqueda(&valor)))
                },
            )
            .map_err(|e| error_sqlite(&e, "registrando función SQLite norm_busqueda"))
    }

    fn ejecutar_migraciones(&mut self) -> Result<(), MambaError> {
        // La tabla de control y la columna checksum se crean dentro de transacción.
        let tx = self
            .conn
            .transaction()
            .map_err(|e| error_sqlite(&e, "iniciando transacción de control de migraciones"))?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                version INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                checksum TEXT NOT NULL DEFAULT '',
                applied_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
            );",
        )
        .map_err(|e| error_sqlite(&e, "creando tabla schema_migrations"))?;
        Self::asegurar_columna(
            &tx,
            "schema_migrations",
            "checksum",
            "ALTER TABLE schema_migrations ADD COLUMN checksum TEXT NOT NULL DEFAULT ''",
        )?;
        tx.commit()
            .map_err(|e| error_sqlite(&e, "confirmando tabla schema_migrations"))?;

        let mut stmt = self
            .conn
            .prepare("SELECT version, name, checksum FROM schema_migrations")
            .map_err(|e| error_sqlite(&e, "leyendo migraciones aplicadas"))?;
        let filas = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| error_sqlite(&e, "consultando migraciones aplicadas"))?;

        let mut aplicadas = std::collections::HashMap::new();
        for fila in filas {
            let (version, nombre, checksum) =
                fila.map_err(|e| error_sqlite(&e, "leyendo fila de migración"))?;
            aplicadas.insert(version, (nombre, checksum));
        }
        drop(stmt);

        for &(version, nombre, sql) in migraciones() {
            let esperado = checksum_sql(sql);
            if let Some((nombre_guardado, checksum_guardado)) = aplicadas.get(&version) {
                if nombre_guardado != nombre {
                    return Err(MambaError::BaseDeDatos {
                        detalle: format!(
                            "nombre divergente en migración {version}: esperado '{nombre}', encontrado '{nombre_guardado}'"
                        ),
                    });
                }
                // Bases creadas antes de la columna `checksum` tenían el valor vacío:
                // se respalda el checksum esperado tras validar que el SQL no cambió.
                if checksum_guardado.is_empty() {
                    self.conn
                        .execute(
                            "UPDATE schema_migrations SET checksum = ?1 WHERE version = ?2",
                            params![esperado, version],
                        )
                        .map_err(|e| {
                            error_sqlite(
                                &e,
                                &format!("actualizando checksum de migración {nombre}"),
                            )
                        })?;
                } else if checksum_guardado != &esperado {
                    return Err(MambaError::BaseDeDatos {
                        detalle: format!(
                            "checksum divergente en migración {nombre} (versión {version}): esperado {esperado}, encontrado {checksum_guardado}"
                        ),
                    });
                }
                continue;
            }

            // 003 reconstruye `clips`: SQLite exige desactivar foreign_keys FUERA
            // de la transacción; se reactiva apenas termina y se valida con
            // PRAGMA foreign_key_check antes de confirmar.
            let reconstruir_tabla = version == 3;
            if reconstruir_tabla {
                self.conn
                    .execute_batch("PRAGMA foreign_keys = OFF;")
                    .map_err(|e| {
                        error_sqlite(&e, "desactivando foreign_keys para migración 003")
                    })?;
            }
            let resultado = self.aplicar_migracion(version, nombre, sql);
            if reconstruir_tabla {
                self.conn
                    .execute_batch("PRAGMA foreign_keys = ON;")
                    .map_err(|e| error_sqlite(&e, "reactivando foreign_keys tras migración 003"))?;
            }
            resultado?;
        }

        let version_final = Self::leer_user_version(&self.conn)?;
        if version_final != VERSION_ACTUAL {
            let tx = self
                .conn
                .transaction()
                .map_err(|e| error_sqlite(&e, "sincronizando user_version final"))?;
            tx.execute_batch(&format!("PRAGMA user_version = {VERSION_ACTUAL};"))
                .map_err(|e| error_sqlite(&e, "fijando user_version final"))?;
            tx.commit()
                .map_err(|e| error_sqlite(&e, "confirmando user_version final"))?;
        }

        self.verificar_foreign_keys()
    }

    fn aplicar_migracion(
        &mut self,
        version: i64,
        nombre: &str,
        sql: &str,
    ) -> Result<(), MambaError> {
        let tx = self.conn.transaction().map_err(|e| {
            error_sqlite(&e, &format!("iniciando transacción de migración {nombre}"))
        })?;

        let sql_efectivo = if version == 2 {
            Self::filtrar_alter_002(&tx, sql)?
        } else {
            sql.to_owned()
        };

        tx.execute_batch(&sql_efectivo)
            .map_err(|e| error_sqlite(&e, &format!("error ejecutando migración {nombre}")))?;

        if version == 3 {
            // Guardas de existencia de columna antes de cualquier ALTER.
            Self::asegurar_columna(
                &tx,
                "clips",
                "parent_clip_id",
                "ALTER TABLE clips ADD COLUMN parent_clip_id INTEGER NULL REFERENCES clips(id) ON DELETE SET NULL",
            )?;
            Self::asegurar_columna(
                &tx,
                "clips",
                "updated_at",
                "ALTER TABLE clips ADD COLUMN updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
            )?;
            Self::verificar_integridad_fk(&tx)?;
        }

        tx.execute(
            "INSERT INTO schema_migrations (version, name, checksum) VALUES (?1, ?2, ?3)",
            params![version, nombre, checksum_sql(sql)],
        )
        .map_err(|e| error_sqlite(&e, &format!("registrando migración {nombre}")))?;

        tx.execute_batch(&format!("PRAGMA user_version = {version};"))
            .map_err(|e| error_sqlite(&e, &format!("fijando user_version = {version}")))?;

        tx.commit()
            .map_err(|e| error_sqlite(&e, &format!("confirmando migración {nombre}")))?;
        Ok(())
    }

    /// Omite los `ALTER TABLE ... ADD COLUMN` de 002 cuyas columnas ya existen.
    fn filtrar_alter_002(conn: &Connection, sql: &str) -> Result<String, MambaError> {
        let columnas = Self::columnas_de(conn, "clips")?;
        let mut lineas = Vec::new();
        for linea in sql.lines() {
            if let Some(resto) = linea.trim().strip_prefix("ALTER TABLE clips ADD COLUMN ")
                && let Some(nombre) = resto.split_whitespace().next()
                && columnas.iter().any(|col| col.eq_ignore_ascii_case(nombre))
            {
                continue;
            }
            lineas.push(linea);
        }
        Ok(lineas.join("\n"))
    }

    fn columnas_de(conn: &Connection, tabla: &str) -> Result<Vec<String>, MambaError> {
        let sql = format!("PRAGMA table_info({tabla});");
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| error_sqlite(&e, &format!("consultando columnas de {tabla}")))?;
        let filas = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|e| error_sqlite(&e, &format!("leyendo columnas de {tabla}")))?;
        let mut columnas = Vec::new();
        for fila in filas {
            columnas.push(fila.map_err(|e| error_sqlite(&e, "leyendo nombre de columna"))?);
        }
        Ok(columnas)
    }

    fn asegurar_columna(
        conn: &Connection,
        tabla: &str,
        columna: &str,
        sql_alter: &str,
    ) -> Result<bool, MambaError> {
        if Self::columnas_de(conn, tabla)?
            .iter()
            .any(|col| col.eq_ignore_ascii_case(columna))
        {
            return Ok(false);
        }
        conn.execute_batch(sql_alter)
            .map_err(|e| error_sqlite(&e, &format!("agregando columna {columna} a {tabla}")))?;
        Ok(true)
    }

    fn verificar_integridad_fk(conn: &Connection) -> Result<(), MambaError> {
        let mut stmt = conn
            .prepare("PRAGMA foreign_key_check;")
            .map_err(|e| error_sqlite(&e, "verificando integridad de claves foráneas"))?;
        let mut filas = stmt
            .query([])
            .map_err(|e| error_sqlite(&e, "ejecutando foreign_key_check"))?;
        if filas
            .next()
            .map_err(|e| error_sqlite(&e, "leyendo resultado de foreign_key_check"))?
            .is_some()
        {
            return Err(MambaError::BaseDeDatos {
                detalle: "integridad de claves foráneas comprometida tras la migración".to_owned(),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection as SqliteConnection;
    use tempfile::tempdir;

    fn abrir_sqlite_crudo(ruta: &Path) -> Result<SqliteConnection, MambaError> {
        SqliteConnection::open(ruta).map_err(|e| error_sqlite(&e, "abriendo SQLite de prueba"))
    }

    #[test]
    fn db_nueva_tiene_user_version_wal_fk_y_checksums() -> Result<(), MambaError> {
        let dir = tempdir().map_err(|e| MambaError::Io {
            contexto: "creando directorio temporal".to_owned(),
            source: e,
        })?;
        let ruta = dir.path().join("mamba.db");
        let db = Database::abrir(&ruta)?;

        assert_eq!(db.user_version()?, 3);
        assert_eq!(db.journal_mode()?.to_ascii_lowercase(), "wal");
        assert!(db.foreign_keys_activas()?);
        let sync: i64 = db
            .conexion()
            .query_row("PRAGMA synchronous;", [], |row| row.get(0))
            .map_err(|e| error_sqlite(&e, "consultando synchronous"))?;
        assert_eq!(sync, 2, "synchronous = FULL");
        let limite: i64 = db
            .conexion()
            .query_row("PRAGMA journal_size_limit;", [], |row| row.get(0))
            .map_err(|e| error_sqlite(&e, "consultando journal_size_limit"))?;
        assert_eq!(limite, JOURNAL_SIZE_LIMIT);

        let checksums_aplicados: Vec<(i64, String)> = db
            .conexion()
            .prepare("SELECT version, checksum FROM schema_migrations ORDER BY version ASC")
            .map_err(|e| error_sqlite(&e, "consultando migraciones"))?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(|e| error_sqlite(&e, "iterando migraciones"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| error_sqlite(&e, "leyendo migraciones"))?;
        assert_eq!(checksums_aplicados.len(), 3);
        for (version, checksum) in &checksums_aplicados {
            let esperado = checksum_sql(migraciones()[(*version - 1) as usize].2);
            assert_eq!(checksum, &esperado);
        }

        let norm: String = db
            .conexion()
            .query_row("SELECT norm_busqueda('CANCIÓN ñ Ü')", [], |row| {
                row.get(0)
            })
            .map_err(|e| error_sqlite(&e, "ejecutando norm_busqueda"))?;
        assert_eq!(norm, "cancion n u");

        let columnas = Database::columnas_de(db.conexion(), "clips")?;
        assert!(columnas.iter().any(|c| c == "parent_clip_id"));
        assert!(columnas.iter().any(|c| c == "updated_at"));
        let tabla_muerta: i64 = db
            .conexion()
            .query_row(
                "SELECT COUNT(1) FROM sqlite_master WHERE type = 'table' AND name = 'audio_track_configs'",
                [],
                |row| row.get(0),
            )
            .map_err(|e| error_sqlite(&e, "verificando eliminación de tabla muerta"))?;
        assert_eq!(tabla_muerta, 0);

        db.cerrar()?;
        Ok(())
    }

    #[test]
    fn migra_desde_001_con_datos_a_003_conservando_filas_y_fks() -> Result<(), MambaError> {
        let dir = tempdir().map_err(|e| MambaError::Io {
            contexto: "creando directorio temporal".to_owned(),
            source: e,
        })?;
        let ruta = dir.path().join("mamba.db");

        let conn = abrir_sqlite_crudo(&ruta)?;
        conn.execute_batch(MIGRACION_001_INICIAL)
            .map_err(|e| error_sqlite(&e, "aplicando 001 de prueba"))?;
        conn.execute(
            "INSERT INTO clips (game_name, file_path, capture_kind, duration_ms, size_bytes)
             VALUES ('FiveM', 'D:\\Clips\\viejo.mp4', 'replay', 1200, 42)",
            [],
        )
        .map_err(|e| error_sqlite(&e, "insertando clip legacy"))?;
        conn.execute(
            "INSERT INTO bookmarks (clip_id, timestamp_ms, label) VALUES (1, 300, 'Momento')",
            [],
        )
        .map_err(|e| error_sqlite(&e, "insertando bookmark legacy"))?;
        conn.execute_batch("PRAGMA user_version = 1;")
            .map_err(|e| error_sqlite(&e, "fijando user_version 1"))?;
        // Tabla de control sin `checksum` (formato previo a esta remediación).
        conn.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL,
                applied_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')));
             INSERT INTO schema_migrations (version, name) VALUES (1, '001_inicial');",
        )
        .map_err(|e| error_sqlite(&e, "creando schema_migrations legacy"))?;
        conn.close()
            .map_err(|(_conn, e)| error_sqlite(&e, "cerrando SQLite legacy"))?;

        let db = Database::abrir(&ruta)?;
        assert_eq!(db.user_version()?, 3);
        assert!(db.foreign_keys_activas()?);

        let (game, captura, bookmark): (String, String, String) = db
            .conexion()
            .query_row(
                "SELECT c.game_name, c.capture_kind, b.label
                 FROM clips c JOIN bookmarks b ON b.clip_id = c.id WHERE c.id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .map_err(|e| error_sqlite(&e, "verificando datos migrados"))?;
        assert_eq!(game, "FiveM");
        assert_eq!(captura, "replay");
        assert_eq!(bookmark, "Momento");

        // El nuevo CHECK admite export/stitch y el índice NOCASE bloquea duplicados.
        db.conexion()
            .execute(
                "INSERT INTO clips (game_name, file_path, capture_kind, duration_ms, size_bytes, audio_tracks_count)
                 VALUES ('FiveM', 'D:\\Clips\\export.mp4', 'export', 1000, 10, 0)",
                [],
            )
            .map_err(|e| error_sqlite(&e, "insertando clip export"))?;
        assert!(
            db.conexion()
                .execute(
                    "INSERT INTO clips (game_name, file_path, capture_kind, duration_ms, size_bytes)
                     VALUES ('FiveM', 'd:\\clips\\EXPORT.mp4', 'replay', 1000, 10)",
                    [],
                )
                .is_err()
        );
        let fk_lista: Vec<String> = db
            .conexion()
            .prepare("PRAGMA foreign_key_list(clips);")
            .map_err(|e| error_sqlite(&e, "consultando FKs de clips"))?
            .query_map([], |row| row.get::<_, String>(2))
            .map_err(|e| error_sqlite(&e, "leyendo FKs de clips"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| error_sqlite(&e, "iterando FKs de clips"))?;
        assert!(
            fk_lista.iter().any(|t| t == "clips"),
            "FK self-referencial de parent_clip_id"
        );
        assert!(fk_lista.iter().any(|t| t == "game_profiles"));

        db.cerrar()?;
        let db = Database::abrir(&ruta)?;
        assert_eq!(db.user_version()?, 3);
        assert_eq!(
            db.conexion()
                .query_row("SELECT COUNT(1) FROM clips", [], |row| row.get::<_, i64>(0))
                .map_err(|e| error_sqlite(&e, "contando clips tras reapertura"))?,
            2
        );
        db.cerrar()?;
        Ok(())
    }

    #[test]
    fn reapertura_idempotente_y_checksum_alterado_detectado() -> Result<(), MambaError> {
        let dir = tempdir().map_err(|e| MambaError::Io {
            contexto: "creando directorio temporal".to_owned(),
            source: e,
        })?;
        let ruta = dir.path().join("mamba.db");
        let db = Database::abrir(&ruta)?;
        db.cerrar()?;
        let db = Database::abrir(&ruta)?;
        assert_eq!(db.user_version()?, 3);
        assert_eq!(
            db.conexion()
                .query_row("SELECT COUNT(1) FROM schema_migrations", [], |row| row
                    .get::<_, i64>(0))
                .map_err(|e| error_sqlite(&e, "contando migraciones"))?,
            3
        );
        db.cerrar()?;

        let conn = abrir_sqlite_crudo(&ruta)?;
        conn.execute(
            "UPDATE schema_migrations SET checksum = 'no_coincide' WHERE version = 2",
            [],
        )
        .map_err(|e| error_sqlite(&e, "alterando checksum de prueba"))?;
        conn.close()
            .map_err(|(_conn, e)| error_sqlite(&e, "cerrando SQLite alterado"))?;

        let error = Database::abrir(&ruta).err();
        assert!(error.is_some_and(|e| e.to_string().contains("checksum divergente")));
        Ok(())
    }

    #[test]
    fn rechaza_base_con_user_version_futura() -> Result<(), MambaError> {
        let dir = tempdir().map_err(|e| MambaError::Io {
            contexto: "creando directorio temporal".to_owned(),
            source: e,
        })?;
        let ruta = dir.path().join("mamba.db");
        let conn = abrir_sqlite_crudo(&ruta)?;
        conn.execute_batch(&format!(
            "{} PRAGMA user_version = {};",
            MIGRACION_001_INICIAL,
            VERSION_ACTUAL + 10
        ))
        .map_err(|e| error_sqlite(&e, "preparando DB de versión futura"))?;
        conn.close()
            .map_err(|(_conn, e)| error_sqlite(&e, "cerrando DB de versión futura"))?;

        let resultado = Database::abrir(&ruta);
        assert!(matches!(
            resultado,
            Err(MambaError::EsquemaIncompatible { .. })
        ));
        Ok(())
    }

    #[test]
    fn checkpoint_wal_y_cierre_preservan_datos() -> Result<(), MambaError> {
        let dir = tempdir().map_err(|e| MambaError::Io {
            contexto: "creando directorio temporal".to_owned(),
            source: e,
        })?;
        let ruta = dir.path().join("mamba.db");
        let db = Database::abrir(&ruta)?;
        db.conexion()
            .execute(
                "INSERT INTO game_profiles (name, exe_pattern) VALUES ('FiveM', 'FiveM.exe')",
                [],
            )
            .map_err(|e| error_sqlite(&e, "insertando perfil para prueba WAL"))?;

        let wal = ruta.with_extension("db-wal");
        assert!(wal.exists());
        db.checkpoint_wal()?;
        let tamano_wal = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
        assert_eq!(tamano_wal, 0, "TRUNCATE debe vaciar el WAL");
        db.cerrar()?;

        let db = Database::abrir(&ruta)?;
        assert_eq!(
            db.conexion()
                .query_row("SELECT name FROM game_profiles", [], |row| row
                    .get::<_, String>(0))
                .map_err(|e| error_sqlite(&e, "leyendo perfil tras reapertura"))?,
            "FiveM"
        );
        db.cerrar()?;
        Ok(())
    }
}
