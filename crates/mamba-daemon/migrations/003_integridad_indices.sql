-- Migración 003: integridad de metadatos, trazabilidad de exports/stitch y plan de índices.
--
-- Se ejecuta dentro de una transacción con `PRAGMA foreign_keys = OFF` temporal
-- (gestionado por el runner en db/mod.rs) para reconstruir `clips` sin disparar
-- ON DELETE CASCADE sobre `bookmarks`; antes de confirmar se valida
-- `PRAGMA foreign_key_check` y al final se reactiva `foreign_keys = ON`.
--
-- Se recrea `clips` porque SQLite no permite `ALTER TABLE ... ADD CONSTRAINT`:
-- así se amplía el CHECK de `capture_kind` (export/stitch) y se agregan los CHECK
-- de las columnas incorporadas en 002, conservando ids, FKs y datos existentes.

-- `audio_track_configs` nunca fue usada por ningún repositorio (esquema muerto).
DROP TABLE IF EXISTS audio_track_configs;

DROP INDEX IF EXISTS idx_clips_profile_id;
DROP INDEX IF EXISTS idx_clips_created_at;
DROP INDEX IF EXISTS idx_clips_game_name;
DROP INDEX IF EXISTS idx_clips_favorite_created;
DROP INDEX IF EXISTS idx_clips_capture_kind;
DROP INDEX IF EXISTS idx_bookmarks_clip_id;

CREATE TABLE clips_003 (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    profile_id INTEGER NULL REFERENCES game_profiles(id) ON DELETE SET NULL,
    game_name TEXT NOT NULL,
    file_path TEXT NOT NULL UNIQUE,
    capture_kind TEXT NOT NULL CHECK (capture_kind IN ('replay', 'recording', 'export', 'stitch')),
    duration_ms INTEGER NOT NULL CHECK (duration_ms >= 0),
    size_bytes INTEGER NOT NULL CHECK (size_bytes >= 0),
    is_favorite INTEGER NOT NULL DEFAULT 0 CHECK (is_favorite IN (0, 1)),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    width INTEGER NOT NULL DEFAULT 1920 CHECK (width > 0),
    height INTEGER NOT NULL DEFAULT 1080 CHECK (height > 0),
    fps INTEGER NOT NULL DEFAULT 60 CHECK (fps > 0),
    codec TEXT NOT NULL DEFAULT 'h264' CHECK (length(codec) BETWEEN 1 AND 16),
    thumbnail_path TEXT NULL,
    audio_tracks_count INTEGER NOT NULL DEFAULT 1 CHECK (audio_tracks_count BETWEEN 0 AND 6)
);

INSERT INTO clips_003 (
    id, profile_id, game_name, file_path, capture_kind, duration_ms, size_bytes,
    is_favorite, created_at, width, height, fps, codec, thumbnail_path, audio_tracks_count
)
SELECT
    id, profile_id, game_name, file_path, capture_kind, duration_ms, size_bytes,
    is_favorite, created_at, width, height, fps, codec, thumbnail_path, audio_tracks_count
FROM clips;

DROP TABLE clips;
ALTER TABLE clips_003 RENAME TO clips;

-- Índices compuestos para ordenamiento, filtros y subconsultas frecuentes.
CREATE INDEX IF NOT EXISTS idx_clips_created_at_id ON clips(created_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_clips_favorite_created_id ON clips(is_favorite, created_at, id);
CREATE INDEX IF NOT EXISTS idx_bookmarks_clip_id_timestamp ON bookmarks(clip_id, timestamp_ms);
CREATE INDEX IF NOT EXISTS idx_clips_game_name_nocase ON clips(game_name COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS idx_clips_capture_kind ON clips(capture_kind);
CREATE INDEX IF NOT EXISTS idx_clips_capture_kind_created_at ON clips(capture_kind, created_at);
CREATE INDEX IF NOT EXISTS idx_clips_profile_id ON clips(profile_id);

-- En Windows las rutas son insensibles a mayúsculas: impide duplicados por caso.
CREATE UNIQUE INDEX IF NOT EXISTS idx_clips_file_path_nocase ON clips(file_path COLLATE NOCASE);

-- Índice de expresión sobre la función determinista registrada por el runner.
CREATE INDEX IF NOT EXISTS idx_clips_norm_game_name ON clips(norm_busqueda(game_name));
