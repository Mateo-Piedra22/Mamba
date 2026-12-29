//! Exportador local del **Paquete de Diagnóstico Sanitizado (`.zip`)**.
//!
//! Genera un archivo `.zip` en `%LOCALAPPDATA%\Mamba\diagnostics\` listo para adjuntar
//! en un Issue de GitHub, incluyendo logs rotativos sanitizados, versión de Windows,
//! encoders GPU detectados, sesiones de audio WASAPI y `config.toml` sin rutas personales
//! ni credenciales.

use std::fs;
use std::path::Path;

use mamba_common::config::MambaConfig;
use mamba_common::error::MambaError;
use mamba_common::ipc::{DaemonStatus, ExportDiagnosticsResult, ListAudioSessionsResult};
use mamba_common::media::EncoderInfo;
use mamba_updater::ZipArchiveWriter;
use serde_json::json;

use crate::sys::thread_prio::marca_temporal_local_compacta;

const MAX_LOG_FILES: usize = 3;
const MAX_LOG_BYTES_PER_FILE: usize = 512 * 1024;

/// Genera un paquete de diagnóstico `.zip` sanitizado en `<data_dir>/diagnostics/`.
pub fn exportar_paquete_diagnostico(
    data_dir: &Path,
    config: &MambaConfig,
    status: &DaemonStatus,
    audio_sessions: &ListAudioSessionsResult,
    encoders: &[EncoderInfo],
    sanitize_user_paths: bool,
) -> Result<ExportDiagnosticsResult, MambaError> {
    let diag_dir = data_dir.join("diagnostics");
    fs::create_dir_all(&diag_dir).map_err(|source| MambaError::Io {
        contexto: format!("crear carpeta de diagnóstico {}", diag_dir.display()),
        source,
    })?;

    let stamp = marca_temporal_local_compacta();
    let zip_path = diag_dir.join(format!("Mamba-Diagnostico-{stamp}.zip"));

    let mut zip = ZipArchiveWriter::nuevo();
    let mut files_included = Vec::new();

    // 1. Resumen del sistema, GPU y daemon
    let os_info = json!({
        "mamba_version": env!("CARGO_PKG_VERSION"),
        "arch": std::env::consts::ARCH,
        "os": std::env::consts::OS,
        "windows_version": leer_version_windows_legible(),
        "sanitized": sanitize_user_paths,
        "daemon_status": {
            "mode": status.mode,
            "tray_state": status.tray_state,
            "active_game": status.active_game,
            "encoder": status.encoder,
            "ram_mb": status.ram_mb,
            "cpu_pct": status.cpu_pct,
            "dropped_frames": status.dropped_frames,
            "replay_fill_sec": status.replay_fill_sec,
            "disk_free_gb": status.disk_free_gb,
            "uptime_ms": status.uptime_ms,
        },
        "encoders": encoders,
    });
    let sistema_txt = sanitizar_texto(
        &serde_json::to_string_pretty(&os_info).unwrap_or_else(|_| "{}".to_owned()),
        sanitize_user_paths,
    );
    zip.agregar_archivo("sistema.json", sistema_txt.as_bytes())?;
    files_included.push("sistema.json".to_owned());

    // 2. Sesiones de audio detectadas (sin íconos base64 pesados ni rutas personales)
    let sesiones_resumen: Vec<_> = audio_sessions
        .sessions
        .iter()
        .map(|s| {
            json!({
                "pid": s.pid,
                "parent_pid": s.parent_pid,
                "exe_name": s.exe_name,
                "display_name": s.display_name,
                "is_emitting_audio": s.is_emitting_audio,
                "matched_family": s.matched_family,
                "matched_group": s.matched_group,
                "is_internal_excluded": s.is_internal_excluded,
            })
        })
        .collect();
    let audio_json = json!({
        "fivem_mode": audio_sessions.fivem_mode,
        "process_loopback_supported": audio_sessions.process_loopback_supported,
        "channels": audio_sessions.channels,
        "warnings": audio_sessions.warnings,
        "sessions": sesiones_resumen,
    });
    let audio_txt = sanitizar_texto(
        &serde_json::to_string_pretty(&audio_json).unwrap_or_else(|_| "{}".to_owned()),
        sanitize_user_paths,
    );
    zip.agregar_archivo("audio_sesiones.json", audio_txt.as_bytes())?;
    files_included.push("audio_sesiones.json".to_owned());

    // 3. config.toml sanitizado
    let cfg_raw = toml::to_string_pretty(config).unwrap_or_else(|_| String::new());
    let cfg_clean = sanitizar_config_toml(&cfg_raw, sanitize_user_paths);
    zip.agregar_archivo("config_sanitizado.toml", cfg_clean.as_bytes())?;
    files_included.push("config_sanitizado.toml".to_owned());

    // 4. Logs rotativos recientes (máx. 3 archivos, 512 KiB c/u)
    let logs_dir = data_dir.join("logs");
    if logs_dir.is_dir()
        && let Ok(entries) = fs::read_dir(&logs_dir)
    {
        let mut archivos: Vec<_> = entries.flatten().filter(|e| e.path().is_file()).collect();
        archivos.sort_by_key(|e| {
            std::cmp::Reverse(
                e.metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH),
            )
        });

        for entry in archivos.into_iter().take(MAX_LOG_FILES) {
            let path = entry.path();
            if let Ok(bytes) = fs::read(&path) {
                let slice = if bytes.len() > MAX_LOG_BYTES_PER_FILE {
                    &bytes[bytes.len() - MAX_LOG_BYTES_PER_FILE..]
                } else {
                    &bytes[..]
                };
                let texto = String::from_utf8_lossy(slice);
                let limpio = sanitizar_texto(&texto, sanitize_user_paths);
                let nombre = entry.file_name().to_string_lossy().into_owned();
                let zip_entry = format!("logs/{nombre}");
                zip.agregar_archivo(&zip_entry, limpio.as_bytes())?;
                files_included.push(zip_entry);
            }
        }
    }

    // 5. Nota explicativa en español rioplatense
    let leeme = format!(
        "Paquete de Diagnóstico de Mamba v{}\r\n\
        Generado 100 % localmente sin enviar datos a ningún servidor.\r\n\
        Sanitización de rutas de usuario: {}\r\n\
        Podés adjuntar este archivo en un Issue de GitHub en:\r\n\
        https://github.com/Mateo-Piedra22/Mamba/issues\r\n",
        env!("CARGO_PKG_VERSION"),
        if sanitize_user_paths {
            "ACTIVADA"
        } else {
            "DESACTIVADA"
        }
    );
    zip.agregar_archivo("LEEME.txt", leeme.as_bytes())?;
    files_included.push("LEEME.txt".to_owned());

    let raw_zip = zip.finalizar()?;
    fs::write(&zip_path, &raw_zip).map_err(|source| MambaError::Io {
        contexto: format!("escribir paquete de diagnóstico {}", zip_path.display()),
        source,
    })?;

    Ok(ExportDiagnosticsResult {
        zip_path: zip_path.to_string_lossy().into_owned(),
        size_bytes: raw_zip.len() as u64,
        files_included,
        sanitized: sanitize_user_paths,
    })
}

/// Sanitiza rutas personales de Windows (`C:\Users\<usuario>` → `C:\Users\<USUARIO>`) y
/// reemplaza el nombre de usuario actual del sistema si está presente.
#[must_use]
pub fn sanitizar_texto(texto: &str, sanitize_user_paths: bool) -> String {
    if !sanitize_user_paths {
        return texto.to_owned();
    }

    let mut out = reemplazar_rutas_users(texto);
    if let Ok(user) = std::env::var("USERNAME")
        && user.len() >= 3
    {
        out = out.replace(&format!("\\{user}\\"), "\\<USUARIO>\\");
        out = out.replace(&format!("/{user}/"), "/<USUARIO>/");
    }
    out
}

fn sanitizar_config_toml(raw: &str, sanitize_user_paths: bool) -> String {
    let mut lineas = Vec::new();
    for linea in raw.lines() {
        let lower = linea.to_ascii_lowercase();
        let es_secreto = (lower.contains("secret")
            || lower.contains("token")
            || lower.contains("password")
            || lower.contains("private_key")
            || lower.contains("webhook_url"))
            && linea.contains('=');
        if es_secreto && let Some((clave, _)) = linea.split_once('=') {
            lineas.push(format!("{clave}= \"<REDACTADO>\""));
            continue;
        }
        lineas.push(sanitizar_texto(linea, sanitize_user_paths));
    }
    lineas.join("\n")
}

fn reemplazar_rutas_users(input: &str) -> String {
    let mut resultado = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let lower: Vec<char> = input.to_ascii_lowercase().chars().collect();
    let mut i = 0;

    while i < chars.len() {
        if coincide_prefijo_users(&lower[i..]) {
            // Copiar "Users\" o "Users/"
            for k in 0..6 {
                resultado.push(chars[i + k]);
            }
            i += 6;
            // Omitir el segmento de nombre de usuario hasta el próximo separador o delimitador
            let mut omitido = false;
            while i < chars.len()
                && !matches!(
                    chars[i],
                    '\\' | '/' | '"' | '\'' | ' ' | '\t' | '\r' | '\n' | ',' | ')'
                )
            {
                i += 1;
                omitido = true;
            }
            if omitido {
                resultado.push_str("<USUARIO>");
            }
        } else {
            resultado.push(chars[i]);
            i += 1;
        }
    }

    resultado
}

fn coincide_prefijo_users(slice: &[char]) -> bool {
    slice.len() >= 7
        && slice[0] == 'u'
        && slice[1] == 's'
        && slice[2] == 'e'
        && slice[3] == 'r'
        && slice[4] == 's'
        && (slice[5] == '\\' || slice[5] == '/')
}

fn leer_version_windows_legible() -> String {
    std::env::var("OS").unwrap_or_else(|_| "Windows_NT".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mamba_common::ipc::{DaemonMode, FivemAudioMode, TrayState};
    use mamba_common::types::{Milliseconds, Pid};

    #[test]
    fn sanitiza_rutas_de_usuario_y_exporta_zip_valido() {
        let base = std::env::temp_dir().join("mamba_diag_bundle_test");
        let _ = fs::remove_dir_all(&base);
        assert!(fs::create_dir_all(base.join("logs")).is_ok());
        assert!(
            fs::write(
                base.join("logs").join("mamba-daemon.log"),
                "INFO guardando clip en C:\\Users\\JuanPerez\\Videos\\Mamba\\clip.mp4\n",
            )
            .is_ok()
        );

        let mut cfg = MambaConfig::default();
        cfg.storage.recordings_dir = Some(r"C:\Users\JuanPerez\Videos\Mamba".to_owned());

        let status = DaemonStatus {
            mode: DaemonMode::Idle,
            tray_state: TrayState::Idle,
            active_game: None,
            encoder: "NVIDIA NVENC H.264".to_owned(),
            ram_mb: 11.4,
            cpu_pct: 0.04,
            gpu_enc_pct: 0.0,
            dropped_frames: 0,
            replay_fill_sec: 0,
            disk_free_gb: 250.0,
            daemon_pid: Pid(4242),
            pipe_name: r"\\.\pipe\mamba-control-v1-test".to_owned(),
            vu_shm_name: r"Local\MambaVuShmV1-test".to_owned(),
            uptime_ms: Milliseconds(12_000),
        };

        let audio = ListAudioSessionsResult {
            sessions: vec![],
            fivem_mode: FivemAudioMode::ProSplit,
            process_loopback_supported: true,
            channels: vec![],
            warnings: vec![],
        };

        let res = exportar_paquete_diagnostico(&base, &cfg, &status, &audio, &[], true);
        assert!(res.is_ok());
        if let Ok(bundle) = res {
            assert!(bundle.sanitized);
            assert!(bundle.size_bytes > 100);
            assert!(bundle.files_included.iter().any(|f| f == "sistema.json"));
            assert!(
                bundle
                    .files_included
                    .iter()
                    .any(|f| f == "config_sanitizado.toml")
            );
            assert!(
                bundle
                    .files_included
                    .iter()
                    .any(|f| f == "logs/mamba-daemon.log")
            );
            let raw = fs::read(&bundle.zip_path);
            assert!(raw.is_ok());
            if let Ok(bytes) = raw {
                assert!(bytes.starts_with(b"PK\x03\x04"));
            }
        }

        // Verificar sanitización directa
        let limpio = sanitizar_texto(
            r"Guardado en C:\Users\JuanPerez\Videos\Mamba\clip.mp4",
            true,
        );
        assert!(!limpio.contains("JuanPerez"));
        assert!(limpio.contains(r"Users\<USUARIO>\Videos"));

        let _ = fs::remove_dir_all(&base);
    }
}
