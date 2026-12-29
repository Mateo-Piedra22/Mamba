//! Biblioteca raíz compartida de Mamba (`mamba-common`).
//!
//! Constituye la **Única Fuente de Verdad (SSOT)** para:
//! - Constantes de protocolo, nombres de IPC y presupuestos de rendimiento ([`constants`]).
//! - Tipos Newtype exactos para aritmética temporal y de dominio ([`types`]).
//! - Errores tipados semánticos en español rioplatense ([`error`]).
//! - Esquema de configuración versionado `config.toml` ([`config`]).
//! - Resolución segura de rutas de datos en Windows con bloqueo anti-OneDrive ([`paths`]).
//! - Contratos IPC Named Pipe y framing ([`ipc`]).
//! - Bloque de memoria compartida lock-free para medidores VU ([`vu`]).
//! - Calculadora de costos de almacenamiento, RAM de buffer y bitrate Discord ([`costos`]).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod audio;
pub mod config;
pub mod constants;
pub mod costos;
pub mod error;
pub mod ipc;
pub mod media;
pub mod paths;
pub mod studio_ipc;
pub mod types;
pub mod updater_ipc;
pub mod vu;
