//! Aplicación parcial, transaccional y estricta de `config.update` sobre `MambaConfig` (SSOT).
//!
//! Opera sobre una copia: si cualquier campo es inválido devuelve `MambaError::Validacion`
//! sin mutar la configuración original. Los enums desconocidos se rechazan explícitamente
//! (nunca se mapean en silencio a un default).

use std::collections::HashSet;
use std::path::Path;

use mamba_common::audio::AudioCodec;
use mamba_common::config::{
    HudCorner, HudScale, MambaConfig, RateControlMode, ReplayStorageMode, UpdateChannel,
    UpdateMode, VideoCodec,
};
use mamba_common::error::MambaError;
use mamba_common::ipc::FivemAudioMode;
use mamba_common::paths::validar_fuera_de_onedrive;
use mamba_common::types::BitrateKbps;

use crate::archivos::validar_ruta_salida;
use serde_json::Value;

fn error_campo(campo: &str, detalle: impl Into<String>) -> MambaError {
    MambaError::Validacion {
        campo: campo.to_owned(),
        detalle: detalle.into(),
    }
}

fn leer_u64(obj: &Value, campo: &str, ruta: &str) -> Result<Option<u64>, MambaError> {
    match obj.get(campo) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_u64().map(Some).ok_or_else(|| {
            error_campo(
                &format!("{ruta}.{campo}"),
                "se esperaba un número entero no negativo",
            )
        }),
    }
}

fn leer_i64(obj: &Value, campo: &str, ruta: &str) -> Result<Option<i64>, MambaError> {
    match obj.get(campo) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| error_campo(&format!("{ruta}.{campo}"), "se esperaba un número entero")),
    }
}

fn leer_bool(obj: &Value, campo: &str, ruta: &str) -> Result<Option<bool>, MambaError> {
    match obj.get(campo) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| error_campo(&format!("{ruta}.{campo}"), "se esperaba true o false")),
    }
}

fn leer_str<'a>(obj: &'a Value, campo: &str, ruta: &str) -> Result<Option<&'a str>, MambaError> {
    match obj.get(campo) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_str().map(Some).ok_or_else(|| {
            error_campo(
                &format!("{ruta}.{campo}"),
                "se esperaba una cadena de texto",
            )
        }),
    }
}

fn validar_hotkey(campo: &str, valor: &str) -> Result<String, MambaError> {
    let limpio = valor.trim();
    if limpio.is_empty() {
        return Err(error_campo(
            campo,
            "el atajo no puede estar vacío (usá por ejemplo 'F8' o 'Alt+F9')",
        ));
    }
    if limpio.len() > 64 {
        return Err(error_campo(
            campo,
            "el atajo excede el largo máximo de 64 caracteres",
        ));
    }
    // Acepta secuencias separadas por '+' con modificadores conocidos y una tecla final.
    let partes: Vec<&str> = limpio.split('+').map(str::trim).collect();
    if partes.iter().any(|p| p.is_empty()) {
        return Err(error_campo(
            campo,
            "formato de atajo inválido (ejemplo válido: 'Ctrl+Shift+F8')",
        ));
    }
    let tecla = partes.last().copied().unwrap_or("");
    if tecla.is_empty() {
        return Err(error_campo(campo, "falta la tecla principal del atajo"));
    }
    Ok(limpio.to_owned())
}

/// Aplica un parche JSON parcial sobre una copia de `cfg`, valida y devuelve `(nueva, restart_pipeline)`.
pub fn aplicar_parche_config(
    cfg: &MambaConfig,
    patch: &Value,
) -> Result<(MambaConfig, bool), MambaError> {
    if !patch.is_object() {
        return Err(error_campo(
            "patch",
            "el parche de configuración debe ser un objeto JSON",
        ));
    }
    let mut nueva = cfg.clone();
    let mut restart_pipeline = false;

    if let Some(done) = leer_bool(patch, "onboarding_completed", "config")? {
        nueva.onboarding_completed = done;
    }

    if let Some(video) = patch.get("video").filter(|v| !v.is_null()) {
        if let Some(w) = leer_u64(video, "width", "video")? {
            let clamped = w.clamp(160, 7_680);
            let par = clamped - (clamped % 2);
            nueva.video.width =
                u32::try_from(par).map_err(|_| error_campo("video.width", "fuera de rango"))?;
            restart_pipeline = true;
        }
        if let Some(h) = leer_u64(video, "height", "video")? {
            let clamped = h.clamp(120, 4_320);
            let par = clamped - (clamped % 2);
            nueva.video.height =
                u32::try_from(par).map_err(|_| error_campo("video.height", "fuera de rango"))?;
            restart_pipeline = true;
        }
        if let Some(fps) = leer_u64(video, "fps", "video")? {
            nueva.video.fps =
                u32::try_from(fps).map_err(|_| error_campo("video.fps", "fuera de rango"))?;
            restart_pipeline = true;
        }
        if let Some(codec) = leer_str(video, "codec", "video")? {
            nueva.video.codec = match codec {
                "h264" => VideoCodec::H264,
                "hevc" => VideoCodec::Hevc,
                "av1" => VideoCodec::Av1,
                otro => {
                    return Err(error_campo(
                        "video.codec",
                        format!("codec '{otro}' no soportado (usá h264, hevc o av1)"),
                    ));
                }
            };
            restart_pipeline = true;
        }
        if let Some(rc) = leer_str(video, "rate_control", "video")? {
            nueva.video.rate_control = match rc {
                "vbr" => RateControlMode::Vbr,
                "cbr" => RateControlMode::Cbr,
                "cqp" => RateControlMode::Cqp,
                otro => {
                    return Err(error_campo(
                        "video.rate_control",
                        format!("control de tasa '{otro}' no soportado (usá cqp, vbr o cbr)"),
                    ));
                }
            };
            restart_pipeline = true;
        }
        if let Some(cqp) = leer_u64(video, "cqp_level", "video")? {
            nueva.video.cqp_level = u8::try_from(cqp.clamp(14, 32))
                .map_err(|_| error_campo("video.cqp_level", "fuera de rango"))?;
        }
        if let Some(br) = leer_u64(video, "bitrate_kbps", "video")? {
            nueva.video.bitrate_kbps = BitrateKbps(
                u32::try_from(br.clamp(1_000, 120_000))
                    .map_err(|_| error_campo("video.bitrate_kbps", "fuera de rango"))?,
            );
        }
        if let Some(gop) = leer_u64(video, "gop_secs", "video")? {
            nueva.video.gop_secs = u32::try_from(gop.clamp(1, 10))
                .map_err(|_| error_campo("video.gop_secs", "fuera de rango"))?;
        }
        if let Some(stretch) = leer_bool(video, "stretch_4_3_to_16_9", "video")? {
            nueva.video.stretch_4_3_to_16_9 = stretch;
        }
        if let Some(hdr) = leer_bool(video, "hdr_to_sdr", "video")? {
            nueva.video.hdr_to_sdr = hdr;
        }
        if let Some(cursor) = leer_bool(video, "capture_cursor", "video")? {
            nueva.video.capture_cursor = cursor;
        }
    }

    if let Some(replay) = patch.get("replay").filter(|v| !v.is_null()) {
        if let Some(startup) = leer_bool(replay, "enabled_on_startup", "replay")? {
            nueva.replay.enabled_on_startup = startup;
        }
        if let Some(dur) = leer_u64(replay, "duration_secs", "replay")? {
            nueva.replay.duration_secs = u32::try_from(dur.clamp(15, 900))
                .map_err(|_| error_campo("replay.duration_secs", "fuera de rango"))?;
        }
        if let Some(prepend) = leer_bool(replay, "prepend_on_record", "replay")? {
            nueva.replay.prepend_on_record = prepend;
        }
        if let Some(mode) = leer_str(replay, "storage_mode", "replay")? {
            nueva.replay.storage_mode = match mode {
                "ram" => ReplayStorageMode::Ram,
                "disk" => ReplayStorageMode::Disk,
                otro => {
                    return Err(error_campo(
                        "replay.storage_mode",
                        format!("modo de almacenamiento '{otro}' no soportado (usá ram o disk)"),
                    ));
                }
            };
            restart_pipeline = true;
        }
    }

    if let Some(audio) = patch.get("audio").filter(|v| !v.is_null()) {
        if let Some(mode) = leer_str(audio, "fivem_mode", "audio")? {
            nueva.audio.fivem_mode = match mode {
                "unified" => FivemAudioMode::Unified,
                "pro_split" => FivemAudioMode::ProSplit,
                otro => {
                    return Err(error_campo(
                        "audio.fivem_mode",
                        format!("modo FiveM '{otro}' no soportado (usá unified o pro_split)"),
                    ));
                }
            };
        }
        if let Some(codec) = leer_str(audio, "codec", "audio")? {
            nueva.audio.codec = match codec {
                "opus" => AudioCodec::Opus,
                "aac_lc" | "aac" => AudioCodec::AacLc,
                otro => {
                    return Err(error_campo(
                        "audio.codec",
                        format!("codec de audio '{otro}' no soportado (usá opus o aac_lc)"),
                    ));
                }
            };
        }
        if let Some(br) = leer_u64(audio, "track_bitrate_kbps", "audio")? {
            nueva.audio.track_bitrate_kbps = BitrateKbps(
                u32::try_from(br.clamp(64, 512))
                    .map_err(|_| error_campo("audio.track_bitrate_kbps", "fuera de rango"))?,
            );
        }
        if let Some(tracks) = leer_u64(audio, "active_tracks", "audio")? {
            nueva.audio.active_tracks = u8::try_from(tracks.clamp(1, 6))
                .map_err(|_| error_campo("audio.active_tracks", "fuera de rango"))?;
        }
        if let Some(rnn) = leer_bool(audio, "mic_rnnoise_enabled", "audio")? {
            nueva.audio.mic_rnnoise_enabled = rnn;
        }
    }

    if let Some(hotkeys) = patch.get("hotkeys").filter(|v| !v.is_null()) {
        let mut vistos: HashSet<String> = HashSet::new();
        let mut registrar = |campo: &str, valor: String| -> Result<String, MambaError> {
            let clave = valor.to_ascii_lowercase();
            if !vistos.insert(clave) {
                return Err(error_campo(
                    campo,
                    "el atajo está duplicado en otro comando",
                ));
            }
            Ok(valor)
        };
        if let Some(v) = leer_str(hotkeys, "save_replay", "hotkeys")? {
            nueva.hotkeys.save_replay = registrar(
                "hotkeys.save_replay",
                validar_hotkey("hotkeys.save_replay", v)?,
            )?;
        }
        if let Some(v) = leer_str(hotkeys, "toggle_recording", "hotkeys")? {
            nueva.hotkeys.toggle_recording = registrar(
                "hotkeys.toggle_recording",
                validar_hotkey("hotkeys.toggle_recording", v)?,
            )?;
        }
        if let Some(v) = leer_str(hotkeys, "add_bookmark", "hotkeys")? {
            nueva.hotkeys.add_bookmark = registrar(
                "hotkeys.add_bookmark",
                validar_hotkey("hotkeys.add_bookmark", v)?,
            )?;
        }
        if let Some(v) = leer_str(hotkeys, "screenshot", "hotkeys")? {
            nueva.hotkeys.screenshot = registrar(
                "hotkeys.screenshot",
                validar_hotkey("hotkeys.screenshot", v)?,
            )?;
        }
        if let Some(v) = leer_str(hotkeys, "open_studio", "hotkeys")? {
            nueva.hotkeys.open_studio = registrar(
                "hotkeys.open_studio",
                validar_hotkey("hotkeys.open_studio", v)?,
            )?;
        }
        if let Some(ptt) = hotkeys.get("push_to_talk") {
            match ptt {
                Value::Null => nueva.hotkeys.push_to_talk = None,
                Value::String(s) => {
                    nueva.hotkeys.push_to_talk = Some(registrar(
                        "hotkeys.push_to_talk",
                        validar_hotkey("hotkeys.push_to_talk", s)?,
                    )?);
                }
                _ => {
                    return Err(error_campo(
                        "hotkeys.push_to_talk",
                        "se esperaba una cadena de texto o null",
                    ));
                }
            }
        }
    }

    if let Some(storage) = patch.get("storage").filter(|v| !v.is_null()) {
        if let Some(dir) = storage.get("recordings_dir") {
            match dir {
                Value::Null => nueva.storage.recordings_dir = None,
                Value::String(s) => {
                    let limpio = s.trim();
                    if limpio.is_empty() {
                        nueva.storage.recordings_dir = None;
                    } else {
                        let ruta = Path::new(limpio);
                        if let Err(err) = validar_ruta_salida(ruta) {
                            return Err(error_campo("storage.recordings_dir", err.to_string()));
                        }
                        if let Err(err) = validar_fuera_de_onedrive(ruta, &[]) {
                            return Err(error_campo("storage.recordings_dir", err.to_string()));
                        }
                        nueva.storage.recordings_dir = Some(limpio.to_owned());
                    }
                }
                _ => {
                    return Err(error_campo(
                        "storage.recordings_dir",
                        "se esperaba una cadena de texto o null",
                    ));
                }
            }
        }
        if let Some(quota) = leer_u64(storage, "max_quota_gb", "storage")? {
            nueva.storage.max_quota_gb = u32::try_from(quota.clamp(1, 10_000))
                .map_err(|_| error_campo("storage.max_quota_gb", "fuera de rango"))?;
        }
        if let Some(days) = leer_u64(storage, "max_age_days", "storage")? {
            // 0 desactiva explícitamente la limpieza por antigüedad (ver StorageConfig).
            nueva.storage.max_age_days = u32::try_from(days.clamp(0, 3_650))
                .map_err(|_| error_campo("storage.max_age_days", "fuera de rango"))?;
        }
    }

    if let Some(hud) = patch.get("hud").filter(|v| !v.is_null()) {
        if let Some(enabled) = leer_bool(hud, "enabled", "hud")? {
            nueva.hud.enabled = enabled;
        }
        if let Some(op) = leer_u64(hud, "opacity_pct", "hud")? {
            nueva.hud.opacity_pct = u8::try_from(op.clamp(20, 100))
                .map_err(|_| error_campo("hud.opacity_pct", "fuera de rango"))?;
        }
        if let Some(snd) = leer_bool(hud, "sound_feedback", "hud")? {
            nueva.hud.sound_feedback = snd;
        }
        if let Some(vol) = leer_u64(hud, "sound_volume_pct", "hud")? {
            nueva.hud.sound_volume_pct = u8::try_from(vol.clamp(0, 100))
                .map_err(|_| error_campo("hud.sound_volume_pct", "fuera de rango"))?;
        }
        if let Some(corner) = leer_str(hud, "corner", "hud")? {
            nueva.hud.corner = match corner {
                "top_left" => HudCorner::TopLeft,
                "top_right" => HudCorner::TopRight,
                "bottom_left" => HudCorner::BottomLeft,
                "bottom_right" => HudCorner::BottomRight,
                otro => {
                    return Err(error_campo(
                        "hud.corner",
                        format!("esquina '{otro}' no soportada"),
                    ));
                }
            };
        }
        if let Some(scale) = leer_str(hud, "scale", "hud")? {
            nueva.hud.scale = match scale {
                "small" => HudScale::Small,
                "medium" => HudScale::Medium,
                "large" => HudScale::Large,
                otro => {
                    return Err(error_campo(
                        "hud.scale",
                        format!("escala '{otro}' no soportada (usá small, medium o large)"),
                    ));
                }
            };
        }
        if let Some(ox) = leer_i64(hud, "offset_x", "hud")? {
            nueva.hud.offset_x = i32::try_from(ox.clamp(0, 400))
                .map_err(|_| error_campo("hud.offset_x", "fuera de rango"))?;
        }
        if let Some(oy) = leer_i64(hud, "offset_y", "hud")? {
            nueva.hud.offset_y = i32::try_from(oy.clamp(0, 400))
                .map_err(|_| error_campo("hud.offset_y", "fuera de rango"))?;
        }
        if let Some(hide) = leer_bool(hud, "auto_hide_when_armed", "hud")? {
            nueva.hud.auto_hide_when_armed = hide;
        }
    }

    if let Some(watcher) = patch.get("watcher").filter(|v| !v.is_null()) {
        if let Some(priv_alt) = leer_bool(watcher, "privacy_pause_on_alt_tab", "watcher")? {
            nueva.watcher.privacy_pause_on_alt_tab = priv_alt;
        }
        if let Some(auto_prof) = leer_bool(watcher, "auto_switch_profiles", "watcher")? {
            nueva.watcher.auto_switch_profiles = auto_prof;
        }
    }

    if let Some(updater) = patch.get("updater").filter(|v| !v.is_null()) {
        if let Some(ch) = leer_str(updater, "channel", "updater")? {
            nueva.updater.channel = match ch {
                "stable" => UpdateChannel::Stable,
                "beta" => UpdateChannel::Beta,
                otro => {
                    return Err(error_campo(
                        "updater.channel",
                        format!("canal '{otro}' no soportado (usá stable o beta)"),
                    ));
                }
            };
        }
        if let Some(auto) = leer_bool(updater, "auto_check", "updater")? {
            nueva.updater.auto_check = auto;
        }
        if let Some(mode) = leer_str(updater, "mode", "updater")? {
            nueva.updater.mode = match mode {
                "auto" => UpdateMode::Auto,
                "notify" => UpdateMode::Notify,
                "manual" => UpdateMode::Manual,
                otro => {
                    return Err(error_campo(
                        "updater.mode",
                        format!("modo '{otro}' no soportado (usá auto, notify o manual)"),
                    ));
                }
            };
        }
        if let Some(show) = leer_bool(updater, "show_whats_new", "updater")? {
            nueva.updater.show_whats_new = show;
        }
        if let Some(seen) = updater.get("last_seen_version") {
            match seen {
                Value::Null => nueva.updater.last_seen_version = None,
                Value::String(s) => {
                    let limpio = s.trim();
                    nueva.updater.last_seen_version = if limpio.is_empty() {
                        None
                    } else {
                        Some(limpio.to_owned())
                    };
                }
                _ => {
                    return Err(error_campo(
                        "updater.last_seen_version",
                        "se esperaba una cadena de texto o null",
                    ));
                }
            }
        }
    }

    nueva.validar()?;
    Ok((nueva, restart_pipeline))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parche_invalido_no_muta_la_configuracion_original() {
        let original = MambaConfig::default();
        let patch = json!({
            "video": { "fps": 45, "codec": "h264" },
            "replay": { "duration_secs": 120 }
        });
        let res = aplicar_parche_config(&original, &patch);
        assert!(res.is_err());
        assert_eq!(original, MambaConfig::default());
    }

    #[test]
    fn rechaza_enum_desconocido_y_strings_invalidos() {
        let original = MambaConfig::default();
        let patch = json!({ "replay": { "storage_mode": "disk " } });
        assert!(aplicar_parche_config(&original, &patch).is_err());
        let patch2 = json!({ "video": { "fps": "60" } });
        assert!(aplicar_parche_config(&original, &patch2).is_err());
    }

    #[test]
    fn valida_carpeta_de_grabaciones_anti_onedrive_y_retencion_cero() {
        let original = MambaConfig::default();
        let rechazada = json!({
            "storage": { "recordings_dir": r"C:\Users\Mateo\OneDrive\Videos\Mamba" }
        });
        assert!(aplicar_parche_config(&original, &rechazada).is_err());
        let relativa = json!({ "storage": { "recordings_dir": "Videos/Mamba" } });
        assert!(aplicar_parche_config(&original, &relativa).is_err());

        let valida = json!({
            "storage": {
                "recordings_dir": r"C:\Users\Mateo\Videos\Mamba",
                "max_age_days": 0,
                "max_quota_gb": 25
            }
        });
        let res = aplicar_parche_config(&original, &valida);
        assert!(res.is_ok());
        if let Ok((nueva, _)) = res {
            assert_eq!(nueva.storage.max_age_days, 0);
            assert_eq!(nueva.storage.max_quota_gb, 25);
        }
    }

    #[test]
    fn parche_valido_devuelve_nueva_config() {
        let original = MambaConfig::default();
        let patch = json!({ "video": { "fps": 30 }, "hud": { "opacity_pct": 90 } });
        let res = aplicar_parche_config(&original, &patch);
        assert!(res.is_ok());
        if let Ok((nueva, _)) = res {
            assert_eq!(nueva.video.fps, 30);
            assert_eq!(nueva.hud.opacity_pct, 90);
            assert_eq!(original.video.fps, 60);
        }
    }
}
