//! Estrategias de almacenamiento para el GOP Circular Ring Buffer (**Strategy Pattern**).
//!
//! - [`RamRingStorage`]: retiene GOPs comprimidos únicamente en RAM (`0` escrituras en SSD
//!   mientras jugás, volcado instantáneo a `.mp4` en `< 100 ms`).
//! - [`DiskRingStorage`]: escribe cada GOP cerrado como archivo rotativo `.mgop` en
//!   `%LOCALAPPDATA%\Mamba\cache\replay\` (fuera de OneDrive) conservando solo un índice
//!   diminuto en RAM (consumo de RAM del daemon `<= 30 MB` incluso con buffers de 15 min)
//!   y eliminando deterministamente cada archivo al rotar y en `Drop`.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use mamba_common::error::MambaError;
use mamba_common::paths::validar_fuera_de_onedrive;
use mamba_common::types::Hns;
use tracing::{debug, warn};

use crate::gop::{GopSegment, GopSegmentMeta};

/// Puerto / estrategia de almacenamiento de segmentos GOP del buffer circular.
pub trait ReplayRingStorage: Send {
    /// Inserta un nuevo segmento GOP al final del ring buffer.
    fn push_gop(&mut self, gop: GopSegment) -> Result<(), MambaError>;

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
    fn push_gop(&mut self, gop: GopSegment) -> Result<(), MambaError> {
        let bytes = gop.ram_bytes();
        self.total_duration_hns = self
            .total_duration_hns
            .saturating_add(gop.meta.duration_hns.raw().max(0));
        self.ram_bytes = self.ram_bytes.saturating_add(bytes);
        self.segments.push_back(gop);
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

/// Estrategia Hybrid Disk Ring: escribe segmentos rotativos `.mgop` en carpeta caché local
/// (`%LOCALAPPDATA%\Mamba\cache\replay\`), manteniendo la RAM del índice por debajo de ~64 KB.
#[derive(Debug)]
pub struct DiskRingStorage {
    cache_dir: PathBuf,
    session_prefix: String,
    entries: VecDeque<DiskGopEntry>,
    total_duration_hns: i64,
    disk_bytes: u64,
    disk_writes: u64,
}

impl DiskRingStorage {
    /// Inicializa un almacenamiento rotativo en `cache_dir` (rechaza rutas dentro de OneDrive).
    ///
    /// Limpia también posibles archivos `.mgop` huérfanos de sesiones anteriores con el mismo prefijo.
    pub fn nuevo(
        cache_dir: PathBuf,
        session_prefix: impl Into<String>,
    ) -> Result<Self, MambaError> {
        validar_fuera_de_onedrive(&cache_dir, &[])?;
        std::fs::create_dir_all(&cache_dir).map_err(|source| MambaError::Io {
            contexto: format!(
                "crear carpeta de caché de Replay en disco {}",
                cache_dir.display()
            ),
            source,
        })?;

        let prefix = session_prefix.into();
        limpiar_huerfanos_en_directorio(&cache_dir, &prefix);

        Ok(Self {
            cache_dir,
            session_prefix: prefix,
            entries: VecDeque::new(),
            total_duration_hns: 0,
            disk_bytes: 0,
            disk_writes: 0,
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
}

impl ReplayRingStorage for DiskRingStorage {
    fn push_gop(&mut self, gop: GopSegment) -> Result<(), MambaError> {
        let encoded = gop.to_bytes()?;
        let final_path = self.path_para_secuencia(gop.meta.sequence);
        let tmp_path = final_path.with_extension("mgop.tmp");

        std::fs::write(&tmp_path, &encoded).map_err(|source| MambaError::Io {
            contexto: format!("escribir segmento Replay temporal {}", tmp_path.display()),
            source,
        })?;
        std::fs::rename(&tmp_path, &final_path).map_err(|source| {
            let _ = std::fs::remove_file(&tmp_path);
            MambaError::Io {
                contexto: format!("publicar segmento Replay {}", final_path.display()),
                source,
            }
        })?;

        let file_bytes = encoded.len() as u64;
        self.total_duration_hns = self
            .total_duration_hns
            .saturating_add(gop.meta.duration_hns.raw().max(0));
        self.disk_bytes = self.disk_bytes.saturating_add(file_bytes);
        self.disk_writes = self.disk_writes.saturating_add(1);
        self.entries.push_back(DiskGopEntry {
            meta: gop.meta,
            file_path: final_path,
            file_bytes,
        });
        Ok(())
    }

    fn pop_oldest(&mut self) -> Result<Option<GopSegmentMeta>, MambaError> {
        let Some(entry) = self.entries.pop_front() else {
            return Ok(None);
        };
        if entry.file_path.exists()
            && let Err(err) = std::fs::remove_file(&entry.file_path)
        {
            warn!(
                ruta = %entry.file_path.display(),
                error = %err,
                "No se pudo eliminar segmento GOP rotado del disco"
            );
        }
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

    fn read_gops_since(&self, min_start_pts: Hns) -> Result<Vec<GopSegment>, MambaError> {
        let mut out = Vec::with_capacity(self.entries.len());
        for entry in &self.entries {
            if entry.meta.end_pts >= min_start_pts {
                let raw = std::fs::read(&entry.file_path).map_err(|source| MambaError::Io {
                    contexto: format!("leer segmento Replay {}", entry.file_path.display()),
                    source,
                })?;
                out.push(GopSegment::from_bytes(&raw)?);
            }
        }
        Ok(out)
    }

    fn read_all_gops(&self) -> Result<Vec<GopSegment>, MambaError> {
        let mut out = Vec::with_capacity(self.entries.len());
        for entry in &self.entries {
            let raw = std::fs::read(&entry.file_path).map_err(|source| MambaError::Io {
                contexto: format!("leer segmento Replay {}", entry.file_path.display()),
                source,
            })?;
            out.push(GopSegment::from_bytes(&raw)?);
        }
        Ok(out)
    }

    fn clear(&mut self) -> Result<(), MambaError> {
        while let Some(entry) = self.entries.pop_front() {
            if entry.file_path.exists()
                && let Err(err) = std::fs::remove_file(&entry.file_path)
            {
                debug!(
                    ruta = %entry.file_path.display(),
                    error = %err,
                    "Aviso eliminando segmento Replay durante clear()"
                );
            }
        }
        self.total_duration_hns = 0;
        self.disk_bytes = 0;
        Ok(())
    }
}

impl Drop for DiskRingStorage {
    fn drop(&mut self) {
        if let Err(err) = self.clear() {
            warn!(error = %err, "Error limpiando archivos temporales de DiskRingStorage en Drop");
        }
    }
}

fn limpiar_huerfanos_en_directorio(dir: &Path, prefix: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let esperado = format!("{prefix}_gop_");
    for entry in entries.flatten() {
        let path = entry.path();
        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && name.starts_with(&esperado)
            && (name.ends_with(".mgop") || name.ends_with(".mgop.tmp"))
        {
            let _ = std::fs::remove_file(&path);
        }
    }
}
