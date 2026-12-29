-- Migración 002: Metadatos de Estudio, Thumbnails y Auto-Prune rápido para Biblioteca M4

ALTER TABLE clips ADD COLUMN width INTEGER NOT NULL DEFAULT 1920;
ALTER TABLE clips ADD COLUMN height INTEGER NOT NULL DEFAULT 1080;
ALTER TABLE clips ADD COLUMN fps INTEGER NOT NULL DEFAULT 60;
ALTER TABLE clips ADD COLUMN codec TEXT NOT NULL DEFAULT 'h264';
ALTER TABLE clips ADD COLUMN thumbnail_path TEXT NULL;
ALTER TABLE clips ADD COLUMN audio_tracks_count INTEGER NOT NULL DEFAULT 1;

CREATE INDEX IF NOT EXISTS idx_clips_favorite_created ON clips(is_favorite, created_at ASC, id ASC);
CREATE INDEX IF NOT EXISTS idx_clips_capture_kind ON clips(capture_kind);
