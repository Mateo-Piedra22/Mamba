//! Repositorios parametrizados (Repository Pattern) sobre SQLite WAL.
//!
//! Toda consulta SQL se centraliza aquí usando parámetros enlazados (`?1`, `?2`, ...).

use mamba_common::error::MambaError;
use mamba_common::ipc::{
    BookmarkItem, ClipMeta, FivemAudioMode, GameProfileItem, ListClipsParams, SaveProfileParams,
    StorageUsageSummary,
};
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
    /// Ancho del video en píxeles.
    pub width: u32,
    /// Alto del video en píxeles.
    pub height: u32,
    /// Cuadros por segundo.
    pub fps: u32,
    /// Codec de video (`"h264"`, `"hevc"`, `"av1"`).
    pub codec: &'a str,
    /// Ruta opcional del thumbnail generado en caché local.
    pub thumbnail_path: Option<&'a str>,
    /// Cantidad de pistas de audio embebidas (`1..=6`).
    pub audio_tracks_count: u8,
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

impl From<BookmarkMeta> for BookmarkItem {
    fn from(value: BookmarkMeta) -> Self {
        Self {
            id: value.id,
            clip_id: value.clip_id,
            timestamp_ms: value.timestamp_ms,
            label: value.label,
        }
    }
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

impl From<GameProfileRow> for GameProfileItem {
    fn from(row: GameProfileRow) -> Self {
        let fivem_mode = if row.fivem_mode == "unified" {
            FivemAudioMode::Unified
        } else {
            FivemAudioMode::ProSplit
        };
        Self {
            id: row.id,
            name: row.name,
            exe_pattern: row.exe_pattern,
            video_codec: row.video_codec,
            cqp_level: row.cqp_level,
            fivem_mode,
            replay_duration_secs: row.replay_duration_secs,
        }
    }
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

    /// Crea o actualiza un perfil de juego desde Studio UI.
    pub fn upsert(&self, params_in: &SaveProfileParams) -> Result<GameProfileRow, MambaError> {
        let nombre = params_in.name.trim();
        let patron = params_in.exe_pattern.trim();
        if nombre.is_empty() || patron.is_empty() {
            return Err(MambaError::Validacion {
                campo: "profile".to_owned(),
                detalle: "nombre y patrón de ejecutable son obligatorios para el perfil".to_owned(),
            });
        }
        let codec = match params_in.video_codec.as_str() {
            "hevc" => "hevc",
            "av1" => "av1",
            _ => "h264",
        };
        let fivem_mode = match params_in.fivem_mode {
            FivemAudioMode::Unified => "unified",
            FivemAudioMode::ProSplit => "pro_split",
        };
        let cqp = params_in.cqp_level.clamp(14, 32);
        let replay_secs = params_in.replay_duration_secs.clamp(15, 900);

        let target_id = if let Some(existing_id) = params_in.id {
            let updated = self
                .conn
                .execute(
                    "UPDATE game_profiles
                     SET name = ?1, exe_pattern = ?2, video_codec = ?3,
                         cqp_level = ?4, fivem_mode = ?5, replay_duration_secs = ?6
                     WHERE id = ?7",
                    params![
                        nombre,
                        patron,
                        codec,
                        i64::from(cqp),
                        fivem_mode,
                        i64::from(replay_secs),
                        existing_id,
                    ],
                )
                .map_err(|e| MambaError::BaseDeDatos {
                    detalle: format!("error actualizando perfil {existing_id}: {e}"),
                })?;
            if updated == 0 {
                return Err(MambaError::Validacion {
                    campo: "id".to_owned(),
                    detalle: format!("no existe el perfil con id {existing_id}"),
                });
            }
            existing_id
        } else {
            self.crear(&NuevoPerfilJuego {
                name: nombre,
                exe_pattern: patron,
                video_codec: codec,
                cqp_level: cqp,
                fivem_mode,
                replay_duration_secs: replay_secs,
            })?
        };

        Ok(GameProfileRow {
            id: target_id,
            name: nombre.to_owned(),
            exe_pattern: patron.to_owned(),
            video_codec: codec.to_owned(),
            cqp_level: cqp,
            fivem_mode: fivem_mode.to_owned(),
            replay_duration_secs: replay_secs,
        })
    }

    /// Elimina un perfil por identificador.
    pub fn eliminar(&self, id: i64) -> Result<(), MambaError> {
        self.conn
            .execute("DELETE FROM game_profiles WHERE id = ?1", [id])
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error eliminando perfil {id}: {e}"),
            })?;
        Ok(())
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

    /// Inserta un clip con sus metadatos completos de Studio y devuelve su identificador.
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
                    (profile_id, game_name, file_path, capture_kind, duration_ms, size_bytes,
                     width, height, fps, codec, thumbnail_path, audio_tracks_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    clip.profile_id,
                    clip.game_name,
                    clip.file_path,
                    clip.capture_kind,
                    duration_i64,
                    size_i64,
                    i64::from(clip.width.max(1)),
                    i64::from(clip.height.max(1)),
                    i64::from(clip.fps.max(1)),
                    clip.codec,
                    clip.thumbnail_path,
                    i64::from(clip.audio_tracks_count.clamp(1, 6)),
                ],
            )
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error insertando clip '{}': {e}", clip.file_path),
            })?;

        Ok(self.conn.last_insert_rowid())
    }

    /// Actualiza la ruta del thumbnail en disco para un clip ya indexado.
    pub fn actualizar_thumbnail(&self, clip_id: i64, thumb_path: &str) -> Result<(), MambaError> {
        self.conn
            .execute(
                "UPDATE clips SET thumbnail_path = ?1 WHERE id = ?2",
                params![thumb_path, clip_id],
            )
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error actualizando thumbnail de clip {clip_id}: {e}"),
            })?;
        Ok(())
    }

    /// Alterna el estado Favorito / Protegido contra Auto-Prune.
    pub fn alternar_favorito(&self, clip_id: i64) -> Result<Option<ClipMeta>, MambaError> {
        let updated = self
            .conn
            .execute(
                "UPDATE clips SET is_favorite = CASE WHEN is_favorite = 1 THEN 0 ELSE 1 END WHERE id = ?1",
                [clip_id],
            )
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error alternando favorito de clip {clip_id}: {e}"),
            })?;
        if updated == 0 {
            return Ok(None);
        }
        self.obtener_por_id(clip_id)
    }

    /// Elimina un clip de SQLite (los bookmarks asociados caen por `ON DELETE CASCADE`).
    pub fn eliminar(&self, clip_id: i64) -> Result<bool, MambaError> {
        let deleted = self
            .conn
            .execute("DELETE FROM clips WHERE id = ?1", [clip_id])
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error eliminando clip {clip_id}: {e}"),
            })?;
        Ok(deleted > 0)
    }

    /// Lista clips con filtros rápidos, búsqueda, ordenamiento y paginación.
    pub fn listar_filtrado(
        &self,
        filtro: &ListClipsParams,
    ) -> Result<(Vec<ClipMeta>, u32), MambaError> {
        let limit = filtro.limit.unwrap_or(100).min(500);
        let offset = filtro.offset.unwrap_or(0);

        let mut clauses: Vec<&str> = Vec::new();
        let mut owned_params: Vec<String> = Vec::new();

        match filtro.filter.as_deref().unwrap_or("all") {
            "fivem" => clauses.push("LOWER(c.game_name) LIKE '%fivem%'"),
            "other" => clauses.push("LOWER(c.game_name) NOT LIKE '%fivem%'"),
            "favorites" => clauses.push("c.is_favorite = 1"),
            "replay" => clauses.push("c.capture_kind = 'replay'"),
            "recording" => clauses.push("c.capture_kind = 'recording'"),
            _ => {}
        }

        if let Some(game) = filtro
            .game
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            owned_params.push(game.to_owned());
            clauses.push("c.game_name = ?");
        }

        if let Some(search) = filtro
            .search
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let pattern = format!("%{}%", search.to_lowercase());
            owned_params.push(pattern.clone());
            owned_params.push(pattern);
            clauses.push("(LOWER(c.game_name) LIKE ? OR LOWER(c.file_path) LIKE ?)");
        }

        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };

        let order_sql = match filtro.sort.as_deref().unwrap_or("newest") {
            "oldest" => "ORDER BY c.created_at ASC, c.id ASC",
            "largest" => "ORDER BY c.size_bytes DESC, c.id DESC",
            "longest" => "ORDER BY c.duration_ms DESC, c.id DESC",
            _ => "ORDER BY c.created_at DESC, c.id DESC",
        };

        let count_sql = format!("SELECT COUNT(1) FROM clips c {where_sql}");
        let total_i64: i64 = self
            .conn
            .query_row(
                &count_sql,
                rusqlite::params_from_iter(owned_params.iter()),
                |row| row.get(0),
            )
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error contando clips filtrados: {e}"),
            })?;

        let select_sql = format!(
            "SELECT c.id, c.profile_id, c.game_name, c.file_path, c.capture_kind,
                    c.duration_ms, c.size_bytes, c.is_favorite, c.created_at,
                    c.width, c.height, c.fps, c.codec, c.thumbnail_path, c.audio_tracks_count,
                    (SELECT COUNT(1) FROM bookmarks b WHERE b.clip_id = c.id) AS bm_count
             FROM clips c
             {where_sql}
             {order_sql}
             LIMIT ? OFFSET ?"
        );

        let mut sql_values: Vec<rusqlite::types::Value> = owned_params
            .into_iter()
            .map(rusqlite::types::Value::Text)
            .collect();
        sql_values.push(rusqlite::types::Value::Integer(i64::from(limit)));
        sql_values.push(rusqlite::types::Value::Integer(i64::from(offset)));

        let mut stmt = self
            .conn
            .prepare(&select_sql)
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error preparando listado filtrado de clips: {e}"),
            })?;

        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(sql_values.iter()),
                mapear_clip_row,
            )
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error ejecutando listado filtrado de clips: {e}"),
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

    /// Lista los clips más recientes con límite y desplazamiento.
    pub fn listar(&self, limit: u32, offset: u32) -> Result<(Vec<ClipMeta>, u32), MambaError> {
        self.listar_filtrado(&ListClipsParams {
            limit: Some(limit),
            offset: Some(offset),
            ..ListClipsParams::default()
        })
    }

    /// Consulta un clip por su identificador único.
    pub fn obtener_por_id(&self, clip_id: i64) -> Result<Option<ClipMeta>, MambaError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT c.id, c.profile_id, c.game_name, c.file_path, c.capture_kind,
                        c.duration_ms, c.size_bytes, c.is_favorite, c.created_at,
                        c.width, c.height, c.fps, c.codec, c.thumbnail_path, c.audio_tracks_count,
                        (SELECT COUNT(1) FROM bookmarks b WHERE b.clip_id = c.id) AS bm_count
                 FROM clips c
                 WHERE c.id = ?1",
            )
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error preparando búsqueda de clip {clip_id}: {e}"),
            })?;

        let mut rows =
            stmt.query_map([clip_id], mapear_clip_row)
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

    /// Lista los nombres de juegos distintos presentes en la biblioteca.
    pub fn listar_juegos_distintos(&self) -> Result<Vec<String>, MambaError> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT game_name FROM clips ORDER BY game_name ASC")
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error consultando juegos distintos: {e}"),
            })?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error iterando juegos distintos: {e}"),
            })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error leyendo nombre de juego: {e}"),
            })?);
        }
        Ok(out)
    }

    /// Calcula el resumen actual de uso de disco y cuota de Auto-Prune.
    pub fn resumen_almacenamiento(
        &self,
        recordings_dir: &str,
        max_quota_gb: u32,
    ) -> Result<StorageUsageSummary, MambaError> {
        let (used_i64, total_i64, protected_i64): (i64, i64, i64) = self
            .conn
            .query_row(
                "SELECT COALESCE(SUM(size_bytes), 0), COUNT(1),
                        COALESCE(SUM(CASE WHEN is_favorite = 1 THEN 1 ELSE 0 END), 0)
                 FROM clips",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error calculando cuota de almacenamiento: {e}"),
            })?;

        let quota_bytes = u64::from(max_quota_gb).saturating_mul(1_000_000_000);
        Ok(StorageUsageSummary {
            recordings_dir: recordings_dir.to_owned(),
            used_bytes: u64::try_from(used_i64).unwrap_or(0),
            quota_bytes,
            total_clips: u32::try_from(total_i64).unwrap_or(u32::MAX),
            protected_clips: u32::try_from(protected_i64).unwrap_or(u32::MAX),
        })
    }

    /// Devuelve todos los clips NO favoritos ordenados del más antiguo al más reciente,
    /// indicando si superan `max_age_days` para el gestor Auto-Prune.
    pub fn listar_candidatos_prune(
        &self,
        max_age_days: u32,
    ) -> Result<Vec<(ClipMeta, bool)>, MambaError> {
        let age_modifier = format!("-{max_age_days} days");
        let check_age = max_age_days > 0;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT c.id, c.profile_id, c.game_name, c.file_path, c.capture_kind,
                        c.duration_ms, c.size_bytes, c.is_favorite, c.created_at,
                        c.width, c.height, c.fps, c.codec, c.thumbnail_path, c.audio_tracks_count,
                        (SELECT COUNT(1) FROM bookmarks b WHERE b.clip_id = c.id) AS bm_count,
                        CASE WHEN ?1 = 1 AND c.created_at < strftime('%Y-%m-%dT%H:%M:%SZ', 'now', ?2)
                             THEN 1 ELSE 0 END AS expired
                 FROM clips c
                 WHERE c.is_favorite = 0
                 ORDER BY c.created_at ASC, c.id ASC",
            )
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error consultando candidatos Auto-Prune: {e}"),
            })?;

        let rows = stmt
            .query_map(params![i64::from(check_age), age_modifier], |row| {
                let meta = mapear_clip_row(row)?;
                let expired: i64 = row.get(16)?;
                Ok((meta, expired == 1))
            })
            .map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error ejecutando candidatos Auto-Prune: {e}"),
            })?;

        let mut out = Vec::new();
        for item in rows {
            out.push(item.map_err(|e| MambaError::BaseDeDatos {
                detalle: format!("error leyendo candidato Auto-Prune: {e}"),
            })?);
        }
        Ok(out)
    }
}

fn mapear_clip_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ClipMeta> {
    let dur: i64 = row.get(5)?;
    let size: i64 = row.get(6)?;
    let fav: i64 = row.get(7)?;
    let w: i64 = row.get(9)?;
    let h: i64 = row.get(10)?;
    let fps: i64 = row.get(11)?;
    let tracks: i64 = row.get(14)?;
    let bm_count: i64 = row.get(15)?;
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
        width: u32::try_from(w.max(1)).unwrap_or(1920),
        height: u32::try_from(h.max(1)).unwrap_or(1080),
        fps: u32::try_from(fps.max(1)).unwrap_or(60),
        codec: row.get(12)?,
        thumbnail_path: row.get(13)?,
        thumbnail_data_url: None,
        bookmark_count: u32::try_from(bm_count.max(0)).unwrap_or(0),
        audio_tracks_count: u8::try_from(tracks.clamp(1, 6)).unwrap_or(1),
    })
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
    fn repositorios_respetan_fks_filtros_y_favoritos() -> Result<(), MambaError> {
        let db = Database::abrir_en_memoria()?;
        let profiles = ProfileRepository::new(db.conexion());
        let clips = ClipRepository::new(db.conexion());
        let bookmarks = BookmarkRepository::new(db.conexion());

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
            width: 1920,
            height: 1080,
            fps: 60,
            codec: "h264",
            thumbnail_path: None,
            audio_tracks_count: 4,
        })?;

        let bm_id = bookmarks.agregar(clip_id, Milliseconds(45_200), "Persecución")?;
        assert!(bm_id > 0);

        let (lista, total) = clips.listar(10, 0)?;
        assert_eq!(total, 1);
        assert_eq!(lista[0].game_name, "FiveM");
        assert_eq!(lista[0].bookmark_count, 1);
        assert_eq!(lista[0].audio_tracks_count, 4);

        let toggled = clips.alternar_favorito(clip_id)?;
        assert_eq!(toggled.map(|c| c.is_favorite), Some(true));

        let (favs, fav_total) = clips.listar_filtrado(&ListClipsParams {
            filter: Some("favorites".to_owned()),
            ..ListClipsParams::default()
        })?;
        assert_eq!(fav_total, 1);
        assert_eq!(favs.len(), 1);

        let bms = bookmarks.listar_por_clip(clip_id)?;
        assert_eq!(bms.len(), 1);
        assert_eq!(bms[0].label, "Persecución");

        Ok(())
    }
}
