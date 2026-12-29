-- Migración 001: Esquema inicial de Mamba (SQLite WAL + FKs indexadas)

CREATE TABLE IF NOT EXISTS game_profiles (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE,
    exe_pattern TEXT NOT NULL,
    video_codec TEXT NOT NULL DEFAULT 'h264',
    cqp_level INTEGER NOT NULL DEFAULT 20,
    fivem_mode TEXT NOT NULL DEFAULT 'pro_split',
    replay_duration_secs INTEGER NOT NULL DEFAULT 120,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
);

CREATE TABLE IF NOT EXISTS clips (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    profile_id INTEGER NULL REFERENCES game_profiles(id) ON DELETE SET NULL,
    game_name TEXT NOT NULL,
    file_path TEXT NOT NULL UNIQUE,
    capture_kind TEXT NOT NULL CHECK (capture_kind IN ('replay', 'recording')),
    duration_ms INTEGER NOT NULL CHECK (duration_ms >= 0),
    size_bytes INTEGER NOT NULL CHECK (size_bytes >= 0),
    is_favorite INTEGER NOT NULL DEFAULT 0 CHECK (is_favorite IN (0, 1)),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
);

CREATE INDEX IF NOT EXISTS idx_clips_profile_id ON clips(profile_id);
CREATE INDEX IF NOT EXISTS idx_clips_created_at ON clips(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_clips_game_name ON clips(game_name);

CREATE TABLE IF NOT EXISTS bookmarks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    clip_id INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    timestamp_ms INTEGER NOT NULL CHECK (timestamp_ms >= 0),
    label TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
);

CREATE INDEX IF NOT EXISTS idx_bookmarks_clip_id ON bookmarks(clip_id);

CREATE TABLE IF NOT EXISTS audio_track_configs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    profile_id INTEGER NOT NULL REFERENCES game_profiles(id) ON DELETE CASCADE,
    channel_id TEXT NOT NULL,
    track_mask INTEGER NOT NULL DEFAULT 1,
    volume_db REAL NOT NULL DEFAULT 0.0,
    muted INTEGER NOT NULL DEFAULT 0 CHECK (muted IN (0, 1)),
    UNIQUE(profile_id, channel_id)
);

CREATE INDEX IF NOT EXISTS idx_audio_track_configs_profile_id ON audio_track_configs(profile_id);
