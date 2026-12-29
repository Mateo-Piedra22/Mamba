//! Biblioteca interna del daemon residente de Mamba (`mamba-daemon`).
//!
//! Expone la máquina de estados ([`state`]), persistencia SQLite WAL ([`db`]),
//! despachador IPC ([`ipc_server`]), logging rotativo ([`logging`]), lanzador UI
//! ([`ui_launcher`]) y adaptadores Win32 RAII encapsulados ([`sys`]).

#![warn(missing_docs)]

pub mod archivos;
pub mod config_patch;
pub mod db;
pub mod diagnostics;
pub mod event_bus;
pub mod ipc_server;
pub mod logging;
pub mod pipeline;
pub mod state;
pub mod studio;
pub mod sys;
pub mod ui_launcher;
