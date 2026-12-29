//! Puerto hexagonal de transporte HTTP/HTTPS para `latest.json` e instaladores `.exe`.
//!
//! Solo se permite HTTPS en producción; el transporte real usa `ureq` (síncrono, liviano,
//! `#![forbid(unsafe_code)]`, sin arrastrar runtime async `tokio` al daemon).

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use mamba_common::config::UpdateChannel;
use mamba_common::error::MambaError;
use mamba_common::updater_ipc::ReleaseManifest;

/// URL oficial del manifiesto `latest.json` para el canal Estable en GitHub Releases.
pub const DEFAULT_STABLE_MANIFEST_URL: &str =
    "https://github.com/Mateo-Piedra22/Mamba/releases/latest/download/latest.json";

/// URL oficial del manifiesto `latest.json` para el canal Beta / Pre-release.
pub const DEFAULT_BETA_MANIFEST_URL: &str =
    "https://github.com/Mateo-Piedra22/Mamba/releases/download/beta/latest.json";

/// Tamaño máximo permitido del manifiesto JSON (256 KiB).
const MAX_MANIFEST_BYTES: u64 = 256 * 1024;

/// Tamaño máximo permitido de un instalador descargado (50 MiB como techo de seguridad).
const MAX_INSTALLER_BYTES: u64 = 50 * 1024 * 1024;

/// Progreso incremental de descarga reportado al estado del actualizador.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DownloadProgress {
    /// Bytes escritos hasta el momento.
    pub downloaded_bytes: u64,
    /// Tamaño total esperado en bytes (`0` si el servidor no envió `Content-Length`).
    pub total_bytes: u64,
    /// Velocidad sostenida de descarga en MB/s.
    pub speed_mbps: f64,
}

/// Resuelve la URL de `latest.json` según el canal seleccionado (permite override en entorno
/// mediante `MAMBA_UPDATER_MANIFEST_URL` para pruebas de staging locales).
#[must_use]
pub fn url_manifiesto_para_canal(channel: UpdateChannel) -> String {
    if let Ok(custom) = std::env::var("MAMBA_UPDATER_MANIFEST_URL")
        && !custom.trim().is_empty()
    {
        return custom.trim().to_owned();
    }
    match channel {
        UpdateChannel::Stable => DEFAULT_STABLE_MANIFEST_URL.to_owned(),
        UpdateChannel::Beta => DEFAULT_BETA_MANIFEST_URL.to_owned(),
    }
}

/// Puerto hexagonal de descarga de manifiestos e instaladores (testeable con *Fake* en CI).
pub trait ReleaseTransport: Send + Sync {
    /// Descarga y deserializa `latest.json` desde `url`.
    fn fetch_latest_manifest(&self, url: &str) -> Result<ReleaseManifest, MambaError>;

    /// Descarga el instalador desde `url` hacia `dest` reportando progreso incremental.
    fn download_file(
        &self,
        url: &str,
        dest: &Path,
        on_progress: &mut dyn FnMut(DownloadProgress),
    ) -> Result<u64, MambaError>;
}

/// Adaptador HTTP/TLS real basado en `ureq` con timeouts estrictos y validación de esquema URL.
#[derive(Debug, Clone)]
pub struct HttpReleaseTransport {
    user_agent: String,
    allow_localhost_http: bool,
    timeout: Duration,
}

impl Default for HttpReleaseTransport {
    fn default() -> Self {
        Self::nuevo()
    }
}

impl HttpReleaseTransport {
    /// Construye el cliente oficial HTTPS-only para GitHub Releases.
    #[must_use]
    pub fn nuevo() -> Self {
        Self {
            user_agent: format!("Mamba-Updater/{}", env!("CARGO_PKG_VERSION")),
            allow_localhost_http: false,
            timeout: Duration::from_secs(20),
        }
    }

    /// Constructor exclusivo para pruebas locales contra `http://127.0.0.1` / `localhost`.
    #[must_use]
    pub fn con_localhost_http() -> Self {
        Self {
            allow_localhost_http: true,
            ..Self::nuevo()
        }
    }

    fn validar_url(&self, url: &str) -> Result<(), MambaError> {
        let trimmed = url.trim();
        if trimmed.starts_with("https://") {
            return Ok(());
        }
        if self.allow_localhost_http
            && (trimmed.starts_with("http://127.0.0.1:")
                || trimmed.starts_with("http://localhost:"))
        {
            return Ok(());
        }
        Err(MambaError::Updater {
            detalle: format!(
                "URL de actualización rechazada por política HTTPS obligatoria: '{trimmed}'"
            ),
        })
    }

    fn agente(&self) -> ureq::Agent {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(self.timeout)
            .user_agent(&self.user_agent)
            .build()
    }
}

impl ReleaseTransport for HttpReleaseTransport {
    fn fetch_latest_manifest(&self, url: &str) -> Result<ReleaseManifest, MambaError> {
        self.validar_url(url)?;
        let resp = self
            .agente()
            .get(url)
            .set("Accept", "application/json")
            .call()
            .map_err(|e| MambaError::Updater {
                detalle: format!("no se pudo consultar latest.json en GitHub Releases: {e}"),
            })?;

        let mut reader = resp.into_reader().take(MAX_MANIFEST_BYTES);
        let mut body = String::new();
        reader
            .read_to_string(&mut body)
            .map_err(|source| MambaError::Io {
                contexto: "leer respuesta de latest.json".to_owned(),
                source,
            })?;

        serde_json::from_str::<ReleaseManifest>(&body).map_err(|e| MambaError::Serializacion {
            detalle: format!("latest.json inválido: {e}"),
        })
    }

    fn download_file(
        &self,
        url: &str,
        dest: &Path,
        on_progress: &mut dyn FnMut(DownloadProgress),
    ) -> Result<u64, MambaError> {
        self.validar_url(url)?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|source| MambaError::Io {
                contexto: format!("crear carpeta de descarga {}", parent.display()),
                source,
            })?;
        }

        let resp = self
            .agente()
            .get(url)
            .call()
            .map_err(|e| MambaError::Updater {
                detalle: format!("error descargando instalador desde {url}: {e}"),
            })?;

        let total_bytes = resp
            .header("Content-Length")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);

        if total_bytes > MAX_INSTALLER_BYTES {
            return Err(MambaError::Updater {
                detalle: format!(
                    "el instalador supera el límite máximo permitido ({total_bytes} bytes)"
                ),
            });
        }

        let mut reader = resp.into_reader();
        let mut file = File::create(dest).map_err(|source| MambaError::Io {
            contexto: format!("crear archivo temporal {}", dest.display()),
            source,
        })?;

        let inicio = Instant::now();
        let mut buf = [0u8; 64 * 1024];
        let mut downloaded: u64 = 0;

        loop {
            let n = reader.read(&mut buf).map_err(|source| {
                let _ = fs::remove_file(dest);
                MambaError::Io {
                    contexto: "leer flujo de descarga del instalador".to_owned(),
                    source,
                }
            })?;
            if n == 0 {
                break;
            }
            downloaded = downloaded.saturating_add(n as u64);
            if downloaded > MAX_INSTALLER_BYTES {
                let _ = fs::remove_file(dest);
                return Err(MambaError::Updater {
                    detalle: "la descarga superó el tamaño máximo de seguridad".to_owned(),
                });
            }
            file.write_all(&buf[..n]).map_err(|source| {
                let _ = fs::remove_file(dest);
                MambaError::Io {
                    contexto: format!("escribir descarga en {}", dest.display()),
                    source,
                }
            })?;

            let elapsed_s = inicio.elapsed().as_secs_f64().max(0.001);
            let speed_mbps = (downloaded as f64 / 1_048_576.0) / elapsed_s;
            on_progress(DownloadProgress {
                downloaded_bytes: downloaded,
                total_bytes,
                speed_mbps,
            });
        }

        file.flush().map_err(|source| MambaError::Io {
            contexto: format!("volcar a disco {}", dest.display()),
            source,
        })?;

        Ok(downloaded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transporte_https_rechaza_http_plano_en_produccion() {
        let transport = HttpReleaseTransport::nuevo();
        let res = transport.fetch_latest_manifest("http://example.com/latest.json");
        assert!(res.is_err());
    }
}
