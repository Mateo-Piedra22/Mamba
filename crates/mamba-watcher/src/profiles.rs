//! Detección automática de juegos (FiveM prioritario), perfiles por juego y privacidad en Alt-Tab.
//!
//! Carga los patrones oficiales de la familia FiveM desde `profiles/app_families.toml` (SSOT)
//! sin duplicar expresiones regulares en múltiples crates.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use mamba_common::config::VideoCodec;
use mamba_common::error::MambaError;
use mamba_common::ipc::{FivemAudioMode, FivemDetectedPids};
use mamba_common::types::{BitrateKbps, Pid};
use regex::Regex;
use serde::Deserialize;

/// Contenido SSOT embebido de `profiles/app_families.toml` para lectura de patrones FiveM.
const DEFAULT_APP_FAMILIES_TOML: &str = include_str!("../../../profiles/app_families.toml");

/// Instantánea inmutable de un proceso activo en Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSnapshot {
    /// Identificador del proceso.
    pub pid: Pid,
    /// Identificador del proceso padre si está disponible.
    pub parent_pid: Option<Pid>,
    /// Nombre del ejecutable (ej. `FiveM_b3095_GTAProcess.exe`).
    pub exe_name: String,
    /// Ruta completa del ejecutable resuelta por el inspector (p. ej. para `path_contains`).
    pub exe_path: Option<String>,
    /// Título de ventana opcional cuando está asociado.
    pub window_title: Option<String>,
}

/// Información de la ventana actualmente en primer plano (foco de teclado del usuario).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForegroundWindowInfo {
    /// PID propietario de la ventana activa.
    pub pid: Pid,
    /// Título visible de la ventana activa.
    pub title: String,
    /// Nombre del ejecutable si pudo resolverse.
    pub exe_name: Option<String>,
}

/// Puerto hexagonal para consultar procesos activos y ventana en foco.
pub trait ProcessInspector: Send + Sync {
    /// Enumera los procesos en ejecución en el sistema.
    fn list_processes(&self) -> Result<Vec<ProcessSnapshot>, MambaError>;

    /// Consulta la ventana que actualmente tiene el foco del usuario.
    fn foreground_window(&self) -> Result<Option<ForegroundWindowInfo>, MambaError>;
}

/// Adaptador *Fake* en memoria para pruebas deterministas en CI sin juegos abiertos.
#[derive(Debug, Default, Clone)]
pub struct FakeProcessInspector {
    state: Arc<Mutex<FakeInspectorState>>,
}

#[derive(Debug, Default)]
struct FakeInspectorState {
    processes: Vec<ProcessSnapshot>,
    foreground: Option<ForegroundWindowInfo>,
}

impl FakeProcessInspector {
    /// Crea un inspector simulado vacío.
    #[must_use]
    pub fn nuevo() -> Self {
        Self::default()
    }

    /// Reemplaza la lista de procesos simulados.
    pub fn set_processes(&self, processes: Vec<ProcessSnapshot>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.processes = processes;
        }
    }

    /// Reemplaza la ventana en foco simulada (para probar Alt-Tab y privacidad).
    pub fn set_foreground(&self, foreground: Option<ForegroundWindowInfo>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.foreground = foreground;
        }
    }
}

impl ProcessInspector for FakeProcessInspector {
    fn list_processes(&self) -> Result<Vec<ProcessSnapshot>, MambaError> {
        let guard = self.state.lock().map_err(|_| MambaError::Watcher {
            detalle: "no se pudo leer el estado del inspector simulado".to_owned(),
        })?;
        Ok(guard.processes.clone())
    }

    fn foreground_window(&self) -> Result<Option<ForegroundWindowInfo>, MambaError> {
        let guard = self.state.lock().map_err(|_| MambaError::Watcher {
            detalle: "no se pudo leer la ventana en foco del inspector simulado".to_owned(),
        })?;
        Ok(guard.foreground.clone())
    }
}

/// Regla declarativa de familia de procesos cargada del SSOT (`profiles/app_families.toml`).
#[derive(Debug, Clone)]
pub struct FamilyRuleWatcher {
    /// Identificador estable de la familia (ej. `fivem-game`).
    pub id: String,
    /// Regex compilada del nombre de ejecutable.
    pub exe_regex: Regex,
    /// Subcadena opcional que debe aparecer en la ruta completa del ejecutable.
    pub path_contains: Option<String>,
    /// Modo de captura declarado (`include_tree` / `include_tree_root`).
    pub mode: Option<String>,
    /// Pista de audio sugerida (`1..=6`).
    pub default_track: Option<u8>,
    /// Volumen sugerido (`0..=100`).
    pub default_volume_pct: Option<u8>,
}

impl FamilyRuleWatcher {
    /// Evalúa si un proceso activo coincide con la regla (exe + `path_contains` si aplica).
    #[must_use]
    pub fn coincide(&self, proceso: &ProcessSnapshot) -> bool {
        if !self.exe_regex.is_match(&proceso.exe_name) {
            return false;
        }
        let Some(needle) = &self.path_contains else {
            return true;
        };
        let Some(path) = &proceso.exe_path else {
            return false;
        };
        path.to_ascii_lowercase()
            .contains(&needle.to_ascii_lowercase())
    }
}

/// Patrones compilados de FiveM (`GTAProcess` + `ChromeBrowser`) y auto-exclusiones de Mamba,
/// cargados directamente desde `profiles/app_families.toml` (SSOT).
#[derive(Debug, Clone)]
pub struct FivemFamilyPatterns {
    /// Regex del proceso principal de FiveM (`FiveM_*GTAProcess.exe`).
    pub fivem_game_regex: Regex,
    /// Regex del proceso auxiliar NUI/Radios (`FiveM_*ChromeBrowser.exe`).
    pub fivem_nui_regex: Regex,
    /// Regex de los propios procesos de Mamba (`mamba-daemon.exe` / `mamba-ui.exe`).
    pub mamba_self_regex: Regex,
    /// Todas las reglas de familia tipadas del SSOT (exe, path_contains, modo, track, volumen).
    pub familias: Vec<FamilyRuleWatcher>,
    /// Todas las regex de auto-exclusión de Mamba (se evalúan todas).
    pub self_excludes: Vec<Regex>,
}

#[derive(Debug, Deserialize)]
struct AppFamiliesFile {
    #[serde(default)]
    version: Option<u32>,
    #[serde(default)]
    family: Vec<AppFamilyEntry>,
    #[serde(default)]
    internal_exclude: Vec<InternalExcludeEntry>,
}

#[derive(Debug, Deserialize)]
struct AppFamilyEntry {
    #[serde(default)]
    id: String,
    exe_regex: String,
    #[serde(default)]
    path_contains: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    default_track: Option<u8>,
    #[serde(default)]
    default_volume_pct: Option<u8>,
}

#[derive(Debug, Deserialize)]
struct InternalExcludeEntry {
    exe_regex: String,
}

impl FivemFamilyPatterns {
    /// Carga los patrones oficiales desde el archivo SSOT `profiles/app_families.toml` embebido.
    pub fn cargar_ssot() -> Result<Self, MambaError> {
        Self::desde_toml(DEFAULT_APP_FAMILIES_TOML)
    }

    /// Parsea los patrones de familia desde una cadena TOML en formato `app_families.toml`.
    pub fn desde_toml(raw: &str) -> Result<Self, MambaError> {
        let parsed: AppFamiliesFile = toml::from_str(raw).map_err(|e| MambaError::Watcher {
            detalle: format!("error leyendo app_families.toml en mamba-watcher: {e}"),
        })?;

        let version = parsed.version.unwrap_or(1);
        if version != 1 {
            return Err(MambaError::Validacion {
                campo: "app_families.version".to_owned(),
                detalle: format!(
                    "versión de app_families.toml no soportada: {version} (se espera 1)"
                ),
            });
        }

        if parsed.family.is_empty() {
            return Err(MambaError::Watcher {
                detalle: "app_families.toml no declara ninguna [[family]]".to_owned(),
            });
        }

        let mut familias = Vec::with_capacity(parsed.family.len());
        for entry in &parsed.family {
            if entry.id.trim().is_empty() {
                return Err(MambaError::Validacion {
                    campo: "app_families.family.id".to_owned(),
                    detalle: "toda familia en app_families.toml debe tener un id no vacío"
                        .to_owned(),
                });
            }
            if entry.exe_regex.trim().is_empty() {
                return Err(MambaError::Validacion {
                    campo: "app_families.family.exe_regex".to_owned(),
                    detalle: format!("la familia '{}' no define exe_regex", entry.id),
                });
            }
            if let Some(modo) = &entry.mode
                && !matches!(modo.as_str(), "include_tree" | "include_tree_root")
            {
                return Err(MambaError::Validacion {
                    campo: "app_families.family.mode".to_owned(),
                    detalle: format!(
                        "modo de captura desconocido '{}' en familia '{}'",
                        modo, entry.id
                    ),
                });
            }
            if let Some(track) = entry.default_track
                && !(1..=6).contains(&track)
            {
                return Err(MambaError::Validacion {
                    campo: "app_families.family.default_track".to_owned(),
                    detalle: format!(
                        "default_track {track} fuera de rango (1..=6) en familia '{}'",
                        entry.id
                    ),
                });
            }
            if let Some(vol) = entry.default_volume_pct
                && vol > 100
            {
                return Err(MambaError::Validacion {
                    campo: "app_families.family.default_volume_pct".to_owned(),
                    detalle: format!(
                        "default_volume_pct {vol} fuera de rango (0..=100) en familia '{}'",
                        entry.id
                    ),
                });
            }
            let regex = Regex::new(&entry.exe_regex).map_err(|e| MambaError::Watcher {
                detalle: format!("regex inválida para familia '{}': {e}", entry.id),
            })?;
            familias.push(FamilyRuleWatcher {
                id: entry.id.clone(),
                exe_regex: regex,
                path_contains: entry.path_contains.clone(),
                mode: entry.mode.clone(),
                default_track: entry.default_track,
                default_volume_pct: entry.default_volume_pct,
            });
        }

        let game_pat = parsed
            .family
            .iter()
            .find(|f| f.id == "fivem-game")
            .map(|f| f.exe_regex.as_str())
            .ok_or_else(|| MambaError::Watcher {
                detalle: "app_families.toml no define la familia 'fivem-game'".to_owned(),
            })?;

        let nui_pat = parsed
            .family
            .iter()
            .find(|f| f.id == "fivem-nui")
            .map(|f| f.exe_regex.as_str())
            .ok_or_else(|| MambaError::Watcher {
                detalle: "app_families.toml no define la familia 'fivem-nui'".to_owned(),
            })?;

        let mut self_excludes = Vec::with_capacity(parsed.internal_exclude.len().max(1));
        for excl in &parsed.internal_exclude {
            let regex = Regex::new(&excl.exe_regex).map_err(|e| MambaError::Watcher {
                detalle: format!("regex inválida para internal_exclude: {e}"),
            })?;
            self_excludes.push(regex);
        }
        if self_excludes.is_empty() {
            let fallback =
                Regex::new("(?i)^mamba-(daemon|ui)\\.exe$").map_err(|e| MambaError::Watcher {
                    detalle: format!("regex por defecto de mamba-self inválida: {e}"),
                })?;
            self_excludes.push(fallback);
        }

        let fivem_game_regex = Regex::new(game_pat).map_err(|e| MambaError::Watcher {
            detalle: format!("regex inválida para fivem-game: {e}"),
        })?;
        let fivem_nui_regex = Regex::new(nui_pat).map_err(|e| MambaError::Watcher {
            detalle: format!("regex inválida para fivem-nui: {e}"),
        })?;
        let mamba_self_regex = self_excludes
            .first()
            .cloned()
            .unwrap_or_else(|| fivem_nui_regex.clone());

        Ok(Self {
            fivem_game_regex,
            fivem_nui_regex,
            mamba_self_regex,
            familias,
            self_excludes,
        })
    }
}

/// Regla declarativa de perfil automático por juego (resolución, bitrate, modo FiveM y replay).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameProfileRule {
    /// Identificador en SQLite (`game_profiles.id`) cuando proviene de la base local.
    pub id: Option<i64>,
    /// Nombre visible del perfil (ej. `"FiveM RP"` o `"Valorant"`).
    pub name: String,
    /// Patrón de coincidencia de ejecutable (glob con `*` o regex si empieza con `(?i)` / `^`).
    pub exe_pattern: String,
    /// Prioridad relativa (mayor = gana primero; FiveM usa `100`).
    pub priority: u32,
    /// Ancho objetivo opcional de video.
    pub width: Option<u32>,
    /// Alto objetivo opcional de video.
    pub height: Option<u32>,
    /// FPS objetivo opcional (`30..=240`).
    pub fps: Option<u32>,
    /// Bitrate objetivo opcional en kbps.
    pub bitrate_kbps: Option<BitrateKbps>,
    /// Nivel CQP opcional (`14..=32`).
    pub cqp_level: Option<u8>,
    /// Codec de video opcional.
    pub video_codec: Option<VideoCodec>,
    /// Modo del grupo inteligente FiveM (`unified` o `pro_split`).
    pub fivem_mode: Option<FivemAudioMode>,
    /// Duración de Instant Replay en segundos (`15..=900`).
    pub replay_duration_secs: Option<u32>,
    /// Activa protección de privacidad en Alt-Tab para este perfil.
    pub privacy_pause_on_alt_tab: bool,
}

impl GameProfileRule {
    /// Perfil predeterminado prioritario para **FiveM**.
    #[must_use]
    pub fn fivem_predeterminado() -> Self {
        Self {
            id: None,
            name: "FiveM".to_owned(),
            exe_pattern: "FiveM_*GTAProcess.exe".to_owned(),
            priority: 100,
            width: Some(1920),
            height: Some(1080),
            fps: Some(60),
            bitrate_kbps: Some(BitrateKbps(20_000)),
            cqp_level: Some(20),
            video_codec: Some(VideoCodec::H264),
            fivem_mode: Some(FivemAudioMode::ProSplit),
            replay_duration_secs: Some(120),
            privacy_pause_on_alt_tab: true,
        }
    }
}

/// Resultado de evaluar los procesos activos y el foco actual contra los perfiles de juego.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameDetectionOutcome {
    /// Nombre del ejecutable del juego objetivo activo (si hay alguno).
    pub active_game_exe: Option<String>,
    /// Título visible de la ventana/juego activo.
    pub active_game_title: Option<String>,
    /// Perfil de juego emparejado (si existe).
    pub matched_profile: Option<GameProfileRule>,
    /// PIDs activos de la familia FiveM (`GTAProcess` + `ChromeBrowser`).
    pub fivem_pids: FivemDetectedPids,
    /// Todos los PIDs pertenecientes al juego detectado.
    pub game_pids: Vec<Pid>,
    /// Indica si la captura debe pausarse/congelarse por privacidad al hacer Alt-Tab.
    pub privacy_paused: bool,
    /// Ejecutable actualmente en primer plano (para diagnóstico).
    pub foreground_exe: Option<String>,
}

struct CompiledProfile {
    rule: GameProfileRule,
    regex: Regex,
}

/// Motor de evaluación de perfiles por juego (FiveM prioritario) y privacidad en Alt-Tab.
pub struct GameProfileMatcher {
    patterns: FivemFamilyPatterns,
    profiles: Vec<CompiledProfile>,
    global_privacy_on_alt_tab: bool,
}

impl GameProfileMatcher {
    /// Crea el matcher cargando patrones SSOT de FiveM y compilando las reglas provistas.
    pub fn nuevo(
        rules: Vec<GameProfileRule>,
        global_privacy_on_alt_tab: bool,
    ) -> Result<Self, MambaError> {
        let patterns = FivemFamilyPatterns::cargar_ssot()?;
        let mut compiled = Vec::with_capacity(rules.len());
        for rule in rules {
            let regex = compilar_patron_exe(&rule.exe_pattern)?;
            compiled.push(CompiledProfile { rule, regex });
        }
        // Ordenamos por prioridad descendente para que FiveM (100) siempre prevalezca
        compiled.sort_by_key(|b| std::cmp::Reverse(b.rule.priority));

        Ok(Self {
            patterns,
            profiles: compiled,
            global_privacy_on_alt_tab,
        })
    }

    /// Reemplaza dinámicamente el conjunto de perfiles sin recrear el servicio.
    pub fn actualizar_perfiles(&mut self, rules: Vec<GameProfileRule>) -> Result<(), MambaError> {
        let mut compiled = Vec::with_capacity(rules.len());
        for rule in rules {
            let regex = compilar_patron_exe(&rule.exe_pattern)?;
            compiled.push(CompiledProfile { rule, regex });
        }
        compiled.sort_by_key(|b| std::cmp::Reverse(b.rule.priority));
        self.profiles = compiled;
        Ok(())
    }

    /// Activa o desactiva globalmente la protección de privacidad en Alt-Tab.
    pub fn set_privacy_on_alt_tab(&mut self, enabled: bool) {
        self.global_privacy_on_alt_tab = enabled;
    }

    fn es_proceso_fivem(&self, exe_name: &str) -> bool {
        self.patterns.fivem_game_regex.is_match(exe_name)
            || self.patterns.fivem_nui_regex.is_match(exe_name)
    }

    fn es_proceso_mamba(&self, exe_name: &str) -> bool {
        self.patterns
            .self_excludes
            .iter()
            .any(|regex| regex.is_match(exe_name))
    }

    /// Evalúa la fotografía actual de procesos + ventana en foco.
    #[must_use]
    pub fn evaluar(
        &self,
        processes: &[ProcessSnapshot],
        foreground: Option<&ForegroundWindowInfo>,
    ) -> GameDetectionOutcome {
        // 1. Detectar siempre la familia completa de FiveM (GTAProcess + ChromeBrowser)
        let mut fivem_game_proc: Option<&ProcessSnapshot> = None;
        let mut fivem_nui_pids = Vec::new();
        for proc in processes {
            if fivem_game_proc.is_none() && self.patterns.fivem_game_regex.is_match(&proc.exe_name)
            {
                fivem_game_proc = Some(proc);
            } else if self.patterns.fivem_nui_regex.is_match(&proc.exe_name) {
                fivem_nui_pids.push(proc.pid);
            }
        }

        let fivem_pids = FivemDetectedPids {
            game_pid: fivem_game_proc.map(|p| p.pid),
            nui_pids: fivem_nui_pids.clone(),
        };

        // 2. Emparejar perfil de mayor prioridad. Si FiveM está corriendo, NUNCA cae al bucle
        // genérico (BUG-A7-016): un perfil genérico no puede robarle prioridad a FiveM cuando no
        // hay una regla FiveM coincidente; se usa el reporte nativo de FiveM más abajo.
        let mut matched: Option<(&GameProfileRule, &ProcessSnapshot)> = None;

        if let Some(fivem_proc) = fivem_game_proc {
            // Sólo reglas explícitamente FiveM (`fivem_mode.is_some()`) pueden emparejar a FiveM;
            // un perfil genérico (p. ej. `*.exe`) nunca le roba prioridad (BUG-A7-016).
            let fivem_rule = self
                .profiles
                .iter()
                .find(|cp| cp.rule.fivem_mode.is_some() && cp.regex.is_match(&fivem_proc.exe_name))
                .map(|cp| &cp.rule);
            if let Some(rule) = fivem_rule {
                matched = Some((rule, fivem_proc));
            }
        } else {
            'outer: for cp in &self.profiles {
                for proc in processes {
                    if self.es_proceso_fivem(&proc.exe_name)
                        || self.es_proceso_mamba(&proc.exe_name)
                    {
                        continue;
                    }
                    if cp.regex.is_match(&proc.exe_name) {
                        matched = Some((&cp.rule, proc));
                        break 'outer;
                    }
                }
            }
        }

        let foreground_exe = foreground.and_then(|fg| {
            fg.exe_name.clone().or_else(|| {
                processes
                    .iter()
                    .find(|p| p.pid == fg.pid)
                    .map(|p| p.exe_name.clone())
            })
        });

        // 3. Construir resultado si se detectó un juego (ya sea por perfil o FiveM nativo)
        if let Some((rule, proc)) = matched {
            let mut game_pids_set: HashSet<Pid> = HashSet::new();
            game_pids_set.insert(proc.pid);
            if self.patterns.fivem_game_regex.is_match(&proc.exe_name) {
                for &nui in &fivem_nui_pids {
                    game_pids_set.insert(nui);
                }
            }
            // Incluimos hijos directos del proceso del juego (ej. overlay/subproceso del motor)
            for p in processes {
                if p.parent_pid == Some(proc.pid) {
                    game_pids_set.insert(p.pid);
                }
            }

            let title = foreground
                .filter(|fg| game_pids_set.contains(&fg.pid) && !fg.title.trim().is_empty())
                .map(|fg| fg.title.clone())
                .or_else(|| proc.window_title.clone())
                .unwrap_or_else(|| rule.name.clone());

            let privacy_paused = self.evaluar_privacidad_alt_tab(
                rule.privacy_pause_on_alt_tab,
                &game_pids_set,
                foreground,
                foreground_exe.as_deref(),
            );

            let mut game_pids: Vec<Pid> = game_pids_set.into_iter().collect();
            game_pids.sort();

            return GameDetectionOutcome {
                active_game_exe: Some(proc.exe_name.clone()),
                active_game_title: Some(title),
                matched_profile: Some(rule.clone()),
                fivem_pids,
                game_pids,
                privacy_paused,
                foreground_exe,
            };
        }

        // Si FiveM corre pero el usuario borró su regla, igual reportamos FiveM nativamente
        if let Some(fivem_proc) = fivem_game_proc {
            let mut game_pids_set: HashSet<Pid> = HashSet::new();
            game_pids_set.insert(fivem_proc.pid);
            for &nui in &fivem_nui_pids {
                game_pids_set.insert(nui);
            }

            let privacy_paused = self.evaluar_privacidad_alt_tab(
                true,
                &game_pids_set,
                foreground,
                foreground_exe.as_deref(),
            );

            let mut game_pids: Vec<Pid> = game_pids_set.into_iter().collect();
            game_pids.sort();

            return GameDetectionOutcome {
                active_game_exe: Some(fivem_proc.exe_name.clone()),
                active_game_title: fivem_proc
                    .window_title
                    .clone()
                    .or_else(|| Some("FiveM".to_owned())),
                matched_profile: None,
                fivem_pids,
                game_pids,
                privacy_paused,
                foreground_exe,
            };
        }

        GameDetectionOutcome {
            active_game_exe: None,
            active_game_title: None,
            matched_profile: None,
            fivem_pids,
            game_pids: Vec::new(),
            privacy_paused: false,
            foreground_exe,
        }
    }

    fn evaluar_privacidad_alt_tab(
        &self,
        profile_privacy_enabled: bool,
        game_pids: &HashSet<Pid>,
        foreground: Option<&ForegroundWindowInfo>,
        foreground_exe: Option<&str>,
    ) -> bool {
        if !self.global_privacy_on_alt_tab || !profile_privacy_enabled {
            return false;
        }
        // Sin ventana en foco (p. ej. escritorio/UAC/cierre de ventana): pausamos por seguridad
        // para no exponer contenido privado en la grabación.
        let Some(fg) = foreground else {
            return true;
        };
        if game_pids.contains(&fg.pid) {
            return false;
        }
        // Si el usuario tiene foco en la propia ventana de Mamba, no contamos como Alt-Tab privado
        if let Some(exe) = foreground_exe
            && self.es_proceso_mamba(exe)
        {
            return false;
        }
        true
    }
}

/// Convierte un patrón glob (`FiveM_*GTAProcess.exe`) o regex explícito a [`Regex`] case-insensitive.
fn compilar_patron_exe(pattern: &str) -> Result<Regex, MambaError> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return Err(MambaError::Validacion {
            campo: "exe_pattern".to_owned(),
            detalle: "el patrón de ejecutable del perfil no puede estar vacío".to_owned(),
        });
    }
    let expr = if trimmed.starts_with("(?") || trimmed.starts_with('^') {
        trimmed.to_owned()
    } else {
        let mut out = String::with_capacity(trimmed.len() + 12);
        out.push_str("(?i)^");
        for ch in trimmed.chars() {
            match ch {
                '*' => out.push_str(".*"),
                '?' => out.push('.'),
                other => out.push_str(&regex::escape(&other.to_string())),
            }
        }
        out.push('$');
        out
    };
    Regex::new(&expr).map_err(|e| MambaError::Validacion {
        campo: "exe_pattern".to_owned(),
        detalle: format!("patrón de perfil inválido '{trimmed}': {e}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc_fivem(pid: u32, exe: &str) -> ProcessSnapshot {
        ProcessSnapshot {
            pid: Pid(pid),
            parent_pid: None,
            exe_name: exe.to_owned(),
            exe_path: Some(format!("C:\\FiveM\\{exe}")),
            window_title: Some("FiveM - Ciudad RP".to_owned()),
        }
    }

    #[test]
    fn detecta_fivem_prioritario_con_pids_nui_y_pausa_privacidad_en_alt_tab()
    -> Result<(), MambaError> {
        let valorant = GameProfileRule {
            id: Some(2),
            name: "Valorant".to_owned(),
            exe_pattern: "VALORANT-Win64-Shipping.exe".to_owned(),
            priority: 50,
            width: Some(1920),
            height: Some(1080),
            fps: Some(60),
            bitrate_kbps: Some(BitrateKbps(18_000)),
            cqp_level: Some(20),
            video_codec: Some(VideoCodec::H264),
            fivem_mode: None,
            replay_duration_secs: Some(60),
            privacy_pause_on_alt_tab: true,
        };
        let fivem = GameProfileRule::fivem_predeterminado();

        let matcher = GameProfileMatcher::nuevo(vec![valorant, fivem], true)?;
        let procs = vec![
            proc_fivem(4000, "FiveM_b3095_GTAProcess.exe"),
            ProcessSnapshot {
                pid: Pid(4050),
                parent_pid: Some(Pid(4000)),
                exe_name: "FiveM_b3095_ChromeBrowser.exe".to_owned(),
                exe_path: Some("C:\\FiveM\\FiveM_b3095_ChromeBrowser.exe".to_owned()),
                window_title: None,
            },
            ProcessSnapshot {
                pid: Pid(9000),
                parent_pid: None,
                exe_name: "chrome.exe".to_owned(),
                exe_path: Some("C:\\Program Files\\Chrome\\chrome.exe".to_owned()),
                window_title: Some("WhatsApp Web".to_owned()),
            },
        ];

        // Con foco en FiveM: no está pausado
        let fg_game = ForegroundWindowInfo {
            pid: Pid(4000),
            title: "FiveM - Ciudad RP".to_owned(),
            exe_name: Some("FiveM_b3095_GTAProcess.exe".to_owned()),
        };
        let res_game = matcher.evaluar(&procs, Some(&fg_game));
        assert_eq!(
            res_game.active_game_exe.as_deref(),
            Some("FiveM_b3095_GTAProcess.exe")
        );
        assert_eq!(
            res_game.matched_profile.as_ref().map(|p| p.name.as_str()),
            Some("FiveM")
        );
        assert_eq!(res_game.fivem_pids.game_pid, Some(Pid(4000)));
        assert_eq!(res_game.fivem_pids.nui_pids, vec![Pid(4050)]);
        assert!(!res_game.privacy_paused);

        // Usuario hace Alt-Tab a Chrome (WhatsApp Web): se activa pausa de privacidad
        let fg_chrome = ForegroundWindowInfo {
            pid: Pid(9000),
            title: "WhatsApp Web".to_owned(),
            exe_name: Some("chrome.exe".to_owned()),
        };
        let res_alttab = matcher.evaluar(&procs, Some(&fg_chrome));
        assert!(res_alttab.privacy_paused);

        // Sin foco (None) con perfil privado activo: también se pausa por seguridad.
        let res_none = matcher.evaluar(&procs, None);
        assert!(res_none.privacy_paused);

        // Vuelve a FiveM: se reanuda la captura
        let res_back = matcher.evaluar(&procs, Some(&fg_game));
        assert!(!res_back.privacy_paused);
        Ok(())
    }

    #[test]
    fn perfil_generico_no_roba_prioridad_a_fivem_sin_regla_fivem() -> Result<(), MambaError> {
        let generico = GameProfileRule {
            id: Some(1),
            name: "Generico Chrome".to_owned(),
            exe_pattern: "*.exe".to_owned(),
            priority: 500,
            width: Some(1280),
            height: Some(720),
            fps: Some(30),
            bitrate_kbps: Some(BitrateKbps(4_000)),
            cqp_level: Some(24),
            video_codec: Some(VideoCodec::H264),
            fivem_mode: None,
            replay_duration_secs: Some(30),
            privacy_pause_on_alt_tab: false,
        };
        let matcher = GameProfileMatcher::nuevo(vec![generico], true)?;
        let procs = vec![
            proc_fivem(4000, "FiveM_b3095_GTAProcess.exe"),
            ProcessSnapshot {
                pid: Pid(9000),
                parent_pid: None,
                exe_name: "chrome.exe".to_owned(),
                exe_path: None,
                window_title: Some("Chrome".to_owned()),
            },
        ];
        let res = matcher.evaluar(&procs, None);
        assert_eq!(
            res.active_game_exe.as_deref(),
            Some("FiveM_b3095_GTAProcess.exe")
        );
        assert!(res.matched_profile.is_none());
        Ok(())
    }

    #[test]
    fn familias_ssot_validan_version_y_path_contains() -> Result<(), MambaError> {
        let patterns = FivemFamilyPatterns::cargar_ssot()?;
        assert!(patterns.familias.iter().any(|f| f.id == "discord"));
        let nui = patterns
            .familias
            .iter()
            .find(|f| f.id == "fivem-nui")
            .ok_or_else(|| MambaError::Watcher {
                detalle: "falta familia fivem-nui en SSOT".to_owned(),
            })?;
        let proc_bien = ProcessSnapshot {
            pid: Pid(10),
            parent_pid: None,
            exe_name: "FiveM_b3095_ChromeBrowser.exe".to_owned(),
            exe_path: Some("C:\\FiveM\\FiveM_b3095_ChromeBrowser.exe".to_owned()),
            window_title: None,
        };
        assert!(nui.coincide(&proc_bien));
        let proc_mal = ProcessSnapshot {
            exe_path: Some("C:\\OtraCarpeta\\ChromeBrowser.exe".to_owned()),
            ..proc_bien
        };
        assert!(!nui.coincide(&proc_mal));

        let mal_version = "version = 99\n[[family]]\nid = \"fivem-game\"\nexe_regex = \"x\"\n[[family]]\nid = \"fivem-nui\"\nexe_regex = \"y\"\n";
        assert!(FivemFamilyPatterns::desde_toml(mal_version).is_err());
        let mal_track = "version = 1\n[[family]]\nid = \"fivem-game\"\nexe_regex = \"x\"\ndefault_track = 9\n[[family]]\nid = \"fivem-nui\"\nexe_regex = \"y\"\n";
        assert!(FivemFamilyPatterns::desde_toml(mal_track).is_err());
        Ok(())
    }
}
