//! Repositorios parametrizados (Repository Pattern) sobre SQLite WAL.
//!
//! Toda consulta SQL se centraliza aquí usando parámetros enlazados (`?1`, `?2`, ...).

use mamba_common::error::MambaError;
use mamba_common::ipc::ClipMeta;
use mamba_common::types::Milliseconds;
use rusqlite::{Connection, params};

/// Datos de entrada para crear un nuevo perfil de juego.
#[derive(Debug, Clone)]
pub struct NuevoPerfilJuego<'a> {
    /// Nombre visible del perfil (ej. `FiveM RP`).
    pub name: &'a str,
    /// Patrón del ejecutable asociado.
    pub exe_pattern: &'a str,
    /// Codec preferido (`h264`, `hevc`, `av1`).
    pub video_codec: &'a str,
    /// Nivel CQP objetivo.
    pub cqp_level: u8,
    /// Modo de audio de FiveM (`unified` o `pro_split`).
    pub fivem_mode: &'a str,
    /// Duración de Instant Replay en segundos.
    pub replay_duration_secs: u32,
}

/// Datos de entrada para indexar un clip recién guardado.
#[derive(Debug, Clone)]
pub struct NuevoClip<'a> {
    /// Perfil asociado (opcional).
    pub profile_id: Option<i64>,
    /// Nombre del juego detectado.
    pub game_name: &'a str,
    /// Ruta absoluta al archivo `.mp4` / `.mkv`.
    pub file_path: &'a str,
    /// Tipo de captura (`replay` o `recording`).
    pub capture_kind: &'a str,
    /// Duración exacta en milisegundos.
    pub duration_ms: Milliseconds,
    /// Tamaño en bytes.
    pub size_bytes: u64,
}

/// Marcador temporal dentro de un clip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookmarkMeta {
    /// Identificador en SQLite.
    pub id: i64,
    /// Clip al que pertenece.
    pub clip_id: i64,
    /// Instante exacto en milisegundos desde el inicio del clip.
    pub timestamp_ms: Milliseconds,
    /// Etiqueta descriptiva en español.
    pub label: String,
}

/// Registro completo de perfil por juego leído desde SQLite (`game_profiles`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameProfileRow {
    /// Identificador único en SQLite.
    pub id: i64,
    /// Nombre visible del perfil.
    pub name: String,
    /// Patrón de ejecutable (`FiveM_*GTAProcess.exe`, etc.).
    pub exe_pattern: String,
    /// Codec preferido (`h264`, `hevc`, `av1`).
    pub video_codec: String,
    /// Nivel CQP objetivo.
    pub cqp_level: u8,
    /// Modo de audio FiveM (`unified` o `pro_split`).
    pub fivem_mode: String,
    /// Duración de Instant Replay en segundos.
    pub replay_duration_secs: u32,
}

/// Repositorio de perfiles por juego (`game_profiles`).
pub struct ProfileRepository<'a> {
    conn: &'a Connection,
}

impl<'a> ProfileRepository<'a> {
    /// Crea un repositorio sobre la conexión dada.
    #[must_use]
    pub const fn new(conn: &'a Connection) -> Self {
        Self { conn }
    }

    /// Inserta un perfil de juego y devuelve su `id`.
    pub fn crear(&self, perfil: &NuevoPerfilJuego<'_>) -> Result<i64, MambaError> {
        self.conn
            .execute(
                "INSERT INTO game_profiles
                    (name, exe_pattern, video_codec, cqp_level, fivem_mode, replay_duration_secs)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    perfil.name,
                    perfil.exe_pattern,
                    perfil.video_codec,
                    i64::from(perfil.cqp_level),
                    perfil.fivem_mode,
                    i64::from(perfil.replay_duration_secs),
                ],
            )
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error insertando perfil '{}': {e}", perfil.name),
            })?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Garantiza que exista el perfil prioritario de FiveM en SQLite si la tabla está vacía.
    pub fn asegurar_perfil_fivem_predeterminado(&self) -> Result<(), MambaError> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(1) FROM game_profiles", [], |row| row.get(0))
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error consultando cantidad de perfiles: {e}"),
            })?;
        if count == 0 {
            let _ = self.crear(&NuevoPerfilJuego {
                name: "FiveM",
                exe_pattern: "FiveM_*GTAProcess.exe",
                video_codec: "h264",
                cqp_level: 20,
                fivem_mode: "pro_split",
                replay_duration_secs: 120,
            })?;
        }
        Ok(())
    }

    /// Lista todos los perfiles de juego persistidos en SQLite.
    pub fn listar_todos(&self) -> Result<Vec<GameProfileRow>, MambaError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, name, exe_pattern, video_codec, cqp_level, fivem_mode, replay_duration_secs
                 FROM game_profiles
                 ORDER BY id ASC",
            )
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error preparando consulta de perfiles: {e}"),
            })?;

        let rows = stmt
            .query_map([], |row| {
                let cqp: i64 = row.get(4)?;
                let replay_secs: i64 = row.get(6)?;
                Ok(GameProfileRow {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    exe_pattern: row.get(2)?,
                    video_codec: row.get(3)?,
                    cqp_level: u8::try_from(cqp.clamp(14, 32)).unwrap_or(20),
                    fivem_mode: row.get(5)?,
                    replay_duration_secs: u32::try_from(replay_secs.clamp(15, 900)).unwrap_or(120),
                })
            })
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error ejecutando consulta de perfiles: {e}"),
            })?;

        let mut list = Vec::new();
        for item in rows {
            list.push(item.map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error leyendo fila de perfil: {e}"),
            })?);
        }
        Ok(list)
    }
}

/// Repositorio de clips indexados (`clips`).
pub struct ClipRepository<'a> {
    conn: &'a Connection,
}

impl<'a> ClipRepository<'a> {
    /// Crea un repositorio sobre la conexión dada.
    #[must_use]
    pub const fn new(conn: &'a Connection) -> Self {
        Self { conn }
    }

    /// Inserta un clip y devuelve su identificador.
    pub fn insertar(&self, clip: &NuevoClip<'_>) -> Result<i64, MambaError> {
        let duration_i64 =
            i64::try_from(clip.duration_ms.raw()).map_err(|_| MambaError::Validacion {
                campo: "duration_ms".to_owned(),
                detalle: "la duración excede el límite entero SQLite".to_owned(),
            })?;
        let size_i64 = i64::try_from(clip.size_bytes).map_err(|_| MambaError::Validacion {
            campo: "size_bytes".to_owned(),
            detalle: "el tamaño del archivo excede el límite entero SQLite".to_owned(),
        })?;

        self.conn
            .execute(
                "INSERT INTO clips
                    (profile_id, game_name, file_path, capture_kind, duration_ms, size_bytes)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    clip.profile_id,
                    clip.game_name,
                    clip.file_path,
                    clip.capture_kind,
                    duration_i64,
                    size_i64,
                ],
            )
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error insertando clip '{}': {e}", clip.file_path),
            })?;

        Ok(self.conn.last_insert_rowid())
    }

    /// Lista los clips más recientes con límite y desplazamiento.
    pub fn listar(&self, limit: u32, offset: u32) -> Result<(Vec<ClipMeta>, u32), MambaError> {
        let total_i64: i64 = self
            .conn
            .query_row("SELECT COUNT(1) FROM clips", [], |row| row.get(0))
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error contando clips: {e}"),
            })?;

        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, profile_id, game_name, file_path, capture_kind,
                        duration_ms, size_bytes, is_favorite, created_at
                 FROM clips
                 ORDER BY created_at DESC, id DESC
                 LIMIT ?1 OFFSET ?2",
            )
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error preparando consulta de clips: {e}"),
            })?;

        let rows = stmt
            .query_map(params![i64::from(limit), i64::from(offset)], |row| {
                let dur: i64 = row.get(5)?;
                let size: i64 = row.get(6)?;
                let fav: i64 = row.get(7)?;
                Ok(ClipMeta {
                    id: row.get(0)?,
                    profile_id: row.get(1)?,
                    game_name: row.get(2)?,
                    file_path: row.get(3)?,
                    capture_kind: row.get(4)?,
                    duration_ms: Milliseconds(u64::try_from(dur).unwrap_or(0)),
                    size_bytes: u64::try_from(size).unwrap_or(0),
                    is_favorite: fav == 1,
                    created_at: row.get(8)?,
                })
            })
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error ejecutando listado de clips: {e}"),
            })?;

        let mut items = Vec::new();
        for item in rows {
            items.push(item.map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error leyendo fila de clip: {e}"),
            })?);
        }

        let total = u32::try_from(total_i64).unwrap_or(u32::MAX);
        Ok((items, total))
    }

    /// Consulta un clip por su identificador único.
    pub fn obtener_por_id(&self, clip_id: i64) -> Result<Option<ClipMeta>, MambaError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, profile_id, game_name, file_path, capture_kind,
                        duration_ms, size_bytes, is_favorite, created_at
                 FROM clips
                 WHERE id = ?1",
            )
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error preparando búsqueda de clip {clip_id}: {e}"),
            })?;

        let mut rows = stmt
            .query_map([clip_id], |row| {
                let dur: i64 = row.get(5)?;
                let size: i64 = row.get(6)?;
                let fav: i64 = row.get(7)?;
                Ok(ClipMeta {
                    id: row.get(0)?,
                    profile_id: row.get(1)?,
                    game_name: row.get(2)?,
                    file_path: row.get(3)?,
                    capture_kind: row.get(4)?,
                    duration_ms: Milliseconds(u64::try_from(dur).unwrap_or(0)),
                    size_bytes: u64::try_from(size).unwrap_or(0),
                    is_favorite: fav == 1,
                    created_at: row.get(8)?,
                })
            })
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error ejecutando búsqueda de clip {clip_id}: {e}"),
            })?;

        match rows.next() {
            Some(Ok(clip)) => Ok(Some(clip)),
            Some(Err(e)) => Err(MambaError::BaseDeDatos {
                detalle: format!("error leyendo clip {clip_id}: {e}"),
            }),
            None => Ok(None),
        }
    }

    /// Comprueba si una ruta de archivo ya se encuentra indexada en la tabla `clips`.
    pub fn existe_por_ruta(&self, file_path: &str) -> Result<bool, MambaError> {
        let count: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(1) FROM clips WHERE file_path = ?1",
                [file_path],
                |row| row.get(0),
            )
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error verificando duplicado de clip '{file_path}': {e}"),
            })?;
        Ok(count > 0)
    }
}

/// Repositorio de marcadores temporales (`bookmarks`).
pub struct BookmarkRepository<'a> {
    conn: &'a Connection,
}

impl<'a> BookmarkRepository<'a> {
    /// Crea un repositorio sobre la conexión dada.
    #[must_use]
    pub const fn new(conn: &'a Connection) -> Self {
        Self { conn }
    }

    /// Agrega un marcador a un clip existente (protegido por FK `clip_id`).
    pub fn agregar(
        &self,
        clip_id: i64,
        timestamp_ms: Milliseconds,
        label: &str,
    ) -> Result<i64, MambaError> {
        let ts = i64::try_from(timestamp_ms.raw()).map_err(|_| MambaError::Validacion {
            campo: "timestamp_ms".to_owned(),
            detalle: "timestamp fuera de rango SQLite".to_owned(),
        })?;

        self.conn
            .execute(
                "INSERT INTO bookmarks (clip_id, timestamp_ms, label) VALUES (?1, ?2, ?3)",
                params![clip_id, ts, label],
            )
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error insertando marcador en clip {clip_id}: {e}"),
            })?;

        Ok(self.conn.last_insert_rowid())
    }

    /// Lista los marcadores de un clip ordenados cronológicamente.
    pub fn listar_por_clip(&self, clip_id: i64) -> Result<Vec<BookmarkMeta>, MambaError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, clip_id, timestamp_ms, label
                 FROM bookmarks
                 WHERE clip_id = ?1
                 ORDER BY timestamp_ms ASC",
            )
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error preparando consulta de marcadores: {e}"),
            })?;

        let rows = stmt
            .query_map([clip_id], |row| {
                let ts: i64 = row.get(2)?;
                Ok(BookmarkMeta {
                    id: row.get(0)?,
                    clip_id: row.get(1)?,
                    timestamp_ms: Milliseconds(u64::try_from(ts).unwrap_or(0)),
                    label: row.get(3)?,
                })
            })
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error consultando marcadores: {e}"),
            })?;

        let mut lista = Vec::new();
        for item in rows {
            lista.push(item.map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error leyendo fila de marcador: {e}"),
            })?);
        }
        Ok(lista)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;

    #[test]
    fn repositorios_respetan_fks_e_indexan_clips_y_marcadores() -> Result<(), MambaError> {
        let db = Database::abrir_en_memoria()?;
        let profiles = ProfileRepository::new(db.conexion());
        let clips = ClipRepository::new(db.conexion());
        let bookmarks = BookmarkRepository::new(db.conexion());

        // FK inválida debe fallar porque foreign_keys = ON
        assert!(
            bookmarks
                .agregar(999, Milliseconds(1000), "Huérfano")
                .is_err()
        );

        let profile_id = profiles.crear(&NuevoPerfilJuego {
            name: "FiveM RP",
            exe_pattern: "FiveM_*GTAProcess.exe",
            video_codec: "h264",
            cqp_level: 20,
            fivem_mode: "pro_split",
            replay_duration_secs: 120,
        })?;

        let clip_id = clips.insertar(&NuevoClip {
            profile_id: Some(profile_id),
            game_name: "FiveM",
            file_path: r"D:\Clips\FiveM_2026.mp4",
            capture_kind: "replay",
            duration_ms: Milliseconds(120_000),
            size_bytes: 84_000_000,
        })?;

        let bm_id = bookmarks.agregar(clip_id, Milliseconds(45_200), "Persecución")?;
        assert!(bm_id > 0);

        let (lista, total) = clips.listar(10, 0)?;
        assert_eq!(total, 1);
        assert_eq!(lista.len(), 1);
        assert_eq!(lista[0].game_name, "FiveM");

        let bms = bookmarks.listar_por_clip(clip_id)?;
        assert_eq!(bms.len(), 1);
        assert_eq!(bms[0].label, "Persecución");

        Ok(())
    }
}
