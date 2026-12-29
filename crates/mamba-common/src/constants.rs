//! Constantes globales de protocolo, rutas y presupuestos de rendimiento de Mamba.
//!
//! Todos los crates y la interfaz UI toman estas definiciones como única fuente de verdad.

/// Versión actual del protocolo IPC entre `mamba-daemon` y `mamba-ui`.
pub const IPC_PROTOCOL_VERSION: u32 = 1;

/// Prefijo del Named Pipe de control aislado por usuario (`\\.\pipe\mamba-control-v1-<SID_HASH>`).
pub const IPC_PIPE_PREFIX: &str = r"\\.\pipe\mamba-control-v1-";

/// Tamaño máximo permitido de un frame IPC (4 MiB) para evitar agotamiento de memoria.
pub const IPC_MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Prefijo del bloque de memoria compartida VU (`Local\MambaVuShmV1-<SID_HASH>`).
pub const VU_SHM_PREFIX: &str = r"Local\MambaVuShmV1-";

/// Firma mágica del bloque de memoria compartida VU (`"MAMB"` en big-endian ASCII).
pub const VU_SHM_MAGIC: u32 = 0x4D41_4D42;

/// Versión del layout binario `#[repr(C)]` del bloque de memoria compartida VU.
pub const VU_SHM_VERSION: u32 = 1;

/// Cantidad máxima de canales simultáneos expuestos en el bloque VU lock-free.
pub const VU_MAX_CHANNELS: usize = 32;

/// Nombre del Mutex Win32 de instancia única para `mamba-daemon`.
pub const SINGLE_INSTANCE_MUTEX_NAME: &str = r"Local\MambaDaemonSingleInstance";

/// Nombre del archivo de bloqueo e información de sesión del daemon.
pub const LOCK_FILE_NAME: &str = "mamba.lock";

/// Versión vigente del esquema de `config.toml`.
pub const CONFIG_SCHEMA_VERSION: u32 = 1;

/// Nombre del archivo de configuración principal.
pub const CONFIG_FILE_NAME: &str = "config.toml";

/// Nombre del archivo de base de datos SQLite en modo WAL.
pub const DB_FILE_NAME: &str = "mamba.db";

/// Variable de entorno opcional para sobrescribir la carpeta de datos de Mamba.
pub const ENV_MAMBA_DATA_DIR: &str = "MAMBA_DATA_DIR";

/// Nombre de la carpeta local utilizada en modo portable junto al ejecutable.
pub const PORTABLE_DATA_DIR_NAME: &str = "portable_data";

/// Archivo marcador opcional que activa explícitamente el modo portable.
pub const PORTABLE_MARKER_FILE_NAME: &str = "mamba.portable";

/// Nombre del directorio de la aplicación dentro de `%LOCALAPPDATA%`.
pub const APP_DIR_NAME: &str = "Mamba";

/// Presupuesto máximo de RAM del daemon en reposo (MB).
pub const BUDGET_IDLE_RAM_MB: f64 = 15.0;

/// Presupuesto máximo de CPU del daemon en reposo (%).
pub const BUDGET_IDLE_CPU_PCT: f64 = 0.1;

/// Presupuesto máximo de RAM en modo Instant Replay con ring en disco (MB).
pub const BUDGET_REPLAY_DISK_RAM_MB: f64 = 30.0;

/// Presupuesto máximo de RAM durante grabación 1080p60 + 4 pistas + RNNoise (MB).
pub const BUDGET_RECORDING_RAM_MB: f64 = 45.0;

/// Cantidad mínima válida de pistas de audio en archivo multipista (Track 1 = Master Mix).
pub const MIN_AUDIO_TRACK: u8 = 1;

/// Cantidad máxima de pistas de audio simultáneas soportadas por Mamba.
pub const MAX_AUDIO_TRACK: u8 = 6;

/// Cantidad de unidades de 100 nanosegundos por milisegundo.
pub const HNS_PER_MILLISECOND: i64 = 10_000;

/// Cantidad de unidades de 100 nanosegundos por segundo.
pub const HNS_PER_SECOND: i64 = 10_000_000;

/// Frecuencia de muestreo estándar interna del motor de audio (Hz).
pub const AUDIO_SAMPLE_RATE_HZ: u32 = 48_000;

/// Margen de overhead de contenedor (2 %) reservado al calcular bitrate para Discord.
pub const DISCORD_CONTAINER_OVERHEAD_RATIO: f64 = 0.02;

/// Piso mínimo de bitrate de video permitido al comprimir para Discord (kbps).
pub const DISCORD_MIN_VIDEO_BITRATE_KBPS: u32 = 150;
