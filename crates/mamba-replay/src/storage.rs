//! Estrategias de almacenamiento para el GOP Circular Ring Buffer (**Strategy Pattern**).
//!
//! - [`RamRingStorage`]: retiene GOPs comprimidos únicamente en RAM (`0` escrituras en SSD
//!   mientras jugás, volcado instantáneo a `.mp4` en `< 100 ms`).
//! - [`DiskRingStorage`]: escribe cada GOP cerrado como archivo rotativo `.mgop` en
//!   `%LOCALAPPDATA%\Mamba\cache\replay\` (fuera de OneDrive) conservando solo un índice
//!   diminuto en RAM (consumo de RAM del daemon `<= 30 MB` incluso con buffers de 15 min)
//!   y eliminando deterministamente cada archivo al rotar y en `Drop`. La E/S se desacopla en
//!   un hilo escritor con cola acotada para no frenar el hilo de captura/encoding.

use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};

use mamba_common::error::MambaError;
use mamba_common::paths::validar_fuera_de_onedrive;
use mamba_common::types::Hns;
use tracing::{debug, warn};

use crate::gop::{GopSegment, GopSegmentMeta};

/// Capacidad de la cola acotada de escritura de segmentos `.mgop` hacia el hilo de I/O.
const CAPACIDAD_COLA_ESCRITURA: usize = 16;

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
    fn oldest_meta(&self) -> Option<&GopSegmentMeta>;

    /// Metadatos del GOP más reciente sin cargarlo desde disco.
    fn newest_meta(&self) -> Option<&GopSegmentMeta>;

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
    segments: VecDeque<GopSegment>,
    total_duration_hns: i64,
    ram_bytes: usize,
}

impl RamRingStorage {
    /// Crea un almacenamiento circular en memoria RAM vacío.
    #[must_use]
    pub fn nuevo() -> Self {
        Self::default()
    }
}

impl ReplayRingStorage for RamRingStorage {
    fn push_gop(&mut self, gop: &GopSegment) -> Result<(), MambaError> {
        let bytes = gop.ram_bytes();
        self.total_duration_hns = self
            .total_duration_hns
            .saturating_add(gop.meta.duration_hns.raw().max(0));
        self.ram_bytes = self.ram_bytes.saturating_add(bytes);
        self.segments.push_back(gop.clone());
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
        Ok(Some(removed.meta))
    }

    fn len(&self) -> usize {
        self.segments.len()
    }

    fn oldest_meta(&self) -> Option<&GopSegmentMeta> {
        self.segments.front().map(|s| &s.meta)
    }

    fn newest_meta(&self) -> Option<&GopSegmentMeta> {
        self.segments.back().map(|s| &s.meta)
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

    fn for_each_gop_since(
        &self,
        min_start_pts: Hns,
        visit: &mut dyn FnMut(GopSegment) -> Result<(), MambaError>,
    ) -> Result<(), MambaError> {
        for seg in &self.segments {
            if seg.meta.end_pts >= min_start_pts {
                visit(seg.clone())?;
            }
        }
        Ok(())
    }

    fn read_gops_since(&self, min_start_pts: Hns) -> Result<Vec<GopSegment>, MambaError> {
        let mut out = Vec::with_capacity(self.segments.len());
        for seg in &self.segments {
            if seg.meta.end_pts >= min_start_pts {
                out.push(seg.clone());
            }
        }
        Ok(out)
    }

    fn read_all_gops(&self) -> Result<Vec<GopSegment>, MambaError> {
        Ok(self.segments.iter().cloned().collect())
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
}

enum WriteCmd {
    Escribir {
        tmp: PathBuf,
        final_path: PathBuf,
        bytes: Vec<u8>,
    },
    Barrier(SyncSender<()>),
    Terminar,
}

/// Estrategia Hybrid Disk Ring: escribe segmentos rotativos `.mgop` en carpeta caché local
/// (`%LOCALAPPDATA%\Mamba\cache\replay\`), manteniendo la RAM del índice por debajo de ~64 KB.
///
/// La serialización y publicación atómica de cada `.mgop` se delega a un hilo escritor con
/// cola acotada (`sync_channel`), evitando bloqueos de disco en el hilo que empuja paquetes.
#[derive(Debug)]
pub struct DiskRingStorage {
    cache_dir: PathBuf,
    session_prefix: String,
    entries: VecDeque<DiskGopEntry>,
    total_duration_hns: i64,
    disk_bytes: u64,
    disk_writes: u64,
    writer_tx: Option<SyncSender<WriteCmd>>,
    writer_thread: Option<JoinHandle<()>>,
    contador_tmp: u64,
}

impl DiskRingStorage {
    /// Inicializa un almacenamiento rotativo en `cache_dir` (rechaza rutas dentro de OneDrive y
    /// prefijos de sesión inseguros). Limpia `.mgop`/`.tmp` huérfanos de sesiones previas de Mamba.
    pub fn nuevo(
        cache_dir: PathBuf,
        session_prefix: impl Into<String>,
    ) -> Result<Self, MambaError> {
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
        let writer_thread = thread::Builder::new()
            .name("mamba-replay-io".to_owned())
            .spawn(move || bucle_escritor(rx))
            .map_err(|source| MambaError::Io {
                contexto: "lanzar hilo de escritura de segmentos Replay".to_owned(),
                source,
            })?;

        Ok(Self {
            cache_dir,
            session_prefix: prefix,
            entries: VecDeque::new(),
            total_duration_hns: 0,
            disk_bytes: 0,
            disk_writes: 0,
            writer_tx: Some(tx),
            writer_thread: Some(writer_thread),
            contador_tmp: 0,
        })
    }

    /// Carpeta de disco utilizada para almacenar los segmentos rotativos.
    #[must_use]
    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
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
        })
    }
}

impl ReplayRingStorage for DiskRingStorage {
    fn push_gop(&mut self, gop: &GopSegment) -> Result<(), MambaError> {
        let encoded = gop.to_bytes()?;
        let final_path = self.path_para_secuencia(gop.meta.sequence);
        let tmp = self.path_temporal(&final_path);
        let file_bytes = encoded.len() as u64;

        let Some(tx) = &self.writer_tx else {
            return Err(MambaError::Replay {
                detalle: "el almacenamiento de disco ya fue cerrado".to_owned(),
            });
        };
        tx.send(WriteCmd::Escribir {
            tmp,
            final_path: final_path.clone(),
            bytes: encoded,
        })
        .map_err(|_| MambaError::Replay {
            detalle: "el hilo de escritura de Replay terminó inesperadamente".to_owned(),
        })?;

        self.total_duration_hns = self
            .total_duration_hns
            .saturating_add(gop.meta.duration_hns.raw().max(0));
        self.disk_bytes = self.disk_bytes.saturating_add(file_bytes);
        self.disk_writes = self.disk_writes.saturating_add(1);
        self.entries.push_back(DiskGopEntry {
            meta: gop.meta.clone(),
            file_path: final_path,
            file_bytes,
        });
        Ok(())
    }

    fn pop_oldest(&mut self) -> Result<Option<GopSegmentMeta>, MambaError> {
        // Los segmentos se escriben de forma asíncrona: esperamos el barrier antes de borrar
        // para no competir con el hilo escritor sobre el mismo archivo.
        if let Err(err) = self.esperar_escrituras() {
            warn!(error = %err, "No se pudo sincronizar el hilo de escritura antes de evictar un GOP");
        }
        let Some(front) = self.entries.front() else {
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
        let Some(entry) = self.entries.pop_front() else {
            return Ok(None);
        };
        self.total_duration_hns = self
            .total_duration_hns
            .saturating_sub(entry.meta.duration_hns.raw().max(0));
        self.disk_bytes = self.disk_bytes.saturating_sub(entry.file_bytes);
        Ok(Some(entry.meta))
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn oldest_meta(&self) -> Option<&GopSegmentMeta> {
        self.entries.front().map(|e| &e.meta)
    }

    fn newest_meta(&self) -> Option<&GopSegmentMeta> {
        self.entries.back().map(|e| &e.meta)
    }

    fn total_duration_hns(&self) -> Hns {
        Hns(self.total_duration_hns)
    }

    fn ram_bytes(&self) -> usize {
        self.entries
            .len()
            .saturating_mul(core::mem::size_of::<DiskGopEntry>() + 96)
    }

    fn disk_bytes(&self) -> u64 {
        self.disk_bytes
    }

    fn disk_writes_count(&self) -> u64 {
        self.disk_writes
    }

    fn flush(&self) -> Result<(), MambaError> {
        self.esperar_escrituras()
    }

    fn for_each_gop_since(
        &self,
        min_start_pts: Hns,
        visit: &mut dyn FnMut(GopSegment) -> Result<(), MambaError>,
    ) -> Result<(), MambaError> {
        self.esperar_escrituras()?;
        for entry in &self.entries {
            if entry.meta.end_pts < min_start_pts {
                continue;
            }
            let raw = match std::fs::read(&entry.file_path) {
                Ok(raw) => raw,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    warn!(
                        ruta = %entry.file_path.display(),
                        error = %err,
                        "No se pudo leer segmento GOP de Replay; se omite"
                    );
                    continue;
                }
            };
            match GopSegment::from_bytes(&raw) {
                Ok(gop) => visit(gop)?,
                Err(err) => {
                    warn!(
                        ruta = %entry.file_path.display(),
                        error = %err,
                        "Segmento GOP corrupto en caché de Replay; se omite"
                    );
                }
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
        while let Some(entry) = self.entries.pop_front() {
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
        self.total_duration_hns = 0;
        self.disk_bytes = 0;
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

fn bucle_escritor(rx: Receiver<WriteCmd>) {
    while let Ok(cmd) = rx.recv() {
        match cmd {
            WriteCmd::Escribir {
                tmp,
                final_path,
                bytes,
            } => {
                if let Err(err) = escribir_segmento_atomico(&tmp, &final_path, &bytes) {
                    warn!(
                        ruta = %final_path.display(),
                        error = %err,
                        "No se pudo escribir segmento GOP de Replay en disco"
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
) -> Result<(), MambaError> {
    let mut archivo = File::create(tmp).map_err(|source| MambaError::Io {
        contexto: format!("crear segmento Replay temporal {}", tmp.display()),
        source,
    })?;
    archivo.write_all(bytes).map_err(|source| MambaError::Io {
        contexto: format!("escribir segmento Replay temporal {}", tmp.display()),
        source,
    })?;
    archivo.sync_all().map_err(|source| MambaError::Io {
        contexto: format!("sincronizar segmento Replay temporal {}", tmp.display()),
        source,
    })?;
    drop(archivo);
    std::fs::rename(tmp, final_path).map_err(|source| {
        if let Err(err) = std::fs::remove_file(tmp) {
            debug!(ruta = %tmp.display(), error = %err, "No se pudo limpiar temporal .tmp de Replay");
        }
        MambaError::Io {
            contexto: format!("publicar segmento Replay {}", final_path.display()),
            source,
        }
    })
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
