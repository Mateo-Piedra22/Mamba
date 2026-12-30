//! Motor de **Game Watcher, Perfiles Automáticos, Privacidad Alt-Tab, Hotkeys y Recuperación** (`mamba-watcher`).
//!
//! Garantías arquitectónicas:
//! - **100 % Anti-Cheat Safe**: cero inyección de DLLs, cero `SetWindowsHookEx` en juegos,
//!   cero lectura de memoria de procesos de terceros. Usa únicamente APIs públicas de Windows
//!   (`CreateToolhelp32Snapshot`, `GetForegroundWindow`, `RegisterHotKey` y `Raw Input`).
//! - `unsafe` estrictamente encapsulado en [`sys`] con comentarios `// SAFETY:` y guardas RAII.
//! - Grafo acíclico (DAG): depende únicamente de `mamba-common` y utilidades estándar.
//! - Puertos hexagonales ([`ProcessInspector`], [`Fmp4PrefixValidator`]) con adaptadores *Fake*
//!   para pruebas deterministas en CI.

#![warn(missing_docs)]

pub mod hotkeys;
pub mod process_cache;
pub mod profiles;
pub mod recovery;
#[cfg(windows)]
pub mod sys;
pub mod watcher;

pub use hotkeys::{
    HotkeyAction, HotkeyBindingEntry, HotkeyBindings, HotkeyModifiers, HotkeyTrigger,
    MouseHotkeyButton, parse_hotkey_binding,
};
pub use process_cache::{CachingProcessInspector, ProcessCacheConfig};
pub use profiles::{
    FakeProcessInspector, FivemFamilyPatterns, ForegroundWindowInfo, GameDetectionOutcome,
    GameProfileMatcher, GameProfileRule, ProcessInspector, ProcessSnapshot,
};
pub use recovery::{
    BasicIsoBmffValidator, Fmp4PrefixValidator, PARTIAL_RECORDING_SUFFIX, RecoveredRecording,
    RecoveryReport, ValidFmp4Prefix, recuperar_grabaciones_interrumpidas, ruta_temporal_grabacion,
};
pub use watcher::{GameWatcherConfig, GameWatcherService, WatcherEvent};
