//! Motor de actualizaciones automáticas seguras y visor de changelogs offline de **Mamba**.
//!
//! Garantías de diseño (`#![forbid(unsafe_code)]`):
//! - **Verificación criptográfica doble obligatoria**: valida el hash `SHA-256` del instalador
//!   descargado y la firma digital `Ed25519` del manifiesto contra una clave pública embebida
//!   en el binario. Ante cualquier fallo elimina inmediatamente el archivo temporal.
//! - **Máquina de estados segura**: jamás reinicia ni aplica una actualización mientras haya
//!   una grabación activa o un juego en ejecución; difiere la instalación a `DeferredWait`.
//! - **Respaldo y rollback atómico**: crea `backups/backup-vX.Y.Z/` con `config.toml` y
//!   `mamba.db` verificados con SHA-256 antes de ejecutar el instalador silencioso (`/S`).
//! - **Changelogs estructurados offline**: parsea `CHANGELOG.md` y mantiene caché persistente
//!   en `changelog-history.json`.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod backup;
pub mod changelog;
pub mod crypto;
pub mod state;
pub mod transport;
pub mod zip_writer;

pub use backup::{BackupMetadata, crear_respaldo_pre_actualizacion, restaurar_respaldo};
pub use changelog::{
    cargar_historial_offline, fusionar_y_guardar_historial, historial_embebido,
    parsear_changelog_markdown,
};
pub use crypto::{
    OFFICIAL_ED25519_PUBLIC_KEY_B64, PLATFORM_WINDOWS_X64, VerificationSummary,
    calcular_sha256_archivo, clave_publica_embebida, decodificar_clave_publica_b64,
    mensaje_canonico_manifiesto, verificar_artefacto_completo, verificar_firma_ed25519,
};
pub use state::{
    InstallerLauncher, ProcessInstallerLauncher, UpdaterManager, es_seguro_aplicar_actualizacion,
};
pub use transport::{
    DEFAULT_BETA_MANIFEST_URL, DEFAULT_STABLE_MANIFEST_URL, DownloadProgress, HttpReleaseTransport,
    ReleaseTransport, url_manifiesto_para_canal,
};
pub use zip_writer::ZipArchiveWriter;
