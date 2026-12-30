//! Escritores `fMP4` crash-safe multi-pista: núcleo síncrono (`Fmp4Muxer`) y escritor con
//! I/O desacoplado en hilo dedicado (`AsyncFmp4Muxer`) sobre canal acotado (`sync_channel`).
//!
//! Soporta video H.264/HEVC/AV1 junto con hasta **6 pistas de audio simultáneas**
//! (`Track 1 = Master Mix` + `Tracks 2..6 = Stems aislados`, AAC-LC u Opus) sincronizadas
//! bajo un reloj base común en unidades [`Hns`] (`100 ns`).

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, SyncSender};
use std::thread::{self, JoinHandle};

use mamba_common::audio::{AudioTrackConfig, EncodedAudioPacket};
use mamba_common::config::VideoCodec;
use mamba_common::constants::HNS_PER_SECOND;
use mamba_common::error::MambaError;
use mamba_common::media::{ChapterBookmark, EncodedVideoPacket};
use mamba_common::types::{Hns, Milliseconds, TrackIndex};
use tracing::{debug, error, warn};

use crate::boxes::{
    FragmentSample, TrackFragmentData, VIDEO_TIMESCALE, VIDEO_TRACK_ID,
    construir_fragmento_multipista, construir_segmento_inicial_completo, hns_a_ticks,
    hns_a_ticks_con_escala, hns_duracion_a_ticks_u32, mp4_track_id_para_audio,
};
use crate::nal::{CodecInitData, ParameterSetCollector, normalizar_paquete};

/// Cota dura de paquetes de audio pendientes por pista antes de forzar flush o error.
const MAX_AUDIO_PENDIENTE_POR_PISTA: usize = 2048;
/// Cota dura de cuadros de video pendientes dentro de un mismo GOP.
const MAX_VIDEO_PENDIENTE: usize = 10_000;
/// Cota dura de bytes de payload pendientes en un fragmento antes de exigir un keyframe/flush.
const MAX_FRAGMENT_PAYLOAD_BYTES: usize = 512 * 1024 * 1024;

/// Escritor de archivo que sincroniza a disco (`sync_data`) en cada `flush`.
struct EscritorDurable(BufWriter<File>);

impl Write for EscritorDurable {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()?;
        self.0.get_ref().sync_data()
    }
}

/// Configuración del muxer Fragmented MP4 crash-safe (video + 0..=6 pistas de audio).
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
    /// Pistas de audio configuradas (`0..=6`; si no está vacía, Track 1 debe ser Master Mix).
    pub audio_tracks: Vec<AudioTrackConfig>,
}

impl Fmp4MuxerConfig {
    /// Construye una configuración estándar con flush de fragmento `<= 2 s` (sin pistas de audio).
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
            audio_tracks: Vec::new(),
        }
    }

    /// Adjunta pistas de audio ordenadas por índice (`1..=6`) validando que Track 1 sea Master Mix.
    pub fn con_pistas_audio(
        mut self,
        mut tracks: Vec<AudioTrackConfig>,
    ) -> Result<Self, MambaError> {
        tracks.sort_by_key(|t| t.track.raw());
        for window in tracks.windows(2) {
            if window[0].track == window[1].track {
                return Err(MambaError::Validacion {
                    campo: "audio_tracks".to_owned(),
                    detalle: format!("pista de audio duplicada: {}", window[0].track),
                });
            }
        }
        if !tracks.is_empty() && !tracks[0].track.is_master() {
            return Err(MambaError::Validacion {
                campo: "audio_tracks".to_owned(),
                detalle: "Track 1 (Master Mix) es obligatorio cuando se graban pistas de audio"
                    .to_owned(),
            });
        }
        for track in &tracks {
            track.validar()?;
        }
        self.audio_tracks = tracks;
        Ok(self)
    }
}

/// Estadísticas finales emitidas por el muxer al cerrar la grabación.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MuxStats {
    /// Total de cuadros de video escritos en fragmentos válidos.
    pub frames_written: u64,
    /// Total de paquetes de audio escritos en todas las pistas.
    pub audio_packets_written: u64,
    /// Total de fragmentos `moof`+`mdat` volcados y sincronizados.
    pub fragments_written: u64,
    /// Total de bytes escritos en el contenedor `.mp4`.
    pub bytes_written: u64,
    /// Duración exacta total escrita en milisegundos.
    pub duration_ms: Milliseconds,
}

struct PendingAudioTrack {
    config: AudioTrackConfig,
    mp4_track_id: u32,
    samples_written: u64,
    last_pts_ticks: u64,
    fragment_base_ticks: u64,
    pending_duration_ticks: u64,
    pending_samples: Vec<FragmentSample>,
}

impl PendingAudioTrack {
    fn nuevo(config: AudioTrackConfig) -> Self {
        let mp4_track_id = mp4_track_id_para_audio(config.track);
        Self {
            config,
            mp4_track_id,
            samples_written: 0,
            last_pts_ticks: 0,
            fragment_base_ticks: 0,
            pending_duration_ticks: 0,
            pending_samples: Vec::with_capacity(128),
        }
    }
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
    pending_payload_bytes: usize,
    audio_tracks: Vec<PendingAudioTrack>,
    chapters: Vec<ChapterBookmark>,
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
        let mut sorted_audio = cfg.audio_tracks.clone();
        sorted_audio.sort_by_key(|t| t.track.raw());
        for window in sorted_audio.windows(2) {
            if window[0].track == window[1].track {
                return Err(MambaError::Validacion {
                    campo: "audio_tracks".to_owned(),
                    detalle: format!("pista de audio duplicada: {}", window[0].track),
                });
            }
        }
        if !sorted_audio.is_empty() && !sorted_audio[0].track.is_master() {
            return Err(MambaError::Validacion {
                campo: "audio_tracks".to_owned(),
                detalle: "Track 1 (Master Mix) es obligatorio cuando se graban pistas de audio"
                    .to_owned(),
            });
        }
        for t in &sorted_audio {
            t.validar()?;
        }

        let audio_tracks = sorted_audio
            .iter()
            .cloned()
            .map(PendingAudioTrack::nuevo)
            .collect();

        let mut cfg_norm = cfg;
        cfg_norm.audio_tracks = sorted_audio;

        Ok(Self {
            writer,
            cfg: cfg_norm,
            collector: ParameterSetCollector::default(),
            init_data: None,
            init_written: false,
            base_dts_hns: None,
            last_dts_ticks: 0,
            fragment_base_ticks: 0,
            fragment_duration_ticks: 0,
            next_sequence_number: 1,
            pending_samples: Vec::with_capacity(128),
            pending_payload_bytes: 0,
            audio_tracks,
            chapters: Vec::new(),
            stats: MuxStats::default(),
        })
    }

    /// Adjunta capítulos/marcadores (`udta`/`chpl`) que se incrustarán en `moov` al abrir el archivo.
    pub fn establecer_capitulos(&mut self, chapters: Vec<ChapterBookmark>) {
        self.chapters = chapters;
    }

    /// Ingiere un paquete de video comprimido respetando orden monotónico en [`Hns`] y flush por IDR `<= 2 s`.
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

        if self.stats.frames_written == 0
            && self.pending_samples.is_empty()
            && !normalizado.is_keyframe
        {
            return Err(MambaError::Validacion {
                campo: "video".to_owned(),
                detalle: "el primer fragmento fMP4 debe iniciar en un cuadro clave (IDR/IRAP)"
                    .to_owned(),
            });
        }
        if self.pending_samples.len() >= MAX_VIDEO_PENDIENTE {
            return Err(MambaError::Muxer {
                detalle: "el GOP de video excede la cota de muestras pendientes sin keyframe"
                    .to_owned(),
            });
        }
        let payload_len = normalizado.payload.len();
        if self.pending_payload_bytes.saturating_add(payload_len) > MAX_FRAGMENT_PAYLOAD_BYTES {
            if normalizado.is_keyframe && !self.pending_samples.is_empty() {
                // Un keyframe puede cerrar el fragmento actual e iniciar uno nuevo dentro de cota.
                self.volcar_fragmento_pendiente()?;
            } else {
                return Err(MambaError::Muxer {
                    detalle: "el fragmento fMP4 excede la cota de 512 MiB sin llegar a un keyframe"
                        .to_owned(),
                });
            }
        }

        // Un fragmento crash-safe solo puede cerrarse en un keyframe: nunca a mitad de GOP.
        if !self.pending_samples.is_empty() && normalizado.is_keyframe {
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
        self.pending_payload_bytes = self.pending_payload_bytes.saturating_add(payload_len);

        self.pending_samples.push(FragmentSample {
            duration_ticks,
            cts_offset_ticks: cts_offset,
            is_keyframe: normalizado.is_keyframe,
            payload: normalizado.payload,
        });

        Ok(())
    }

    /// Ingiere un paquete de audio comprimido (AAC-LC u Opus) para una de las pistas `1..=6`.
    pub fn escribir_paquete_audio(
        &mut self,
        packet: &EncodedAudioPacket,
    ) -> Result<(), MambaError> {
        if packet.data.is_empty() {
            return Ok(());
        }
        let base_hns = match self.base_dts_hns {
            Some(base) => base,
            None => {
                self.base_dts_hns = Some(packet.pts);
                packet.pts
            }
        };

        let track_idx = self
            .audio_tracks
            .iter()
            .position(|t| t.config.track == packet.track)
            .ok_or_else(|| MambaError::Muxer {
                detalle: format!(
                    "pista de audio {} no declarada en Fmp4MuxerConfig",
                    packet.track
                ),
            })?;
        let max_frag_ticks = hns_a_ticks(self.cfg.max_fragment_duration).max(1);
        if self.pending_samples.is_empty()
            && self.init_data.is_some()
            && self
                .audio_tracks
                .iter()
                .any(|t| t.pending_duration_ticks >= max_frag_ticks.saturating_mul(2))
        {
            self.volcar_fragmento_pendiente()?;
        }
        if self.audio_tracks[track_idx].pending_samples.len() >= MAX_AUDIO_PENDIENTE_POR_PISTA {
            if self.pending_samples.is_empty() {
                self.volcar_fragmento_pendiente()?;
            } else {
                return Err(MambaError::Muxer {
                    detalle: "demasiados paquetes de audio pendientes sin keyframe de video"
                        .to_owned(),
                });
            }
        }
        let track_state = &mut self.audio_tracks[track_idx];

        if !self.init_written
            && let Some(priv_data) = &packet.codec_private_data
            && !priv_data.is_empty()
        {
            track_state.config.codec_private_data = priv_data.clone();
            if let Some(cfg_track) = self
                .cfg
                .audio_tracks
                .iter_mut()
                .find(|t| t.track == packet.track)
            {
                cfg_track.codec_private_data = priv_data.clone();
            }
        }

        let timescale = track_state.config.sample_rate_hz;
        let rel_pts_hns = packet.pts.checked_sub(base_hns).unwrap_or(Hns::ZERO);
        let raw_pts_ticks = hns_a_ticks_con_escala(rel_pts_hns, timescale);

        let default_dur = track_state.config.codec.frame_samples_48k();
        let dur_ticks = if packet.duration.raw() > 0 {
            u32::try_from(hns_a_ticks_con_escala(packet.duration, timescale).max(1))
                .unwrap_or(default_dur)
        } else {
            default_dur
        };

        let pts_ticks =
            if track_state.samples_written == 0 && track_state.pending_samples.is_empty() {
                raw_pts_ticks
            } else if raw_pts_ticks <= track_state.last_pts_ticks {
                track_state
                    .last_pts_ticks
                    .saturating_add(u64::from(dur_ticks))
            } else {
                raw_pts_ticks
            };

        if self.pending_payload_bytes.saturating_add(packet.data.len()) > MAX_FRAGMENT_PAYLOAD_BYTES
        {
            return Err(MambaError::Muxer {
                detalle:
                    "el fragmento fMP4 excede la cota de 512 MiB en paquetes de audio pendientes"
                        .to_owned(),
            });
        }
        if track_state.pending_samples.is_empty() {
            track_state.fragment_base_ticks = pts_ticks;
        }
        track_state.last_pts_ticks = pts_ticks;
        track_state.pending_duration_ticks = track_state
            .pending_duration_ticks
            .saturating_add(u64::from(dur_ticks));
        self.pending_payload_bytes = self.pending_payload_bytes.saturating_add(packet.data.len());
        track_state.pending_samples.push(FragmentSample {
            duration_ticks: dur_ticks,
            cts_offset_ticks: 0,
            is_keyframe: true,
            payload: packet.data.clone(),
        });

        Ok(())
    }

    /// Fuerza el volcado inmediato de las muestras pendientes (video y audio) y sincroniza el destino.
    pub fn finalizar(mut self) -> Result<(W, MuxStats), MambaError> {
        if self.stats.frames_written == 0
            && self.pending_samples.is_empty()
            && self
                .audio_tracks
                .iter()
                .any(|t| t.samples_written > 0 || !t.pending_samples.is_empty())
        {
            return Err(MambaError::Muxer {
                detalle: "el muxer fMP4 requiere al menos un cuadro de video; no se admite finalizar un archivo solo de audio".to_owned(),
            });
        }
        if self.tiene_muestras_pendientes() {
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

    fn tiene_muestras_pendientes(&self) -> bool {
        !self.pending_samples.is_empty()
            || self
                .audio_tracks
                .iter()
                .any(|t| !t.pending_samples.is_empty())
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

        let init_bytes = construir_segmento_inicial_completo(
            self.cfg.width,
            self.cfg.height,
            self.cfg.fps,
            self.cfg.codec,
            init_data,
            self.cfg.is_hdr,
            &self.cfg.audio_tracks,
            &self.chapters,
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
        if !self.tiene_muestras_pendientes() {
            return Ok(());
        }
        self.asegurar_cabecera_escrita()?;

        let mut trafs: Vec<TrackFragmentData<'_>> = Vec::with_capacity(1 + self.audio_tracks.len());
        if !self.pending_samples.is_empty() {
            trafs.push(TrackFragmentData {
                track_id: VIDEO_TRACK_ID,
                base_decode_time_ticks: self.fragment_base_ticks,
                samples: &self.pending_samples,
            });
        }
        for audio in &self.audio_tracks {
            if !audio.pending_samples.is_empty() {
                trafs.push(TrackFragmentData {
                    track_id: audio.mp4_track_id,
                    base_decode_time_ticks: audio.fragment_base_ticks,
                    samples: &audio.pending_samples,
                });
            }
        }

        let frag_bytes = construir_fragmento_multipista(self.next_sequence_number, &trafs)?;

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
        let mut audio_en_frag = 0u64;
        for audio in &mut self.audio_tracks {
            let count = audio.pending_samples.len() as u64;
            audio.samples_written = audio.samples_written.saturating_add(count);
            audio_en_frag = audio_en_frag.saturating_add(count);
            audio.pending_samples.clear();
            audio.pending_duration_ticks = 0;
        }

        self.stats.frames_written = self.stats.frames_written.saturating_add(frames_en_frag);
        self.stats.audio_packets_written = self
            .stats
            .audio_packets_written
            .saturating_add(audio_en_frag);
        self.stats.fragments_written = self.stats.fragments_written.saturating_add(1);
        self.stats.bytes_written = self
            .stats
            .bytes_written
            .saturating_add(frag_bytes.len() as u64);

        if frames_en_frag > 0 {
            let total_ticks = self
                .fragment_base_ticks
                .saturating_add(self.fragment_duration_ticks);
            self.stats.duration_ms =
                Milliseconds(total_ticks.saturating_mul(1_000) / u64::from(VIDEO_TIMESCALE));
        }

        debug!(
            seq = self.next_sequence_number,
            video_frames = frames_en_frag,
            audio_packets = audio_en_frag,
            bytes = frag_bytes.len(),
            "Fragmento fMP4 multi-pista volcado y sincronizado"
        );

        self.next_sequence_number = self.next_sequence_number.saturating_add(1);
        self.pending_samples.clear();
        self.pending_payload_bytes = 0;
        self.fragment_duration_ticks = 0;
        Ok(())
    }

    /// Devuelve el índice de pistas de audio actualmente registradas en el muxer.
    #[must_use]
    pub fn pistas_audio_configuradas(&self) -> Vec<TrackIndex> {
        self.cfg.audio_tracks.iter().map(|t| t.track).collect()
    }
}

enum IoCommand {
    Video(EncodedVideoPacket),
    Audio(EncodedAudioPacket),
    Finish,
}

/// Escritor `fMP4` crash-safe con hilo de I/O desacoplado sobre un canal acotado.
///
/// Garantiza que la latencia del disco nunca frene el hilo de captura/encoding GPU ni el mezclador de audio.
pub struct AsyncFmp4Muxer {
    tx: Option<SyncSender<IoCommand>>,
    worker: Option<JoinHandle<Result<MuxStats, MambaError>>>,
    rutas: Option<(PathBuf, PathBuf)>,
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
        // Si la ruta ya termina en `.mamba.part` (pipeline que ya construyó el temporal), no
        // volvemos a anexar el sufijo: se escribe directamente ahí y la publicación final la hace
        // el llamador. Así el nombre en disco coincide con el que espera la recuperación.
        let (parte, final_path) = if path.as_os_str().to_string_lossy().ends_with(".mamba.part") {
            (path.to_path_buf(), path.to_path_buf())
        } else {
            let mut parte_os = OsString::from(path.as_os_str());
            parte_os.push(".mamba.part");
            (PathBuf::from(parte_os), path.to_path_buf())
        };
        let file = File::create(&parte).map_err(|source| MambaError::Io {
            contexto: format!("crear archivo temporal fMP4 {}", parte.display()),
            source,
        })?;
        let writer = EscritorDurable(BufWriter::with_capacity(256 * 1024, file));
        let mut muxer = Self::con_writer(writer, cfg)?;
        muxer.rutas = Some((parte, final_path));
        Ok(muxer)
    }

    /// Inicia el muxer asíncrono sobre cualquier destino [`Write`] + [`Send`] (útil en tests).
    pub fn con_writer<W: Write + Send + 'static>(
        writer: W,
        cfg: Fmp4MuxerConfig,
    ) -> Result<Self, MambaError> {
        let capacity = cfg.io_queue_capacity.clamp(4, 512);
        let mut muxer = Fmp4Muxer::nuevo(writer, cfg)?;
        let (tx, rx) = mpsc::sync_channel::<IoCommand>(capacity);

        let worker = thread::Builder::new()
            .name("mamba-mux-io".to_owned())
            .spawn(move || -> Result<MuxStats, MambaError> {
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        IoCommand::Video(pkt) => {
                            if let Err(err) = muxer.escribir_paquete(&pkt) {
                                error!(error = %err, "Error escribiendo video en hilo I/O fMP4");
                                return Err(err);
                            }
                        }
                        IoCommand::Audio(pkt) => {
                            if let Err(err) = muxer.escribir_paquete_audio(&pkt) {
                                error!(error = %err, "Error escribiendo audio en hilo I/O fMP4");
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
            rutas: None,
        })
    }

    /// Clona el emisor acotado de paquetes de audio para que el hilo codificador de audio
    /// pueda enviar paquetes al mismo archivo `fMP4` sin compartir mutex con el hilo de video.
    pub fn clon_emisor_audio(&self) -> Result<AsyncAudioPacketSender, MambaError> {
        let tx = self.tx.as_ref().ok_or_else(|| MambaError::Muxer {
            detalle: "el muxer fMP4 ya fue finalizado".to_owned(),
        })?;
        Ok(AsyncAudioPacketSender { tx: tx.clone() })
    }

    /// Encola un paquete de video codificado sin bloquear al encoder mientras haya espacio.
    pub fn intentar_enviar(&self, packet: EncodedVideoPacket) -> Result<bool, MambaError> {
        let tx = self.tx.as_ref().ok_or_else(|| MambaError::Muxer {
            detalle: "el muxer fMP4 ya fue finalizado".to_owned(),
        })?;
        match tx.try_send(IoCommand::Video(packet)) {
            Ok(()) => Ok(true),
            Err(mpsc::TrySendError::Full(_)) => Ok(false),
            Err(mpsc::TrySendError::Disconnected(_)) => Err(MambaError::Muxer {
                detalle: "el hilo de escritura fMP4 terminó inesperadamente".to_owned(),
            }),
        }
    }

    /// Encola un paquete de audio codificado sin bloquear al hilo de audio mientras haya espacio.
    pub fn intentar_enviar_audio(&self, packet: EncodedAudioPacket) -> Result<bool, MambaError> {
        let tx = self.tx.as_ref().ok_or_else(|| MambaError::Muxer {
            detalle: "el muxer fMP4 ya fue finalizado".to_owned(),
        })?;
        match tx.try_send(IoCommand::Audio(packet)) {
            Ok(()) => Ok(true),
            Err(mpsc::TrySendError::Full(_)) => Ok(false),
            Err(mpsc::TrySendError::Disconnected(_)) => Err(MambaError::Muxer {
                detalle: "el hilo de escritura fMP4 terminó inesperadamente".to_owned(),
            }),
        }
    }

    /// Envía un paquete de video esperando espacio en la cola acotada (drenado final y tests).
    pub fn enviar_bloqueante(&self, packet: EncodedVideoPacket) -> Result<(), MambaError> {
        let tx = self.tx.as_ref().ok_or_else(|| MambaError::Muxer {
            detalle: "el muxer fMP4 ya fue finalizado".to_owned(),
        })?;
        tx.send(IoCommand::Video(packet))
            .map_err(|_| MambaError::Muxer {
                detalle: "el hilo de escritura fMP4 cerró el canal".to_owned(),
            })
    }

    /// Envía un paquete de audio esperando espacio en la cola acotada (drenado final y tests).
    pub fn enviar_audio_bloqueante(&self, packet: EncodedAudioPacket) -> Result<(), MambaError> {
        let tx = self.tx.as_ref().ok_or_else(|| MambaError::Muxer {
            detalle: "el muxer fMP4 ya fue finalizado".to_owned(),
        })?;
        tx.send(IoCommand::Audio(packet))
            .map_err(|_| MambaError::Muxer {
                detalle: "el hilo de escritura fMP4 cerró el canal".to_owned(),
            })
    }

    /// Finaliza el archivo, espera el vaciado completo del hilo de disco y devuelve las métricas.
    pub fn finalizar(mut self) -> Result<MuxStats, MambaError> {
        if let Some(tx) = self.tx.take()
            && let Err(err) = tx.send(IoCommand::Finish)
        {
            warn!(error = %err, "No se pudo enviar la orden de cierre al hilo I/O fMP4");
        }
        let handle = self.worker.take().ok_or_else(|| MambaError::Muxer {
            detalle: "el hilo del muxer ya fue unido".to_owned(),
        })?;
        let stats = handle.join().map_err(|_| MambaError::Muxer {
            detalle: "fallo inesperado al esperar la finalizacion del hilo I/O fMP4".to_owned(),
        })??;
        if let Some((parte, final_path)) = self.rutas.take()
            && parte != final_path
        {
            std::fs::rename(&parte, &final_path).map_err(|source| MambaError::Io {
                contexto: format!(
                    "renombrar {} a {} tras sincronizar",
                    parte.display(),
                    final_path.display()
                ),
                source,
            })?;
        }
        Ok(stats)
    }
}

/// Emisor liviano y clonable para que el hilo codificador de audio envíe paquetes al `AsyncFmp4Muxer`.
#[derive(Clone)]
pub struct AsyncAudioPacketSender {
    tx: SyncSender<IoCommand>,
}

impl AsyncAudioPacketSender {
    /// Intenta enviar un paquete de audio sin bloquear el hilo de audio/encoding.
    pub fn intentar_enviar(&self, packet: EncodedAudioPacket) -> Result<bool, MambaError> {
        match self.tx.try_send(IoCommand::Audio(packet)) {
            Ok(()) => Ok(true),
            Err(mpsc::TrySendError::Full(_)) => Ok(false),
            Err(mpsc::TrySendError::Disconnected(_)) => Err(MambaError::Muxer {
                detalle: "el hilo de escritura fMP4 cerró el canal de audio".to_owned(),
            }),
        }
    }

    /// Envía un paquete de audio esperando espacio durante el drenado ordenado.
    pub fn enviar_bloqueante(&self, packet: EncodedAudioPacket) -> Result<(), MambaError> {
        self.tx
            .send(IoCommand::Audio(packet))
            .map_err(|_| MambaError::Muxer {
                detalle: "el hilo de escritura fMP4 cerró el canal de audio".to_owned(),
            })
    }
}

impl Drop for AsyncFmp4Muxer {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take()
            && let Err(err) = tx.send(IoCommand::Finish)
        {
            warn!(error = %err, "No se pudo pedir cierre ordenado del muxer fMP4 en Drop");
        }
        if let Some(handle) = self.worker.take()
            && let Err(panic) = handle.join()
        {
            warn!(error = ?panic, "El hilo I/O fMP4 terminó con pánico al soltar el muxer");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use mamba_common::audio::AudioCodec;
    use mamba_common::types::BitrateKbps;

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

        let corte_abrupto = bytes.len() - 400;
        let tras_crash = truncar_y_validar_fmp4(&bytes, corte_abrupto)?;
        assert!(tras_crash.has_ftyp);
        assert!(tras_crash.has_moov);
        assert_eq!(tras_crash.complete_fragments.len(), 2);
        assert!(tras_crash.trailing_truncated_bytes > 0);
        assert!(tras_crash.timestamps_monotonicos());
        assert!(tras_crash.playable_duration_ms() >= 3_990);

        Ok(())
    }

    #[test]
    fn fmp4_multipista_6_pistas_aac_y_opus_verifica_track1_master_y_crash_safe()
    -> Result<(), MambaError> {
        let nombres = [
            "Master Mix",
            "FiveM Juego",
            "FiveM NUI / Radios",
            "Micrófono",
            "Discord",
            "Spotify",
        ];
        let mut pistas = Vec::with_capacity(6);
        for (idx, nombre) in nombres.iter().enumerate() {
            let track = TrackIndex::new(u8::try_from(idx + 1).unwrap_or(1))?;
            // Combinamos AAC-LC en pistas 1..=5 y Opus en pista 6 para probar ambos sample entries
            let codec = if idx == 5 {
                AudioCodec::Opus
            } else {
                AudioCodec::AacLc
            };
            pistas.push(AudioTrackConfig::estandar(
                track,
                *nombre,
                codec,
                BitrateKbps(192),
            ));
        }

        let cfg =
            Fmp4MuxerConfig::estandar(1920, 1080, 60, VideoCodec::H264).con_pistas_audio(pistas)?;
        let mut muxer = Fmp4Muxer::nuevo(Cursor::new(Vec::new()), cfg)?;

        let video_pkts = generar_paquetes_h264(240, 60, 2); // 4 s = 2 fragmentos
        let aac_dur = Hns(213_333); // 1024 samples @ 48 kHz
        let opus_dur = Hns(200_000); // 960 samples @ 48 kHz

        for (i, vpkt) in video_pkts.iter().enumerate() {
            muxer.escribir_paquete(vpkt)?;
            if i % 2 == 0 {
                let pts = vpkt.pts;
                for track_num in 1u8..=6 {
                    let track = TrackIndex::new(track_num)?;
                    let (codec, dur) = if track_num == 6 {
                        (AudioCodec::Opus, opus_dur)
                    } else {
                        (AudioCodec::AacLc, aac_dur)
                    };
                    muxer.escribir_paquete_audio(&EncodedAudioPacket {
                        track,
                        pts,
                        duration: dur,
                        codec,
                        data: vec![0xDE, 0xAD, track_num, u8::try_from(i & 0xFF).unwrap_or(0)],
                        codec_private_data: None,
                    })?;
                }
            }
        }

        let (cursor, stats) = muxer.finalizar()?;
        assert_eq!(stats.frames_written, 240);
        assert_eq!(stats.audio_packets_written, 120 * 6);
        assert_eq!(stats.fragments_written, 2);

        let bytes = cursor.into_inner();
        let insp = inspeccionar_fmp4(&bytes)?;
        assert!(insp.has_ftyp && insp.has_moov);
        // 1 pista de video + 6 pistas de audio = 7 pistas totales
        assert_eq!(insp.tracks.len(), 7);
        let audio_tracks = insp.audio_tracks();
        assert_eq!(audio_tracks.len(), 6);
        assert_eq!(audio_tracks[0].name, "Master Mix");
        assert!(audio_tracks[0].enabled);
        assert_eq!(&audio_tracks[0].codec_fourcc, b"mp4a");
        assert_eq!(&audio_tracks[5].codec_fourcc, b"Opus");
        // Los stems 2..6 están habilitados y con alternate_group 0 para ser seleccionables.
        assert!(audio_tracks[1].enabled);
        assert!(insp.timestamps_monotonicos());
        // Cada fragmento debe tener 1 traf de video + 6 trafs de audio = 7 trafs
        assert_eq!(insp.complete_fragments.len(), 2);
        assert_eq!(insp.complete_fragments[0].trafs.len(), 7);
        assert_eq!(insp.complete_fragments[1].trafs.len(), 7);

        // Simulamos corte abrupto en el segundo fragmento -> el primero queda 100 % intacto
        let tras_crash = truncar_y_validar_fmp4(&bytes, bytes.len() - 256)?;
        assert_eq!(tras_crash.complete_fragments.len(), 1);
        assert_eq!(tras_crash.complete_fragments[0].trafs.len(), 7);
        assert!(tras_crash.timestamps_monotonicos());
        Ok(())
    }

    #[test]
    fn rechaza_configuracion_audio_sin_track_1_master_mix() -> Result<(), MambaError> {
        let solo_track_2 = vec![AudioTrackConfig::estandar(
            TrackIndex::new(2)?,
            "Game",
            AudioCodec::AacLc,
            BitrateKbps(192),
        )];
        let res = Fmp4MuxerConfig::estandar(1920, 1080, 60, VideoCodec::H264)
            .con_pistas_audio(solo_track_2);
        assert!(res.is_err());
        Ok(())
    }

    #[test]
    fn rechaza_primer_cuadro_no_keyframe() -> Result<(), MambaError> {
        let cfg = Fmp4MuxerConfig::estandar(1280, 720, 60, VideoCodec::H264);
        let mut muxer = Fmp4Muxer::nuevo(Cursor::new(Vec::new()), cfg)?;
        let pkts = generar_paquetes_h264(2, 60, 2);
        let no_kf = EncodedVideoPacket {
            is_keyframe: false,
            data: paquete_sintetico_h264(false, 1),
            ..pkts[1].clone()
        };
        let res = muxer.escribir_paquete(&no_kf);
        assert!(matches!(res, Err(MambaError::Validacion { campo, .. }) if campo == "video"));
        Ok(())
    }

    #[test]
    fn muxer_asincrono_usa_mamba_part_durable_y_renombra_al_finalizar() -> Result<(), MambaError> {
        let dir = std::env::temp_dir().join(format!("mamba_mux_part_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let archivo = dir.join("prueba_part.mp4");
        let parte = dir.join("prueba_part.mp4.mamba.part");
        let cfg = Fmp4MuxerConfig::estandar(1280, 720, 60, VideoCodec::H264);
        let muxer = AsyncFmp4Muxer::crear_archivo(&archivo, cfg)?;
        for pkt in generar_paquetes_h264(240, 60, 2) {
            muxer.enviar_bloqueante(pkt)?;
        }
        // Mientras el muxer está activo solo existe el archivo temporal.
        assert!(parte.exists());
        assert!(!archivo.exists());
        let stats = muxer.finalizar()?;
        assert_eq!(stats.fragments_written, 2);
        assert!(archivo.exists());
        assert!(!parte.exists());

        // Simulación de crash: sin finalizar, el `.mamba.part` queda recuperable e inspeccionable.
        let archivo2 = dir.join("prueba_crash.mp4");
        let parte2 = dir.join("prueba_crash.mp4.mamba.part");
        {
            let muxer2 = AsyncFmp4Muxer::crear_archivo(
                &archivo2,
                Fmp4MuxerConfig::estandar(1280, 720, 60, VideoCodec::H264),
            )?;
            for pkt in generar_paquetes_h264(240, 60, 2) {
                muxer2.enviar_bloqueante(pkt)?;
            }
            std::mem::drop(muxer2);
        }
        assert!(parte2.exists());
        assert!(!archivo2.exists());
        let bytes = std::fs::read(&parte2).map_err(|source| MambaError::Io {
            contexto: "leer .mamba.part tras crash simulado".to_owned(),
            source,
        })?;
        let insp = inspeccionar_fmp4(&bytes)?;
        assert!(insp.has_ftyp && insp.has_moov);
        assert!(insp.playable_duration_ms() >= 3_900);
        let _ = std::fs::remove_dir_all(&dir);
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

    #[test]
    fn muxer_asincrono_respeta_ruta_part_existente_sin_duplicar_sufijo() -> Result<(), MambaError> {
        let dir =
            std::env::temp_dir().join(format!("mamba_mux_doble_part_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let parte = dir.join("clip.mp4.mamba.part");
        let doble = dir.join("clip.mp4.mamba.part.mamba.part");
        let cfg = Fmp4MuxerConfig::estandar(1280, 720, 60, VideoCodec::H264);
        let muxer = AsyncFmp4Muxer::crear_archivo(&parte, cfg)?;
        for pkt in generar_paquetes_h264(120, 60, 2) {
            muxer.enviar_bloqueante(pkt)?;
        }
        let _stats = muxer.finalizar()?;
        assert!(
            parte.exists(),
            "el .mamba.part debe quedar en la ruta indicada"
        );
        assert!(!doble.exists(), "no debe anexarse un segundo .mamba.part");
        let bytes = std::fs::read(&parte).map_err(|source| MambaError::Io {
            contexto: "leer .mamba.part sin sufijo duplicado".to_owned(),
            source,
        })?;
        let insp = inspeccionar_fmp4(&bytes)?;
        assert!(insp.has_ftyp && insp.has_moov);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn rechaza_finalizar_fmp4_solo_con_audio() -> Result<(), MambaError> {
        let pistas = vec![AudioTrackConfig::estandar(
            TrackIndex::new(1)?,
            "Master Mix",
            AudioCodec::AacLc,
            BitrateKbps(128),
        )];
        let cfg =
            Fmp4MuxerConfig::estandar(1280, 720, 60, VideoCodec::H264).con_pistas_audio(pistas)?;
        let mut muxer = Fmp4Muxer::nuevo(Cursor::new(Vec::new()), cfg)?;
        muxer.escribir_paquete_audio(&EncodedAudioPacket {
            track: TrackIndex::new(1)?,
            pts: Hns::ZERO,
            duration: Hns(213_333),
            codec: AudioCodec::AacLc,
            data: vec![0xAA, 0xBB, 0xCC],
            codec_private_data: None,
        })?;
        let res = muxer.finalizar();
        assert!(matches!(res, Err(MambaError::Muxer { .. })));
        Ok(())
    }
}
