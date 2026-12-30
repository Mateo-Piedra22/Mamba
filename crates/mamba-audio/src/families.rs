//! Resolvedor de Familias de Procesos (**Smart Process Family Resolver**, SSOT).
//!
//! Lee las reglas declarativas desde `profiles/app_families.toml` (sin hardcodear regex
//! de FiveM ni Discord en el código), soporta familias personalizadas del usuario,
//! deduplica árboles padre-hijo para jamás capturar doble, resuelve FiveM Unificado y
//! Pro-Split, y garantiza la auto-exclusión permanente de `mamba-daemon` / `mamba-ui`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use mamba_common::audio::AudioCaptureMode;
use mamba_common::error::MambaError;
use mamba_common::ipc::FivemAudioMode;
use mamba_common::types::Pid;
use regex::Regex;
use serde::{Deserialize, Serialize};

const MAX_PROCESS_DEPTH: usize = 64;

struct ProcessIndex<'a> {
    by_pid: HashMap<Pid, &'a ProcessSnapshot>,
}

impl<'a> ProcessIndex<'a> {
    fn nuevo(processes: &'a [ProcessSnapshot]) -> Self {
        Self {
            by_pid: processes.iter().map(|p| (p.pid, p)).collect(),
        }
    }
}

/// Contenido SSOT embebido directamente desde `profiles/app_families.toml`.
pub const DEFAULT_APP_FAMILIES_TOML: &str = include_str!("../../../profiles/app_families.toml");

/// Identificador canónico de la familia principal de FiveM (`GTAProcess`).
pub const FIVEM_GAME_FAMILY_ID: &str = "fivem-game";

/// Identificador canónico de la familia NUI / Radios de FiveM (`ChromeBrowser` + CEF).
pub const FIVEM_NUI_FAMILY_ID: &str = "fivem-nui";

/// Identificador del canal unificado cuando FiveM está en `FivemAudioMode::Unified`.
pub const FIVEM_UNIFIED_CHANNEL_ID: &str = "fivem";

/// Grupo lógico de FiveM definido en `profiles/app_families.toml`.
pub const FIVEM_GROUP_ID: &str = "fivem";

/// Regla declarativa de una familia de procesos en `app_families.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FamilyRuleConfig {
    /// Identificador único estable (ej. `"fivem-game"`, `"fivem-nui"`, `"discord"`).
    pub id: String,
    /// Nombre visible en español (`es-AR`).
    pub display_name: String,
    /// Grupo lógico de pertenencia (ej. `"fivem"`, `"comms"`, `"music"`, `"custom"`).
    pub group: String,
    /// Rol semántico opcional (ej. `"game_primary"`, `"game_secondary"`, `"voice_chat"`).
    #[serde(default)]
    pub role: String,
    /// Expresión regular sobre el nombre del ejecutable (ej. `FiveM_b3095_GTAProcess.exe`).
    pub exe_regex: String,
    /// Subcadena opcional requerida dentro de la ruta completa del ejecutable (case-insensitive).
    #[serde(default)]
    pub path_contains: Option<String>,
    /// Modo de captura WASAPI (`include_tree`, `include_tree_root`, `exclude_tree`).
    #[serde(default)]
    pub mode: AudioCaptureMode,
    /// Pista de audio por defecto (`2..=6`; Track 1 Master siempre se suma aparte).
    #[serde(default = "default_track_extra")]
    pub default_track: u8,
    /// Volumen inicial sugerido en porcentaje (`0..=200`).
    #[serde(default = "default_volume_pct")]
    pub default_volume_pct: u16,
}

impl FamilyRuleConfig {
    /// Valida el esquema declarativo con errores tipados antes de compilar la regla.
    pub fn validar(&self) -> Result<(), MambaError> {
        if self.id.trim().is_empty() || self.id.chars().any(char::is_whitespace) {
            return Err(MambaError::Validacion {
                campo: "family.id".to_owned(),
                detalle: "el identificador no puede estar vacío ni contener espacios".to_owned(),
            });
        }
        if self.display_name.trim().is_empty() {
            return Err(MambaError::Validacion {
                campo: format!("family.{}.display_name", self.id),
                detalle: "el nombre visible no puede estar vacío".to_owned(),
            });
        }
        if self.group.trim().is_empty() {
            return Err(MambaError::Validacion {
                campo: format!("family.{}.group", self.id),
                detalle: "el grupo no puede estar vacío".to_owned(),
            });
        }
        if self.exe_regex.trim().is_empty() {
            return Err(MambaError::Validacion {
                campo: format!("family.{}.exe_regex", self.id),
                detalle: "la expresión regular no puede estar vacía".to_owned(),
            });
        }
        if !regex_anclada(&self.exe_regex) {
            return Err(MambaError::Validacion {
                campo: format!("family.{}.exe_regex", self.id),
                detalle: "exe_regex debe estar anclada con ^...$ para no capturar nombres de ejecutable parecidos (ej. opera.exe.bak)".to_owned(),
            });
        }
        if self
            .path_contains
            .as_ref()
            .is_some_and(|p| p.trim().is_empty())
        {
            return Err(MambaError::Validacion {
                campo: format!("family.{}.path_contains", self.id),
                detalle: "path_contains no puede ser una cadena vacía".to_owned(),
            });
        }
        if !(2..=6).contains(&self.default_track) {
            return Err(MambaError::Validacion {
                campo: format!("family.{}.default_track", self.id),
                detalle: format!(
                    "default_track debe estar entre 2 y 6 (recibido {})",
                    self.default_track
                ),
            });
        }
        if self.default_volume_pct > 200 {
            return Err(MambaError::Validacion {
                campo: format!("family.{}.default_volume_pct", self.id),
                detalle: format!(
                    "default_volume_pct debe estar entre 0 y 200 (recibido {})",
                    self.default_volume_pct
                ),
            });
        }
        Ok(())
    }
}

const fn default_track_extra() -> u8 {
    6
}

/// Verifica que una regex de ejecutable esté anclada de extremo a extremo (`^...$`),
/// permitiendo banderas inline iniciales como `(?i)`. Evita coincidencias parciales peligrosas.
fn regex_anclada(expr: &str) -> bool {
    let mut resto = expr.trim();
    while resto.starts_with("(?") {
        let Some(fin) = resto.find(')') else {
            break;
        };
        let banderas = &resto[2..fin];
        if !banderas.is_empty()
            && banderas
                .chars()
                .all(|c| matches!(c, 'i' | 'm' | 's' | 'U' | 'u' | 'x' | 'R' | '-'))
        {
            resto = &resto[fin + 1..];
        } else {
            break;
        }
    }
    resto.starts_with('^') && resto.ends_with('$')
}

const fn default_volume_pct() -> u16 {
    100
}

/// Regla de auto-exclusión interna (Mamba nunca captura sus propios sonidos UI/alerta).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InternalExcludeRuleConfig {
    /// Identificador de la regla de exclusión.
    pub id: String,
    /// Expresión regular del ejecutable a excluir siempre.
    pub exe_regex: String,
}

/// Esquema raíz de `profiles/app_families.toml` y `app_families_user.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppFamiliesFile {
    /// Versión del formato declarativo.
    #[serde(default = "default_schema_version")]
    pub version: u32,
    /// Reglas de familias de procesos conocidas o personalizadas.
    #[serde(default)]
    pub family: Vec<FamilyRuleConfig>,
    /// Reglas de procesos internos siempre auto-excluidos.
    #[serde(default)]
    pub internal_exclude: Vec<InternalExcludeRuleConfig>,
}

const fn default_schema_version() -> u32 {
    1
}

/// Información mínima de un proceso vivo de Windows necesaria para resolver familias y árboles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSnapshot {
    /// PID del proceso.
    pub pid: Pid,
    /// PID del proceso padre (si está disponible en el snapshot Win32).
    pub parent_pid: Option<Pid>,
    /// Nombre del ejecutable (ej. `FiveM_b3095_ChromeBrowser.exe`).
    pub exe_name: String,
    /// Ruta completa del ejecutable si pudo resolverse con `QueryFullProcessImageNameW`.
    pub exe_path: Option<String>,
}

/// Coincidencia de un proceso contra las reglas cargadas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FamilyMatch {
    /// Identificador de la familia coincidente.
    pub family_id: String,
    /// Nombre visible de la familia.
    pub display_name: String,
    /// Grupo lógico (ej. `"fivem"`, `"comms"`, `"music"`).
    pub group: String,
    /// Modo de captura WASAPI.
    pub mode: AudioCaptureMode,
    /// Pista stem por defecto (`2..=6`).
    pub default_track: u8,
    /// Volumen sugerido en porcentaje.
    pub default_volume_pct: u16,
}

/// Objetivo concreto de captura WASAPI deduplicado por árbol padre-hijo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCaptureTarget {
    /// Canal lógico del mezclador al cual alimenta este stream (ej. `"fivem"`, `"fivem-game"`, `"fivem-nui"`).
    pub channel_id: String,
    /// Etiqueta visible del canal.
    pub display_name: String,
    /// PID raíz sobre el cual se abrirá `ActivateAudioInterfaceAsync`.
    pub target_pid: Pid,
    /// Modo WASAPI a aplicar (`IncludeTree` o `ExcludeTree`).
    pub loopback_mode: AudioCaptureMode,
    /// Pista stem sugerida (`2..=6`).
    pub default_track: u8,
    /// Identificador de la familia que originó este objetivo.
    pub source_family_id: String,
}

/// Plan de re-enganche incremental cuando un proceso aparece o muere (ej. reinicio de `ChromeBrowser`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RebindPlan {
    /// Pares `(channel_id, pid)` nuevos que deben abrir capturador WASAPI inmediatamente.
    pub to_attach: Vec<(String, Pid)>,
    /// Pares `(channel_id, pid)` obsoletos cuyos capturadores deben cerrarse.
    pub to_detach: Vec<(String, Pid)>,
}

impl RebindPlan {
    /// Calcula el diferencial exacto entre el conjunto activo previo y el nuevo conjunto resuelto.
    #[must_use]
    pub fn calcular(
        activos_previos: &[(String, Pid)],
        nuevos_objetivos: &[ResolvedCaptureTarget],
    ) -> Self {
        let prev_set: BTreeSet<(String, Pid)> = activos_previos.iter().cloned().collect();
        let next_set: BTreeSet<(String, Pid)> = nuevos_objetivos
            .iter()
            .map(|t| (t.channel_id.clone(), t.target_pid))
            .collect();

        let to_attach = next_set.difference(&prev_set).cloned().collect();
        let to_detach = prev_set.difference(&next_set).cloned().collect();
        Self {
            to_attach,
            to_detach,
        }
    }

    /// Indica si hubo cambios que exijan re-enganche dinámico.
    #[must_use]
    pub fn tiene_cambios(&self) -> bool {
        !self.to_attach.is_empty() || !self.to_detach.is_empty()
    }
}

struct CompiledFamilyRule {
    config: FamilyRuleConfig,
    regex: Regex,
    path_contains_lower: Option<String>,
}

struct CompiledExcludeRule {
    regex: Regex,
}

/// Resolvedor compilado de familias de procesos y deduplicador de árboles Win32.
pub struct ProcessFamilyResolver {
    families: Vec<CompiledFamilyRule>,
    internal_excludes: Vec<CompiledExcludeRule>,
}

impl ProcessFamilyResolver {
    /// Crea un resolvedor vacío sin reglas (fallback extremo infalible si falla la carga).
    #[must_use]
    pub const fn vacio() -> Self {
        Self {
            families: Vec::new(),
            internal_excludes: Vec::new(),
        }
    }

    /// Carga las reglas oficiales SSOT embebidas desde `profiles/app_families.toml`.
    pub fn desde_ssot_embebido() -> Result<Self, MambaError> {
        Self::desde_toml_str(DEFAULT_APP_FAMILIES_TOML)
    }

    /// Parsea y compila reglas desde contenido TOML.
    pub fn desde_toml_str(raw: &str) -> Result<Self, MambaError> {
        let parsed: AppFamiliesFile = toml::from_str(raw).map_err(|e| MambaError::Config {
            detalle: format!("error parseando reglas de app_families.toml: {e}"),
        })?;
        Self::desde_archivo_parseado(parsed)
    }

    /// Carga reglas base desde `profiles/app_families.toml` (o SSOT embebido si la ruta no existe)
    /// y fusiona familias personalizadas opcionales del usuario (`app_families_user.toml`).
    pub fn cargar_con_personalizadas(
        base_path: Option<&Path>,
        user_override_path: Option<&Path>,
    ) -> Result<Self, MambaError> {
        let mut base: AppFamiliesFile = if let Some(path) = base_path
            && path.exists()
        {
            let texto = std::fs::read_to_string(path).map_err(|source| MambaError::Io {
                contexto: format!("leer {}", path.display()),
                source,
            })?;
            toml::from_str(&texto).map_err(|e| MambaError::Config {
                detalle: format!("formato inválido en {}: {e}", path.display()),
            })?
        } else {
            toml::from_str(DEFAULT_APP_FAMILIES_TOML).map_err(|e| MambaError::Config {
                detalle: format!("formato inválido en SSOT app_families.toml: {e}"),
            })?
        };

        if let Some(user_path) = user_override_path
            && user_path.exists()
        {
            let user_raw = std::fs::read_to_string(user_path).map_err(|source| MambaError::Io {
                contexto: format!("leer familias personalizadas {}", user_path.display()),
                source,
            })?;
            let user_file: AppFamiliesFile =
                toml::from_str(&user_raw).map_err(|e| MambaError::Config {
                    detalle: format!("formato inválido en {}: {e}", user_path.display()),
                })?;

            for fam in user_file.family {
                if let Some(existing) = base.family.iter_mut().find(|f| f.id == fam.id) {
                    *existing = fam;
                } else {
                    base.family.push(fam);
                }
            }
            for exc in user_file.internal_exclude {
                if !base.internal_exclude.iter().any(|e| e.id == exc.id) {
                    base.internal_exclude.push(exc);
                }
            }
        }

        Self::desde_archivo_parseado(base)
    }

    fn desde_archivo_parseado(file: AppFamiliesFile) -> Result<Self, MambaError> {
        if file.version != 1 {
            return Err(MambaError::Validacion {
                campo: "version".to_owned(),
                detalle: format!(
                    "versión de esquema no soportada {} (esperada 1)",
                    file.version
                ),
            });
        }

        let mut families = Vec::with_capacity(file.family.len());
        let mut ids_vistos = HashSet::new();
        for cfg in file.family {
            cfg.validar()?;
            if !ids_vistos.insert(cfg.id.clone()) {
                return Err(MambaError::Validacion {
                    campo: format!("family.{}.id", cfg.id),
                    detalle: "identificador de familia duplicado".to_owned(),
                });
            }
            families.push(Self::compilar_familia(cfg)?);
        }

        let mut internal_excludes = Vec::with_capacity(file.internal_exclude.len());
        for exc in file.internal_exclude {
            if exc.id.trim().is_empty() || exc.exe_regex.trim().is_empty() {
                return Err(MambaError::Validacion {
                    campo: "internal_exclude".to_owned(),
                    detalle: "cada regla de exclusión requiere id y exe_regex".to_owned(),
                });
            }
            let regex = Regex::new(&exc.exe_regex).map_err(|e| MambaError::Validacion {
                campo: format!("internal_exclude.{}.exe_regex", exc.id),
                detalle: format!("expresión regular inválida '{}': {e}", exc.exe_regex),
            })?;
            internal_excludes.push(CompiledExcludeRule { regex });
        }

        Ok(Self {
            families,
            internal_excludes,
        })
    }

    fn compilar_familia(cfg: FamilyRuleConfig) -> Result<CompiledFamilyRule, MambaError> {
        cfg.validar()?;
        let regex = Regex::new(&cfg.exe_regex).map_err(|e| MambaError::Validacion {
            campo: format!("family.{}.exe_regex", cfg.id),
            detalle: format!("expresión regular inválida '{}': {e}", cfg.exe_regex),
        })?;
        let path_contains_lower = cfg.path_contains.as_ref().map(|p| p.to_ascii_lowercase());
        Ok(CompiledFamilyRule {
            config: cfg,
            regex,
            path_contains_lower,
        })
    }

    /// Agrega o reemplaza en caliente una familia personalizada del usuario.
    pub fn registrar_familia_personalizada(
        &mut self,
        cfg: FamilyRuleConfig,
    ) -> Result<(), MambaError> {
        let compiled = Self::compilar_familia(cfg)?;
        if let Some(slot) = self
            .families
            .iter_mut()
            .find(|f| f.config.id == compiled.config.id)
        {
            *slot = compiled;
        } else {
            self.families.push(compiled);
        }
        Ok(())
    }

    /// Lista todas las reglas de familias cargadas actualmente.
    #[must_use]
    pub fn reglas(&self) -> Vec<FamilyRuleConfig> {
        self.families.iter().map(|f| f.config.clone()).collect()
    }

    /// Verifica si un ejecutable corresponde a una auto-exclusión interna (`mamba-daemon`/`mamba-ui`).
    #[must_use]
    pub fn es_exclusion_interna(&self, exe_name: &str) -> bool {
        self.internal_excludes
            .iter()
            .any(|rule| rule.regex.is_match(exe_name))
    }

    /// Clasifica un proceso individual (usando también el mapa completo de procesos para detectar
    /// subprocesos CEF/Chromium lanzados bajo FiveM). Construye el índice para una sola consulta.
    #[must_use]
    pub fn clasificar_proceso(
        &self,
        proc_info: &ProcessSnapshot,
        all_processes: &[ProcessSnapshot],
    ) -> Option<FamilyMatch> {
        let index = ProcessIndex::nuevo(all_processes);
        let mut cache = HashMap::new();
        self.clasificar_en_indice(proc_info.pid, &index, &mut cache)
    }

    /// Clasifica todos los procesos de una lista en una sola pasada, reutilizando el índice
    /// de PIDs y la caché memoizada (O(N)) para listados WASAPI o resolución masiva.
    #[must_use]
    pub fn clasificar_procesos(
        &self,
        all_processes: &[ProcessSnapshot],
    ) -> HashMap<Pid, Option<FamilyMatch>> {
        let index = ProcessIndex::nuevo(all_processes);
        let mut cache = HashMap::with_capacity(all_processes.len());
        for proc_info in all_processes {
            let _clasificado = self.clasificar_en_indice(proc_info.pid, &index, &mut cache);
        }
        cache
    }

    fn clasificar_en_indice(
        &self,
        pid: Pid,
        index: &ProcessIndex<'_>,
        cache: &mut HashMap<Pid, Option<FamilyMatch>>,
    ) -> Option<FamilyMatch> {
        if let Some(cached) = cache.get(&pid) {
            return cached.clone();
        }
        let Some(proc_info) = index.by_pid.get(&pid).copied() else {
            cache.insert(pid, None);
            return None;
        };
        let resultado = if self.es_exclusion_interna(&proc_info.exe_name) {
            None
        } else if let Some(directo) = self.coincidencia_directa(proc_info) {
            Some(directo)
        } else if let Some(nui_rule) = self
            .families
            .iter()
            .find(|f| f.config.id == FIVEM_NUI_FAMILY_ID)
        {
            // Subprocesos CEF/Chromium de FiveM (ej. CefSharp.BrowserSubprocess.exe)
            // ubicados dentro de la ruta de FiveM o descendientes de ChromeBrowser.
            if es_subproceso_cef_fivem(proc_info)
                || self.tiene_ancestro_familia(proc_info, index, FIVEM_NUI_FAMILY_ID)
            {
                Some(Self::a_family_match(&nui_rule.config))
            } else {
                None
            }
        } else {
            None
        };
        cache.insert(pid, resultado.clone());
        resultado
    }

    /// Resuelve todos los objetivos de captura WASAPI deduplicados por árbol padre-hijo
    /// respetando el modo de FiveM (`Unified` o `ProSplit`) y el modo efectivo de cada regla.
    #[must_use]
    pub fn resolver_objetivos(
        &self,
        processes: &[ProcessSnapshot],
        fivem_mode: FivemAudioMode,
    ) -> Vec<ResolvedCaptureTarget> {
        let index = ProcessIndex::nuevo(processes);
        let mut cache = HashMap::with_capacity(processes.len());

        // Agrupamos coincidencias por family_id una sola vez (clasificación memoizada).
        let mut por_familia: HashMap<String, Vec<(Pid, FamilyMatch)>> = HashMap::new();
        for proc_info in processes {
            if let Some(matched) = self.clasificar_en_indice(proc_info.pid, &index, &mut cache) {
                por_familia
                    .entry(matched.family_id.clone())
                    .or_default()
                    .push((proc_info.pid, matched));
            }
        }

        let mut resultado = Vec::new();
        let mut pids_ya_cubiertos_por_arbol: HashSet<Pid> = HashSet::new();

        // Prioridad explícita: orden de declaración en las reglas cargadas.
        for rule in &self.families {
            let family_id = &rule.config.id;
            let Some(items) = por_familia.get(family_id) else {
                continue;
            };
            let Some((_, first_match)) = items.first() else {
                continue;
            };
            let mode = first_match.mode;

            let pids_candidatos: Vec<Pid> = match mode {
                AudioCaptureMode::IncludeTreeRoot => {
                    let mut raices = BTreeSet::new();
                    for (pid, _) in items {
                        let raiz =
                            self.encontrar_raiz_de_familia(*pid, family_id, &index, &mut cache);
                        raices.insert(raiz);
                    }
                    deduplicar_arbol_procesos(
                        &raices.into_iter().collect::<Vec<_>>(),
                        &index.by_pid,
                    )
                }
                _ => {
                    let crudos: Vec<Pid> = items.iter().map(|(pid, _)| *pid).collect();
                    deduplicar_arbol_procesos(&crudos, &index.by_pid)
                }
            };

            let (channel_id, display_name, default_track) =
                if first_match.group == FIVEM_GROUP_ID && fivem_mode == FivemAudioMode::Unified {
                    (
                        FIVEM_UNIFIED_CHANNEL_ID.to_owned(),
                        "FiveM (Juego + NUI)".to_owned(),
                        2,
                    )
                } else {
                    (
                        first_match.family_id.clone(),
                        first_match.display_name.clone(),
                        first_match.default_track,
                    )
                };

            let mode_efectivo = match mode {
                AudioCaptureMode::IncludeTreeRoot => AudioCaptureMode::IncludeTree,
                otro => otro,
            };
            let cubre_arbol = matches!(
                mode,
                AudioCaptureMode::IncludeTree | AudioCaptureMode::IncludeTreeRoot
            );

            for target_pid in pids_candidatos {
                if tiene_ancestro_en_conjunto(
                    target_pid,
                    &pids_ya_cubiertos_por_arbol,
                    &index.by_pid,
                ) {
                    continue;
                }
                if cubre_arbol {
                    pids_ya_cubiertos_por_arbol.insert(target_pid);
                }
                resultado.push(ResolvedCaptureTarget {
                    channel_id: channel_id.clone(),
                    display_name: display_name.clone(),
                    target_pid,
                    loopback_mode: mode_efectivo,
                    default_track,
                    source_family_id: family_id.clone(),
                });
            }
        }

        resultado
    }

    /// Calcula el conjunto deduplicado de PIDs a excluir para el Modo Exclusión
    /// (`PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE`), incluyendo siempre
    /// `mamba-daemon.exe` y `mamba-ui.exe` más cualquier PID o familia solicitada por el usuario.
    #[must_use]
    pub fn resolver_pids_exclusion(
        &self,
        processes: &[ProcessSnapshot],
        familias_excluidas: &[String],
        pids_extra_excluidos: &[Pid],
    ) -> Vec<Pid> {
        let index = ProcessIndex::nuevo(processes);
        let mut cache = HashMap::with_capacity(processes.len());
        let mut candidatos: BTreeSet<Pid> = pids_extra_excluidos.iter().copied().collect();

        for proc_info in processes {
            if self.es_exclusion_interna(&proc_info.exe_name) {
                candidatos.insert(proc_info.pid);
                continue;
            }
            if let Some(matched) = self.clasificar_en_indice(proc_info.pid, &index, &mut cache)
                && familias_excluidas
                    .iter()
                    .any(|f| f == &matched.family_id || f == &matched.group)
            {
                let raiz = if matched.mode == AudioCaptureMode::IncludeTreeRoot {
                    self.encontrar_raiz_de_familia(
                        proc_info.pid,
                        &matched.family_id,
                        &index,
                        &mut cache,
                    )
                } else {
                    proc_info.pid
                };
                candidatos.insert(raiz);
            }
        }

        deduplicar_arbol_procesos(&candidatos.into_iter().collect::<Vec<_>>(), &index.by_pid)
    }

    fn coincidencia_directa(&self, proc_info: &ProcessSnapshot) -> Option<FamilyMatch> {
        let path_lower = proc_info.exe_path.as_ref().map(|p| p.to_ascii_lowercase());

        for rule in &self.families {
            if !rule.regex.is_match(&proc_info.exe_name) {
                continue;
            }
            if let Some(required_substr) = &rule.path_contains_lower {
                // Si la ruta del binario está disponible, exigimos que contenga el segmento
                // requerido (ej. "fivem"). Si no fue accesible (permisos), permitimos match
                // por nombre específico del ejecutable.
                if let Some(ref p) = path_lower
                    && !p.contains(required_substr)
                {
                    continue;
                }
            }
            return Some(Self::a_family_match(&rule.config));
        }
        None
    }

    fn tiene_ancestro_familia(
        &self,
        proc_info: &ProcessSnapshot,
        index: &ProcessIndex<'_>,
        target_family_id: &str,
    ) -> bool {
        let mut cursor = proc_info.parent_pid;
        let mut visitados = HashSet::new();
        visitados.insert(proc_info.pid);
        let mut saltos = 0usize;

        while let Some(ppid) = cursor {
            if saltos >= MAX_PROCESS_DEPTH || !visitados.insert(ppid) {
                break;
            }
            saltos += 1;
            let Some(parent) = index.by_pid.get(&ppid).copied() else {
                break;
            };
            if let Some(m) = self.coincidencia_directa(parent)
                && m.family_id == target_family_id
            {
                return true;
            }
            cursor = parent.parent_pid;
        }
        false
    }

    fn encontrar_raiz_de_familia(
        &self,
        pid: Pid,
        family_id: &str,
        index: &ProcessIndex<'_>,
        cache: &mut HashMap<Pid, Option<FamilyMatch>>,
    ) -> Pid {
        let mut actual = pid;
        let mut visitados = HashSet::new();
        visitados.insert(actual);
        let mut saltos = 0usize;

        while let Some(info) = index.by_pid.get(&actual).copied() {
            let Some(ppid) = info.parent_pid else {
                break;
            };
            if saltos >= MAX_PROCESS_DEPTH || !visitados.insert(ppid) {
                break;
            }
            saltos += 1;
            let Some(parent) = index.by_pid.get(&ppid).copied() else {
                break;
            };
            let mismo = self
                .clasificar_en_indice(parent.pid, index, cache)
                .is_some_and(|m| m.family_id == family_id);
            if mismo {
                actual = ppid;
            } else {
                break;
            }
        }
        actual
    }

    fn a_family_match(cfg: &FamilyRuleConfig) -> FamilyMatch {
        FamilyMatch {
            family_id: cfg.id.clone(),
            display_name: cfg.display_name.clone(),
            group: cfg.group.clone(),
            mode: cfg.mode,
            default_track: cfg.default_track,
            default_volume_pct: cfg.default_volume_pct,
        }
    }
}

/// Elimina cualquier PID cuyo ancestro (directo o transitivo) ya esté presente en `pids`,
/// evitando capturas duplicadas con `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`.
#[must_use]
pub fn deduplicar_arbol_procesos(
    pids: &[Pid],
    by_pid: &HashMap<Pid, &ProcessSnapshot>,
) -> Vec<Pid> {
    let set: HashSet<Pid> = pids.iter().copied().collect();
    let mut filtrados: BTreeSet<Pid> = BTreeSet::new();

    for &pid in pids {
        if !tiene_ancestro_en_conjunto(pid, &set, by_pid) {
            filtrados.insert(pid);
        }
    }

    filtrados.into_iter().collect()
}

fn tiene_ancestro_en_conjunto(
    pid: Pid,
    conjunto: &HashSet<Pid>,
    by_pid: &HashMap<Pid, &ProcessSnapshot>,
) -> bool {
    let mut visitados = HashSet::new();
    visitados.insert(pid);
    let mut cursor = by_pid.get(&pid).and_then(|p| p.parent_pid);
    let mut saltos = 0usize;

    while let Some(ppid) = cursor {
        if saltos >= MAX_PROCESS_DEPTH || !visitados.insert(ppid) {
            break;
        }
        saltos += 1;
        if conjunto.contains(&ppid) {
            return true;
        }
        cursor = by_pid.get(&ppid).and_then(|p| p.parent_pid);
    }
    false
}

fn es_subproceso_cef_fivem(proc_info: &ProcessSnapshot) -> bool {
    let Some(path) = &proc_info.exe_path else {
        return false;
    };
    let path_lower = path.to_ascii_lowercase();
    if !path_lower.contains("fivem") {
        return false;
    }
    let exe_lower = proc_info.exe_name.to_ascii_lowercase();
    exe_lower.contains("cef") || exe_lower.contains("chromebrowser")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc_snap(pid: u32, ppid: Option<u32>, exe: &str, path: Option<&str>) -> ProcessSnapshot {
        ProcessSnapshot {
            pid: Pid(pid),
            parent_pid: ppid.map(Pid),
            exe_name: exe.to_owned(),
            exe_path: path.map(ToOwned::to_owned),
        }
    }

    #[test]
    fn resuelve_todos_los_builds_de_fivem_y_chromebrowser_en_pro_split_y_unificado()
    -> Result<(), MambaError> {
        let resolver = ProcessFamilyResolver::desde_ssot_embebido()?;

        let builds = ["", "_b2802", "_b2944", "_b3095", "_b3258"];
        for build in builds {
            let gta_exe = format!("FiveM{build}_GTAProcess.exe");
            let nui_exe = format!("FiveM{build}_ChromeBrowser.exe");
            let snaps = vec![
                proc_snap(
                    100,
                    None,
                    "FiveM.exe",
                    Some(r"C:\Users\u\AppData\Local\FiveM\FiveM.exe"),
                ),
                proc_snap(
                    200,
                    Some(100),
                    &gta_exe,
                    Some(
                        r"C:\Users\u\AppData\Local\FiveM\FiveM.app\data\cache\subprocess\FiveM_GTAProcess.exe",
                    ),
                ),
                proc_snap(
                    300,
                    Some(100),
                    &nui_exe,
                    Some(
                        r"C:\Users\u\AppData\Local\FiveM\FiveM.app\data\cache\subprocess\FiveM_ChromeBrowser.exe",
                    ),
                ),
                // Subproceso hijo CEF de ChromeBrowser -> debe deduplicarse
                proc_snap(
                    301,
                    Some(300),
                    &nui_exe,
                    Some(
                        r"C:\Users\u\AppData\Local\FiveM\FiveM.app\data\cache\subprocess\FiveM_ChromeBrowser.exe",
                    ),
                ),
                proc_snap(
                    302,
                    Some(301),
                    "CefSharp.BrowserSubprocess.exe",
                    Some(
                        r"C:\Users\u\AppData\Local\FiveM\FiveM.app\cef\CefSharp.BrowserSubprocess.exe",
                    ),
                ),
            ];

            // Modo Pro-Split: 2 objetivos (PID 200 en fivem-game, PID 300 en fivem-nui; 301 y 302 deduplicados)
            let split = resolver.resolver_objetivos(&snaps, FivemAudioMode::ProSplit);
            assert_eq!(split.len(), 2, "fallo en build {build}: {split:?}");
            assert!(split.iter().any(|t| t.channel_id == "fivem-game"
                && t.target_pid == Pid(200)
                && t.default_track == 2));
            assert!(split.iter().any(|t| t.channel_id == "fivem-nui"
                && t.target_pid == Pid(300)
                && t.default_track == 3));

            // Modo Unificado: ambos PIDs (200 y 300) alimentan el canal único "fivem" sin duplicar hijos
            let unified = resolver.resolver_objetivos(&snaps, FivemAudioMode::Unified);
            assert_eq!(unified.len(), 2);
            assert!(
                unified
                    .iter()
                    .all(|t| t.channel_id == "fivem" && t.default_track == 2)
            );
        }
        Ok(())
    }

    #[test]
    fn deduplica_arbol_electron_de_discord_spotify_y_autoexcluye_mamba() -> Result<(), MambaError> {
        let resolver = ProcessFamilyResolver::desde_ssot_embebido()?;
        let snaps = vec![
            proc_snap(
                1000,
                None,
                "Discord.exe",
                Some(r"C:\Users\u\AppData\Local\Discord\Discord.exe"),
            ),
            proc_snap(
                1001,
                Some(1000),
                "Discord.exe",
                Some(r"C:\Users\u\AppData\Local\Discord\Discord.exe"),
            ),
            proc_snap(
                1002,
                Some(1001),
                "Discord.exe",
                Some(r"C:\Users\u\AppData\Local\Discord\Discord.exe"),
            ),
            proc_snap(
                2000,
                None,
                "Vesktop.exe",
                Some(r"C:\Program Files\Vesktop\Vesktop.exe"),
            ),
            proc_snap(
                2001,
                Some(2000),
                "Vesktop.exe",
                Some(r"C:\Program Files\Vesktop\Vesktop.exe"),
            ),
            proc_snap(
                3000,
                None,
                "Spotify.exe",
                Some(r"C:\Users\u\AppData\Roaming\Spotify\Spotify.exe"),
            ),
            proc_snap(
                3001,
                Some(3000),
                "Spotify.exe",
                Some(r"C:\Users\u\AppData\Roaming\Spotify\Spotify.exe"),
            ),
            proc_snap(
                9000,
                None,
                "mamba-daemon.exe",
                Some(r"C:\Mamba\mamba-daemon.exe"),
            ),
            proc_snap(
                9001,
                Some(9000),
                "mamba-ui.exe",
                Some(r"C:\Mamba\mamba-ui.exe"),
            ),
        ];

        assert!(resolver.es_exclusion_interna("mamba-daemon.exe"));
        assert!(resolver.es_exclusion_interna("MAMBA-UI.EXE"));

        let targets = resolver.resolver_objetivos(&snaps, FivemAudioMode::ProSplit);
        // Discord raíz (1000), Vesktop raíz (2000), Spotify raíz (3000); mamba nunca aparece como objetivo
        let pids: Vec<u32> = targets.iter().map(|t| t.target_pid.raw()).collect();
        assert_eq!(pids, vec![1000, 2000, 3000]);

        // Modo exclusión siempre incluye mamba-daemon (9000; 9001 es hijo y se deduplica) + Spotify (3000)
        let excluidos = resolver.resolver_pids_exclusion(&snaps, &["spotify".to_owned()], &[]);
        assert_eq!(excluidos, vec![Pid(3000), Pid(9000)]);
        Ok(())
    }

    #[test]
    fn rebind_plan_detecta_reinicio_de_chromebrowser_para_reenganche_rapido()
    -> Result<(), MambaError> {
        let resolver = ProcessFamilyResolver::desde_ssot_embebido()?;
        let t0 = vec![
            proc_snap(200, Some(100), "FiveM_b3095_GTAProcess.exe", None),
            proc_snap(
                300,
                Some(100),
                "FiveM_b3095_ChromeBrowser.exe",
                Some(r"C:\FiveM\ChromeBrowser.exe"),
            ),
        ];
        let objetivos_t0 = resolver.resolver_objetivos(&t0, FivemAudioMode::ProSplit);
        let activos: Vec<(String, Pid)> = objetivos_t0
            .iter()
            .map(|t| (t.channel_id.clone(), t.target_pid))
            .collect();

        // ChromeBrowser reinicia con nuevo PID 450 al cambiar de servidor
        let t1 = vec![
            proc_snap(200, Some(100), "FiveM_b3095_GTAProcess.exe", None),
            proc_snap(
                450,
                Some(100),
                "FiveM_b3095_ChromeBrowser.exe",
                Some(r"C:\FiveM\ChromeBrowser.exe"),
            ),
        ];
        let objetivos_t1 = resolver.resolver_objetivos(&t1, FivemAudioMode::ProSplit);
        let plan = RebindPlan::calcular(&activos, &objetivos_t1);

        assert!(plan.tiene_cambios());
        assert_eq!(plan.to_detach, vec![("fivem-nui".to_owned(), Pid(300))]);
        assert_eq!(plan.to_attach, vec![("fivem-nui".to_owned(), Pid(450))]);
        Ok(())
    }

    #[test]
    fn soporta_familias_personalizadas_del_usuario() -> Result<(), MambaError> {
        let mut resolver = ProcessFamilyResolver::desde_ssot_embebido()?;
        resolver.registrar_familia_personalizada(FamilyRuleConfig {
            id: "soundpad".to_owned(),
            display_name: "Soundpad".to_owned(),
            group: "custom".to_owned(),
            role: "media".to_owned(),
            exe_regex: "(?i)^Soundpad\\.exe$".to_owned(),
            path_contains: None,
            mode: AudioCaptureMode::IncludeTree,
            default_track: 6,
            default_volume_pct: 85,
        })?;

        let snaps = vec![proc_snap(777, None, "Soundpad.exe", None)];
        let targets = resolver.resolver_objetivos(&snaps, FivemAudioMode::ProSplit);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].channel_id, "soundpad");
        assert_eq!(targets[0].default_track, 6);
        Ok(())
    }

    #[test]
    fn valida_esquema_de_familias_y_respeta_modo_de_captura() -> Result<(), MambaError> {
        let mut cfg = FamilyRuleConfig {
            id: "excluida".to_owned(),
            display_name: "App Excluida".to_owned(),
            group: "custom".to_owned(),
            role: String::new(),
            exe_regex: r"(?i)^Excluida\.exe$".to_owned(),
            path_contains: None,
            mode: AudioCaptureMode::ExcludeTree,
            default_track: 6,
            default_volume_pct: 100,
        };
        assert!(cfg.validar().is_ok());
        cfg.default_track = 1;
        assert!(cfg.validar().is_err());
        cfg.default_track = 6;
        cfg.default_volume_pct = 201;
        assert!(cfg.validar().is_err());
        cfg.default_volume_pct = 100;
        cfg.exe_regex = "[".to_owned();

        let mut resolver = ProcessFamilyResolver::desde_ssot_embebido()?;
        assert!(resolver.registrar_familia_personalizada(cfg).is_err());

        let toml_invalido = r#"
version = 1
[[family]]
id = "mala"
display_name = "Mala"
group = "custom"
exe_regex = "(?i)^Mala\\.exe$"
default_track = 1
"#;
        assert!(ProcessFamilyResolver::desde_toml_str(toml_invalido).is_err());

        // Regex sin anclar se rechaza explícitamente (CAM-A5-010).
        let sin_anclar = r#"
version = 1
[[family]]
id = "parcial"
display_name = "Parcial"
group = "custom"
exe_regex = "opera"
default_track = 6
"#;
        assert!(ProcessFamilyResolver::desde_toml_str(sin_anclar).is_err());

        // Clasificación masiva memoizada coincide con la consulta individual.
        let snaps_masivos = vec![
            proc_snap(1, None, "FiveM_b3258_GTAProcess.exe", None),
            proc_snap(2, Some(1), "FiveM_b3258_ChromeBrowser.exe", None),
            proc_snap(3, None, "explorer.exe", None),
        ];
        let clasificados = resolver.clasificar_procesos(&snaps_masivos);
        assert_eq!(clasificados.len(), 3);
        assert_eq!(
            clasificados
                .get(&Pid(2))
                .and_then(|m| m.as_ref())
                .map(|m| m.family_id.as_str()),
            Some(FIVEM_NUI_FAMILY_ID)
        );

        resolver.registrar_familia_personalizada(FamilyRuleConfig {
            id: "excluida".to_owned(),
            display_name: "App Excluida".to_owned(),
            group: "custom".to_owned(),
            role: String::new(),
            exe_regex: r"(?i)^Excluida\.exe$".to_owned(),
            path_contains: None,
            mode: AudioCaptureMode::ExcludeTree,
            default_track: 6,
            default_volume_pct: 100,
        })?;
        let snaps = vec![proc_snap(555, None, "Excluida.exe", None)];
        let targets = resolver.resolver_objetivos(&snaps, FivemAudioMode::ProSplit);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].loopback_mode, AudioCaptureMode::ExcludeTree);
        Ok(())
    }

    #[test]
    fn resuelve_1000_procesos_sin_regresion_cuadratica() -> Result<(), MambaError> {
        let resolver = ProcessFamilyResolver::desde_ssot_embebido()?;
        let mut snaps = Vec::with_capacity(1000);
        snaps.push(proc_snap(1, None, "explorer.exe", None));
        for i in 2..=1000u32 {
            snaps.push(proc_snap(
                i,
                Some(1),
                &format!("Inocuo{i}.exe"),
                Some(r"C:\Apps\Inocuo.exe"),
            ));
        }
        let inicio = std::time::Instant::now();
        let targets = resolver.resolver_objetivos(&snaps, FivemAudioMode::ProSplit);
        assert!(targets.is_empty());
        assert!(inicio.elapsed() < std::time::Duration::from_millis(500));
        Ok(())
    }
}
