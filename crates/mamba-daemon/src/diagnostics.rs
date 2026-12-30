//! Exportador local del **Paquete de Diagnóstico Sanitizado (`.zip`)**.
//!
//! Genera un archivo `.zip` en `%LOCALAPPDATA%\Mamba\diagnostics\` listo para adjuntar
//! en un Issue de GitHub, incluyendo logs rotativos recientes sanitizados, versión real de
//! Windows, encoders GPU detectados, sesiones de audio WASAPI y `config.toml` sin rutas
//! personales, tokens ni credenciales.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use mamba_common::config::MambaConfig;
use mamba_common::error::MambaError;
use mamba_common::ipc::{DaemonStatus, ExportDiagnosticsResult, ListAudioSessionsResult};
use mamba_common::media::EncoderInfo;
use mamba_updater::ZipArchiveWriter;
use serde_json::json;
use tracing::warn;

use crate::sys::thread_prio::marca_temporal_local_compacta;

const MAX_LOG_FILES: usize = 3;
const MAX_LOG_BYTES_PER_FILE: usize = 512 * 1024;
const MAX_TOTAL_CONTENT_BYTES: usize = 4 * 1024 * 1024;

/// Genera un paquete de diagnóstico `.zip` sanitizado en `<data_dir>/diagnostics/`.
pub fn exportar_paquete_diagnostico(
    data_dir: &Path,
    config: &MambaConfig,
    status: &DaemonStatus,
    audio_sessions: &ListAudioSessionsResult,
    encoders: &[EncoderInfo],
    encoders_error: Option<&str>,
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
    let mut total_bytes = 0usize;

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
            "private_mb": status.private_mb,
            "cpu_pct": status.cpu_pct,
            "dropped_frames": status.dropped_frames,
            "replay_fill_sec": status.replay_fill_sec,
            "disk_free_gb": status.disk_free_gb,
            "uptime_ms": status.uptime_ms,
            "tray_ok": status.tray_ok,
            "ipc_ok": status.ipc_ok,
            "watcher_ok": status.watcher_ok,
            "hud_ok": status.hud_ok,
            "replay_ring_ok": status.replay_ring_ok,
        },
        "encoders": encoders,
        "encoders_error": encoders_error,
    });
    let sistema_txt = sanitizar_texto(
        &serde_json::to_string_pretty(&os_info).unwrap_or_else(|_| "{}".to_owned()),
        sanitize_user_paths,
    );
    total_bytes += sistema_txt.len();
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
    total_bytes += audio_txt.len();
    zip.agregar_archivo("audio_sesiones.json", audio_txt.as_bytes())?;
    files_included.push("audio_sesiones.json".to_owned());

    // 3. config.toml sanitizado (secretos siempre redactados)
    let cfg_raw = toml::to_string_pretty(config).unwrap_or_else(|_| String::new());
    let cfg_clean = sanitizar_config_toml(&cfg_raw, sanitize_user_paths);
    total_bytes += cfg_clean.len();
    zip.agregar_archivo("config_sanitizado.toml", cfg_clean.as_bytes())?;
    files_included.push("config_sanitizado.toml".to_owned());

    // 4. Logs rotativos recientes (sólo mamba-daemon.log*, máx. 3 archivos, cola de 512 KiB)
    let logs_dir = data_dir.join("logs");
    if logs_dir.is_dir()
        && let Ok(entries) = fs::read_dir(&logs_dir)
    {
        let mut archivos: Vec<_> = entries
            .flatten()
            .filter(|e| {
                let nombre = e.file_name().to_string_lossy().to_ascii_lowercase();
                e.path().is_file() && nombre.starts_with("mamba-daemon.log")
            })
            .collect();
        archivos.sort_by_key(|e| {
            std::cmp::Reverse(
                e.metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH),
            )
        });

        for entry in archivos.into_iter().take(MAX_LOG_FILES) {
            if total_bytes >= MAX_TOTAL_CONTENT_BYTES {
                break;
            }
            let path = entry.path();
            match leer_cola_archivo(&path, MAX_LOG_BYTES_PER_FILE) {
                Ok(bytes) => {
                    let texto = String::from_utf8_lossy(&bytes);
                    let limpio = sanitizar_texto(&texto, sanitize_user_paths);
                    let recorte = MAX_TOTAL_CONTENT_BYTES.saturating_sub(total_bytes);
                    let contenido = if limpio.len() > recorte {
                        &limpio[..recorte]
                    } else {
                        &limpio
                    };
                    total_bytes += contenido.len();
                    let nombre = entry.file_name().to_string_lossy().into_owned();
                    let zip_entry = format!("logs/{nombre}");
                    zip.agregar_archivo(&zip_entry, contenido.as_bytes())?;
                    files_included.push(zip_entry);
                }
                Err(err) => {
                    warn!(ruta = %path.display(), error = %err, "No se pudo leer log para diagnóstico");
                }
            }
        }
    }

    // 5. Nota explicativa en español rioplatense
    let leeme = format!(
        "Paquete de Diagnóstico de Mamba v{}\r\n\
        Generado 100 % localmente sin enviar datos a ningún servidor.\r\n\
        Sanitización de rutas de usuario: {} (los secretos siempre se redactan)\r\n\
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

/// Lee sólo la cola de `max_bytes` de un archivo usando `seek` (sin cargarlo completo en memoria).
fn leer_cola_archivo(path: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    let mut archivo = File::open(path)?;
    let len = archivo.metadata()?.len();
    let inicio = len.saturating_sub(u64::try_from(max_bytes).unwrap_or(u64::MAX));
    archivo.seek(SeekFrom::Start(inicio))?;
    let mut buffer = Vec::with_capacity(max_bytes.min(usize::try_from(len).unwrap_or(max_bytes)));
    archivo.read_to_end(&mut buffer)?;
    Ok(buffer)
}

/// Sanitiza texto: rutas de cualquier usuario, `%USERPROFILE%`, tokens, credenciales,
/// URLs con query, e-mails y hostname. Los secretos se redactan SIEMPRE, incluso si
/// `sanitize_user_paths` es `false`.
#[must_use]
pub fn sanitizar_texto(texto: &str, sanitize_user_paths: bool) -> String {
    let mut out = redactar_secretos(texto);
    if sanitize_user_paths {
        out = reemplazar_rutas_users(&out);
        out = out.replace("%USERPROFILE%", "<USERPROFILE>");
        if let Ok(user) = std::env::var("USERNAME")
            && user.len() >= 3
        {
            out = out.replace(&format!("\\{user}\\"), "\\<USUARIO>\\");
            out = out.replace(&format!("/{user}/"), "/<USUARIO>/");
        }
    }
    out
}

fn sanitizar_config_toml(raw: &str, sanitize_user_paths: bool) -> String {
    let mut lineas = Vec::new();
    let mut en_multilinea = false;
    for linea in raw.lines() {
        let lower = linea.to_ascii_lowercase();
        let clave_sensible = lower.contains("secret")
            || lower.contains("token")
            || lower.contains("password")
            || lower.contains("private_key")
            || lower.contains("webhook_url")
            || lower.contains("authorization")
            || lower.contains("api_key")
            || lower.contains("credential");
        if en_multilinea {
            lineas.push("<REDACTADO>".to_owned());
            if linea.matches("\"\"\"").count() % 2 == 1 || linea.matches("'''").count() % 2 == 1 {
                en_multilinea = false;
            }
            continue;
        }
        if clave_sensible && let Some((clave, valor)) = linea.split_once('=') {
            lineas.push(format!("{clave}= \"<REDACTADO>\""));
            let triple_doble = valor.matches("\"\"\"").count() % 2 == 1;
            let triple_simple = valor.matches("'''").count() % 2 == 1;
            if triple_doble || triple_simple {
                en_multilinea = true;
            }
            continue;
        }
        lineas.push(sanitizar_texto(linea, sanitize_user_paths));
    }
    lineas.join("\n")
}

fn redactar_secretos(input: &str) -> String {
    let mut out = input.to_owned();

    // Tokens conocidos y asignaciones clave=valor / Authorization
    for marcador in [
        "ghp_",
        "github_pat_",
        "gho_",
        "sk-",
        "Bearer ",
        "token=",
        "access_token=",
        "refresh_token=",
        "password=",
        "secret=",
        "api_key=",
        "apikey=",
        "authorization:",
        "Authorization:",
    ] {
        out = redactar_valor_despues_de(&out, marcador);
    }

    // URLs: ocultar userinfo y query string
    out = redactar_urls(&out);

    // E-mails
    out = redactar_emails(&out);

    // Hostname del equipo
    if let Ok(host) = std::env::var("COMPUTERNAME")
        && host.len() >= 3
    {
        out = out.replace(&host, "<HOST>");
    }
    out
}

fn redactar_valor_despues_de(input: &str, marcador: &str) -> String {
    let mut resultado = String::with_capacity(input.len());
    let mut resto = input;
    while let Some(pos) = resto.find(marcador) {
        let (antes, desde) = resto.split_at(pos);
        resultado.push_str(antes);
        resultado.push_str(marcador);
        let tras = &desde[marcador.len()..];
        let espacios = tras.len() - tras.trim_start().len();
        resultado.push_str(&tras[..espacios]);
        let tras = &tras[espacios..];
        // Consumir el valor hasta delimitador de línea/espacio/comilla/coma
        let fin = tras
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | '}' | ']' | '&'))
            .unwrap_or(tras.len());
        if fin > 0 {
            resultado.push_str("<REDACTADO>");
        }
        resto = &tras[fin..];
    }
    resultado.push_str(resto);
    resultado
}

fn redactar_urls(input: &str) -> String {
    let mut resultado = String::with_capacity(input.len());
    let mut resto = input;
    while let Some(pos) = resto.find("http") {
        let (antes, desde) = resto.split_at(pos);
        resultado.push_str(antes);
        let es_url = desde.starts_with("http://") || desde.starts_with("https://");
        if !es_url {
            resultado.push('h');
            resto = &desde[1..];
            continue;
        }
        let fin = desde
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | '>' | ']'))
            .unwrap_or(desde.len());
        let url = &desde[..fin];
        let (base, query) = match url.split_once('?') {
            Some((b, _)) => (b, true),
            None => (url, false),
        };
        // Ocultar credenciales embebidas (https://user:pass@host)
        let base_limpia = if let Some(esquema) = base.find("://") {
            let tras = &base[esquema + 3..];
            if let Some(arroba) = tras.find('@') {
                format!(
                    "{}://<CREDENCIALES>@{}",
                    &base[..esquema],
                    &tras[arroba + 1..]
                )
            } else {
                base.to_owned()
            }
        } else {
            base.to_owned()
        };
        resultado.push_str(&base_limpia);
        if query {
            resultado.push_str("?<QUERY_REDACTADA>");
        }
        resto = &desde[fin..];
    }
    resultado.push_str(resto);
    resultado
}

fn redactar_emails(input: &str) -> String {
    let mut resultado = String::new();
    for token in input.split_inclusive(|c: char| {
        c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ',' | '(' | ')')
    }) {
        let es_email = token
            .find('@')
            .is_some_and(|at| at > 0 && token[at + 1..].contains('.') && !token.contains("://"));
        if es_email {
            let sufijo = token
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ',' | '(' | ')')
                })
                .map_or("", |i| &token[i..]);
            resultado.push_str("<EMAIL>");
            resultado.push_str(sufijo);
        } else {
            resultado.push_str(token);
        }
    }
    resultado
}

fn reemplazar_rutas_users(input: &str) -> String {
    let mut resultado = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let lower: Vec<char> = input.to_ascii_lowercase().chars().collect();
    let mut i = 0;

    while i < chars.len() {
        if coincide_prefijo_users(&lower[i..]) {
            for k in 0..6 {
                resultado.push(chars[i + k]);
            }
            i += 6;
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

/// Lee la versión real de Windows desde el Registro (`ProductName` + `CurrentBuildNumber`).
fn leer_version_windows_legible() -> String {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::ERROR_SUCCESS;
        use windows::Win32::System::Registry::HKEY;
        use windows::Win32::System::Registry::{
            HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
        };
        use windows::core::PCWSTR;

        fn leer_valor(clave: HKEY, nombre: &str) -> Option<String> {
            let wide = crate::sys::to_wide_null(nombre);
            let mut tipo = windows::Win32::System::Registry::REG_VALUE_TYPE(0);
            let mut tamano: u32 = 0;
            // SAFETY: Primera consulta de tamaño con buffer nulo.
            let res = unsafe {
                RegQueryValueExW(
                    clave,
                    PCWSTR(wide.as_ptr()),
                    None,
                    Some(&mut tipo),
                    None,
                    Some(&mut tamano),
                )
            };
            if res != ERROR_SUCCESS || tamano == 0 {
                return None;
            }
            let mut buffer = vec![0u8; tamano as usize];
            // SAFETY: `buffer` tiene `tamano` bytes disponibles.
            let res = unsafe {
                RegQueryValueExW(
                    clave,
                    PCWSTR(wide.as_ptr()),
                    None,
                    Some(&mut tipo),
                    Some(buffer.as_mut_ptr()),
                    Some(&mut tamano),
                )
            };
            if res != ERROR_SUCCESS || tipo != REG_SZ {
                return None;
            }
            let u16s: Vec<u16> = buffer
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|c| *c != 0)
                .collect();
            Some(String::from_utf16_lossy(&u16s))
        }

        let subclave = crate::sys::to_wide_null(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
        let mut clave = HKEY::default();
        // SAFETY: `subclave` es UTF-16 terminado en nulo; `clave` recibe el handle abierto.
        let abierto = unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(subclave.as_ptr()),
                Some(0),
                KEY_READ,
                &mut clave,
            )
        };
        if abierto == ERROR_SUCCESS {
            let producto = leer_valor(clave, "ProductName");
            let build = leer_valor(clave, "CurrentBuildNumber");
            let ubr = leer_valor(clave, "UBR");
            // SAFETY: `clave` fue abierta con éxito por `RegOpenKeyExW`.
            let _ = unsafe { RegCloseKey(clave) };
            if let Some(nombre) = producto {
                let sufijo_build = match (build, ubr) {
                    (Some(b), Some(u)) => format!(" (build {b}.{u})"),
                    (Some(b), None) => format!(" (build {b})"),
                    _ => String::new(),
                };
                return format!("{nombre}{sufijo_build}");
            }
        }
        "Windows (versión no disponible)".to_owned()
    }
    #[cfg(not(windows))]
    {
        "Windows (no aplica)".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mamba_common::ipc::{AudioCaptureHealth, DaemonMode, FivemAudioMode, TrayState};
    use mamba_common::types::{Milliseconds, Pid};

    fn status_demo() -> DaemonStatus {
        DaemonStatus {
            mode: DaemonMode::Idle,
            tray_state: TrayState::Idle,
            active_game: None,
            encoder: "NVIDIA NVENC H.264".to_owned(),
            ram_mb: 11.4,
            private_mb: 9.8,
            cpu_pct: 0.04,
            gpu_enc_pct: None,
            dropped_frames: 0,
            replay_fill_sec: 0,
            disk_free_gb: 250.0,
            daemon_pid: Pid(4242),
            pipe_name: r"\\.\pipe\mamba-control-v1-test".to_owned(),
            vu_shm_name: r"Local\MambaVuShmV1-test".to_owned(),
            uptime_ms: Milliseconds(12_000),
            tray_ok: true,
            ipc_ok: true,
            watcher_ok: true,
            hud_ok: false,
            replay_ring_ok: false,
            last_error: None,
            audio_health: AudioCaptureHealth::default(),
        }
    }

    #[test]
    fn sanitiza_rutas_de_usuario_y_exporta_zip_valido() {
        let base = std::env::temp_dir().join("mamba_diag_bundle_test");
        let _ = fs::remove_dir_all(&base);
        assert!(fs::create_dir_all(base.join("logs")).is_ok());
        assert!(
            fs::write(
                base.join("logs").join("mamba-daemon.log"),
                "INFO guardando clip en C:\\Users\\JuanPerez\\Videos\\Mamba\\clip.mp4 token=abc123\n",
            )
            .is_ok()
        );

        let mut cfg = MambaConfig::default();
        cfg.storage.recordings_dir = Some(r"C:\Users\JuanPerez\Videos\Mamba".to_owned());

        let audio = ListAudioSessionsResult {
            sessions: vec![],
            fivem_mode: FivemAudioMode::ProSplit,
            process_loopback_supported: true,
            channels: vec![],
            warnings: vec![],
            health: AudioCaptureHealth::default(),
        };

        let res =
            exportar_paquete_diagnostico(&base, &cfg, &status_demo(), &audio, &[], None, true);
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

        let limpio = sanitizar_texto(
            r"Guardado en C:\Users\JuanPerez\Videos\Mamba\clip.mp4",
            true,
        );
        assert!(!limpio.contains("JuanPerez"));
        assert!(limpio.contains(r"Users\<USUARIO>\Videos"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn redacta_secretos_emails_urls_y_rutas_siempre() {
        let entrada = "token=ghp_secreto123 Authorization: Bearer eyJabc.def mail: mateo@example.com https://user:pass@host.tld/path?token=xyz&a=1 C:\\Users\\OtroUsuario\\file.txt";
        let limpio = sanitizar_texto(entrada, false);
        assert!(!limpio.contains("ghp_secreto123"));
        assert!(!limpio.contains("eyJabc.def"));
        assert!(!limpio.contains("mateo@example.com"));
        assert!(!limpio.contains("user:pass"));
        assert!(!limpio.contains("token=xyz"));
        assert!(limpio.contains("<REDACTADO>"));
        assert!(limpio.contains("<EMAIL>"));
        assert!(limpio.contains("<CREDENCIALES>"));
        assert!(limpio.contains("<QUERY_REDACTADA>"));
    }
}
