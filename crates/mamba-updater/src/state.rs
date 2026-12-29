//! Máquina de estados segura del actualizador automático de Mamba.
//!
//! Reglas inquebrantables:
//! 1. Jamás aplica ni reinicia Mamba si el daemon está grabando (`Recording`, `Saving`,
//!    `Finalizing`) o si hay un juego activo (`active_game.is_some()`).
//! 2. Nunca instala sin pasar antes verificación doble `SHA-256` + `Ed25519`.
//! 3. Crea respaldo automático `backup-vX.Y.Z/` antes de ejecutar el instalador `/S`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use mamba_common::config::{UpdateChannel, UpdateMode};
use mamba_common::error::MambaError;
use mamba_common::ipc::DaemonMode;
use mamba_common::updater_ipc::{
    ReleaseManifest, UpdaterCheckResult, UpdaterDownloadResult, UpdaterInstallResult, UpdaterPhase,
    UpdaterStatusResult,
};
use semver::Version;
use tracing::{info, warn};

use crate::backup::crear_respaldo_pre_actualizacion;
use crate::changelog::{
    cargar_historial_offline, fusionar_y_guardar_historial, historial_embebido,
};
use crate::crypto::{PLATFORM_WINDOWS_X64, clave_publica_embebida, verificar_artefacto_completo};
use crate::transport::{
    DownloadProgress, HttpReleaseTransport, ReleaseTransport, url_manifiesto_para_canal,
};

/// Puerto hexagonal para ejecutar el instalador NSIS silencioso (`/S`) tras verificar firmas.
pub trait InstallerLauncher: Send + Sync {
    /// Lanza el instalador verificado de forma silenciosa y no bloqueante.
    fn lanzar_instalador_silencioso(&self, installer_path: &Path) -> Result<(), MambaError>;
}

/// Adaptador de producción que ejecuta `Mamba-Setup-X.Y.Z-x64.exe /S`.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessInstallerLauncher;

impl InstallerLauncher for ProcessInstallerLauncher {
    fn lanzar_instalador_silencioso(&self, installer_path: &Path) -> Result<(), MambaError> {
        if !installer_path.is_file() {
            return Err(MambaError::Updater {
                detalle: format!(
                    "el instalador verificado no existe en {}",
                    installer_path.display()
                ),
            });
        }
        Command::new(installer_path)
            .arg("/S")
            .spawn()
            .map_err(|source| MambaError::Io {
                contexto: format!("iniciar instalador silencioso {}", installer_path.display()),
                source,
            })?;
        Ok(())
    }
}

/// Evalúa si es 100 % seguro reiniciar y aplicar una actualización en este instante.
///
/// Devuelve `Ok(())` únicamente si no hay grabación en curso ni juego detectado activo;
/// de lo contrario devuelve el motivo en español para mostrar en la UI.
pub fn es_seguro_aplicar_actualizacion(
    daemon_mode: DaemonMode,
    active_game: Option<&str>,
) -> Result<(), String> {
    match daemon_mode {
        DaemonMode::Recording => {
            return Err(
                "Hay una grabación en curso. La actualización se aplicará automáticamente al finalizar."
                    .to_owned(),
            );
        }
        DaemonMode::Saving | DaemonMode::Finalizing => {
            return Err(
                "Se está finalizando un clip en disco. Esperando a completar la escritura."
                    .to_owned(),
            );
        }
        DaemonMode::Idle | DaemonMode::ReplayArmed => {}
    }

    if let Some(game) = active_game.filter(|g| !g.trim().is_empty()) {
        return Err(format!(
            "Juego activo detectado ({game}). La actualización se aplicará al cerrar el juego."
        ));
    }

    Ok(())
}

/// Gestor principal del ciclo de vida del Auto-Updater Ed25519 y Changelogs offline.
pub struct UpdaterManager {
    current_version: String,
    data_dir: PathBuf,
    public_key: [u8; 32],
    phase: UpdaterPhase,
    channel: UpdateChannel,
    mode: UpdateMode,
    downloaded_bytes: u64,
    total_bytes: u64,
    speed_mbps: f64,
    sha256_verified: bool,
    ed25519_verified: bool,
    deferred_reason: Option<String>,
    last_error: Option<String>,
    backup_path: Option<PathBuf>,
    verified_installer_path: Option<PathBuf>,
    pending_release: Option<ReleaseManifest>,
    history: Vec<ReleaseManifest>,
    manifest_url_override: Option<String>,
}

impl UpdaterManager {
    /// Construye el gestor usando la clave pública Ed25519 oficial embebida y la versión actual.
    #[must_use]
    pub fn nuevo(
        current_version: String,
        data_dir: PathBuf,
        channel: UpdateChannel,
        mode: UpdateMode,
    ) -> Self {
        let public_key = clave_publica_embebida().unwrap_or([0u8; 32]);
        Self::con_clave_publica(current_version, data_dir, channel, mode, public_key)
    }

    /// Construye el gestor con clave pública inyectable (útil en tests de seguridad y staging).
    #[must_use]
    pub fn con_clave_publica(
        current_version: String,
        data_dir: PathBuf,
        channel: UpdateChannel,
        mode: UpdateMode,
        public_key: [u8; 32],
    ) -> Self {
        let history_path = data_dir.join("changelog-history.json");
        let history =
            cargar_historial_offline(&history_path).unwrap_or_else(|_| historial_embebido());

        Self {
            current_version,
            data_dir,
            public_key,
            phase: UpdaterPhase::Idle,
            channel,
            mode,
            downloaded_bytes: 0,
            total_bytes: 0,
            speed_mbps: 0.0,
            sha256_verified: false,
            ed25519_verified: false,
            deferred_reason: None,
            last_error: None,
            backup_path: None,
            verified_installer_path: None,
            pending_release: None,
            history,
            manifest_url_override: None,
        }
    }

    /// Define una URL explícita de manifiesto (exclusivo para pruebas de integración locales).
    pub fn set_manifest_url_override(&mut self, url: Option<String>) {
        self.manifest_url_override = url;
    }

    /// Sincroniza canal y modo cuando el usuario edita `config.toml`.
    pub fn actualizar_preferencias(&mut self, channel: UpdateChannel, mode: UpdateMode) {
        self.channel = channel;
        self.mode = mode;
    }

    /// Fase actual de la máquina de estados.
    #[must_use]
    pub const fn phase(&self) -> UpdaterPhase {
        self.phase
    }

    /// Construye la fotografía de estado completa para `updater.status` y la Vista 6 de UI.
    #[must_use]
    pub fn estado_snapshot(
        &self,
        daemon_mode: DaemonMode,
        active_game: Option<&str>,
        show_whats_new_pref: bool,
        last_seen_version: Option<&str>,
    ) -> UpdaterStatusResult {
        let safety = es_seguro_aplicar_actualizacion(daemon_mode, active_game);
        let can_apply_now = safety.is_ok();
        let deferred_reason = self.deferred_reason.clone().or_else(|| safety.err());

        let show_whats_new_modal = show_whats_new_pref
            && last_seen_version
                .map(|seen| seen != self.current_version)
                .unwrap_or(true);

        let whats_new_release = self
            .history
            .iter()
            .find(|r| r.version == self.current_version)
            .cloned()
            .or_else(|| self.history.first().cloned());

        UpdaterStatusResult {
            phase: self.phase,
            current_version: self.current_version.clone(),
            channel: self.channel,
            mode: self.mode,
            downloaded_bytes: self.downloaded_bytes,
            total_bytes: self.total_bytes,
            speed_mbps: self.speed_mbps,
            sha256_verified: self.sha256_verified,
            ed25519_verified: self.ed25519_verified,
            can_apply_now,
            deferred_reason,
            last_error: self.last_error.clone(),
            backup_path: self
                .backup_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            pending_release: self.pending_release.clone(),
            history: self.history.clone(),
            show_whats_new_modal,
            whats_new_release,
        }
    }

    /// Consulta `latest.json` usando el transporte por defecto (`HttpReleaseTransport`).
    pub fn comprobar_con_http(
        &mut self,
        channel: UpdateChannel,
        force: bool,
        daemon_mode: DaemonMode,
        active_game: Option<&str>,
        show_whats_new_pref: bool,
        last_seen_version: Option<&str>,
    ) -> Result<UpdaterCheckResult, MambaError> {
        let transport = HttpReleaseTransport::nuevo();
        self.comprobar_actualizaciones(
            &transport,
            channel,
            force,
            daemon_mode,
            active_game,
            show_whats_new_pref,
            last_seen_version,
        )
    }

    /// Consulta `latest.json` respetando canal (`Stable`/`Beta`) y modo (`Auto`/`Notify`/`Manual`).
    #[allow(clippy::too_many_arguments)]
    pub fn comprobar_actualizaciones(
        &mut self,
        transport: &dyn ReleaseTransport,
        channel: UpdateChannel,
        force: bool,
        daemon_mode: DaemonMode,
        active_game: Option<&str>,
        show_whats_new_pref: bool,
        last_seen_version: Option<&str>,
    ) -> Result<UpdaterCheckResult, MambaError> {
        self.channel = channel;

        if self.mode == UpdateMode::Manual && !force {
            let status = self.estado_snapshot(
                daemon_mode,
                active_game,
                show_whats_new_pref,
                last_seen_version,
            );
            return Ok(UpdaterCheckResult {
                update_available: false,
                current_version: self.current_version.clone(),
                release: None,
                status,
            });
        }

        self.phase = UpdaterPhase::Checking;
        self.last_error = None;

        let url = self
            .manifest_url_override
            .clone()
            .unwrap_or_else(|| url_manifiesto_para_canal(channel));

        let manifest = match transport.fetch_latest_manifest(&url) {
            Ok(m) => m,
            Err(err) => {
                self.phase = UpdaterPhase::Idle;
                self.last_error = Some(err.to_string());
                return Err(err);
            }
        };

        // Guardar en historial offline para consulta sin internet
        let history_path = self.data_dir.join("changelog-history.json");
        if let Ok(updated_hist) =
            fusionar_y_guardar_historial(&history_path, std::slice::from_ref(&manifest))
        {
            self.history = updated_hist;
        }

        let is_newer = es_version_mas_reciente(&self.current_version, &manifest.version, channel)?;
        if is_newer {
            self.phase = UpdaterPhase::UpdateAvailable;
            self.pending_release = Some(manifest.clone());
            self.sha256_verified = false;
            self.ed25519_verified = false;
            self.verified_installer_path = None;
            info!(
                actual = %self.current_version,
                nueva = %manifest.version,
                "Nueva actualización de Mamba detectada"
            );
        } else {
            self.phase = UpdaterPhase::UpToDate;
            self.pending_release = None;
        }

        let status = self.estado_snapshot(
            daemon_mode,
            active_game,
            show_whats_new_pref,
            last_seen_version,
        );
        Ok(UpdaterCheckResult {
            update_available: is_newer,
            current_version: self.current_version.clone(),
            release: if is_newer { Some(manifest) } else { None },
            status,
        })
    }

    /// Descarga el instalador de la versión pendiente y ejecuta verificación criptográfica doble
    /// (`SHA-256` + `Ed25519`). Si falla, borra el archivo temporal y pasa a `VerificationFailed`.
    pub fn descargar_y_verificar(
        &mut self,
        transport: &dyn ReleaseTransport,
        daemon_mode: DaemonMode,
        active_game: Option<&str>,
        show_whats_new_pref: bool,
        last_seen_version: Option<&str>,
    ) -> Result<UpdaterDownloadResult, MambaError> {
        let manifest = self
            .pending_release
            .clone()
            .ok_or_else(|| MambaError::Updater {
                detalle: "no hay ninguna actualización pendiente para descargar; consultá primero con updater.check".to_owned(),
            })?;

        let artifact = manifest
            .platforms
            .get(PLATFORM_WINDOWS_X64)
            .ok_or_else(|| MambaError::Updater {
                detalle: format!(
                    "el manifiesto v{} no contiene descarga para {PLATFORM_WINDOWS_X64}",
                    manifest.version
                ),
            })?;

        self.phase = UpdaterPhase::Downloading;
        self.downloaded_bytes = 0;
        self.total_bytes = artifact.size_bytes;
        self.speed_mbps = 0.0;
        self.sha256_verified = false;
        self.ed25519_verified = false;
        self.last_error = None;

        let updates_dir = self.data_dir.join("cache").join("updates");
        fs::create_dir_all(&updates_dir).map_err(|source| MambaError::Io {
            contexto: format!("crear carpeta de updates {}", updates_dir.display()),
            source,
        })?;

        let part_path = updates_dir.join(format!("Mamba-Setup-{}-x64.exe.part", manifest.version));
        let final_path = updates_dir.join(format!("Mamba-Setup-{}-x64.exe", manifest.version));

        let mut ultimo_progreso = DownloadProgress {
            downloaded_bytes: 0,
            total_bytes: artifact.size_bytes,
            speed_mbps: 0.0,
        };

        let mut cb = |p: DownloadProgress| {
            ultimo_progreso = p;
        };

        if let Err(err) = transport.download_file(&artifact.url, &part_path, &mut cb) {
            let _ = fs::remove_file(&part_path);
            self.phase = UpdaterPhase::UpdateAvailable;
            self.last_error = Some(err.to_string());
            return Err(err);
        }

        self.downloaded_bytes = ultimo_progreso.downloaded_bytes;
        if ultimo_progreso.total_bytes > 0 {
            self.total_bytes = ultimo_progreso.total_bytes;
        }
        self.speed_mbps = (ultimo_progreso.speed_mbps * 100.0).round() / 100.0;

        self.phase = UpdaterPhase::Verifying;
        let verification = match verificar_artefacto_completo(
            &part_path,
            &manifest,
            PLATFORM_WINDOWS_X64,
            &self.public_key,
        ) {
            Ok(v) => v,
            Err(err) => {
                // `verificar_artefacto_completo` ya eliminó `part_path`
                self.phase = UpdaterPhase::VerificationFailed;
                self.sha256_verified = false;
                self.ed25519_verified = false;
                self.verified_installer_path = None;
                self.last_error = Some(err.to_string());
                warn!(error = %err, "Verificación Ed25519/SHA-256 fallida; archivo temporal eliminado");
                return Err(err);
            }
        };

        if final_path.exists() {
            let _ = fs::remove_file(&final_path);
        }
        fs::rename(&part_path, &final_path).map_err(|source| MambaError::Io {
            contexto: format!("promover instalador verificado a {}", final_path.display()),
            source,
        })?;

        self.sha256_verified = true;
        self.ed25519_verified = verification.ed25519_verified;
        self.downloaded_bytes = verification.size_bytes;
        self.total_bytes = verification.size_bytes;
        self.verified_installer_path = Some(final_path.clone());
        self.phase = UpdaterPhase::ReadyToInstall;

        info!(
            version = %manifest.version,
            sha256 = %verification.sha256_hex,
            bytes = verification.size_bytes,
            "Instalador descargado y verificado (SHA-256 + Ed25519 ✓)"
        );

        let status = self.estado_snapshot(
            daemon_mode,
            active_game,
            show_whats_new_pref,
            last_seen_version,
        );
        Ok(UpdaterDownloadResult {
            verified: true,
            installer_path: final_path.to_string_lossy().into_owned(),
            sha256: verification.sha256_hex,
            ed25519_verified: verification.ed25519_verified,
            size_bytes: verification.size_bytes,
            status,
        })
    }

    /// Solicita aplicar la actualización ya verificada.
    ///
    /// Jamás reinicia ni ejecuta el instalador mientras haya grabación o juego activo:
    /// en ese escenario pasa a `DeferredWait` para aplicarla al terminar.
    #[allow(clippy::too_many_arguments)]
    pub fn solicitar_instalacion(
        &mut self,
        daemon_mode: DaemonMode,
        active_game: Option<&str>,
        defer_until_idle: bool,
        launcher: &dyn InstallerLauncher,
        show_whats_new_pref: bool,
        last_seen_version: Option<&str>,
    ) -> Result<UpdaterInstallResult, MambaError> {
        if !self.sha256_verified || !self.ed25519_verified {
            return Err(MambaError::Updater {
                detalle: "no se puede instalar una actualización sin verificación criptográfica SHA-256 + Ed25519 previa".to_owned(),
            });
        }

        let installer_path =
            self.verified_installer_path
                .clone()
                .ok_or_else(|| MambaError::Updater {
                    detalle: "no se encontró un instalador verificado listo para aplicar"
                        .to_owned(),
                })?;

        let safety = es_seguro_aplicar_actualizacion(daemon_mode, active_game);
        if defer_until_idle || safety.is_err() {
            let reason = safety.err().unwrap_or_else(|| {
                "Instalación programada para aplicarse al cerrar o terminar la grabación."
                    .to_owned()
            });
            self.phase = UpdaterPhase::DeferredWait;
            self.deferred_reason = Some(reason.clone());
            let status = self.estado_snapshot(
                daemon_mode,
                active_game,
                show_whats_new_pref,
                last_seen_version,
            );
            return Ok(UpdaterInstallResult {
                scheduled: true,
                applied_immediately: false,
                deferred: true,
                backup_path: self
                    .backup_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
                message: reason,
                status,
            });
        }

        self.aplicar_ahora(
            &installer_path,
            daemon_mode,
            active_game,
            launcher,
            show_whats_new_pref,
            last_seen_version,
        )
    }

    /// Llamado por `mamba-daemon` cuando termina una grabación o se cierra el juego activo.
    /// Si había una actualización en `DeferredWait`, ejecuta respaldo + instalador silencioso.
    pub fn notificar_inactivo(
        &mut self,
        daemon_mode: DaemonMode,
        active_game: Option<&str>,
        launcher: &dyn InstallerLauncher,
    ) -> Result<bool, MambaError> {
        if self.phase != UpdaterPhase::DeferredWait {
            return Ok(false);
        }
        if es_seguro_aplicar_actualizacion(daemon_mode, active_game).is_err() {
            return Ok(false);
        }
        let Some(installer_path) = self.verified_installer_path.clone() else {
            return Ok(false);
        };
        let _ = self.aplicar_ahora(
            &installer_path,
            daemon_mode,
            active_game,
            launcher,
            false,
            None,
        )?;
        Ok(true)
    }

    fn aplicar_ahora(
        &mut self,
        installer_path: &Path,
        daemon_mode: DaemonMode,
        active_game: Option<&str>,
        launcher: &dyn InstallerLauncher,
        show_whats_new_pref: bool,
        last_seen_version: Option<&str>,
    ) -> Result<UpdaterInstallResult, MambaError> {
        // Respaldo obligatorio antes de sobreescribir config.toml o migrar SQLite
        let backup_dir = crear_respaldo_pre_actualizacion(&self.data_dir, &self.current_version)?;
        self.backup_path = Some(backup_dir.clone());
        self.phase = UpdaterPhase::Applying;
        self.deferred_reason = None;

        launcher.lanzar_instalador_silencioso(installer_path)?;

        let status = self.estado_snapshot(
            daemon_mode,
            active_game,
            show_whats_new_pref,
            last_seen_version,
        );
        Ok(UpdaterInstallResult {
            scheduled: true,
            applied_immediately: true,
            deferred: false,
            backup_path: Some(backup_dir.to_string_lossy().into_owned()),
            message: format!(
                "Respaldo creado en {} e instalador silencioso iniciado.",
                backup_dir.display()
            ),
            status,
        })
    }
}

/// Compara dos versiones semánticas respetando las reglas del canal (`Stable` ignora pre-releases).
pub fn es_version_mas_reciente(
    actual: &str,
    remota: &str,
    channel: UpdateChannel,
) -> Result<bool, MambaError> {
    let cur =
        Version::parse(actual.trim().trim_start_matches('v')).map_err(|e| MambaError::Updater {
            detalle: format!("versión local inválida '{actual}': {e}"),
        })?;
    let rem =
        Version::parse(remota.trim().trim_start_matches('v')).map_err(|e| MambaError::Updater {
            detalle: format!("versión remota inválida '{remota}': {e}"),
        })?;

    if channel == UpdateChannel::Stable && !rem.pre.is_empty() {
        return Ok(false);
    }

    Ok(rem > cur)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64_STD;
    use ed25519_dalek::{Signer, SigningKey};
    use mamba_common::constants::{CONFIG_FILE_NAME, DB_FILE_NAME};
    use mamba_common::updater_ipc::PlatformArtifact;
    use sha2::{Digest, Sha256};

    use super::*;
    use crate::crypto::mensaje_canonico_manifiesto;

    struct FakeTransport {
        manifest: ReleaseManifest,
        payload: Vec<u8>,
    }

    impl ReleaseTransport for FakeTransport {
        fn fetch_latest_manifest(&self, _url: &str) -> Result<ReleaseManifest, MambaError> {
            Ok(self.manifest.clone())
        }

        fn download_file(
            &self,
            _url: &str,
            dest: &Path,
            on_progress: &mut dyn FnMut(DownloadProgress),
        ) -> Result<u64, MambaError> {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|source| MambaError::Io {
                    contexto: "crear parent fake".to_owned(),
                    source,
                })?;
            }
            fs::write(dest, &self.payload).map_err(|source| MambaError::Io {
                contexto: "escribir payload fake".to_owned(),
                source,
            })?;
            let total = self.payload.len() as u64;
            on_progress(DownloadProgress {
                downloaded_bytes: total,
                total_bytes: total,
                speed_mbps: 18.4,
            });
            Ok(total)
        }
    }

    struct FakeLauncher {
        launched: Arc<AtomicBool>,
    }

    impl InstallerLauncher for FakeLauncher {
        fn lanzar_instalador_silencioso(&self, _installer_path: &Path) -> Result<(), MambaError> {
            self.launched.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    fn crear_fixture_firmado(
        version: &str,
        payload: &[u8],
        corromper_firma: bool,
    ) -> ([u8; 32], ReleaseManifest) {
        let sk = SigningKey::from_bytes(&[0x77u8; 32]);
        let pk = sk.verifying_key().to_bytes();

        let digest = Sha256::digest(payload);
        let mut sha_hex = String::with_capacity(64);
        for b in digest {
            sha_hex.push_str(&format!("{b:02x}"));
        }

        let size = payload.len() as u64;
        let msg = mensaje_canonico_manifiesto(version, UpdateChannel::Stable, &sha_hex, size);
        let sig = sk.sign(msg.as_bytes());
        let mut sig_bytes = sig.to_bytes();
        if corromper_firma {
            sig_bytes[0] ^= 0xAA;
        }

        let mut platforms = BTreeMap::new();
        platforms.insert(
            PLATFORM_WINDOWS_X64.to_owned(),
            PlatformArtifact {
                url: format!("https://github.com/Mateo-Piedra22/Mamba/releases/download/v{version}/Mamba-Setup-{version}-x64.exe"),
                portable_url: None,
                sha256: sha_hex,
                signature: BASE64_STD.encode(sig_bytes),
                size_bytes: size,
            },
        );

        let manifest = ReleaseManifest {
            version: version.to_owned(),
            channel: UpdateChannel::Stable,
            pub_date: "2026-12-29T18:00:00Z".to_owned(),
            min_os_build: 19041,
            headline: "Mamba v1.0.0 Estable".to_owned(),
            highlights: vec!["Instalador NSIS y Auto-Updater Ed25519".to_owned()],
            sections: vec![],
            platforms,
        };
        (pk, manifest)
    }

    #[test]
    fn rc1_a_v1_0_0_difiere_durante_grabacion_y_aplica_al_quedar_inactivo_con_backup() {
        let data_dir = std::env::temp_dir().join("mamba_updater_fsm_rc1_test");
        let _ = fs::remove_dir_all(&data_dir);
        assert!(fs::create_dir_all(&data_dir).is_ok());
        assert!(fs::write(data_dir.join(CONFIG_FILE_NAME), "schema_version = 1\n").is_ok());
        assert!(fs::write(data_dir.join(DB_FILE_NAME), b"SQLite format 3\0test").is_ok());

        let payload = b"NSIS_FAKE_INSTALLER_MAMBA_1_0_0".to_vec();
        let (pk, manifest) = crear_fixture_firmado("1.0.0", &payload, false);
        let transport = FakeTransport { manifest, payload };
        let launched = Arc::new(AtomicBool::new(false));
        let launcher = FakeLauncher {
            launched: Arc::clone(&launched),
        };

        let mut mgr = UpdaterManager::con_clave_publica(
            "1.0.0-rc1".to_owned(),
            data_dir.clone(),
            UpdateChannel::Stable,
            UpdateMode::Notify,
            pk,
        );

        // 1. Detectar v1.0.0 desde v1.0.0-rc1
        let check = mgr.comprobar_actualizaciones(
            &transport,
            UpdateChannel::Stable,
            true,
            DaemonMode::Recording,
            Some("FiveM"),
            true,
            None,
        );
        assert!(check.is_ok());
        if let Ok(c) = check {
            assert!(c.update_available);
            assert_eq!(mgr.phase(), UpdaterPhase::UpdateAvailable);
        }

        // 2. Descargar y verificar SHA-256 + Ed25519
        let dl =
            mgr.descargar_y_verificar(&transport, DaemonMode::Recording, Some("FiveM"), true, None);
        assert!(dl.is_ok());
        if let Ok(d) = dl {
            assert!(d.verified);
            assert!(d.ed25519_verified);
            assert_eq!(mgr.phase(), UpdaterPhase::ReadyToInstall);
        }

        // 3. Intentar instalar MIENTRAS GRABA FiveM -> JAMÁS debe ejecutar el instalador
        let inst = mgr.solicitar_instalacion(
            DaemonMode::Recording,
            Some("FiveM"),
            false,
            &launcher,
            true,
            None,
        );
        assert!(inst.is_ok());
        if let Ok(res) = inst {
            assert!(res.deferred);
            assert!(!res.applied_immediately);
            assert_eq!(mgr.phase(), UpdaterPhase::DeferredWait);
            assert!(!launched.load(Ordering::SeqCst));
        }

        // 4. Sigue con juego activo aunque detuvo grabación -> sigue diferido
        let still_busy = mgr.notificar_inactivo(DaemonMode::Idle, Some("FiveM"), &launcher);
        assert_eq!(still_busy.ok(), Some(false));
        assert!(!launched.load(Ordering::SeqCst));

        // 5. Terminó la grabación y cerró FiveM -> crea backup-v1.0.0-rc1 y aplica
        let applied = mgr.notificar_inactivo(DaemonMode::Idle, None, &launcher);
        assert_eq!(applied.ok(), Some(true));
        assert!(launched.load(Ordering::SeqCst));
        assert_eq!(mgr.phase(), UpdaterPhase::Applying);
        assert!(data_dir.join("backups").join("backup-v1.0.0-rc1").is_dir());

        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn firma_invalida_impide_instalacion_y_limpia_temporal() {
        let data_dir = std::env::temp_dir().join("mamba_updater_fsm_badsig_test");
        let _ = fs::remove_dir_all(&data_dir);
        let payload = b"NSIS_BAD_SIG".to_vec();
        let (pk, manifest) = crear_fixture_firmado("1.0.0", &payload, true);
        let transport = FakeTransport { manifest, payload };
        let launcher = FakeLauncher {
            launched: Arc::new(AtomicBool::new(false)),
        };

        let mut mgr = UpdaterManager::con_clave_publica(
            "1.0.0-rc1".to_owned(),
            data_dir.clone(),
            UpdateChannel::Stable,
            UpdateMode::Notify,
            pk,
        );
        assert!(
            mgr.comprobar_actualizaciones(
                &transport,
                UpdateChannel::Stable,
                true,
                DaemonMode::Idle,
                None,
                true,
                None,
            )
            .is_ok()
        );

        let dl = mgr.descargar_y_verificar(&transport, DaemonMode::Idle, None, true, None);
        assert!(dl.is_err());
        assert_eq!(mgr.phase(), UpdaterPhase::VerificationFailed);
        assert!(
            !data_dir
                .join("cache")
                .join("updates")
                .join("Mamba-Setup-1.0.0-x64.exe.part")
                .exists()
        );

        // Intentar instalar tras fallo debe fallar siempre
        let inst = mgr.solicitar_instalacion(DaemonMode::Idle, None, false, &launcher, true, None);
        assert!(inst.is_err());

        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn modo_manual_no_hace_peticiones_de_red_en_segundo_plano() {
        let data_dir = std::env::temp_dir().join("mamba_updater_manual_test");
        let _ = fs::remove_dir_all(&data_dir);
        let payload = b"x".to_vec();
        let (pk, manifest) = crear_fixture_firmado("2.0.0", &payload, false);
        let transport = FakeTransport { manifest, payload };

        let mut mgr = UpdaterManager::con_clave_publica(
            "1.0.0".to_owned(),
            data_dir.clone(),
            UpdateChannel::Stable,
            UpdateMode::Manual,
            pk,
        );

        let res = mgr.comprobar_actualizaciones(
            &transport,
            UpdateChannel::Stable,
            false,
            DaemonMode::Idle,
            None,
            true,
            None,
        );
        assert!(res.is_ok());
        if let Ok(r) = res {
            assert!(!r.update_available);
            assert_eq!(mgr.phase(), UpdaterPhase::Idle);
        }

        let _ = fs::remove_dir_all(&data_dir);
    }
}
