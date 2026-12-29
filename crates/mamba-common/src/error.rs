//! Errores semánticos tipados de Mamba en español rioplatense (`es-AR`).

use std::path::PathBuf;
use thiserror::Error;

/// Error de dominio unificado para los crates de biblioteca de Mamba.
#[derive(Debug, Error)]
pub enum MambaError {
    /// Otra instancia de `mamba-daemon` ya se encuentra en ejecución.
    #[error("Mamba ya está ejecutándose en segundo plano ({detalle})")]
    InstanciaDuplicada {
        /// Información diagnóstica del recurso ocupado.
        detalle: String,
    },

    /// Se intentó ubicar la base de datos o caché de Replay dentro de OneDrive.
    #[error(
        "No se permite guardar datos activos ni caché de Mamba dentro de OneDrive ({ruta}). Elegí una carpeta local como %LOCALAPPDATA%\\Mamba."
    )]
    RutaEnOneDrive {
        /// Ruta bloqueada detectada dentro de OneDrive.
        ruta: PathBuf,
    },

    /// No se pudo resolver una ruta de datos válida en el sistema.
    #[error("No se pudo determinar una carpeta de datos válida para Mamba: {detalle}")]
    RutaInvalida {
        /// Motivo del fallo al resolver rutas.
        detalle: String,
    },

    /// Error al leer, validar o persistir `config.toml`.
    #[error("Error de configuración: {detalle}")]
    Config {
        /// Detalle técnico en español del problema de configuración.
        detalle: String,
    },

    /// Versión de esquema no soportada en `config.toml` o migraciones.
    #[error("Versión de esquema incompatible: esperada {esperada}, encontrada {encontrada}")]
    EsquemaIncompatible {
        /// Versión soportada por esta compilación.
        esperada: u32,
        /// Versión encontrada en el archivo.
        encontrada: u32,
    },

    /// Error de validación de entrada o invariante de dominio.
    #[error("Valor inválido en '{campo}': {detalle}")]
    Validacion {
        /// Nombre del campo o parámetro inválido.
        campo: String,
        /// Explicación clara de la restricción incumplida.
        detalle: String,
    },

    /// Transición ilegal en la máquina de estados del daemon.
    #[error("Transición de estado no permitida: no se puede pasar de {desde} a {hacia}")]
    TransicionEstadoInvalida {
        /// Estado de origen.
        desde: String,
        /// Estado solicitado.
        hacia: String,
    },

    /// Error en el transporte, framing o contrato IPC.
    #[error("Error de comunicación IPC: {detalle}")]
    Ipc {
        /// Descripción del error IPC.
        detalle: String,
    },

    /// Error al operar sobre la base de datos local SQLite.
    #[error("Error en la base de datos local: {detalle}")]
    BaseDeDatos {
        /// Descripción del error SQLite.
        detalle: String,
    },

    /// Error en el subsistema de captura GPU (D3D11, WGC o DXGI Desktop Duplication).
    #[error("Error de captura de video: {detalle}")]
    Captura {
        /// Descripción técnica en español del fallo de captura.
        detalle: String,
    },

    /// Error en la detección o codificación por hardware (Media Foundation MFT).
    #[error("Error de codificador de video: {detalle}")]
    Encoder {
        /// Descripción técnica en español del fallo de codificación.
        detalle: String,
    },

    /// Error al empaquetar o escribir el contenedor `fMP4` crash-safe.
    #[error("Error del contenedor fMP4: {detalle}")]
    Muxer {
        /// Descripción técnica en español del fallo del muxer.
        detalle: String,
    },

    /// Error en el motor de audio multi-proceso WASAPI, DSP o codificación de audio.
    #[error("Error del motor de audio: {detalle}")]
    Audio {
        /// Descripción técnica en español del fallo de audio.
        detalle: String,
    },

    /// Error en el motor de Instant Replay, Prepend Buffer o capturas de pantalla.
    #[error("Error de Instant Replay: {detalle}")]
    Replay {
        /// Descripción técnica en español del fallo en el ring buffer o volcado.
        detalle: String,
    },

    /// Error en el watcher de juegos, perfiles automáticos, hotkeys o recuperación.
    #[error("Error del watcher de juegos: {detalle}")]
    Watcher {
        /// Descripción técnica en español del fallo del watcher.
        detalle: String,
    },

    /// Error en la cápsula HUD DirectComposition o feedback sonoro.
    #[error("Error del HUD: {detalle}")]
    Hud {
        /// Descripción técnica en español del fallo del HUD.
        detalle: String,
    },

    /// Error en el actualizador automático Ed25519 o generación de respaldos.
    #[error("Error del actualizador: {detalle}")]
    Updater {
        /// Descripción técnica en español del fallo de actualización.
        detalle: String,
    },

    /// Error de sistema operativo o entrada/salida.
    #[error("Error de entrada/salida ({contexto}): {source}")]
    Io {
        /// Operación que falló.
        contexto: String,
        /// Error subyacente del sistema operativo.
        #[source]
        source: std::io::Error,
    },

    /// Error de serialización o deserialización JSON/TOML.
    #[error("Error de serialización: {detalle}")]
    Serializacion {
        /// Motivo del fallo al serializar o parsear.
        detalle: String,
    },
}

impl MambaError {
    /// Devuelve un código estable legible por máquina para respuestas IPC y telemetría local.
    #[must_use]
    pub const fn codigo(&self) -> &'static str {
        match self {
            Self::InstanciaDuplicada { .. } => "MAMBA_INSTANCIA_DUPLICADA",
            Self::RutaEnOneDrive { .. } => "MAMBA_RUTA_ONEDRIVE",
            Self::RutaInvalida { .. } => "MAMBA_RUTA_INVALIDA",
            Self::Config { .. } => "MAMBA_CONFIG_ERROR",
            Self::EsquemaIncompatible { .. } => "MAMBA_ESQUEMA_INCOMPATIBLE",
            Self::Validacion { .. } => "MAMBA_VALIDACION",
            Self::TransicionEstadoInvalida { .. } => "MAMBA_ESTADO_INVALIDO",
            Self::Ipc { .. } => "MAMBA_IPC_ERROR",
            Self::BaseDeDatos { .. } => "MAMBA_DB_ERROR",
            Self::Captura { .. } => "MAMBA_CAPTURA_ERROR",
            Self::Encoder { .. } => "MAMBA_ENCODER_ERROR",
            Self::Muxer { .. } => "MAMBA_MUXER_ERROR",
            Self::Audio { .. } => "MAMBA_AUDIO_ERROR",
            Self::Replay { .. } => "MAMBA_REPLAY_ERROR",
            Self::Watcher { .. } => "MAMBA_WATCHER_ERROR",
            Self::Hud { .. } => "MAMBA_HUD_ERROR",
            Self::Updater { .. } => "MAMBA_UPDATER_ERROR",
            Self::Io { .. } => "MAMBA_IO_ERROR",
            Self::Serializacion { .. } => "MAMBA_SERIALIZACION",
        }
    }
}
