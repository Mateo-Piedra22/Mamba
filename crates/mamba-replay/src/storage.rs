//! Estrategias de almacenamiento para el GOP Circular Ring Buffer (**Strategy Pattern**).
//!
//! - [`RamRingStorage`]: retiene GOPs comprimidos únicamente en RAM (`0` escrituras en SSD
//!   mientras jugás, volcado instantáneo a `.mp4` en `< 100 ms`) y comparte cada segmento por
//!   `Arc` para que un plan de volcado no copie payloads completos.
//! - [`DiskRingStorage`]: escribe cada GOP cerrado como archivo rotativo `.mgop` en
//!   `%LOCALAPPDATA%\Mamba\cache\replay\` (fuera de OneDrive) conservando solo un índice
//!   diminuto en RAM (consumo de RAM del daemon `<= 30 MB` incluso con buffers de 15 min)
//!   y eliminando deterministamente cada archivo al rotar y en `Drop`.
//!   La E/S se desacopla en un hilo escritor con cola acotada, confirmaciones (*ack*) por
//!   segmento, presupuesto máximo de bytes en disco y degradación controlada ante disco lleno
//!   o cuota excedida (sin entradas fantasma ni pánicos).

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mamba_common::error::MambaError;
use mamba_common::paths::validar_fuera_de_onedrive;
use mamba_common::types::Hns;
use tracing::{debug, warn};

use crate::gop::{GopSegment, GopSegmentMeta};

/// Capacidad de la cola acotada de escritura de segmentos `.mgop` hacia el hilo de I/O.
const CAPACIDAD_COLA_ESCRITURA: usize = 16;
/// Presupuesto por defecto de bytes en disco cuando se construye un [`DiskRingStorage`] directo
/// (2 GiB). El ring buffer siempre pasa el presupuesto configurado explícitamente.
const DEFAULT_MAX_DISK_BYTES_STORAGE: u64 = 2 * 1024 * 1024 * 1024;
/// Tiempo máximo de espera de una confirmación de escritura en un plan de volcado.
const ESPERA_ESCRITURA_MAX: Duration = Duration::from_secs(10);

/// Valida que `session_prefix` sólo use caracteres seguros `[A-Za-z0-9_-]` y longitud acotada,
/// impidiendo separadores o `..` que escapen de `cache_dir`.
pub fn validar_session_prefix(prefijo: &str) -> Result<(), MambaError> {
    if prefijo.is_empty()
        || prefijo.len() > 64
        || !prefijo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(MambaError::Validacion {
            campo: "replay.session_prefix".to_owned(),
            detalle: "el prefijo de sesión de Replay sólo admite [A-Za-z0-9_-] (1..=64 caracteres)"
                .to_owned(),
        });
    }
    Ok(())
}

/// Clasificación tipada de incidentes de escritura del Disk Ring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IncidenteEscritura {
    /// El volumen reportó disco lleno (`ERROR_DISK_FULL` / `ERROR_HANDLE_DISK_FULL`).
    DiscoLleno,
    /// El segmento no entra en el presupuesto máximo configurado de bytes en disco.
    CuotaExcedida {
        /// Bytes que se necesitaban reservar incluyendo el segmento nuevo.
        requerido: u64,
        /// Presupuesto máximo configurado para el Disk Ring.
        presupuesto: u64,
    },
    /// Otro error de E/S al crear, escribir, sincronizar o publicar el `.mgop`.
    Io {
        /// Detalle legible en español del fallo.
        detalle: String,
    },
}

/// Estado de salud observable del almacenamiento para alertas y degradación controlada.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SaludAlmacenamiento {
    /// Cantidad acumulada de escrituras o reservas rechazadas por incidentes.
    pub escrituras_fallidas: u64,
    /// Cantidad acumulada de segmentos rechazados por exceder la cuota de disco.
    pub rechazos_por_cuota: u64,
    /// Cantidad acumulada de GOPs evictados internamente para respetar el presupuesto.
    pub evicciones_por_presupuesto: u64,
    /// `true` cuando el almacenamiento está operando degradado tras un incidente.
    pub degradado: bool,
    /// `true` cuando el último incidente vigente fue disco lleno.
    pub disco_lleno: bool,
    /// `true` cuando el último incidente vigente fue cuota excedida.
    pub cuota_excedida: bool,
    /// Último incidente observado (histórico, aunque el almacenamiento se haya recuperado).
    pub ultimo_incidente: Option<IncidenteEscritura>,
}

/// Contadores de lectura perezosa de segmentos `.mgop`, útiles para verificar que un volcado en
/// streaming no lee todo el buffer antes de tiempo.
#[derive(Debug, Default)]
pub struct ContadoresLecturaGop {
    gops_leidos: AtomicU64,
    bytes_leidos: AtomicU64,
}

impl ContadoresLecturaGop {
    /// Devuelve la cantidad de intentos de lectura de `.mgop` registrados.
    #[must_use]
    pub fn gops_leidos(&self) -> u64 {
        self.gops_leidos.load(Ordering::Relaxed)
    }

    /// Devuelve la cantidad de bytes de `.mgop` leídos efectivamente.
    #[must_use]
    pub fn bytes_leidos(&self) -> u64 {
        self.bytes_leidos.load(Ordering::Relaxed)
    }

    /// Reinicia ambos contadores a cero.
    pub fn reiniciar(&self) {
        self.gops_leidos.store(0, Ordering::Relaxed);
        self.bytes_leidos.store(0, Ordering::Relaxed);
    }

    fn registrar_intento(&self) {
        self.gops_leidos.fetch_add(1, Ordering::Relaxed);
    }

    fn registrar_bytes(&self, bytes: usize) {
        let bytes = u64::try_from(bytes).unwrap_or(u64::MAX);
        self.bytes_leidos.fetch_add(bytes, Ordering::Relaxed);
    }
}

/// Confirmación compartida de la escritura de un segmento `.mgop` hacia el hilo escritor.
///
/// Un plan de volcado puede conservar el `Arc<EsperaEscritura>` y esperar la confirmación en un
/// hilo dedicado sin bloquear el hilo de captura ni retener el lock del [`ReplayRingBuffer`].
#[derive(Default)]
pub struct EsperaEscritura {
    resultado: Mutex<Option<Result<(), IncidenteEscritura>>>,
    condicion: Condvar,
}

impl std::fmt::Debug for EsperaEscritura {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EsperaEscritura").finish_non_exhaustive()
    }
}

impl EsperaEscritura {
    fn publicar(&self, resultado: Result<(), IncidenteEscritura>) {
        if let Ok(mut guardia) = self.resultado.lock() {
            *guardia = Some(resultado);
            self.condicion.notify_all();
        }
    }

    /// Espera a que el hilo escritor confirme el `.mgop` (éxito o incidente tipado).
    ///
    /// Devuelve `Ok` si la escritura se publicó correctamente, o un error de Replay con el
    /// incidente o el tiempo de espera agotado. Nunca entra en pánico ante locks envenenados.
    pub fn esperar(&self) -> Result<(), MambaError> {
        let mut guardia = self.resultado.lock().map_err(|_| MambaError::Replay {
            detalle: "el estado de confirmación de escritura de Replay quedó envenenado".to_owned(),
        })?;
        let limite = Instant::now() + ESPERA_ESCRITURA_MAX;
        loop {
            if let Some(resultado) = guardia.as_ref() {
                let copia = resultado.clone();
                return copia.map_err(|incidente| MambaError::Replay {
                    detalle: format!("escritura .mgop no confirmada: {incidente:?}"),
                });
            }
            let restante = limite.saturating_duration_since(Instant::now());
            if restante.is_zero() {
                return Err(MambaError::Replay {
                    detalle:
                        "tiempo de espera agotado aguardando la escritura de un segmento .mgop"
                            .to_owned(),
                });
            }
            let (nuevo, _) = self
                .condicion
                .wait_timeout(guardia, restante)
                .map_err(|_| MambaError::Replay {
                    detalle: "el estado de confirmación de escritura de Replay quedó envenenado"
                        .to_owned(),
                })?;
            guardia = nuevo;
        }
    }
}

/// Localización de un segmento GOP para un volcado en streaming sin copiar payloads completos.
#[derive(Debug, Clone)]
pub enum FuenteGop {
    /// Segmento ya residente en RAM compartido por `Arc` (cero copia profunda al planificar).
    SegmentoRam(Arc<GopSegment>),
    /// Archivo `.mgop` en disco que se leerá perezosamente recién al ejecutar el volcado.
    Archivo {
        /// Ruta absoluta del archivo `.mgop` en la carpeta de caché.
        ruta: PathBuf,
        /// Confirmación del hilo escritor para esperar el `.mgop` si aún está pendiente.
        espera: Option<Arc<EsperaEscritura>>,
        /// Contadores compartidos de lectura para diagnóstico y pruebas de pereza.
        contadores: Arc<ContadoresLecturaGop>,
    },
    /// Copia propietaria para estrategias personalizadas que no exponen una referencia estable.
    Copia(GopSegment),
}

impl FuenteGop {
    /// Carga perezosamente el segmento GOP desde su fuente, o devuelve `Ok(None)` si el archivo
    /// fue evictado, falló su escritura o está corrupto (se registra `warn` y se omite).
    pub fn cargar(&self) -> Result<Option<GopSegment>, MambaError> {
        match self {
            Self::SegmentoRam(segmento) => Ok(Some((**segmento).clone())),
            Self::Archivo {
                ruta,
                espera,
                contadores,
            } => {
                if let Some(espera) = espera
                    && let Err(err) = espera.esperar()
                {
                    warn!(
                        ruta = %ruta.display(),
                        error = %err,
                        "El segmento .mgop no tuvo confirmación de escritura; se omite del volcado"
                    );
                    return Ok(None);
                }
                Ok(leer_gop_de_archivo(ruta, contadores))
            }
            Self::Copia(segmento) => Ok(Some(segmento.clone())),
        }
    }
}

/// Puerto / estrategia de almacenamiento de segmentos GOP del buffer circular.
pub trait ReplayRingStorage: Send {
    /// Inserta un nuevo segmento GOP al final del ring buffer.
    fn push_gop(&mut self, gop: &GopSegment) -> Result<(), MambaError>;

    /// Expulsa y libera el segmento GOP más antiguo (evicción circular sin fugas).
    fn pop_oldest(&mut self) -> Result<Option<GopSegmentMeta>, MambaError>;

    /// Cantidad de GOPs cerrados actualmente en almacenamiento.
    fn len(&self) -> usize;

    /// Indica si no hay segmentos GOP almacenados.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Metadatos del GOP más antiguo sin cargarlo desde disco.
    fn oldest_meta(&self) -> Option<GopSegmentMeta>;

    /// Metadatos del GOP más reciente sin cargarlo desde disco.
    fn newest_meta(&self) -> Option<GopSegmentMeta>;

    /// Duración total acumulada de todos los segmentos cerrados en [`Hns`].
    fn total_duration_hns(&self) -> Hns;

    /// Huella actual en RAM de este almacenamiento en bytes.
    fn ram_bytes(&self) -> usize;

    /// Espacio actualmente ocupado en disco en bytes (`0` para `RamRingStorage`).
    fn disk_bytes(&self) -> u64;

    /// Cantidad total de escrituras a disco efectuadas (`0` garantizado para `RamRingStorage`).
    fn disk_writes_count(&self) -> u64;

    /// Garantiza que todas las escrituras pendientes del almacenamiento finalizaron.
    fn flush(&self) -> Result<(), MambaError> {
        Ok(())
    }

    /// Synchroniza el estado interno de salud sin bloquear (por ejemplo, drena acks del hilo
    /// escritor). Por defecto no hace nada.
    fn sincronizar_estado(&mut self) {}

    /// Devuelve el estado de salud actual del almacenamiento (contadores, degradación).
    fn salud(&self) -> SaludAlmacenamiento {
        SaludAlmacenamiento::default()
    }

    /// Lista los metadatos de los GOPs cerrados junto a una estimación conservadora de su huella
    /// en RAM, sin leer payloads del disco. Las estrategias personalizadas deberían sobreescribir
    /// este método para mantener la pereza del volcado.
    fn metas_gop(&self) -> Vec<(GopSegmentMeta, usize)> {
        match self.read_all_gops() {
            Ok(gops) => gops
                .into_iter()
                .map(|gop| {
                    let bytes = gop.ram_bytes();
                    (gop.meta, bytes)
                })
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Devuelve la fuente perezosa de un segmento identificado por sus metadatos. Las estrategias
    /// personalizadas pueden sobreescribirla; por defecto se copia el segmento cargado.
    fn fuente_gop(&self, meta: &GopSegmentMeta) -> Result<FuenteGop, MambaError> {
        let gops = self.read_all_gops()?;
        let encontrado = gops
            .into_iter()
            .find(|gop| gop.meta.sequence == meta.sequence)
            .ok_or_else(|| MambaError::Replay {
                detalle: format!(
                    "no se encontró el segmento GOP {} en el almacenamiento de Replay",
                    meta.sequence
                ),
            })?;
        Ok(FuenteGop::Copia(encontrado))
    }

    /// Recorre en streaming los GOPs cuyo rango alcanza o supera `min_start_pts`, sin obligar a
    /// materializar todos los segmentos a la vez.
    fn for_each_gop_since(
        &self,
        min_start_pts: Hns,
        visit: &mut dyn FnMut(GopSegment) -> Result<(), MambaError>,
    ) -> Result<(), MambaError> {
        for gop in self.read_gops_since(min_start_pts)? {
            visit(gop)?;
        }
        Ok(())
    }

    /// Lee todos los GOPs cuyo rango alcanza o supera `min_start_pts`, en orden cronológico.
    fn read_gops_since(&self, min_start_pts: Hns) -> Result<Vec<GopSegment>, MambaError>;

    /// Lee todos los segmentos GOP almacenados en orden cronológico.
    fn read_all_gops(&self) -> Result<Vec<GopSegment>, MambaError>;

    /// Vacía completamente el almacenamiento y libera memoria/archivos temporales.
    fn clear(&mut self) -> Result<(), MambaError>;
}

/// Estrategia RAM Ring: **cero escrituras a SSD** y volcado `< 100 ms`.
#[derive(Debug, Default)]
pub struct RamRingStorage {
    segments: VecDeque<Arc<GopSegment>>,
    total_duration_hns: i64,
    ram_bytes: usize,
}

impl RamRingStorage {
    /// Crea un almacenamiento circular en memoria RAM vacío.
    #[must_use]
    pub fn nuevo() -> Self {
        Self::default()
    }

    /// Inserta un segmento ya propio sin clonar su payload (usado al degradar un Disk Ring a RAM).
    pub(crate) fn insertar_gop_propio(&mut self, gop: GopSegment) -> Result<(), MambaError> {
        if gop.video.is_empty() || !gop.video[0].is_keyframe {
            return Err(MambaError::Replay {
                detalle: "no se puede insertar en RAM un GOP sin Keyframe IDR inicial".to_owned(),
            });
        }
        let bytes = gop.ram_bytes();
        self.total_duration_hns = self
            .total_duration_hns
            .saturating_add(gop.meta.duration_hns.raw().max(0));
        self.ram_bytes = self.ram_bytes.saturating_add(bytes);
        self.segments.push_back(Arc::new(gop));
        Ok(())
    }
}

impl ReplayRingStorage for RamRingStorage {
    fn push_gop(&mut self, gop: &GopSegment) -> Result<(), MambaError> {
        let bytes = gop.ram_bytes();
        self.total_duration_hns = self
            .total_duration_hns
            .saturating_add(gop.meta.duration_hns.raw().max(0));
        self.ram_bytes = self.ram_bytes.saturating_add(bytes);
        self.segments.push_back(Arc::new(gop.clone()));
        Ok(())
    }

    fn pop_oldest(&mut self) -> Result<Option<GopSegmentMeta>, MambaError> {
        let Some(removed) = self.segments.pop_front() else {
            return Ok(None);
        };
        let bytes = removed.ram_bytes();
        self.total_duration_hns = self
            .total_duration_hns
            .saturating_sub(removed.meta.duration_hns.raw().max(0));
        self.ram_bytes = self.ram_bytes.saturating_sub(bytes);
        Ok(Some(removed.meta.clone()))
    }

    fn len(&self) -> usize {
        self.segments.len()
    }

    fn oldest_meta(&self) -> Option<GopSegmentMeta> {
        self.segments.front().map(|segmento| segmento.meta.clone())
    }

    fn newest_meta(&self) -> Option<GopSegmentMeta> {
        self.segments.back().map(|segmento| segmento.meta.clone())
    }

    fn total_duration_hns(&self) -> Hns {
        Hns(self.total_duration_hns)
    }

    fn ram_bytes(&self) -> usize {
        self.ram_bytes
    }

    fn disk_bytes(&self) -> u64 {
        0
    }

    fn disk_writes_count(&self) -> u64 {
        0
    }

    fn metas_gop(&self) -> Vec<(GopSegmentMeta, usize)> {
        self.segments
            .iter()
            .map(|segmento| (segmento.meta.clone(), segmento.ram_bytes()))
            .collect()
    }

    fn fuente_gop(&self, meta: &GopSegmentMeta) -> Result<FuenteGop, MambaError> {
        let segmento = self
            .segments
            .iter()
            .find(|segmento| segmento.meta.sequence == meta.sequence)
            .ok_or_else(|| MambaError::Replay {
                detalle: format!(
                    "no se encontró el segmento GOP {} en RamRingStorage",
                    meta.sequence
                ),
            })?;
        Ok(FuenteGop::SegmentoRam(Arc::clone(segmento)))
    }

    fn for_each_gop_since(
        &self,
        min_start_pts: Hns,
        visit: &mut dyn FnMut(GopSegment) -> Result<(), MambaError>,
    ) -> Result<(), MambaError> {
        for segmento in &self.segments {
            if segmento.meta.end_pts >= min_start_pts {
                visit((**segmento).clone())?;
            }
        }
        Ok(())
    }

    fn read_gops_since(&self, min_start_pts: Hns) -> Result<Vec<GopSegment>, MambaError> {
        let mut out = Vec::with_capacity(self.segments.len());
        for segmento in &self.segments {
            if segmento.meta.end_pts >= min_start_pts {
                out.push((**segmento).clone());
            }
        }
        Ok(out)
    }

    fn read_all_gops(&self) -> Result<Vec<GopSegment>, MambaError> {
        Ok(self
            .segments
            .iter()
            .map(|segmento| (**segmento).clone())
            .collect())
    }

    fn clear(&mut self) -> Result<(), MambaError> {
        self.segments.clear();
        self.segments.shrink_to_fit();
        self.total_duration_hns = 0;
        self.ram_bytes = 0;
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct DiskGopEntry {
    meta: GopSegmentMeta,
    file_path: PathBuf,
    file_bytes: u64,
    espera: Arc<EsperaEscritura>,
}

#[derive(Debug, Default)]
struct EstadoDisk {
    entries: VecDeque<DiskGopEntry>,
    total_duration_hns: i64,
    disk_bytes: u64,
    disk_writes: u64,
    escrituras_fallidas: u64,
    rechazos_por_cuota: u64,
    evicciones_por_cuota: u64,
    degradado: bool,
    ultimo_incidente: Option<IncidenteEscritura>,
}

enum WriteCmd {
    Escribir {
        secuencia: u64,
        tmp: PathBuf,
        final_path: PathBuf,
        bytes: Vec<u8>,
        espera: Arc<EsperaEscritura>,
    },
    Barrier(SyncSender<()>),
    Terminar,
}

#[derive(Debug)]
struct AckEscritura {
    secuencia: u64,
    incidente: Option<IncidenteEscritura>,
}

/// Estrategia Hybrid Disk Ring: escribe segmentos rotativos `.mgop` en carpeta caché local
/// (`%LOCALAPPDATA%\Mamba\cache\replay\`), manteniendo la RAM del índice por debajo de ~64 KB.
///
/// La serialización y publicación atómica de cada `.mgop` se delega a un hilo escritor con
/// cola acotada (`sync_channel`), evitando bloqueos de disco en el hilo que empuja paquetes.
/// Cada escritura recibe confirmación (*ack*) para evitar entradas fantasma, y el estado de salud
/// (`SaludAlmacenamiento`) expone contadores e incidentes tipados ante disco lleno o cuota.
#[derive(Debug)]
pub struct DiskRingStorage {
    cache_dir: PathBuf,
    session_prefix: String,
    estado: RefCell<EstadoDisk>,
    writer_tx: Option<SyncSender<WriteCmd>>,
    writer_thread: Option<JoinHandle<()>>,
    ack_rx: Receiver<AckEscritura>,
    contador_tmp: u64,
    max_disk_bytes: u64,
    contadores_lectura: Arc<ContadoresLecturaGop>,
    #[cfg(test)]
    simulador_disco_lleno: Arc<AtomicBool>,
}

impl DiskRingStorage {
    /// Inicializa un almacenamiento rotativo en `cache_dir` (rechaza rutas dentro de OneDrive y
    /// prefijos de sesión inseguros) con el presupuesto por defecto de 2 GiB. Limpia
    /// `.mgop`/`.tmp` huérfanos de sesiones previas de Mamba.
    pub fn nuevo(
        cache_dir: PathBuf,
        session_prefix: impl Into<String>,
    ) -> Result<Self, MambaError> {
        Self::nuevo_con_presupuesto(cache_dir, session_prefix, DEFAULT_MAX_DISK_BYTES_STORAGE)
    }

    /// Inicializa un almacenamiento rotativo con un presupuesto máximo explícito de bytes en disco.
    pub fn nuevo_con_presupuesto(
        cache_dir: PathBuf,
        session_prefix: impl Into<String>,
        max_disk_bytes: u64,
    ) -> Result<Self, MambaError> {
        if max_disk_bytes == 0 {
            return Err(MambaError::Validacion {
                campo: "replay.max_disk_bytes".to_owned(),
                detalle: "el presupuesto de disco del Replay debe ser mayor a cero".to_owned(),
            });
        }
        validar_fuera_de_onedrive(&cache_dir, &[])?;
        let prefix = session_prefix.into();
        validar_session_prefix(&prefix)?;
        std::fs::create_dir_all(&cache_dir).map_err(|source| MambaError::Io {
            contexto: format!(
                "crear carpeta de caché de Replay en disco {}",
                cache_dir.display()
            ),
            source,
        })?;

        limpiar_huerfanos_en_directorio(&cache_dir);

        let (tx, rx) = mpsc::sync_channel::<WriteCmd>(CAPACIDAD_COLA_ESCRITURA);
        let (ack_tx, ack_rx) = mpsc::channel::<AckEscritura>();
        let simulador_disco_lleno = Arc::new(AtomicBool::new(false));
        let simulador_hilo = Arc::clone(&simulador_disco_lleno);
        let writer_thread = thread::Builder::new()
            .name("mamba-replay-io".to_owned())
            .spawn(move || bucle_escritor(rx, ack_tx, simulador_hilo))
            .map_err(|source| MambaError::Io {
                contexto: "lanzar hilo de escritura de segmentos Replay".to_owned(),
                source,
            })?;

        Ok(Self {
            cache_dir,
            session_prefix: prefix,
            estado: RefCell::new(EstadoDisk::default()),
            writer_tx: Some(tx),
            writer_thread: Some(writer_thread),
            ack_rx,
            contador_tmp: 0,
            max_disk_bytes,
            contadores_lectura: Arc::new(ContadoresLecturaGop::default()),
            #[cfg(test)]
            simulador_disco_lleno,
        })
    }

    /// Carpeta de disco utilizada para almacenar los segmentos rotativos.
    #[must_use]
    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    /// Contadores compartidos de lecturas perezosas de `.mgop` (diagnóstico y tests).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn contadores_lectura(&self) -> Arc<ContadoresLecturaGop> {
        Arc::clone(&self.contadores_lectura)
    }

    /// Control del simulador de disco lleno para pruebas deterministas sin depender del volumen.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn simulador_disco_lleno(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.simulador_disco_lleno)
    }

    /// Presupuesto máximo de bytes en disco configurado para este almacenamiento.
    #[must_use]
    pub fn max_disk_bytes(&self) -> u64 {
        self.max_disk_bytes
    }

    fn path_para_secuencia(&self, seq: u64) -> PathBuf {
        self.cache_dir
            .join(format!("{}_gop_{seq:010}.mgop", self.session_prefix))
    }

    fn path_temporal(&mut self, final_path: &Path) -> PathBuf {
        self.contador_tmp = self.contador_tmp.saturating_add(1);
        let mut os = final_path.as_os_str().to_os_string();
        os.push(format!(".{}.tmp", self.contador_tmp));
        PathBuf::from(os)
    }

    fn esperar_escrituras(&self) -> Result<(), MambaError> {
        let Some(tx) = &self.writer_tx else {
            return Ok(());
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(WriteCmd::Barrier(reply_tx))
            .map_err(|_| MambaError::Replay {
                detalle: "el hilo de escritura de Replay terminó inesperadamente".to_owned(),
            })?;
        reply_rx.recv().map_err(|_| MambaError::Replay {
            detalle: "el hilo de escritura de Replay no respondió al barrier".to_owned(),
        })?;
        self.drenar_resultados();
        Ok(())
    }

    fn registrar_incidente(&self, incidente: IncidenteEscritura) {
        let mut estado = self.estado.borrow_mut();
        estado.escrituras_fallidas = estado.escrituras_fallidas.saturating_add(1);
        if matches!(incidente, IncidenteEscritura::CuotaExcedida { .. }) {
            estado.rechazos_por_cuota = estado.rechazos_por_cuota.saturating_add(1);
        }
        estado.degradado = true;
        estado.ultimo_incidente = Some(incidente);
    }

    fn drenar_resultados(&self) {
        loop {
            match self.ack_rx.try_recv() {
                Ok(ack) => {
                    let mut estado = self.estado.borrow_mut();
                    if let Some(incidente) = ack.incidente {
                        if let Some(posicion) = estado
                            .entries
                            .iter()
                            .position(|entry| entry.meta.sequence == ack.secuencia)
                            && let Some(entry) = estado.entries.remove(posicion)
                        {
                            estado.total_duration_hns = estado
                                .total_duration_hns
                                .saturating_sub(entry.meta.duration_hns.raw().max(0));
                            estado.disk_bytes = estado.disk_bytes.saturating_sub(entry.file_bytes);
                        }
                        estado.escrituras_fallidas = estado.escrituras_fallidas.saturating_add(1);
                        if matches!(incidente, IncidenteEscritura::CuotaExcedida { .. }) {
                            estado.rechazos_por_cuota = estado.rechazos_por_cuota.saturating_add(1);
                        }
                        estado.degradado = true;
                        estado.ultimo_incidente = Some(incidente);
                    } else {
                        estado.disk_writes = estado.disk_writes.saturating_add(1);
                        estado.degradado = false;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
    }

    fn asegurar_presupuesto(&mut self, file_bytes: u64) -> Result<(), MambaError> {
        loop {
            let usado = self.estado.borrow().disk_bytes;
            let requerido = usado.saturating_add(file_bytes);
            if requerido <= self.max_disk_bytes {
                return Ok(());
            }
            match self.pop_oldest()? {
                Some(_) => {
                    let mut estado = self.estado.borrow_mut();
                    estado.evicciones_por_cuota = estado.evicciones_por_cuota.saturating_add(1);
                }
                None => {
                    let usado = self.estado.borrow().disk_bytes;
                    let requerido = usado.saturating_add(file_bytes);
                    if requerido <= self.max_disk_bytes {
                        return Ok(());
                    }
                    self.registrar_incidente(IncidenteEscritura::CuotaExcedida {
                        requerido,
                        presupuesto: self.max_disk_bytes,
                    });
                    return Err(MambaError::Replay {
                        detalle: format!(
                            "el segmento GOP de {file_bytes} bytes excede el presupuesto de disco configurado de {} bytes",
                            self.max_disk_bytes
                        ),
                    });
                }
            }
        }
    }
}

impl ReplayRingStorage for DiskRingStorage {
    fn push_gop(&mut self, gop: &GopSegment) -> Result<(), MambaError> {
        self.drenar_resultados();
        let encoded = gop.to_bytes()?;
        let file_bytes = u64::try_from(encoded.len()).unwrap_or(u64::MAX);
        self.asegurar_presupuesto(file_bytes)?;
        let final_path = self.path_para_secuencia(gop.meta.sequence);
        let tmp = self.path_temporal(&final_path);
        let espera = Arc::new(EsperaEscritura::default());
        let Some(tx) = &self.writer_tx else {
            return Err(MambaError::Replay {
                detalle: "el almacenamiento de disco ya fue cerrado".to_owned(),
            });
        };
        let envio = tx.send(WriteCmd::Escribir {
            secuencia: gop.meta.sequence,
            tmp,
            final_path: final_path.clone(),
            bytes: encoded,
            espera: Arc::clone(&espera),
        });
        if envio.is_err() {
            self.registrar_incidente(IncidenteEscritura::Io {
                detalle: "el hilo de escritura de Replay terminó inesperadamente".to_owned(),
            });
            return Err(MambaError::Replay {
                detalle: "el hilo de escritura de Replay terminó inesperadamente".to_owned(),
            });
        }

        let mut estado = self.estado.borrow_mut();
        estado.total_duration_hns = estado
            .total_duration_hns
            .saturating_add(gop.meta.duration_hns.raw().max(0));
        estado.disk_bytes = estado.disk_bytes.saturating_add(file_bytes);
        estado.entries.push_back(DiskGopEntry {
            meta: gop.meta.clone(),
            file_path: final_path,
            file_bytes,
            espera,
        });
        Ok(())
    }

    fn pop_oldest(&mut self) -> Result<Option<GopSegmentMeta>, MambaError> {
        // Los segmentos se escriben de forma asíncrona: esperamos el barrier antes de borrar
        // para no competir con el hilo escritor sobre el mismo archivo.
        if let Err(err) = self.esperar_escrituras() {
            warn!(error = %err, "No se pudo sincronizar el hilo de escritura antes de evictar un GOP");
        }
        let Some(front) = ({
            let estado = self.estado.borrow();
            estado.entries.front().cloned()
        }) else {
            return Ok(None);
        };
        let path = front.file_path.clone();
        if path.exists()
            && let Err(err) = std::fs::remove_file(&path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            // No descartamos la entrada si el borrado falló: se reintentará en la próxima evicción.
            warn!(
                ruta = %path.display(),
                error = %err,
                "No se pudo eliminar segmento GOP rotado del disco; se reintentará"
            );
            return Ok(None);
        }
        let mut estado = self.estado.borrow_mut();
        let Some(entry) = estado.entries.pop_front() else {
            return Ok(None);
        };
        if entry.meta.sequence != front.meta.sequence {
            estado.entries.push_front(entry);
            return Ok(None);
        }
        estado.total_duration_hns = estado
            .total_duration_hns
            .saturating_sub(entry.meta.duration_hns.raw().max(0));
        estado.disk_bytes = estado.disk_bytes.saturating_sub(entry.file_bytes);
        Ok(Some(entry.meta))
    }

    fn len(&self) -> usize {
        self.estado.borrow().entries.len()
    }

    fn oldest_meta(&self) -> Option<GopSegmentMeta> {
        self.estado
            .borrow()
            .entries
            .front()
            .map(|entry| entry.meta.clone())
    }

    fn newest_meta(&self) -> Option<GopSegmentMeta> {
        self.estado
            .borrow()
            .entries
            .back()
            .map(|entry| entry.meta.clone())
    }

    fn total_duration_hns(&self) -> Hns {
        Hns(self.estado.borrow().total_duration_hns)
    }

    fn ram_bytes(&self) -> usize {
        self.estado
            .borrow()
            .entries
            .len()
            .saturating_mul(core::mem::size_of::<DiskGopEntry>() + 96)
    }

    fn disk_bytes(&self) -> u64 {
        self.estado.borrow().disk_bytes
    }

    fn disk_writes_count(&self) -> u64 {
        self.estado.borrow().disk_writes
    }

    fn flush(&self) -> Result<(), MambaError> {
        self.esperar_escrituras()
    }

    fn sincronizar_estado(&mut self) {
        self.drenar_resultados();
    }

    fn salud(&self) -> SaludAlmacenamiento {
        self.drenar_resultados();
        let estado = self.estado.borrow();
        let degradado = estado.degradado;
        SaludAlmacenamiento {
            escrituras_fallidas: estado.escrituras_fallidas,
            rechazos_por_cuota: estado.rechazos_por_cuota,
            evicciones_por_presupuesto: estado.evicciones_por_cuota,
            degradado,
            disco_lleno: degradado
                && matches!(
                    estado.ultimo_incidente,
                    Some(IncidenteEscritura::DiscoLleno)
                ),
            cuota_excedida: degradado
                && matches!(
                    estado.ultimo_incidente,
                    Some(IncidenteEscritura::CuotaExcedida { .. })
                ),
            ultimo_incidente: estado.ultimo_incidente.clone(),
        }
    }

    fn metas_gop(&self) -> Vec<(GopSegmentMeta, usize)> {
        let estado = self.estado.borrow();
        estado
            .entries
            .iter()
            .map(|entry| {
                (
                    entry.meta.clone(),
                    entry.meta.ram_bytes_estimado(entry.file_bytes),
                )
            })
            .collect()
    }

    fn fuente_gop(&self, meta: &GopSegmentMeta) -> Result<FuenteGop, MambaError> {
        let estado = self.estado.borrow();
        let entry = estado
            .entries
            .iter()
            .find(|entry| entry.meta.sequence == meta.sequence)
            .ok_or_else(|| MambaError::Replay {
                detalle: format!(
                    "no se encontró el segmento GOP {} en el Disk Ring",
                    meta.sequence
                ),
            })?;
        Ok(FuenteGop::Archivo {
            ruta: entry.file_path.clone(),
            espera: Some(Arc::clone(&entry.espera)),
            contadores: Arc::clone(&self.contadores_lectura),
        })
    }

    fn for_each_gop_since(
        &self,
        min_start_pts: Hns,
        visit: &mut dyn FnMut(GopSegment) -> Result<(), MambaError>,
    ) -> Result<(), MambaError> {
        self.esperar_escrituras()?;
        let rutas: Vec<PathBuf> = {
            let estado = self.estado.borrow();
            estado
                .entries
                .iter()
                .filter(|entry| entry.meta.end_pts >= min_start_pts)
                .map(|entry| entry.file_path.clone())
                .collect()
        };
        for ruta in rutas {
            if let Some(gop) = leer_gop_de_archivo(&ruta, &self.contadores_lectura) {
                visit(gop)?;
            }
        }
        Ok(())
    }

    fn read_gops_since(&self, min_start_pts: Hns) -> Result<Vec<GopSegment>, MambaError> {
        let mut out = Vec::new();
        self.for_each_gop_since(min_start_pts, &mut |gop| {
            out.push(gop);
            Ok(())
        })?;
        Ok(out)
    }

    fn read_all_gops(&self) -> Result<Vec<GopSegment>, MambaError> {
        self.read_gops_since(Hns(i64::MIN))
    }

    fn clear(&mut self) -> Result<(), MambaError> {
        let mut primer_error: Option<MambaError> = None;
        if let Err(err) = self.esperar_escrituras() {
            warn!(error = %err, "Barrier falló al vaciar DiskRingStorage");
        }
        let entries: Vec<DiskGopEntry> = {
            let mut estado = self.estado.borrow_mut();
            let entries = estado.entries.drain(..).collect();
            estado.total_duration_hns = 0;
            estado.disk_bytes = 0;
            entries
        };
        for entry in entries {
            if entry.file_path.exists()
                && let Err(err) = std::fs::remove_file(&entry.file_path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                warn!(
                    ruta = %entry.file_path.display(),
                    error = %err,
                    "No se pudo eliminar segmento GOP durante clear()"
                );
                if primer_error.is_none() {
                    primer_error = Some(MambaError::Io {
                        contexto: format!("eliminar segmento GOP {}", entry.file_path.display()),
                        source: err,
                    });
                }
            }
        }
        // Eliminamos temporales `.tmp` de esta sesión que hayan quedado de escrituras fallidas.
        if let Ok(lectura) = std::fs::read_dir(&self.cache_dir) {
            let prefijo_tmp = format!("{}_gop_", self.session_prefix);
            for entry in lectura.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if name.starts_with(&prefijo_tmp)
                    && name.ends_with(".tmp")
                    && let Err(err) = std::fs::remove_file(&path)
                    && err.kind() != std::io::ErrorKind::NotFound
                {
                    warn!(
                        ruta = %path.display(),
                        error = %err,
                        "No se pudo eliminar temporal .tmp durante clear()"
                    );
                }
            }
        }
        if let Some(err) = primer_error {
            return Err(err);
        }
        Ok(())
    }
}

impl Drop for DiskRingStorage {
    fn drop(&mut self) {
        if let Err(err) = self.clear() {
            warn!(
                error = %err,
                "Error limpiando archivos temporales de DiskRingStorage en Drop"
            );
        }
        if let Some(tx) = self.writer_tx.take()
            && let Err(err) = tx.send(WriteCmd::Terminar)
        {
            warn!(error = %err, "No se pudo detener el hilo escritor de Replay");
        }
        if let Some(handle) = self.writer_thread.take()
            && let Err(panic) = handle.join()
        {
            warn!(error = ?panic, "El hilo escritor de Replay terminó con pánico");
        }
    }
}

fn bucle_escritor(
    rx: Receiver<WriteCmd>,
    ack_tx: mpsc::Sender<AckEscritura>,
    simulador_disco_lleno: Arc<AtomicBool>,
) {
    while let Ok(cmd) = rx.recv() {
        match cmd {
            WriteCmd::Escribir {
                secuencia,
                tmp,
                final_path,
                bytes,
                espera,
            } => {
                let resultado = if simulador_disco_lleno.load(Ordering::Relaxed) {
                    Err(IncidenteEscritura::DiscoLleno)
                } else {
                    escribir_segmento_atomico(&tmp, &final_path, &bytes)
                };
                if let Err(err) = &resultado {
                    warn!(
                        ruta = %final_path.display(),
                        incidente = ?err,
                        "No se pudo escribir segmento GOP de Replay en disco"
                    );
                }
                espera.publicar(resultado.clone());
                let incidente = resultado.err();
                if ack_tx
                    .send(AckEscritura {
                        secuencia,
                        incidente,
                    })
                    .is_err()
                {
                    debug!(
                        "El receptor de confirmaciones del Disk Ring de Replay ya no está activo"
                    );
                }
            }
            WriteCmd::Barrier(reply) => {
                if let Err(err) = reply.send(()) {
                    debug!(error = %err, "Receptor del barrier de Replay ya no está activo");
                }
            }
            WriteCmd::Terminar => break,
        }
    }
}

fn escribir_segmento_atomico(
    tmp: &Path,
    final_path: &Path,
    bytes: &[u8],
) -> Result<(), IncidenteEscritura> {
    let resultado = escribir_sin_limpieza(tmp, final_path, bytes);
    if resultado.is_err() {
        match std::fs::remove_file(tmp) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                debug!(
                    ruta = %tmp.display(),
                    error = %err,
                    "No se pudo limpiar temporal .tmp de Replay tras fallo de escritura"
                );
            }
        }
    }
    resultado
}

fn escribir_sin_limpieza(
    tmp: &Path,
    final_path: &Path,
    bytes: &[u8],
) -> Result<(), IncidenteEscritura> {
    let mut archivo = File::create(tmp).map_err(|source| {
        clasificar_io(
            format!("crear segmento Replay temporal {}", tmp.display()),
            source,
        )
    })?;
    archivo.write_all(bytes).map_err(|source| {
        clasificar_io(
            format!("escribir segmento Replay temporal {}", tmp.display()),
            source,
        )
    })?;
    archivo.sync_all().map_err(|source| {
        clasificar_io(
            format!("sincronizar segmento Replay temporal {}", tmp.display()),
            source,
        )
    })?;
    drop(archivo);
    std::fs::rename(tmp, final_path).map_err(|source| {
        clasificar_io(
            format!("publicar segmento Replay {}", final_path.display()),
            source,
        )
    })
}

fn clasificar_io(contexto: String, source: std::io::Error) -> IncidenteEscritura {
    if es_error_disco_lleno(&source) {
        IncidenteEscritura::DiscoLleno
    } else {
        IncidenteEscritura::Io {
            detalle: format!("{contexto}: {source}"),
        }
    }
}

fn es_error_disco_lleno(err: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        matches!(err.raw_os_error(), Some(112 | 39))
    }
    #[cfg(not(windows))]
    {
        matches!(err.raw_os_error(), Some(28))
    }
}

fn leer_gop_de_archivo(ruta: &Path, contadores: &ContadoresLecturaGop) -> Option<GopSegment> {
    contadores.registrar_intento();
    let raw = match std::fs::read(ruta) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            warn!(
                ruta = %ruta.display(),
                error = %err,
                "No se pudo leer segmento GOP de Replay; se omite"
            );
            return None;
        }
    };
    contadores.registrar_bytes(raw.len());
    match GopSegment::from_bytes(&raw) {
        Ok(gop) => Some(gop),
        Err(err) => {
            warn!(
                ruta = %ruta.display(),
                error = %err,
                "Segmento GOP corrupto en caché de Replay; se omite"
            );
            None
        }
    }
}

fn limpiar_huerfanos_en_directorio(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // Patrón global de la caché de Replay de Mamba: `*_gop_*.mgop` y sus temporales `.tmp`.
        if name.contains("_gop_")
            && (name.ends_with(".mgop") || name.ends_with(".tmp"))
            && let Err(err) = std::fs::remove_file(&path)
        {
            debug!(
                ruta = %path.display(),
                error = %err,
                "No se pudo limpiar huérfano .mgop/.tmp al iniciar Replay"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mamba_common::config::VideoCodec;
    use mamba_common::media::EncodedVideoPacket;

    fn crear_gop(sequence: u64, payload: usize) -> Result<GopSegment, MambaError> {
        let seq_i64 = i64::try_from(sequence).unwrap_or(0);
        let pts = Hns(seq_i64.saturating_mul(10_000_000));
        let duration = Hns(10_000_000);
        let end_pts = Hns(pts.raw().saturating_add(duration.raw()));
        let priv_data = vec![0x00, 0x00, 0x00, 0x01, 0x67];
        Ok(GopSegment {
            meta: GopSegmentMeta {
                sequence,
                start_pts: pts,
                end_pts,
                duration_hns: duration,
                video_packets: 1,
                audio_packets: 0,
                payload_bytes: payload,
            },
            video_codec_private_data: Some(priv_data.clone()),
            video: vec![EncodedVideoPacket {
                pts,
                dts: pts,
                duration,
                is_keyframe: true,
                codec: VideoCodec::H264,
                data: vec![0x65; payload],
                codec_private_data: Some(priv_data),
            }],
            audio: Vec::new(),
        })
    }

    fn dir_temporal(nombre: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "mamba_replay_storage_{nombre}_{}",
            std::process::id()
        ))
    }

    fn contar_archivos(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .map(|lectura| {
                lectura
                    .flatten()
                    .filter(|entry| entry.path().is_file())
                    .count()
            })
            .unwrap_or(0)
    }

    #[test]
    fn fuente_ram_comparte_arc_sin_clonar_payload() -> Result<(), MambaError> {
        let mut storage = RamRingStorage::nuevo();
        let gop = crear_gop(1, 512)?;
        storage.push_gop(&gop)?;
        let metas = storage.metas_gop();
        assert_eq!(metas.len(), 1);
        let (meta, bytes_estimados) = metas[0].clone();
        assert_eq!(bytes_estimados, gop.ram_bytes());
        let fuente_a = storage.fuente_gop(&meta)?;
        let fuente_b = storage.fuente_gop(&meta)?;
        match (fuente_a, fuente_b) {
            (FuenteGop::SegmentoRam(a), FuenteGop::SegmentoRam(b)) => {
                assert!(
                    Arc::ptr_eq(&a, &b),
                    "el plan debe compartir el Arc sin copiar"
                );
            }
            _ => {
                return Err(MambaError::Replay {
                    detalle: "RamRingStorage debe exponer FuenteGop::SegmentoRam".to_owned(),
                });
            }
        }
        Ok(())
    }

    #[test]
    fn disco_lleno_no_deja_entrada_fantasma_y_reporta_salud() -> Result<(), MambaError> {
        let dir = dir_temporal("lleno");
        let _ = std::fs::remove_dir_all(&dir);
        let mut storage = DiskRingStorage::nuevo(dir.clone(), "disco_lleno")?;
        let simulador = storage.simulador_disco_lleno();
        simulador.store(true, Ordering::Relaxed);

        storage.push_gop(&crear_gop(1, 256)?)?;
        storage.push_gop(&crear_gop(2, 256)?)?;
        storage.flush()?;

        let salud = storage.salud();
        assert_eq!(storage.len(), 0);
        assert_eq!(storage.disk_bytes(), 0);
        assert_eq!(storage.disk_writes_count(), 0);
        assert_eq!(salud.escrituras_fallidas, 2);
        assert!(salud.degradado);
        assert!(salud.disco_lleno);
        assert!(matches!(
            salud.ultimo_incidente,
            Some(IncidenteEscritura::DiscoLleno)
        ));
        assert_eq!(contar_archivos(&dir), 0, "no deben quedar .mgop ni .tmp");

        simulador.store(false, Ordering::Relaxed);
        storage.push_gop(&crear_gop(3, 256)?)?;
        storage.flush()?;
        let salud = storage.salud();
        assert_eq!(storage.len(), 1);
        assert!(storage.disk_bytes() > 0);
        assert_eq!(storage.disk_writes_count(), 1);
        assert!(!salud.degradado);
        assert!(!salud.disco_lleno);
        assert_eq!(contar_archivos(&dir), 1);

        drop(storage);
        assert_eq!(contar_archivos(&dir), 0);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn cuota_disco_evita_gops_y_rechaza_sin_entrada_fantasma() -> Result<(), MambaError> {
        let dir = dir_temporal("cuota");
        let _ = std::fs::remove_dir_all(&dir);
        let gop = crear_gop(1, 200)?;
        let tamano = u64::try_from(gop.to_bytes()?.len()).unwrap_or(0);
        assert!(
            tamano > 10,
            "el .mgop de prueba debe tener tamaño razonable"
        );
        let presupuesto = tamano.saturating_mul(2);

        let mut storage =
            DiskRingStorage::nuevo_con_presupuesto(dir.clone(), "cuota", presupuesto)?;
        for seq in 1..=5u64 {
            storage.push_gop(&crear_gop(seq, 200)?)?;
        }
        storage.flush()?;
        let salud = storage.salud();
        assert!(storage.len() <= 2, "GOPs retenidos: {}", storage.len());
        assert!(storage.disk_bytes() <= presupuesto);
        assert!(salud.evicciones_por_presupuesto >= 3);
        assert_eq!(contar_archivos(&dir), storage.len());
        drop(storage);
        let _ = std::fs::remove_dir_all(&dir);

        // Un único segmento que excede el presupuesto se rechaza sin dejar entrada fantasma.
        let dir_rechazo = dir_temporal("cuota_rechazo");
        let _ = std::fs::remove_dir_all(&dir_rechazo);
        let presupuesto_minimo = tamano.saturating_div(2).max(1);
        let mut storage = DiskRingStorage::nuevo_con_presupuesto(
            dir_rechazo.clone(),
            "cuota_rechazo",
            presupuesto_minimo,
        )?;
        assert!(storage.push_gop(&crear_gop(7, 200)?).is_err());
        let salud = storage.salud();
        assert!(salud.cuota_excedida);
        assert!(salud.rechazos_por_cuota >= 1);
        assert_eq!(storage.len(), 0);
        assert_eq!(storage.disk_bytes(), 0);
        assert_eq!(contar_archivos(&dir_rechazo), 0);
        drop(storage);
        let _ = std::fs::remove_dir_all(&dir_rechazo);
        Ok(())
    }
}
