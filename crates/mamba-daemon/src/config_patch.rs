//! Aplicación parcial validada de `config.update` sobre `MambaConfig` (SSOT).
//!
//! Mantiene `ipc_server.rs` compacto y permite actualizar cualquier pestaña de Ajustes
//! (`video`, `replay`, `audio`, `hotkeys`, `storage`, `hud`, `watcher`, `updater`,
//! `onboarding_completed`) validando todas las invariantes antes de escribir `config.toml`.

use mamba_common::audio::AudioCodec;
use mamba_common::config::{
    HudCorner, HudScale, MambaConfig, RateControlMode, ReplayStorageMode, UpdateChannel,
    UpdateMode, VideoCodec,
};
use mamba_common::error::MambaError;
use mamba_common::ipc::FivemAudioMode;
use mamba_common::types::BitrateKbps;
use serde_json::Value;

/// Aplica un parche JSON parcial sobre `cfg` y valida todas las reglas de negocio.
pub fn aplicar_parche_config(cfg: &mut MambaConfig, patch: &Value) -> Result<bool, MambaError> {
    let mut restart_pipeline = false;

    if let Some(done) = patch.get("onboarding_completed").and_then(Value::as_bool) {
        cfg.onboarding_completed = done;
    }

    if let Some(video) = patch.get("video") {
        if let Some(w) = video.get("width").and_then(Value::as_u64) {
            cfg.video.width = u32::try_from(w).unwrap_or(1920);
            restart_pipeline = true;
        }
        if let Some(h) = video.get("height").and_then(Value::as_u64) {
            cfg.video.height = u32::try_from(h).unwrap_or(1080);
            restart_pipeline = true;
        }
        if let Some(fps) = video.get("fps").and_then(Value::as_u64) {
            cfg.video.fps = u32::try_from(fps).unwrap_or(60);
            restart_pipeline = true;
        }
        if let Some(codec) = video.get("codec").and_then(Value::as_str) {
            cfg.video.codec = match codec {
                "hevc" => VideoCodec::Hevc,
                "av1" => VideoCodec::Av1,
                _ => VideoCodec::H264,
            };
            restart_pipeline = true;
        }
        if let Some(rc) = video.get("rate_control").and_then(Value::as_str) {
            cfg.video.rate_control = match rc {
                "vbr" => RateControlMode::Vbr,
                "cbr" => RateControlMode::Cbr,
                _ => RateControlMode::Cqp,
            };
            restart_pipeline = true;
        }
        if let Some(cqp) = video.get("cqp_level").and_then(Value::as_u64) {
            cfg.video.cqp_level = u8::try_from(cqp.clamp(14, 32)).unwrap_or(20);
        }
        if let Some(br) = video.get("bitrate_kbps").and_then(Value::as_u64) {
            cfg.video.bitrate_kbps =
                BitrateKbps(u32::try_from(br.clamp(1_000, 120_000)).unwrap_or(20_000));
        }
        if let Some(gop) = video.get("gop_secs").and_then(Value::as_u64) {
            cfg.video.gop_secs = u32::try_from(gop).unwrap_or(2);
        }
        if let Some(stretch) = video.get("stretch_4_3_to_16_9").and_then(Value::as_bool) {
            cfg.video.stretch_4_3_to_16_9 = stretch;
        }
        if let Some(hdr) = video.get("hdr_to_sdr").and_then(Value::as_bool) {
            cfg.video.hdr_to_sdr = hdr;
        }
        if let Some(cursor) = video.get("capture_cursor").and_then(Value::as_bool) {
            cfg.video.capture_cursor = cursor;
        }
    }

    if let Some(replay) = patch.get("replay") {
        if let Some(startup) = replay.get("enabled_on_startup").and_then(Value::as_bool) {
            cfg.replay.enabled_on_startup = startup;
        }
        if let Some(dur) = replay.get("duration_secs").and_then(Value::as_u64) {
            cfg.replay.duration_secs = u32::try_from(dur).unwrap_or(120);
        }
        if let Some(prepend) = replay.get("prepend_on_record").and_then(Value::as_bool) {
            cfg.replay.prepend_on_record = prepend;
        }
        if let Some(mode) = replay.get("storage_mode").and_then(Value::as_str) {
            cfg.replay.storage_mode = match mode {
                "disk" => ReplayStorageMode::Disk,
                _ => ReplayStorageMode::Ram,
            };
            restart_pipeline = true;
        }
    }

    if let Some(audio) = patch.get("audio") {
        if let Some(mode) = audio.get("fivem_mode").and_then(Value::as_str) {
            cfg.audio.fivem_mode = match mode {
                "unified" => FivemAudioMode::Unified,
                _ => FivemAudioMode::ProSplit,
            };
        }
        if let Some(codec) = audio.get("codec").and_then(Value::as_str) {
            cfg.audio.codec = match codec {
                "opus" => AudioCodec::Opus,
                _ => AudioCodec::AacLc,
            };
        }
        if let Some(br) = audio.get("track_bitrate_kbps").and_then(Value::as_u64) {
            cfg.audio.track_bitrate_kbps =
                BitrateKbps(u32::try_from(br.clamp(64, 512)).unwrap_or(192));
        }
        if let Some(tracks) = audio.get("active_tracks").and_then(Value::as_u64) {
            cfg.audio.active_tracks = u8::try_from(tracks).unwrap_or(4);
        }
        if let Some(rnn) = audio.get("mic_rnnoise_enabled").and_then(Value::as_bool) {
            cfg.audio.mic_rnnoise_enabled = rnn;
        }
    }

    if let Some(hotkeys) = patch.get("hotkeys") {
        if let Some(v) = hotkeys.get("save_replay").and_then(Value::as_str) {
            cfg.hotkeys.save_replay = v.trim().to_owned();
        }
        if let Some(v) = hotkeys.get("toggle_recording").and_then(Value::as_str) {
            cfg.hotkeys.toggle_recording = v.trim().to_owned();
        }
        if let Some(v) = hotkeys.get("add_bookmark").and_then(Value::as_str) {
            cfg.hotkeys.add_bookmark = v.trim().to_owned();
        }
        if let Some(v) = hotkeys.get("screenshot").and_then(Value::as_str) {
            cfg.hotkeys.screenshot = v.trim().to_owned();
        }
        if let Some(v) = hotkeys.get("open_studio").and_then(Value::as_str) {
            cfg.hotkeys.open_studio = v.trim().to_owned();
        }
        if let Some(ptt) = hotkeys.get("push_to_talk") {
            cfg.hotkeys.push_to_talk = ptt
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
        }
    }

    if let Some(storage) = patch.get("storage") {
        if let Some(dir) = storage.get("recordings_dir") {
            cfg.storage.recordings_dir = dir
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
        }
        if let Some(quota) = storage.get("max_quota_gb").and_then(Value::as_u64) {
            cfg.storage.max_quota_gb = u32::try_from(quota.clamp(1, 10_000)).unwrap_or(50);
        }
        if let Some(days) = storage.get("max_age_days").and_then(Value::as_u64) {
            cfg.storage.max_age_days = u32::try_from(days.min(3_650)).unwrap_or(30);
        }
    }

    if let Some(hud) = patch.get("hud") {
        if let Some(enabled) = hud.get("enabled").and_then(Value::as_bool) {
            cfg.hud.enabled = enabled;
        }
        if let Some(op) = hud.get("opacity_pct").and_then(Value::as_u64) {
            cfg.hud.opacity_pct = u8::try_from(op).unwrap_or(85);
        }
        if let Some(snd) = hud.get("sound_feedback").and_then(Value::as_bool) {
            cfg.hud.sound_feedback = snd;
        }
        if let Some(vol) = hud.get("sound_volume_pct").and_then(Value::as_u64) {
            cfg.hud.sound_volume_pct = u8::try_from(vol).unwrap_or(60);
        }
        if let Some(corner) = hud.get("corner").and_then(Value::as_str) {
            cfg.hud.corner = match corner {
                "top_left" => HudCorner::TopLeft,
                "bottom_left" => HudCorner::BottomLeft,
                "bottom_right" => HudCorner::BottomRight,
                _ => HudCorner::TopRight,
            };
        }
        if let Some(scale) = hud.get("scale").and_then(Value::as_str) {
            cfg.hud.scale = match scale {
                "small" => HudScale::Small,
                "large" => HudScale::Large,
                _ => HudScale::Medium,
            };
        }
        if let Some(ox) = hud.get("offset_x").and_then(Value::as_i64) {
            cfg.hud.offset_x = i32::try_from(ox.clamp(0, 400)).unwrap_or(20);
        }
        if let Some(oy) = hud.get("offset_y").and_then(Value::as_i64) {
            cfg.hud.offset_y = i32::try_from(oy.clamp(0, 400)).unwrap_or(20);
        }
        if let Some(hide) = hud.get("auto_hide_when_armed").and_then(Value::as_bool) {
            cfg.hud.auto_hide_when_armed = hide;
        }
    }

    if let Some(watcher) = patch.get("watcher") {
        if let Some(priv_alt) = watcher
            .get("privacy_pause_on_alt_tab")
            .and_then(Value::as_bool)
        {
            cfg.watcher.privacy_pause_on_alt_tab = priv_alt;
        }
        if let Some(auto_prof) = watcher.get("auto_switch_profiles").and_then(Value::as_bool) {
            cfg.watcher.auto_switch_profiles = auto_prof;
        }
    }

    if let Some(updater) = patch.get("updater") {
        if let Some(ch) = updater.get("channel").and_then(Value::as_str) {
            cfg.updater.channel = match ch {
                "beta" => UpdateChannel::Beta,
                _ => UpdateChannel::Stable,
            };
        }
        if let Some(auto) = updater.get("auto_check").and_then(Value::as_bool) {
            cfg.updater.auto_check = auto;
        }
        if let Some(mode) = updater.get("mode").and_then(Value::as_str) {
            cfg.updater.mode = match mode {
                "auto" => UpdateMode::Auto,
                "manual" => UpdateMode::Manual,
                _ => UpdateMode::Notify,
            };
        }
        if let Some(show) = updater.get("show_whats_new").and_then(Value::as_bool) {
            cfg.updater.show_whats_new = show;
        }
        if let Some(seen) = updater.get("last_seen_version") {
            cfg.updater.last_seen_version = seen
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
        }
    }

    cfg.validar()?;
    Ok(restart_pipeline)
}
