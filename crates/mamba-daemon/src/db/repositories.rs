//! Repositorios parametrizados (Repository Pattern) sobre SQLite WAL.
//!
//! Toda consulta SQL se centraliza aquí usando parámetros enlazados (`?1`, `?2`, ...).
//! Las escrituras multi-paso se agrupan en `UnitOfWork` sobre `rusqlite::Transaction`.

use mamba_common::error::MambaError;
use mamba_common::ipc::{
    BookmarkItem, ClipMeta, FivemAudioMode, GameProfileItem, ListClipsParams, SaveProfileParams,
    StorageUsageSummary,
};
use mamba_common::types::Milliseconds;
use rusqlite::{Connection, params};

/// Construye un `MambaError::BaseDeDatos` conservando el detalle SQLite completo.
#[must_use]
pub fn error_sqlite(e: &rusqlite::Error, contexto: &str) -> MambaError {
    MambaError::BaseDeDatos {
        detalle: format!("{contexto}: {e}"),
    }
}

/// Normaliza texto para búsqueda insensible a mayúsculas y acentos.
///
/// Aplica minúsculas Unicode, transliteración explícita de vocales acentuadas y
/// signos latinos frecuentes (español/francés: `áéíóúüñçàèìòùâêîôûãõëïÿ`, más
/// `äåöøæœß`) y descarta marcas combinantes comunes (bloques U+0300..U+036F,
/// U+1AB0..U+1AFF, U+1DC0..U+1DFF, U+20D0..U+20FF y U+FE20..U+FE2F).
/// Alcance deliberado: sin dependencias externas ni normalización NFD completa
/// de alfabetos no latinos; la función SQLite `norm_busqueda` usa exactamente
/// esta misma implementación para mantener SSOT entre Rust y SQL.
#[must_use]
pub fn normalizar_busqueda(texto: &str) -> String {
    let mut salida = String::with_capacity(texto.len());
    for caracter in texto.to_lowercase().chars() {
        if es_marca_combinante(caracter) {
            continue;
        }
        if let Some(base) = base_latina(caracter) {
            salida.push_str(base);
        } else {
            salida.push(caracter);
        }
    }
    salida
}

fn es_marca_combinante(caracter: char) -> bool {
    let codigo = u32::from(caracter);
    matches!(
        codigo,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C5
            | 0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06DC
            | 0x06DF..=0x06E4
            | 0x06E7..=0x06E8
            | 0x06EA..=0x06ED
            | 0x0711
            | 0x0730..=0x074A
            | 0x07A6..=0x07B0
            | 0x07EB..=0x07F3
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE20..=0xFE2F
    )
}

fn base_latina(caracter: char) -> Option<&'static str> {
    match caracter {
        'á' | 'à' | 'â' | 'ã' | 'ä' | 'å' => Some("a"),
        'é' | 'è' | 'ê' | 'ë' => Some("e"),
        'í' | 'ì' | 'î' | 'ï' => Some("i"),
        'ó' | 'ò' | 'ô' | 'õ' | 'ö' | 'ø' => Some("o"),
        'ú' | 'ù' | 'û' | 'ü' => Some("u"),
        'ñ' => Some("n"),
        'ç' => Some("c"),
        'ÿ' => Some("y"),
        'æ' => Some("ae"),
        'œ' => Some("oe"),
        'ß' => Some("ss"),
        _ => None,
    }
}

/// Construye un patrón `LIKE` normalizado con `%` en los extremos y escapa `\`, `%` y `_`.
#[must_use]
pub fn patron_like(texto: &str) -> String {
    let mut patron = String::with_capacity(texto.len() + 2);
    patron.push('%');
    for caracter in normalizar_busqueda(texto).chars() {
        if matches!(caracter, '\\' | '%' | '_') {
            patron.push('\\');
        }
        patron.push(caracter);
    }
    patron.push('%');
    patron
}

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
    /// Clip original del que deriva este `export` o `stitch` (opcional, FK `ON DELETE SET NULL`).
    pub parent_clip_id: Option<i64>,
    /// Nombre del juego detectado.
    pub game_name: &'a str,
    /// Ruta absoluta al archivo `.mp4` / `.mkv`.
    pub file_path: &'a str,
    /// Tipo de captura (`replay`, `recording`, `export` o `stitch`).
    pub capture_kind: &'a str,
    /// Duración exacta en milisegundos.
    pub duration_ms: Milliseconds,
    /// Tamaño en bytes.
    pub size_bytes: u64,
    /// Ancho del video en píxeles (>= 1).
    pub width: u32,
    /// Alto del video en píxeles (>= 1).
    pub height: u32,
    /// Cuadros por segundo (>= 1).
    pub fps: u32,
    /// Codec de video (`"h264"`, `"hevc"`, `"av1"`; 1..=16 caracteres).
    pub codec: &'a str,
    /// Ruta opcional del thumbnail generado en caché local.
    pub thumbnail_path: Option<&'a str>,
    /// Cantidad real de pistas de audio embebidas (`0..=6`; 0 si el clip no tiene audio).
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

/// Unidad de trabajo transaccional sobre una conexión SQLite.
///
/// Permite agrupar operaciones multi-paso de repositorios bajo una única
/// transacción (`COMMIT` o `ROLLBACK` explícitos); `Transaction` derefiere a
/// `Connection`, por lo que los repositorios se construyen sobre la misma tx.
pub struct UnitOfWork<'a> {
    tx: rusqlite::Transaction<'a>,
}

impl<'a> UnitOfWork<'a> {
    /// Inicia una transacción de lectura/escritura sobre `conn`.
    pub fn new(conn: &'a mut Connection) -> Result<Self, MambaError> {
        let tx = conn
            .transaction()
            .map_err(|e| error_sqlite(&e, "iniciando unidad de trabajo SQLite"))?;
        Ok(Self { tx })
    }

    /// Confirma todos los cambios de la unidad de trabajo.
    pub fn commit(self) -> Result<(), MambaError> {
        self.tx
            .commit()
            .map_err(|e| error_sqlite(&e, "confirmando unidad de trabajo SQLite"))
    }

    /// Descarta todos los cambios de la unidad de trabajo.
    pub fn rollback(self) -> Result<(), MambaError> {
        self.tx
            .rollback()
            .map_err(|e| error_sqlite(&e, "revirtiendo unidad de trabajo SQLite"))
    }

    /// Devuelve un repositorio de clips enlazado a la transacción activa.
    #[must_use]
    pub fn repositorio_clips(&self) -> ClipRepository<'_> {
        ClipRepository::new(&self.tx)
    }

    /// Devuelve un repositorio de marcadores enlazado a la transacción activa.
    #[must_use]
    pub fn repositorio_bookmarks(&self) -> BookmarkRepository<'_> {
        BookmarkRepository::new(&self.tx)
    }

    /// Devuelve un repositorio de perfiles enlazado a la transacción activa.
    #[must_use]
    pub fn repositorio_perfiles(&self) -> ProfileRepository<'_> {
        ProfileRepository::new(&self.tx)
    }

    /// Elimina un clip junto con sus marcadores de forma atómica.
    pub fn eliminar_clip_con_bookmarks(&self, clip_id: i64) -> Result<bool, MambaError> {
        self.repositorio_bookmarks().eliminar_por_clip(clip_id)?;
        self.repositorio_clips().eliminar(clip_id)
    }

    /// Inserta un clip y registra su thumbnail en una sola transacción.
    pub fn insertar_y_thumbnail(
        &self,
        clip: &NuevoClip<'_>,
        thumb_path: &str,
    ) -> Result<i64, MambaError> {
        let repo = self.repositorio_clips();
        let id = repo.insertar(clip)?;
        repo.actualizar_thumbnail(id, thumb_path)?;
        Ok(id)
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
            .map_err(|e| error_sqlite(&e, &format!("insertando perfil '{}'", perfil.name)))?;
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
                .map_err(|e| error_sqlite(&e, &format!("actualizando perfil {existing_id}")))?;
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
            .map_err(|e| error_sqlite(&e, &format!("eliminando perfil {id}")))?;
        Ok(())
    }

    /// Garantiza que exista el perfil prioritario de FiveM sin check-then-insert ni carreras.
    pub fn asegurar_perfil_fivem_predeterminado(&self) -> Result<(), MambaError> {
        self.conn
            .execute(
                "INSERT OR IGNORE INTO game_profiles
                    (name, exe_pattern, video_codec, cqp_level, fivem_mode, replay_duration_secs)
                 VALUES ('FiveM', 'FiveM_*GTAProcess.exe', 'h264', 20, 'pro_split', 120)",
                [],
            )
            .map_err(|e| error_sqlite(&e, "asegurando perfil predeterminado de FiveM"))?;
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
            .map_err(|e| error_sqlite(&e, "preparando consulta de perfiles"))?;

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
            .map_err(|e| error_sqlite(&e, "ejecutando consulta de perfiles"))?;

        let mut list = Vec::new();
        for item in rows {
            list.push(item.map_err(|e| error_sqlite(&e, "leyendo fila de perfil"))?);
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

    /// Valida los metadatos de dominio antes de persistir un clip.
    fn validar_nuevo_clip(clip: &NuevoClip<'_>) -> Result<(), MambaError> {
        if !matches!(
            clip.capture_kind,
            "replay" | "recording" | "export" | "stitch"
        ) {
            return Err(MambaError::Validacion {
                campo: "capture_kind".to_owned(),
                detalle: "tipo de captura inválido (esperado replay, recording, export o stitch)"
                    .to_owned(),
            });
        }
        if clip.audio_tracks_count > 6 {
            return Err(MambaError::Validacion {
                campo: "audio_tracks_count".to_owned(),
                detalle: "se admiten entre 0 y 6 pistas de audio".to_owned(),
            });
        }
        if clip.file_path.trim().is_empty() {
            return Err(MambaError::Validacion {
                campo: "file_path".to_owned(),
                detalle: "la ruta del archivo no puede estar vacía".to_owned(),
            });
        }
        if clip.game_name.trim().is_empty() {
            return Err(MambaError::Validacion {
                campo: "game_name".to_owned(),
                detalle: "el nombre del juego no puede estar vacío".to_owned(),
            });
        }
        if clip.width < 1 || clip.height < 1 || clip.fps < 1 {
            return Err(MambaError::Validacion {
                campo: "dimensiones".to_owned(),
                detalle: "ancho, alto y fps deben ser mayores o iguales a 1".to_owned(),
            });
        }
        let largo_codec = clip.codec.chars().count();
        if !(1..=16).contains(&largo_codec) || clip.codec.trim().is_empty() {
            return Err(MambaError::Validacion {
                campo: "codec".to_owned(),
                detalle: "el codec debe tener entre 1 y 16 caracteres".to_owned(),
            });
        }
        Ok(())
    }

    /// Inserta un clip con sus metadatos completos de Studio y devuelve su identificador.
    pub fn insertar(&self, clip: &NuevoClip<'_>) -> Result<i64, MambaError> {
        Self::validar_nuevo_clip(clip)?;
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
                    (profile_id, parent_clip_id, game_name, file_path, capture_kind, duration_ms,
                     size_bytes, width, height, fps, codec, thumbnail_path, audio_tracks_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    clip.profile_id,
                    clip.parent_clip_id,
                    clip.game_name,
                    clip.file_path,
                    clip.capture_kind,
                    duration_i64,
                    size_i64,
                    i64::from(clip.width),
                    i64::from(clip.height),
                    i64::from(clip.fps),
                    clip.codec,
                    clip.thumbnail_path,
                    i64::from(clip.audio_tracks_count),
                ],
            )
            .map_err(|e| error_sqlite(&e, &format!("insertando clip '{}'", clip.file_path)))?;

        Ok(self.conn.last_insert_rowid())
    }

    /// Actualiza la ruta del thumbnail en disco para un clip ya indexado.
    pub fn actualizar_thumbnail(&self, clip_id: i64, thumb_path: &str) -> Result<(), MambaError> {
        self.conn
            .execute(
                "UPDATE clips SET thumbnail_path = ?1 WHERE id = ?2",
                params![thumb_path, clip_id],
            )
            .map_err(|e| error_sqlite(&e, &format!("actualizando thumbnail de clip {clip_id}")))?;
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
            .map_err(|e| error_sqlite(&e, &format!("alternando favorito de clip {clip_id}")))?;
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
            .map_err(|e| error_sqlite(&e, &format!("eliminando clip {clip_id}")))?;
        Ok(deleted > 0)
    }

    /// Lista clips con filtros rápidos, búsqueda, ordenamiento y paginación.
    pub fn listar_filtrado(
        &self,
        filtro: &ListClipsParams,
    ) -> Result<(Vec<ClipMeta>, u32), MambaError> {
        let limit = filtro.limit.unwrap_or(100).min(500);
        let offset = filtro.offset.unwrap_or(0);

        let mut clauses: Vec<String> = Vec::new();
        let mut owned_params: Vec<String> = Vec::new();

        match filtro.filter.as_deref().unwrap_or("all") {
            "fivem" => clauses.push("norm_busqueda(c.game_name) LIKE '%fivem%'".to_owned()),
            "other" => clauses.push("norm_busqueda(c.game_name) NOT LIKE '%fivem%'".to_owned()),
            "favorites" => clauses.push("c.is_favorite = 1".to_owned()),
            "replay" => clauses.push("c.capture_kind = 'replay'".to_owned()),
            "recording" => clauses.push("c.capture_kind = 'recording'".to_owned()),
            "export" => clauses.push("c.capture_kind = 'export'".to_owned()),
            "stitch" => clauses.push("c.capture_kind = 'stitch'".to_owned()),
            _ => {}
        }

        if let Some(game) = filtro
            .game
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let p = owned_params.len() + 1;
            owned_params.push(game.to_owned());
            clauses.push(format!("c.game_name = ?{p}"));
        }

        if let Some(search) = filtro
            .search
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let p = owned_params.len() + 1;
            owned_params.push(patron_like(search));
            clauses.push(format!(
                "(norm_busqueda(c.game_name) LIKE ?{p} ESCAPE '\\' OR norm_busqueda(c.file_path) LIKE ?{p} ESCAPE '\\')"
            ));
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
            .map_err(|e| error_sqlite(&e, "contando clips filtrados"))?;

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
            .map_err(|e| error_sqlite(&e, "preparando listado filtrado de clips"))?;

        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(sql_values.iter()),
                mapear_clip_row,
            )
            .map_err(|e| error_sqlite(&e, "ejecutando listado filtrado de clips"))?;

        let mut items = Vec::new();
        for item in rows {
            items.push(item.map_err(|e| error_sqlite(&e, "leyendo fila de clip"))?);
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
            .map_err(|e| error_sqlite(&e, &format!("preparando búsqueda de clip {clip_id}")))?;

        let mut rows = stmt
            .query_map([clip_id], mapear_clip_row)
            .map_err(|e| error_sqlite(&e, &format!("ejecutando búsqueda de clip {clip_id}")))?;

        match rows.next() {
            Some(Ok(clip)) => Ok(Some(clip)),
            Some(Err(e)) => Err(error_sqlite(&e, &format!("leyendo clip {clip_id}"))),
            None => Ok(None),
        }
    }

    /// Comprueba si una ruta de archivo ya se encuentra indexada (Windows: sin distinguir caso).
    pub fn existe_por_ruta(&self, file_path: &str) -> Result<bool, MambaError> {
        let count: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(1) FROM clips WHERE file_path = ?1 COLLATE NOCASE",
                [file_path],
                |row| row.get(0),
            )
            .map_err(|e| {
                error_sqlite(&e, &format!("verificando duplicado de clip '{file_path}'"))
            })?;
        Ok(count > 0)
    }

    /// Lista los nombres de juegos distintos presentes en la biblioteca.
    pub fn listar_juegos_distintos(&self) -> Result<Vec<String>, MambaError> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT game_name FROM clips ORDER BY game_name ASC")
            .map_err(|e| error_sqlite(&e, "consultando juegos distintos"))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| error_sqlite(&e, "iterando juegos distintos"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| error_sqlite(&e, "leyendo nombre de juego"))?);
        }
        Ok(out)
    }

    /// Devuelve `(id, file_path, is_favorite)` para cada clip indexado.
    fn rutas_indexadas(&self) -> Result<Vec<(i64, String, i64)>, MambaError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, file_path, is_favorite FROM clips ORDER BY id ASC")
            .map_err(|e| error_sqlite(&e, "preparando lectura de rutas indexadas"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(|e| error_sqlite(&e, "leyendo rutas indexadas"))?;
        let mut out = Vec::new();
        for fila in rows {
            out.push(fila.map_err(|e| error_sqlite(&e, "leyendo fila de ruta indexada"))?);
        }
        Ok(out)
    }

    /// Calcula el resumen de uso real en disco y la cuota de Auto-Prune.
    ///
    /// `used_bytes` se obtiene estadisticando cada archivo indexado (`fs::metadata`),
    /// no sumando `size_bytes` de la DB; los archivos ausentes aportan 0 bytes.
    /// `quota_bytes` usa GB decimales (`1_000_000_000` bytes por GB).
    pub fn resumen_almacenamiento(
        &self,
        recordings_dir: &str,
        max_quota_gb: u32,
    ) -> Result<StorageUsageSummary, MambaError> {
        let mut used_bytes = 0_u64;
        let mut total_clips = 0_u32;
        let mut protected_clips = 0_u32;

        for (_, ruta, favorito) in self.rutas_indexadas()? {
            total_clips = total_clips.saturating_add(1);
            if favorito == 1 {
                protected_clips = protected_clips.saturating_add(1);
            }
            let tamano = std::fs::metadata(&ruta).map(|m| m.len()).unwrap_or(0);
            used_bytes = used_bytes.saturating_add(tamano);
        }

        Ok(StorageUsageSummary {
            recordings_dir: recordings_dir.to_owned(),
            used_bytes,
            quota_bytes: u64::from(max_quota_gb).saturating_mul(1_000_000_000),
            total_clips,
            protected_clips,
        })
    }

    /// Sincroniza `size_bytes` con el tamaño real en disco y devuelve cuántos
    /// archivos indexados ya no existen (para que Studio los limpie explícitamente).
    pub fn reconciliar_tamanos(&self) -> Result<u64, MambaError> {
        let mut faltantes = 0_u64;
        for (id, ruta, _) in self.rutas_indexadas()? {
            match std::fs::metadata(&ruta) {
                Ok(metadatos) => {
                    let tamano = i64::try_from(metadatos.len()).unwrap_or(i64::MAX);
                    self.conn
                        .execute(
                            "UPDATE clips SET size_bytes = ?1 WHERE id = ?2",
                            params![tamano, id],
                        )
                        .map_err(|e| {
                            error_sqlite(&e, &format!("reconciliando tamaño de clip {id}"))
                        })?;
                }
                Err(_) => faltantes = faltantes.saturating_add(1),
            }
        }
        Ok(faltantes)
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
            .map_err(|e| error_sqlite(&e, "consultando candidatos Auto-Prune"))?;

        let rows = stmt
            .query_map(params![i64::from(check_age), age_modifier], |row| {
                let meta = mapear_clip_row(row)?;
                let expired: i64 = row.get(16)?;
                Ok((meta, expired == 1))
            })
            .map_err(|e| error_sqlite(&e, "ejecutando candidatos Auto-Prune"))?;

        let mut out = Vec::new();
        for item in rows {
            out.push(item.map_err(|e| error_sqlite(&e, "leyendo candidato Auto-Prune"))?);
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
        width: u32::try_from(w).unwrap_or(1),
        height: u32::try_from(h).unwrap_or(1),
        fps: u32::try_from(fps).unwrap_or(1),
        codec: row.get(12)?,
        thumbnail_path: row.get(13)?,
        thumbnail_data_url: None,
        bookmark_count: u32::try_from(bm_count).unwrap_or(0),
        audio_tracks_count: u8::try_from(tracks.clamp(0, 6)).unwrap_or(0),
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
            .map_err(|e| error_sqlite(&e, &format!("insertando marcador en clip {clip_id}")))?;

        Ok(self.conn.last_insert_rowid())
    }

    /// Elimina todos los marcadores de un clip.
    pub fn eliminar_por_clip(&self, clip_id: i64) -> Result<u64, MambaError> {
        self.conn
            .execute("DELETE FROM bookmarks WHERE clip_id = ?1", [clip_id])
            .map(|n| u64::try_from(n).unwrap_or(0))
            .map_err(|e| error_sqlite(&e, &format!("eliminando marcadores de clip {clip_id}")))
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
            .map_err(|e| error_sqlite(&e, "preparando consulta de marcadores"))?;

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
            .map_err(|e| error_sqlite(&e, "consultando marcadores"))?;

        let mut lista = Vec::new();
        for item in rows {
            lista.push(item.map_err(|e| error_sqlite(&e, "leyendo fila de marcador"))?);
        }
        Ok(lista)
    }
}

/// Construye un `NuevoClip` de prueba con valores válidos por defecto.
#[cfg(test)]
fn clip_prueba<'a>(ruta: &'a str, juego: &'a str) -> NuevoClip<'a> {
    NuevoClip {
        profile_id: None,
        parent_clip_id: None,
        game_name: juego,
        file_path: ruta,
        capture_kind: "replay",
        duration_ms: Milliseconds(10_000),
        size_bytes: 100,
        width: 1920,
        height: 1080,
        fps: 60,
        codec: "h264",
        thumbnail_path: None,
        audio_tracks_count: 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use std::path::Path;
    use tempfile::tempdir;

    fn directorio_temporal() -> std::io::Result<tempfile::TempDir> {
        tempdir()
    }

    fn escribir_archivo(ruta: &Path, contenido: &[u8]) -> std::io::Result<()> {
        std::fs::write(ruta, contenido)
    }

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

        let mut entrada = clip_prueba(r"D:\Clips\FiveM_2026.mp4", "FiveM");
        entrada.profile_id = Some(profile_id);
        entrada.size_bytes = 84_000_000;
        entrada.audio_tracks_count = 4;
        let clip_id = clips.insertar(&entrada)?;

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

    #[test]
    fn patron_like_y_normalizar_busqueda_son_deterministas() {
        assert_eq!(normalizar_busqueda("CANCIÓN ñ Ü"), "cancion n u");
        assert_eq!(normalizar_busqueda("Café naïve"), "cafe naive");
        assert_eq!(patron_like("100%_done\\"), "%100\\%\\_done\\\\%");
        assert_eq!(patron_like("CANCIÓN"), "%cancion%");
    }

    #[test]
    fn busqueda_escapa_comodines_y_ignora_acentos() -> Result<(), MambaError> {
        let db = Database::abrir_en_memoria()?;
        let clips = ClipRepository::new(db.conexion());
        clips.insertar(&clip_prueba(r"D:\Clips\Canción.mp4", "CANCIÓN"))?;
        clips.insertar(&clip_prueba(r"D:\Clips\100%_done.mp4", "100%_done"))?;
        clips.insertar(&clip_prueba(r"D:\Clips\a\b.mp4", "Ruta con backslash"))?;

        let (res, total) = clips.listar_filtrado(&ListClipsParams {
            search: Some("canción".to_owned()),
            ..ListClipsParams::default()
        })?;
        assert_eq!(total, 1);
        assert_eq!(res[0].game_name, "CANCIÓN");

        let (_, total) = clips.listar_filtrado(&ListClipsParams {
            search: Some("CANCIÓN".to_owned()),
            ..ListClipsParams::default()
        })?;
        assert_eq!(total, 1);

        // '%' y '_' se tratan como caracteres literales, no como comodines.
        let (_, total_pct) = clips.listar_filtrado(&ListClipsParams {
            search: Some("%".to_owned()),
            ..ListClipsParams::default()
        })?;
        assert_eq!(total_pct, 1);
        let (_, total_guion) = clips.listar_filtrado(&ListClipsParams {
            search: Some("_".to_owned()),
            ..ListClipsParams::default()
        })?;
        assert_eq!(total_guion, 1);
        // Todas las rutas Windows contienen '\', y 'a\b' debe coincidir literalmente.
        let (_, total_bs) = clips.listar_filtrado(&ListClipsParams {
            search: Some("\\".to_owned()),
            ..ListClipsParams::default()
        })?;
        assert_eq!(total_bs, 3);
        let (res, total_ab) = clips.listar_filtrado(&ListClipsParams {
            search: Some(r"a\b".to_owned()),
            ..ListClipsParams::default()
        })?;
        assert_eq!(total_ab, 1);
        assert_eq!(res[0].file_path, r"D:\Clips\a\b.mp4");

        let (_, total_fivem) = clips.listar_filtrado(&ListClipsParams {
            filter: Some("fivem".to_owned()),
            ..ListClipsParams::default()
        })?;
        assert_eq!(total_fivem, 0);
        Ok(())
    }

    #[test]
    fn inserta_parent_clip_id_export_y_audio_cero_con_validaciones() -> Result<(), MambaError> {
        let db = Database::abrir_en_memoria()?;
        let clips = ClipRepository::new(db.conexion());
        let origen = clips.insertar(&clip_prueba(r"D:\Clips\origen.mp4", "FiveM"))?;

        let mut export = clip_prueba(r"D:\Clips\export.mp4", "FiveM");
        export.parent_clip_id = Some(origen);
        export.capture_kind = "export";
        export.audio_tracks_count = 0;
        let export_id = clips.insertar(&export)?;
        assert_eq!(
            db.conexion()
                .query_row(
                    "SELECT parent_clip_id, audio_tracks_count, capture_kind FROM clips WHERE id = ?1",
                    [export_id],
                    |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?))
                )
                .map_err(|e| error_sqlite(&e, "leyendo metadatos de export"))?,
            (Some(origen), 0, "export".to_owned())
        );

        // El clip exportado se lee con 0 pistas (sin clamp a 1).
        let meta = clips
            .obtener_por_id(export_id)?
            .ok_or_else(|| MambaError::BaseDeDatos {
                detalle: "no se encontró el clip exportado".to_owned(),
            })?;
        assert_eq!(meta.audio_tracks_count, 0);

        let mut invalida = clip_prueba(r"D:\Clips\invalida.mp4", "FiveM");
        invalida.audio_tracks_count = 7;
        assert!(clips.insertar(&invalida).is_err());
        invalida = clip_prueba(r"D:\Clips\invalida.mp4", "FiveM");
        invalida.capture_kind = "otro";
        assert!(clips.insertar(&invalida).is_err());
        invalida = clip_prueba("", "FiveM");
        assert!(clips.insertar(&invalida).is_err());
        invalida = clip_prueba(r"D:\Clips\invalida.mp4", "   ");
        assert!(clips.insertar(&invalida).is_err());
        invalida = clip_prueba(r"D:\Clips\invalida.mp4", "FiveM");
        invalida.width = 0;
        assert!(clips.insertar(&invalida).is_err());
        invalida = clip_prueba(r"D:\Clips\invalida.mp4", "FiveM");
        invalida.codec = "";
        assert!(clips.insertar(&invalida).is_err());
        invalida = clip_prueba(r"D:\Clips\invalida.mp4", "FiveM");
        invalida.parent_clip_id = Some(9999);
        assert!(clips.insertar(&invalida).is_err());

        assert!(clips.existe_por_ruta(r"d:\clips\ORIGEN.mp4")?);
        Ok(())
    }

    #[test]
    fn resumen_y_reconciliacion_usan_tamano_real_del_disco() -> Result<(), MambaError> {
        let dir = directorio_temporal().map_err(|e| MambaError::Io {
            contexto: "creando directorio temporal".to_owned(),
            source: e,
        })?;
        let db = Database::abrir_en_memoria()?;
        let clips = ClipRepository::new(db.conexion());

        let ruta1 = dir.path().join("clip1.mp4");
        let ruta2 = dir.path().join("clip2.mp4");
        let ruta3 = dir.path().join("faltante.mp4");
        escribir_archivo(&ruta1, &vec![7_u8; 1234]).map_err(|e| MambaError::Io {
            contexto: "escribiendo clip1".to_owned(),
            source: e,
        })?;
        escribir_archivo(&ruta2, &vec![9_u8; 567]).map_err(|e| MambaError::Io {
            contexto: "escribiendo clip2".to_owned(),
            source: e,
        })?;

        let ruta1_str = ruta1.to_string_lossy();
        let ruta2_str = ruta2.to_string_lossy();
        let ruta3_str = ruta3.to_string_lossy();
        let mut c1 = clip_prueba(&ruta1_str, "FiveM");
        c1.size_bytes = 999_999_999; // DB desactualizada a propósito
        let id1 = clips.insertar(&c1)?;
        let mut c2 = clip_prueba(&ruta2_str, "FiveM");
        c2.size_bytes = 1;
        let id2 = clips.insertar(&c2)?;
        clips.insertar(&clip_prueba(&ruta3_str, "FiveM"))?;
        clips.alternar_favorito(id1)?;

        let resumen = clips.resumen_almacenamiento(&dir.path().to_string_lossy(), 2)?;
        assert_eq!(resumen.used_bytes, 1234 + 567);
        assert_eq!(resumen.total_clips, 3);
        assert_eq!(resumen.protected_clips, 1);
        assert_eq!(resumen.quota_bytes, 2_000_000_000);

        assert_eq!(clips.reconciliar_tamanos()?, 1);
        let tamano1: i64 = db
            .conexion()
            .query_row("SELECT size_bytes FROM clips WHERE id = ?1", [id1], |row| {
                row.get(0)
            })
            .map_err(|e| error_sqlite(&e, "leyendo tamaño reconciliado 1"))?;
        let tamano2: i64 = db
            .conexion()
            .query_row("SELECT size_bytes FROM clips WHERE id = ?1", [id2], |row| {
                row.get(0)
            })
            .map_err(|e| error_sqlite(&e, "leyendo tamaño reconciliado 2"))?;
        assert_eq!(tamano1, 1234);
        assert_eq!(tamano2, 567);
        Ok(())
    }

    #[test]
    fn explain_query_plan_usa_indices_en_listados() -> Result<(), MambaError> {
        let db = Database::abrir_en_memoria()?;

        let plan_defecto: Vec<String> = db
            .conexion()
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT c.id, (SELECT COUNT(1) FROM bookmarks b WHERE b.clip_id = c.id) AS bm_count
                 FROM clips c
                 ORDER BY c.created_at DESC, c.id DESC
                 LIMIT 100 OFFSET 0",
            )
            .map_err(|e| error_sqlite(&e, "preparando explain defecto"))?
            .query_map([], |row| row.get::<_, String>(3))
            .map_err(|e| error_sqlite(&e, "ejecutando explain defecto"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| error_sqlite(&e, "leyendo explain defecto"))?;
        assert!(
            plan_defecto
                .iter()
                .any(|linea| linea.contains("idx_clips_created_at_id")),
            "plan defecto: {plan_defecto:?}"
        );
        assert!(
            plan_defecto
                .iter()
                .any(|linea| linea.contains("idx_bookmarks_clip_id_timestamp")),
            "plan bookmarks: {plan_defecto:?}"
        );
        assert!(
            !plan_defecto
                .iter()
                .any(|l| l.contains("USE TEMP B-TREE FOR ORDER BY"))
        );

        let plan_prune: Vec<String> = db
            .conexion()
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT c.id, (SELECT COUNT(1) FROM bookmarks b WHERE b.clip_id = c.id) AS bm_count
                 FROM clips c
                 WHERE c.is_favorite = 0
                 ORDER BY c.created_at ASC, c.id ASC",
            )
            .map_err(|e| error_sqlite(&e, "preparando explain prune"))?
            .query_map([], |row| row.get::<_, String>(3))
            .map_err(|e| error_sqlite(&e, "ejecutando explain prune"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| error_sqlite(&e, "leyendo explain prune"))?;
        assert!(
            plan_prune
                .iter()
                .any(|linea| linea.contains("idx_clips_favorite_created_id")),
            "plan prune: {plan_prune:?}"
        );
        assert!(
            !plan_prune
                .iter()
                .any(|l| l.contains("USE TEMP B-TREE FOR ORDER BY"))
        );
        Ok(())
    }

    #[test]
    fn unit_of_work_commit_rollback_y_operaciones_multi_paso() -> Result<(), MambaError> {
        let mut db = Database::abrir_en_memoria()?;

        {
            let uow = UnitOfWork::new(db.conexion_mut())?;
            uow.repositorio_clips()
                .insertar(&clip_prueba(r"D:\Clips\rollback.mp4", "FiveM"))?;
            uow.rollback()?;
        }
        assert_eq!(ClipRepository::new(db.conexion()).listar(10, 0)?.1, 0);

        let clip_id = {
            let uow = UnitOfWork::new(db.conexion_mut())?;
            let id = uow.insertar_y_thumbnail(
                &clip_prueba(r"D:\Clips\commit.mp4", "FiveM"),
                r"D:\Clips\commit.jpg",
            )?;
            uow.repositorio_bookmarks()
                .agregar(id, Milliseconds(500), "Jugada")?;
            uow.commit()?;
            id
        };
        assert_eq!(ClipRepository::new(db.conexion()).listar(10, 0)?.1, 1);

        {
            let uow = UnitOfWork::new(db.conexion_mut())?;
            assert!(uow.eliminar_clip_con_bookmarks(clip_id)?);
            uow.commit()?;
        }
        assert_eq!(ClipRepository::new(db.conexion()).listar(10, 0)?.1, 0);
        assert_eq!(
            BookmarkRepository::new(db.conexion())
                .listar_por_clip(clip_id)?
                .len(),
            0
        );
        Ok(())
    }

    #[test]
    fn perfil_fivem_predeterminado_es_idempotente() -> Result<(), MambaError> {
        let db = Database::abrir_en_memoria()?;
        let perfiles = ProfileRepository::new(db.conexion());
        perfiles.asegurar_perfil_fivem_predeterminado()?;
        perfiles.asegurar_perfil_fivem_predeterminado()?;
        assert_eq!(perfiles.listar_todos()?.len(), 1);
        Ok(())
    }
}
