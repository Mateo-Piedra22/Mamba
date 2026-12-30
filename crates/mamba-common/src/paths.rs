//! Resolución determinista de rutas de datos de Mamba en Windows.
//!
//! Prioridad de resolución:
//! 1. Variable de entorno `MAMBA_DATA_DIR` (si está definida y no vacía).
//! 2. Modo portable (`./portable_data/` junto al ejecutable) cuando existe dicha carpeta
//!    o el archivo marcador `mamba.portable`.
//! 3. Carpeta estándar de usuario `%LOCALAPPDATA%\Mamba`.
//!
//! **Invariante de seguridad**: nunca se permite almacenar la base SQLite activa (`mamba.db`)
//! ni el caché de Instant Replay dentro de una carpeta sincronizada con OneDrive.

use std::path::{Component, Path, PathBuf};

use crate::constants::{
    APP_DIR_NAME, CONFIG_FILE_NAME, DB_FILE_NAME, ENV_MAMBA_DATA_DIR, LOCK_FILE_NAME,
    PORTABLE_DATA_DIR_NAME, PORTABLE_MARKER_FILE_NAME,
};
use crate::error::MambaError;

/// Conjunto de rutas operativas resueltas para el runtime de Mamba.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MambaPaths {
    data_dir: PathBuf,
    portable: bool,
}

/// Variables de entorno relevantes inyectables para pruebas deterministas.
#[derive(Debug, Clone, Default)]
pub struct EntornoRutas {
    /// Valor de `MAMBA_DATA_DIR`.
    pub mamba_data_dir: Option<PathBuf>,
    /// Valor de `LOCALAPPDATA`.
    pub local_app_data: Option<PathBuf>,
    /// Directorio que contiene el ejecutable actual.
    pub exe_dir: Option<PathBuf>,
    /// Rutas conocidas de OneDrive (`OneDrive`, `OneDriveCommercial`, `OneDriveConsumer`).
    pub onedrive_roots: Vec<PathBuf>,
}

impl EntornoRutas {
    /// Captura las variables de entorno actuales del sistema operativo.
    #[must_use]
    pub fn desde_sistema() -> Self {
        let mut onedrive_roots = Vec::new();
        for key in ["OneDrive", "OneDriveCommercial", "OneDriveConsumer"] {
            if let Some(val) = std::env::var_os(key)
                && !val.is_empty()
            {
                onedrive_roots.push(PathBuf::from(val));
            }
        }

        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf));

        Self {
            mamba_data_dir: std::env::var_os(ENV_MAMBA_DATA_DIR)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            local_app_data: std::env::var_os("LOCALAPPDATA")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            exe_dir,
            onedrive_roots,
        }
    }
}

impl MambaPaths {
    /// Resuelve las rutas de datos usando el entorno real del sistema operativo.
    pub fn resolver_sistema() -> Result<Self, MambaError> {
        Self::resolver_con_entorno(&EntornoRutas::desde_sistema())
    }

    /// Resuelve y valida las rutas a partir de un [`EntornoRutas`] explícito.
    pub fn resolver_con_entorno(env: &EntornoRutas) -> Result<Self, MambaError> {
        let (data_dir, portable) = if let Some(override_dir) = &env.mamba_data_dir {
            (override_dir.clone(), false)
        } else if let Some(exe_dir) = &env.exe_dir {
            let portable_dir = exe_dir.join(PORTABLE_DATA_DIR_NAME);
            let marker = exe_dir.join(PORTABLE_MARKER_FILE_NAME);
            if portable_dir.is_dir() || marker.is_file() {
                (portable_dir, true)
            } else {
                let local =
                    env.local_app_data
                        .as_ref()
                        .ok_or_else(|| MambaError::RutaInvalida {
                            detalle: "la variable de entorno LOCALAPPDATA no está definida"
                                .to_owned(),
                        })?;
                (local.join(APP_DIR_NAME), false)
            }
        } else {
            let local = env
                .local_app_data
                .as_ref()
                .ok_or_else(|| MambaError::RutaInvalida {
                    detalle: "la variable de entorno LOCALAPPDATA no está definida".to_owned(),
                })?;
            (local.join(APP_DIR_NAME), false)
        };

        validar_fuera_de_onedrive(&data_dir, &env.onedrive_roots)?;
        Ok(Self { data_dir, portable })
    }

    /// Crea toda la jerarquía de carpetas necesarias en disco si aún no existen.
    pub fn asegurar_directorios(&self) -> Result<(), MambaError> {
        let dirs = [
            self.data_dir(),
            &self.logs_dir(),
            &self.replay_cache_dir(),
            &self.updates_cache_dir(),
            &self.backups_dir(),
            &self.diagnostics_dir(),
            &self.addons_dir(),
        ];
        for dir in dirs {
            std::fs::create_dir_all(dir).map_err(|source| MambaError::Io {
                contexto: format!("crear carpeta de datos {}", dir.display()),
                source,
            })?;
        }
        Ok(())
    }

    /// Indica si Mamba está operando en modo portable (`./portable_data/`).
    #[must_use]
    pub const fn es_portable(&self) -> bool {
        self.portable
    }

    /// Carpeta raíz de datos del runtime.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Ruta completa a `config.toml`.
    #[must_use]
    pub fn config_path(&self) -> PathBuf {
        self.data_dir.join(CONFIG_FILE_NAME)
    }

    /// Ruta completa a la base de datos SQLite (`mamba.db`).
    #[must_use]
    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join(DB_FILE_NAME)
    }

    /// Ruta completa al archivo de bloqueo e información de sesión (`mamba.lock`).
    #[must_use]
    pub fn lock_file_path(&self) -> PathBuf {
        self.data_dir.join(LOCK_FILE_NAME)
    }

    /// Carpeta de logs rotativos (`logs/`).
    #[must_use]
    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    /// Carpeta de caché temporal para el modo híbrido/disco de Instant Replay (`cache/replay/`).
    #[must_use]
    pub fn replay_cache_dir(&self) -> PathBuf {
        self.data_dir.join("cache").join("replay")
    }

    /// Carpeta de respaldos previos a migraciones o actualizaciones (`backups/`).
    #[must_use]
    pub fn backups_dir(&self) -> PathBuf {
        self.data_dir.join("backups")
    }

    /// Carpeta de add-ons opcionales (`addons/`).
    #[must_use]
    pub fn addons_dir(&self) -> PathBuf {
        self.data_dir.join("addons")
    }

    /// Carpeta de descarga temporal de instaladores verificados (`cache/updates/`).
    #[must_use]
    pub fn updates_cache_dir(&self) -> PathBuf {
        self.data_dir.join("cache").join("updates")
    }

    /// Ruta del archivo de historial offline de changelogs (`changelog-history.json`).
    #[must_use]
    pub fn changelog_history_path(&self) -> PathBuf {
        self.data_dir.join("changelog-history.json")
    }

    /// Carpeta de paquetes de diagnóstico exportados (`diagnostics/`).
    #[must_use]
    pub fn diagnostics_dir(&self) -> PathBuf {
        self.data_dir.join("diagnostics")
    }
}

/// Verifica que una ruta de almacenamiento activo (DB o caché Replay) no resida dentro de OneDrive.
///
/// Realiza canonicalización de mejor esfuerzo (resolviendo symlinks/junctions y ancestros
/// existentes aunque el destino todavía no exista) y complementa con las raíces de OneDrive del
/// entorno cuando no se inyectan explícitamente.
pub fn validar_fuera_de_onedrive(
    ruta: &Path,
    onedrive_roots: &[PathBuf],
) -> Result<(), MambaError> {
    let mut roots: Vec<PathBuf> = onedrive_roots.to_vec();
    if roots.is_empty() {
        for key in ["OneDrive", "OneDriveCommercial", "OneDriveConsumer"] {
            if let Some(val) = std::env::var_os(key)
                && !val.is_empty()
            {
                roots.push(PathBuf::from(val));
            }
        }
    }

    let canonica = canonicalizar_mejor_esfuerzo(ruta);
    let normalizada = normalizar_para_comparacion(&canonica);
    let normalizada_literal = normalizar_para_comparacion(ruta);

    for root in &roots {
        let root_canonica = canonicalizar_mejor_esfuerzo(root);
        let root_norm = normalizar_para_comparacion(&root_canonica);
        let root_literal = normalizar_para_comparacion(root);
        if !root_norm.is_empty() && pertenece_a(&normalizada, &root_norm) {
            return Err(MambaError::RutaEnOneDrive {
                ruta: ruta.to_path_buf(),
            });
        }
        if !root_literal.is_empty() && pertenece_a(&normalizada_literal, &root_literal) {
            return Err(MambaError::RutaEnOneDrive {
                ruta: ruta.to_path_buf(),
            });
        }
    }

    for comp in canonica.components().chain(ruta.components()) {
        if let Component::Normal(seg) = comp {
            let texto = seg.to_string_lossy().to_ascii_lowercase();
            if texto == "onedrive" || texto.starts_with("onedrive - ") {
                return Err(MambaError::RutaEnOneDrive {
                    ruta: ruta.to_path_buf(),
                });
            }
        }
    }

    Ok(())
}

fn pertenece_a(ruta_norm: &str, root_norm: &str) -> bool {
    ruta_norm == root_norm || ruta_norm.starts_with(&format!("{root_norm}/"))
}

fn canonicalizar_mejor_esfuerzo(ruta: &Path) -> PathBuf {
    if let Ok(canonica) = std::fs::canonicalize(ruta) {
        return limpiar_verbatim(&canonica);
    }
    let mut existente = ruta.to_path_buf();
    let mut sufijo = Vec::new();
    while !existente.exists() {
        let Some(nombre) = existente.file_name().map(std::ffi::OsString::from) else {
            break;
        };
        sufijo.push(nombre);
        if !existente.pop() {
            break;
        }
    }
    if let Ok(canonica) = std::fs::canonicalize(&existente) {
        let mut resultado = limpiar_verbatim(&canonica);
        for parte in sufijo.into_iter().rev() {
            resultado.push(parte);
        }
        return resultado;
    }
    ruta.to_path_buf()
}

fn limpiar_verbatim(ruta: &Path) -> PathBuf {
    let texto = ruta.to_string_lossy();
    if let Some(resto) = texto.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{resto}"))
    } else if let Some(resto) = texto.strip_prefix(r"\\?\") {
        PathBuf::from(resto)
    } else {
        ruta.to_path_buf()
    }
}

fn normalizar_para_comparacion(ruta: &Path) -> String {
    ruta.to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resuelve_localappdata_por_defecto() {
        let env = EntornoRutas {
            mamba_data_dir: None,
            local_app_data: Some(PathBuf::from(r"C:\Users\Tester\AppData\Local")),
            exe_dir: Some(PathBuf::from(r"C:\Program Files\Mamba")),
            onedrive_roots: vec![PathBuf::from(r"C:\Users\Tester\OneDrive")],
        };

        let paths = MambaPaths::resolver_con_entorno(&env);
        assert!(paths.is_ok());
        if let Ok(p) = paths {
            assert!(!p.es_portable());
            assert_eq!(
                p.data_dir(),
                Path::new(r"C:\Users\Tester\AppData\Local\Mamba")
            );
            assert_eq!(
                p.db_path(),
                PathBuf::from(r"C:\Users\Tester\AppData\Local\Mamba\mamba.db")
            );
        }
    }

    #[test]
    fn respeta_override_mamba_data_dir() {
        let env = EntornoRutas {
            mamba_data_dir: Some(PathBuf::from(r"D:\MambaData")),
            local_app_data: Some(PathBuf::from(r"C:\Users\Tester\AppData\Local")),
            exe_dir: None,
            onedrive_roots: vec![],
        };

        let paths = MambaPaths::resolver_con_entorno(&env);
        assert!(paths.is_ok());
        if let Ok(p) = paths {
            assert_eq!(p.data_dir(), Path::new(r"D:\MambaData"));
            assert_eq!(p.config_path(), PathBuf::from(r"D:\MambaData\config.toml"));
        }
    }

    #[test]
    fn rechaza_ruta_dentro_de_onedrive() {
        let env = EntornoRutas {
            mamba_data_dir: Some(PathBuf::from(r"C:\Users\Tester\OneDrive\MambaData")),
            local_app_data: Some(PathBuf::from(r"C:\Users\Tester\AppData\Local")),
            exe_dir: None,
            onedrive_roots: vec![PathBuf::from(r"C:\Users\Tester\OneDrive")],
        };

        let res = MambaPaths::resolver_con_entorno(&env);
        assert!(matches!(res, Err(MambaError::RutaEnOneDrive { .. })));
    }

    #[test]
    fn rechaza_onedrive_empresarial_por_componente() {
        let res = validar_fuera_de_onedrive(
            Path::new(r"C:\Users\Tester\OneDrive - MiEmpresa\Mamba"),
            &[],
        );
        assert!(matches!(res, Err(MambaError::RutaEnOneDrive { .. })));
    }

    #[test]
    fn rechaza_subcarpeta_real_y_no_existente_de_raiz_onedrive() -> Result<(), MambaError> {
        let base =
            std::env::temp_dir().join(format!("mamba_onedrive_canon_test_{}", std::process::id()));
        let root = base.join("SyncCloud");
        let dentro = root.join("Mamba");
        std::fs::create_dir_all(&dentro).map_err(|source| MambaError::Io {
            contexto: "crear carpeta OneDrive simulada".to_owned(),
            source,
        })?;
        assert!(validar_fuera_de_onedrive(&dentro, std::slice::from_ref(&root)).is_err());
        let inexistente = root.join("nueva").join("Mamba");
        assert!(validar_fuera_de_onedrive(&inexistente, std::slice::from_ref(&root)).is_err());

        let fuera = base.join("Local").join("Mamba");
        std::fs::create_dir_all(&fuera).map_err(|source| MambaError::Io {
            contexto: "crear carpeta local simulada".to_owned(),
            source,
        })?;
        assert!(validar_fuera_de_onedrive(&fuera, std::slice::from_ref(&root)).is_ok());
        let _resultado_limpieza = std::fs::remove_dir_all(&base);
        Ok(())
    }
}
