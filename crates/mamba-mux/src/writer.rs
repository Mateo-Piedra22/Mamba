//! Escritores `fMP4` crash-safe: núcleo síncrono (`Fmp4Muxer`) y escritor con I/O desacoplado
//! en hilo dedicado (`AsyncFmp4Muxer`) sobre canal acotado (`sync_channel`).

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::mpsc::{self, SyncSender};
use std::thread::{self, JoinHandle};

use mamba_common::config::VideoCodec;
use mamba_common::constants::HNS_PER_SECOND;
use mamba_common::error::MambaError;
use mamba_common::media::EncodedVideoPacket;
use mamba_common::types::{Hns, Milliseconds};
use tracing::{debug, error};

use crate::boxes::{
    FragmentSample, VIDEO_TIMESCALE, construir_fragmento, construir_segmento_inicial, hns_a_ticks,
    hns_duracion_a_ticks_u32,
};
use crate::nal::{CodecInitData, ParameterSetCollector, normalizar_paquete};

/// Configuración del muxer Fragmented MP4 crash-safe.
#[derive(Debug, Clone)]
pub struct Fmp4MuxerConfig {
    /// Ancho del video en píxeles.
    pub width: u32,
    /// Alto del video en píxeles.
    pub height: u32,
    /// Cuadros por segundo nominales.
    pub fps: u32,
    /// Codec del bitstream de video.
    pub codec: VideoCodec,
    /// Duración máxima objetivo de cada fragmento crash-safe (por defecto `2 s`).
    pub max_fragment_duration: Hns,
    /// Indica si la pista transporta metadatos HDR10 (BT.2020/PQ) en lugar de SDR (BT.709).
    pub is_hdr: bool,
    /// Capacidad del canal acotado hacia el hilo de disco (evita crecimiento infinito de RAM).
    pub io_queue_capacity: usize,
}

impl Fmp4MuxerConfig {
    /// Construye una configuración estándar con flush de fragmento `<= 2 s`.
    #[must_use]
    pub const fn estandar(width: u32, height: u32, fps: u32, codec: VideoCodec) -> Self {
        Self {
            width,
            height,
            fps,
            codec,
            max_fragment_duration: Hns(2 * HNS_PER_SECOND),
            is_hdr: false,
            io_queue_capacity: 16,
        }
    }
}

/// Estadísticas finales emitidas por el muxer al cerrar la grabación.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MuxStats {
    /// Total de cuadros escritos en fragmentos válidos.
    pub frames_written: u64,
    /// Total de fragmentos `moof`+`mdat` volcados y sincronizados.
    pub fragments_written: u64,
    /// Total de bytes escritos en el contenedor `.mp4`.
    pub bytes_written: u64,
    /// Duración exacta total escrita en milisegundos.
    pub duration_ms: Milliseconds,
}

/// Núcleo síncrono del escritor `fMP4` crash-safe sobre cualquier destino [`Write`].
pub struct Fmp4Muxer<W: Write> {
    writer: W,
    cfg: Fmp4MuxerConfig,
    collector: ParameterSetCollector,
    init_data: Option<CodecInitData>,
    init_written: bool,
    base_dts_hns: Option<Hns>,
    last_dts_ticks: u64,
    fragment_base_ticks: u64,
    fragment_duration_ticks: u64,
    next_sequence_number: u32,
    pending_samples: Vec<FragmentSample>,
    stats: MuxStats,
}

impl<W: Write> Fmp4Muxer<W> {
    /// Crea un nuevo escritor `fMP4` sobre el stream proporcionado.
    pub fn nuevo(writer: W, cfg: Fmp4MuxerConfig) -> Result<Self, MambaError> {
        if cfg.width == 0 || cfg.height == 0 || cfg.fps == 0 {
            return Err(MambaError::Validacion {
                campo: "fmp4_config".to_owned(),
                detalle: "ancho, alto y FPS deben ser mayores a cero".to_owned(),
            });
        }
        Ok(Self {
            writer,
            cfg,
            collector: ParameterSetCollector::default(),
            init_data: None,
            init_written: false,
            base_dts_hns: None,
            last_dts_ticks: 0,
            fragment_base_ticks: 0,
            fragment_duration_ticks: 0,
            next_sequence_number: 1,
            pending_samples: Vec::with_capacity(128),
            stats: MuxStats::default(),
        })
    }

    /// Ingiere un paquete comprimido respetando orden monotónico en [`Hns`] y flush por IDR `<= 2 s`.
    pub fn escribir_paquete(&mut self, packet: &EncodedVideoPacket) -> Result<(), MambaError> {
        let normalizado = normalizar_paquete(
            self.cfg.codec,
            &packet.data,
            packet.codec_private_data.as_deref(),
            packet.is_keyframe,
            &mut self.collector,
        )?;

        if self.init_data.is_none() {
            self.init_data = normalizado.discovered_init;
        }

        // Normalizamos el reloj QPC/HNS relativo al primer cuadro válido
        let base_hns = match self.base_dts_hns {
            Some(base) => base,
            None => {
                self.base_dts_hns = Some(packet.dts);
                packet.dts
            }
        };

        let rel_dts_hns = packet.dts.checked_sub(base_hns).unwrap_or(Hns::ZERO);
        let rel_pts_hns = packet.pts.checked_sub(base_hns).unwrap_or(rel_dts_hns);

        let raw_dts_ticks = hns_a_ticks(rel_dts_hns);
        // Garantizamos monotonicidad estricta ante cualquier jitter del driver
        let dts_ticks = if self.stats.frames_written == 0 && self.pending_samples.is_empty() {
            raw_dts_ticks
        } else if raw_dts_ticks <= self.last_dts_ticks {
            self.last_dts_ticks.saturating_add(1)
        } else {
            raw_dts_ticks
        };

        let pts_ticks = hns_a_ticks(rel_pts_hns);
        let cts_offset = i32::try_from(i128::from(pts_ticks) - i128::from(dts_ticks)).unwrap_or(0);
        let duration_ticks = hns_duracion_a_ticks_u32(packet.duration, self.cfg.fps);

        // Si llega un Keyframe IDR y ya tenemos muestras acumuladas, volcamos el fragmento
        // previo para mantener cada fragmento alineado a IDR y <= 2 s.
        let max_frag_ticks = hns_a_ticks(self.cfg.max_fragment_duration).max(1);
        let debe_volcar_antes = !self.pending_samples.is_empty()
            && (normalizado.is_keyframe
                || self.fragment_duration_ticks >= max_frag_ticks.saturating_mul(2));

        if debe_volcar_antes {
            self.volcar_fragmento_pendiente()?;
        }

        if self.pending_samples.is_empty() {
            self.fragment_base_ticks = dts_ticks;
            self.fragment_duration_ticks = 0;
        }

        self.last_dts_ticks = dts_ticks;
        self.fragment_duration_ticks = self
            .fragment_duration_ticks
            .saturating_add(u64::from(duration_ticks));

        self.pending_samples.push(FragmentSample {
            duration_ticks,
            cts_offset_ticks: cts_offset,
            is_keyframe: normalizado.is_keyframe,
            payload: normalizado.payload,
        });

        Ok(())
    }

    /// Fuerza el volcado inmediato de las muestras pendientes y sincroniza el destino.
    pub fn finalizar(mut self) -> Result<(W, MuxStats), MambaError> {
        if !self.pending_samples.is_empty() {
            self.volcar_fragmento_pendiente()?;
        }
        self.writer.flush().map_err(|source| MambaError::Io {
            contexto: "vaciar buffer final del contenedor fMP4".to_owned(),
            source,
        })?;
        Ok((self.writer, self.stats))
    }

    /// Devuelve una fotografía actual de las estadísticas escritas hasta el momento.
    #[must_use]
    pub const fn stats(&self) -> MuxStats {
        self.stats
    }

    fn asegurar_cabecera_escrita(&mut self) -> Result<(), MambaError> {
        if self.init_written {
            return Ok(());
        }
        let init_data = self
            .init_data
            .as_ref()
            .ok_or_else(|| MambaError::Muxer {
                detalle: "no se recibieron cabeceras de secuencia (SPS/PPS/VPS o AV1 SeqHdr) antes de escribir el primer fragmento fMP4".to_owned(),
            })?;

        let init_bytes = construir_segmento_inicial(
            self.cfg.width,
            self.cfg.height,
            self.cfg.fps,
            self.cfg.codec,
            init_data,
            self.cfg.is_hdr,
        )?;
        self.writer
            .write_all(&init_bytes)
            .map_err(|source| MambaError::Io {
                contexto: "escribir segmento inicial ftyp+moov".to_owned(),
                source,
            })?;
        self.writer.flush().map_err(|source| MambaError::Io {
            contexto: "sincronizar segmento inicial ftyp+moov".to_owned(),
            source,
        })?;

        self.stats.bytes_written = self
            .stats
            .bytes_written
            .saturating_add(init_bytes.len() as u64);
        self.init_written = true;
        Ok(())
    }

    fn volcar_fragmento_pendiente(&mut self) -> Result<(), MambaError> {
        if self.pending_samples.is_empty() {
            return Ok(());
        }
        self.asegurar_cabecera_escrita()?;

        let frag_bytes = construir_fragmento(
            self.next_sequence_number,
            self.fragment_base_ticks,
            &self.pending_samples,
        )?;

        self.writer
            .write_all(&frag_bytes)
            .map_err(|source| MambaError::Io {
                contexto: format!(
                    "escribir fragmento fMP4 #{} a disco",
                    self.next_sequence_number
                ),
                source,
            })?;
        self.writer.flush().map_err(|source| MambaError::Io {
            contexto: format!(
                "sincronizar fragmento crash-safe fMP4 #{}",
                self.next_sequence_number
            ),
            source,
        })?;

        let frames_en_frag = self.pending_samples.len() as u64;
        self.stats.frames_written = self.stats.frames_written.saturating_add(frames_en_frag);
        self.stats.fragments_written = self.stats.fragments_written.saturating_add(1);
        self.stats.bytes_written = self
            .stats
            .bytes_written
            .saturating_add(frag_bytes.len() as u64);

        let total_ticks = self
            .fragment_base_ticks
            .saturating_add(self.fragment_duration_ticks);
        self.stats.duration_ms =
            Milliseconds(total_ticks.saturating_mul(1_000) / u64::from(VIDEO_TIMESCALE));

        debug!(
            seq = self.next_sequence_number,
            frames = frames_en_frag,
            bytes = frag_bytes.len(),
            "Fragmento fMP4 volcado y sincronizado"
        );

        self.next_sequence_number = self.next_sequence_number.saturating_add(1);
        self.pending_samples.clear();
        self.fragment_duration_ticks = 0;
        Ok(())
    }
}

enum IoCommand {
    Packet(EncodedVideoPacket),
    Finish,
}

/// Escritor `fMP4` crash-safe con hilo de I/O desacoplado sobre un canal acotado.
///
/// Garantiza que la latencia del disco nunca frene el hilo de captura/encoding GPU.
pub struct AsyncFmp4Muxer {
    tx: Option<SyncSender<IoCommand>>,
    worker: Option<JoinHandle<Result<MuxStats, MambaError>>>,
}

impl AsyncFmp4Muxer {
    /// Abre o crea el archivo `.mp4` de salida e inicia el hilo dedicado de escritura I/O.
    pub fn crear_archivo(path: &Path, cfg: Fmp4MuxerConfig) -> Result<Self, MambaError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| MambaError::Io {
                contexto: format!("crear carpeta de grabación {}", parent.display()),
                source,
            })?;
        }
        let file = File::create(path).map_err(|source| MambaError::Io {
            contexto: format!("crear archivo fMP4 {}", path.display()),
            source,
        })?;
        let writer = BufWriter::with_capacity(256 * 1024, file);
        Self::con_writer(writer, cfg)
    }

    /// Inicia el muxer asíncrono sobre cualquier destino [`Write`] + [`Send`] (útil en tests).
    pub fn con_writer<W: Write + Send + 'static>(
        writer: W,
        cfg: Fmp4MuxerConfig,
    ) -> Result<Self, MambaError> {
        let capacity = cfg.io_queue_capacity.clamp(4, 256);
        let mut muxer = Fmp4Muxer::nuevo(writer, cfg)?;
        let (tx, rx) = mpsc::sync_channel::<IoCommand>(capacity);

        let worker = thread::Builder::new()
            .name("mamba-mux-io".to_owned())
            .spawn(move || -> Result<MuxStats, MambaError> {
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        IoCommand::Packet(pkt) => {
                            if let Err(err) = muxer.escribir_paquete(&pkt) {
                                error!(error = %err, "Error escribiendo paquete en hilo I/O fMP4");
                                return Err(err);
                            }
                        }
                        IoCommand::Finish => break,
                    }
                }
                let (_writer, stats) = muxer.finalizar()?;
                Ok(stats)
            })
            .map_err(|source| MambaError::Io {
                contexto: "lanzar hilo de I/O mamba-mux".to_owned(),
                source,
            })?;

        Ok(Self {
            tx: Some(tx),
            worker: Some(worker),
        })
    }

    /// Encola un paquete codificado hacia el hilo de disco sin bloquear al encoder
    /// mientras haya espacio en el canal acotado.
    ///
    /// Devuelve `Ok(true)` si se encoló o `Ok(false)` si la cola de disco está llena
    /// (backpressure explícito: el caller incrementa `dropped_frames` sin bloquear a la GPU).
    pub fn intentar_enviar(&self, packet: EncodedVideoPacket) -> Result<bool, MambaError> {
        let tx = self.tx.as_ref().ok_or_else(|| MambaError::Muxer {
            detalle: "el muxer fMP4 ya fue finalizado".to_owned(),
        })?;
        match tx.try_send(IoCommand::Packet(packet)) {
            Ok(()) => Ok(true),
            Err(mpsc::TrySendError::Full(_)) => Ok(false),
            Err(mpsc::TrySendError::Disconnected(_)) => Err(MambaError::Muxer {
                detalle: "el hilo de escritura fMP4 terminó inesperadamente".to_owned(),
            }),
        }
    }

    /// Envía un paquete esperando espacio en la cola acotada (uso en pruebas y drenado final).
    pub fn enviar_bloqueante(&self, packet: EncodedVideoPacket) -> Result<(), MambaError> {
        let tx = self.tx.as_ref().ok_or_else(|| MambaError::Muxer {
            detalle: "el muxer fMP4 ya fue finalizado".to_owned(),
        })?;
        tx.send(IoCommand::Packet(packet))
            .map_err(|_| MambaError::Muxer {
                detalle: "el hilo de escritura fMP4 cerró el canal".to_owned(),
            })
    }

    /// Finaliza el archivo, espera el vaciado completo del hilo de disco y devuelve las métricas.
    pub fn finalizar(mut self) -> Result<MuxStats, MambaError> {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(IoCommand::Finish);
        }
        let handle = self.worker.take().ok_or_else(|| MambaError::Muxer {
            detalle: "el hilo del muxer ya fue unido".to_owned(),
        })?;
        handle.join().map_err(|_| MambaError::Muxer {
            detalle: "fallo inesperado al esperar la finalización del hilo I/O fMP4".to_owned(),
        })?
    }
}

impl Drop for AsyncFmp4Muxer {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(IoCommand::Finish);
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::inspect::{inspeccionar_fmp4, truncar_y_validar_fmp4};
    use crate::nal::paquete_sintetico_h264;

    fn generar_paquetes_h264(
        total_frames: u32,
        fps: u32,
        gop_secs: u32,
    ) -> Vec<EncodedVideoPacket> {
        let gop_frames = fps * gop_secs;
        let frame_dur = Hns(HNS_PER_SECOND / i64::from(fps));
        (0..total_frames)
            .map(|idx| {
                let is_kf = idx % gop_frames == 0;
                let pts = Hns(i64::from(idx) * frame_dur.raw() + 50_000_000);
                EncodedVideoPacket {
                    pts,
                    dts: pts,
                    duration: frame_dur,
                    is_keyframe: is_kf,
                    codec: VideoCodec::H264,
                    data: paquete_sintetico_h264(is_kf, idx),
                    codec_private_data: None,
                }
            })
            .collect()
    }

    #[test]
    fn fmp4_escribe_fragmentos_alineados_a_idr_y_sobrevive_a_corte_abrupto()
    -> Result<(), MambaError> {
        // 6 segundos a 60 FPS con GOP de 2 s = 3 fragmentos de 120 frames
        let cfg = Fmp4MuxerConfig::estandar(1920, 1080, 60, VideoCodec::H264);
        let mut muxer = Fmp4Muxer::nuevo(Cursor::new(Vec::new()), cfg)?;

        for pkt in generar_paquetes_h264(360, 60, 2) {
            muxer.escribir_paquete(&pkt)?;
        }

        let (cursor, stats) = muxer.finalizar()?;
        assert_eq!(stats.frames_written, 360);
        assert_eq!(stats.fragments_written, 3);
        assert_eq!(stats.duration_ms, Milliseconds(5_999));

        let bytes = cursor.into_inner();
        let inspeccion = inspeccionar_fmp4(&bytes)?;
        assert!(inspeccion.has_ftyp);
        assert!(inspeccion.has_moov);
        assert_eq!(inspeccion.complete_fragments.len(), 3);
        assert_eq!(inspeccion.trailing_truncated_bytes, 0);
        assert!(inspeccion.timestamps_monotonicos());
        for frag in &inspeccion.complete_fragments {
            assert!(frag.starts_with_keyframe);
            assert_eq!(frag.sample_count, 120);
        }

        // Simulación de crash (taskkill /F / corte de luz) cortando el último fragmento por la mitad
        let corte_abrupto = bytes.len() - 400;
        let tras_crash = truncar_y_validar_fmp4(&bytes, corte_abrupto)?;
        assert!(tras_crash.has_ftyp);
        assert!(tras_crash.has_moov);
        assert_eq!(tras_crash.complete_fragments.len(), 2);
        assert!(tras_crash.trailing_truncated_bytes > 0);
        assert!(tras_crash.timestamps_monotonicos());
        // Al menos 4 s reproducibles de 6 s totales (pérdida <= 2 s)
        assert!(tras_crash.playable_duration_ms() >= 3_990);

        Ok(())
    }

    #[test]
    fn muxer_asincrono_desacoplado_escribe_archivo_real_y_cierra_limpio() -> Result<(), MambaError>
    {
        let dir = std::env::temp_dir().join(format!("mamba_mux_test_{}", std::process::id()));
        let archivo = dir.join("prueba_crash_safe.mp4");
        let cfg = Fmp4MuxerConfig::estandar(1280, 720, 60, VideoCodec::H264);

        let muxer = AsyncFmp4Muxer::crear_archivo(&archivo, cfg)?;
        for pkt in generar_paquetes_h264(240, 60, 2) {
            muxer.enviar_bloqueante(pkt)?;
        }
        let stats = muxer.finalizar()?;
        assert_eq!(stats.frames_written, 240);
        assert_eq!(stats.fragments_written, 2);

        let raw = std::fs::read(&archivo).map_err(|source| MambaError::Io {
            contexto: "leer mp4 generado".to_owned(),
            source,
        })?;
        let insp = inspeccionar_fmp4(&raw)?;
        assert!(insp.has_ftyp && insp.has_moov);
        assert_eq!(insp.complete_fragments.len(), 2);
        assert!(insp.timestamps_monotonicos());

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
