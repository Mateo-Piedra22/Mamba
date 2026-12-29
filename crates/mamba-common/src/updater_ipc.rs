//! Contratos IPC SSOT de Fase M5 (Auto-Updater Ed25519, Changelogs estructurados
//! in-app, historial offline y Exportación de Paquete de Diagnóstico `.zip`).
//!
//! Todos los tipos aquí definidos tienen espejo tipado 1:1 en `apps/mamba-ui/src/lib/ipc.ts`
//! y son validados automáticamente por `scripts/verificar-ipc.mjs`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::config::{UpdateChannel, UpdateMode};

/// Categoría semántica de una sección en el visor de Changelogs in-app.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangelogCategory {
    /// Mejoras específicas para FiveM (`GTAProcess` / `ChromeBrowser`).
    Fivem,
    /// Nuevas funcionalidades principales.
    Feature,
    /// Optimizaciones medibles de RAM, CPU o latencia (con `metric_badge`).
    Perf,
    /// Correcciones de errores y estabilidad.
    Fix,
}

/// Ítem individual dentro de una sección de changelog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangelogItem {
    /// Título breve del cambio en español rioplatense (`es-AR`).
    pub title: String,
    /// Explicación clara del impacto para el usuario.
    pub detail: String,
    /// Insignia opcional de métrica monospace (ej. `"-4.2 MB RAM"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metric_badge: Option<String>,
}

/// Sección agrupada de cambios dentro de una versión.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangelogSection {
    /// Categoría visual (`fivem`, `feature`, `perf`, `fix`).
    pub category: ChangelogCategory,
    /// Etiqueta localizada de la pill (`"FiveM"`, `"Nuevo"`, `"Rendimiento"`, `"Correcciones"`).
    pub label: String,
    /// Lista ordenada de cambios en esta categoría.
    pub items: Vec<ChangelogItem>,
}

/// Artefacto distribuible por plataforma dentro de `latest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformArtifact {
    /// URL HTTPS del instalador `.exe` NSIS en GitHub Releases.
    pub url: String,
    /// URL HTTPS opcional del paquete Portable `.zip`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub portable_url: Option<String>,
    /// Hash SHA-256 hexadecimal en minúsculas del instalador `.exe`.
    pub sha256: String,
    /// Firma Ed25519 en Base64 estándar sobre el mensaje canónico del manifiesto.
    pub signature: String,
    /// Tamaño exacto en bytes del instalador `.exe`.
    pub size_bytes: u64,
}

/// Manifiesto completo de una versión (`latest.json` e historial offline `changelog-history.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    /// Versión semántica (`1.0.0`, `1.1.0-beta.1`, etc.).
    pub version: String,
    /// Canal de distribución (`stable` o `beta`).
    pub channel: UpdateChannel,
    /// Fecha de publicación en formato ISO-8601 UTC.
    pub pub_date: String,
    /// Build mínimo de Windows 10/11 requerido (por defecto `19041`).
    #[serde(default = "default_min_os_build")]
    pub min_os_build: u32,
    /// Titular destacado mostrado en el banner superior de la versión.
    pub headline: String,
    /// Puntos clave destacados en tarjetas Obsidian & Venom.
    #[serde(default)]
    pub highlights: Vec<String>,
    /// Secciones categorizadas del changelog.
    #[serde(default)]
    pub sections: Vec<ChangelogSection>,
    /// Mapa de artefactos por plataforma (ej. `"windows-x86_64"`).
    #[serde(default)]
    pub platforms: BTreeMap<String, PlatformArtifact>,
}

const fn default_min_os_build() -> u32 {
    19041
}

/// Estado de la máquina de estados del actualizador seguro.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UpdaterPhase {
    /// Inactivo, sin consulta reciente.
    #[default]
    Idle,
    /// Consultando `latest.json` en GitHub Releases.
    Checking,
    /// La versión instalada ya es igual o superior a la publicada.
    UpToDate,
    /// Existe una versión más reciente disponible para descargar.
    UpdateAvailable,
    /// Descargando el instalador con seguimiento de progreso y velocidad.
    Downloading,
    /// Verificando SHA-256 y firma digital Ed25519.
    Verifying,
    /// La verificación criptográfica falló y el archivo temporal fue eliminado.
    VerificationFailed,
    /// Verificado (`SHA-256` + `Ed25519 ✓`) y listo para instalar.
    ReadyToInstall,
    /// Instalación diferida porque hay una grabación o juego activo.
    DeferredWait,
    /// Aplicando respaldo pre-actualización e instalador silencioso (`/S`).
    Applying,
}

/// Fotografía completa del estado del actualizador y del historial de novedades offline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdaterStatusResult {
    /// Fase actual de la máquina de estados del actualizador.
    pub phase: UpdaterPhase,
    /// Versión instalada actualmente (`CARGO_PKG_VERSION`).
    pub current_version: String,
    /// Canal configurado (`stable` o `beta`).
    pub channel: UpdateChannel,
    /// Modo de comportamiento configurado (`auto`, `notify` o `manual`).
    pub mode: UpdateMode,
    /// Bytes descargados actualmente del instalador.
    pub downloaded_bytes: u64,
    /// Tamaño total esperado del instalador en bytes.
    pub total_bytes: u64,
    /// Velocidad de descarga medida en MB/s.
    pub speed_mbps: f64,
    /// Confirma verificación exitosa del hash SHA-256 del instalador.
    pub sha256_verified: bool,
    /// Confirma verificación exitosa de la firma digital Ed25519.
    pub ed25519_verified: bool,
    /// Indica si el daemon permite reiniciar/instalar en este instante (sin grabación ni juego activo).
    pub can_apply_now: bool,
    /// Motivo en español por el que la instalación está diferida (si corresponde).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deferred_reason: Option<String>,
    /// Último error ocurrido en la consulta, descarga o verificación.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Ruta del respaldo automático pre-actualización (`backup-vX.Y.Z/`) si fue creado.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    /// Manifiesto de la actualización pendiente o verificada (si existe).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_release: Option<ReleaseManifest>,
    /// Historial completo offline (`changelog-history.json`), ordenado de más reciente a más antiguo.
    pub history: Vec<ReleaseManifest>,
    /// Indica si debe mostrarse el modal "Qué hay de nuevo" tras actualizar.
    pub show_whats_new_modal: bool,
    /// Manifiesto correspondiente a la versión recién instalada para el modal "Qué hay de nuevo".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub whats_new_release: Option<ReleaseManifest>,
}

/// Parámetros de `updater.check`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdaterCheckParams {
    /// Canal a consultar (si se omite, usa `config.updater.channel`).
    #[serde(default)]
    pub channel: Option<UpdateChannel>,
    /// Permite forzar consulta manual incluso cuando el modo es `manual`.
    #[serde(default)]
    pub force: bool,
}

/// Respuesta de `updater.check`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdaterCheckResult {
    /// `true` cuando existe una versión remota estrictamente superior a la instalada.
    pub update_available: bool,
    /// Versión actualmente instalada.
    pub current_version: String,
    /// Manifiesto de la nueva versión si está disponible.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release: Option<ReleaseManifest>,
    /// Estado consolidado del actualizador tras la comprobación.
    pub status: UpdaterStatusResult,
}

/// Parámetros de `updater.download`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdaterDownloadParams {
    /// Versión específica a descargar (opcional; por defecto la última detectada).
    #[serde(default)]
    pub version: Option<String>,
}

/// Respuesta de `updater.download`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdaterDownloadResult {
    /// `true` solo si SHA-256 y Ed25519 fueron verificados con éxito.
    pub verified: bool,
    /// Ruta local del instalador verificado.
    pub installer_path: String,
    /// SHA-256 verificado en hexadecimal minúsculas.
    pub sha256: String,
    /// Confirmación explícita de firma Ed25519 válida.
    pub ed25519_verified: bool,
    /// Tamaño verificado en bytes.
    pub size_bytes: u64,
    /// Estado consolidado del actualizador tras descargar y verificar.
    pub status: UpdaterStatusResult,
}

/// Parámetros de `updater.install`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdaterInstallParams {
    /// Si es `true` (o si hay grabación/juego activo), programa la instalación al quedar inactivo.
    #[serde(default)]
    pub defer_until_idle: bool,
}

/// Respuesta de `updater.install`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdaterInstallResult {
    /// Indica si la instalación fue iniciada o programada con éxito.
    pub scheduled: bool,
    /// `true` si se inició la aplicación inmediata; `false` si quedó diferida hasta estar inactivo.
    pub applied_immediately: bool,
    /// `true` si quedó en estado `deferred_wait` por grabación o juego activo.
    pub deferred: bool,
    /// Ruta del respaldo `backup-vX.Y.Z/` creado antes de aplicar.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    /// Mensaje claro para el usuario en español (`es-AR`).
    pub message: String,
    /// Estado consolidado del actualizador.
    pub status: UpdaterStatusResult,
}

/// Parámetros de `updater.dismiss_whats_new`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DismissWhatsNewParams {
    /// Versión confirmada por el usuario.
    pub version: String,
    /// Si es `true`, desactiva futuros modales automáticos "Qué hay de nuevo".
    #[serde(default)]
    pub disable_future: bool,
}

/// Respuesta de `updater.dismiss_whats_new`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DismissWhatsNewResult {
    /// Confirma la persistencia en `config.toml`.
    pub ok: bool,
    /// Versión marcada como vista.
    pub last_seen_version: String,
    /// Estado resultante de `config.updater.show_whats_new`.
    pub show_whats_new: bool,
}

/// Parámetros de `diagnostics.export_bundle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportDiagnosticsParams {
    /// Sanitiza rutas personales (`C:\Users\<usuario>` → `C:\Users\<USUARIO>`) y elimina posibles secretos.
    #[serde(default = "default_sanitize")]
    pub sanitize_user_paths: bool,
}

impl Default for ExportDiagnosticsParams {
    fn default() -> Self {
        Self {
            sanitize_user_paths: true,
        }
    }
}

const fn default_sanitize() -> bool {
    true
}

/// Respuesta de `diagnostics.export_bundle`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportDiagnosticsResult {
    /// Ruta absoluta del paquete `.zip` sanitizado generado localmente.
    pub zip_path: String,
    /// Tamaño del archivo `.zip` en bytes.
    pub size_bytes: u64,
    /// Lista de archivos incluidos dentro del paquete de diagnóstico.
    pub files_included: Vec<String>,
    /// Confirma si se aplicó sanitización de rutas de usuario.
    pub sanitized: bool,
}
