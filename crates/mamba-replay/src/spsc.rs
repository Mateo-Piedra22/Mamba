//! Actor **SPSC / propietario único** para el hot path de Instant Replay sin lock externo.
//!
//! El [`ReplayRingBuffer`] sigue siendo de propiedad única (`&mut self`), pero en lugar de
//! compartirlo bajo un `Mutex`/`RwLock` desde el hilo de captura, este módulo separa:
//! - [`ReplayIngesta`]: handle clonable y thread-safe que sólo encola paquetes/comandos en un
//!   canal acotado (`try_enviar_video`/`try_enviar_audio` no bloquean ni tocan el ring).
//! - [`ReplayWorker`]: hilo propietario exclusivo del [`ReplayRingBuffer`], que aplica los
//!   paquetes en orden FIFO y atiende consultas de stats, bookmarks, clear y planes de volcado.
//!
//! Así el hilo de captura nunca espera por el lock del buffer ni por la E/S del Disk Ring; el
//! único costo del hot path es un envío acotado al canal (con contador de descartes si se llena).
//! El volcado se planifica en el hilo propietario con [`ReplayIngesta::solicitar_dump`] y el
//! [`DumpPlan`] resultante se ejecuta fuera del actor, en el hilo que elija el daemon.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};

use mamba_common::audio::EncodedAudioPacket;
use mamba_common::error::MambaError;
use mamba_common::media::EncodedVideoPacket;
use tracing::{debug, warn};

use crate::gop::ReplayBookmark;
use crate::ring::{DumpPlan, ReplayBufferConfig, ReplayRingBuffer, ReplayStats};

enum ComandoReplay {
    Video(EncodedVideoPacket),
    Audio(EncodedAudioPacket),
    Bookmark {
        label: Option<String>,
        respuesta: SyncSender<ReplayBookmark>,
    },
    Stats {
        respuesta: SyncSender<ReplayStats>,
    },
    Dump {
        requested: Option<u32>,
        respuesta: SyncSender<Result<DumpPlan, MambaError>>,
    },
    ActualizarDuracion {
        secs: u32,
        respuesta: SyncSender<Result<(), MambaError>>,
    },
    Clear {
        respuesta: SyncSender<Result<(), MambaError>>,
    },
    Terminar,
}

fn error_worker_detenido() -> MambaError {
    MambaError::Replay {
        detalle: "el hilo propietario del Replay ya no está activo".to_owned(),
    }
}

/// Handle de ingesta **sin lock externo** hacia el hilo propietario del ring buffer.
///
/// Es `Clone + Send + Sync`; el uso recomendado es un único productor (captura) llamando a
/// [`Self::try_enviar_video`]/[`Self::try_enviar_audio`] en el hot path. Si la cola acotada se
/// llena, esos métodos devuelven `Ok(false)` y suman al contador [`Self::descartes_cola`] sin
/// bloquear ni entrar en pánico. Para backpressure explícito existen [`Self::enviar_video`] y
/// [`Self::enviar_audio`] (bloquean sólo por cola llena, nunca por el ring).
#[derive(Clone)]
pub struct ReplayIngesta {
    tx: SyncSender<ComandoReplay>,
    descartes_cola: Arc<AtomicU64>,
    errores_push: Arc<AtomicU64>,
}

impl fmt::Debug for ReplayIngesta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplayIngesta")
            .field(
                "descartes_cola",
                &self.descartes_cola.load(Ordering::Relaxed),
            )
            .field("errores_push", &self.errores_push.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl ReplayIngesta {
    fn enviar(&self, comando: ComandoReplay) -> Result<(), MambaError> {
        self.tx.send(comando).map_err(|_| error_worker_detenido())
    }

    fn intentar(&self, comando: ComandoReplay) -> Result<bool, MambaError> {
        match self.tx.try_send(comando) {
            Ok(()) => Ok(true),
            Err(mpsc::TrySendError::Full(_)) => {
                self.descartes_cola.fetch_add(1, Ordering::Relaxed);
                Ok(false)
            }
            Err(mpsc::TrySendError::Disconnected(_)) => Err(error_worker_detenido()),
        }
    }

    /// Intenta encolar un paquete de video sin bloquear ni tocar el ring buffer.
    ///
    /// Devuelve `Ok(true)` si se aceptó en la cola, `Ok(false)` si la cola acotada está llena
    /// (se incrementa [`Self::descartes_cola`]) o error si el hilo propietario ya terminó.
    pub fn try_enviar_video(&self, packet: EncodedVideoPacket) -> Result<bool, MambaError> {
        self.intentar(ComandoReplay::Video(packet))
    }

    /// Intenta encolar un paquete de audio sin bloquear ni tocar el ring buffer.
    pub fn try_enviar_audio(&self, packet: EncodedAudioPacket) -> Result<bool, MambaError> {
        self.intentar(ComandoReplay::Audio(packet))
    }

    /// Encola un paquete de video aplicando backpressure por cola llena (nunca lock del ring).
    pub fn enviar_video(&self, packet: EncodedVideoPacket) -> Result<(), MambaError> {
        self.enviar(ComandoReplay::Video(packet))
    }

    /// Encola un paquete de audio aplicando backpressure por cola llena.
    pub fn enviar_audio(&self, packet: EncodedAudioPacket) -> Result<(), MambaError> {
        self.enviar(ComandoReplay::Audio(packet))
    }

    /// Cantidad acumulada de paquetes descartados por cola llena en los métodos `try_`.
    #[must_use]
    pub fn descartes_cola(&self) -> u64 {
        self.descartes_cola.load(Ordering::Relaxed)
    }

    /// Cantidad acumulada de errores devueltos por `push_video`/`push_audio` en el hilo propietario.
    #[must_use]
    pub fn errores_push(&self) -> u64 {
        self.errores_push.load(Ordering::Relaxed)
    }

    /// Inserta un bookmark en el hilo propietario y devuelve el marcador creado.
    pub fn add_bookmark(&self, label: Option<String>) -> Result<ReplayBookmark, MambaError> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.enviar(ComandoReplay::Bookmark {
            label,
            respuesta: tx,
        })?;
        rx.recv().map_err(|_| error_worker_detenido())
    }

    /// Consulta las estadísticas actuales del ring buffer (incluye flush del Disk Ring).
    pub fn stats(&self) -> Result<ReplayStats, MambaError> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.enviar(ComandoReplay::Stats { respuesta: tx })?;
        rx.recv().map_err(|_| error_worker_detenido())
    }

    /// Solicita un [`DumpPlan`] liviano al hilo propietario; la ejecución del volcado debe
    /// hacerse fuera del actor con [`DumpPlan::for_each_gop`] o [`DumpPlan::for_each_paquete`].
    pub fn solicitar_dump(&self, requested: Option<u32>) -> Result<DumpPlan, MambaError> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.enviar(ComandoReplay::Dump {
            requested,
            respuesta: tx,
        })?;
        rx.recv().map_err(|_| error_worker_detenido())?
    }

    /// Actualiza la duración objetivo del buffer en el hilo propietario.
    pub fn actualizar_duracion_secs(&self, secs: u32) -> Result<(), MambaError> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.enviar(ComandoReplay::ActualizarDuracion {
            secs,
            respuesta: tx,
        })?;
        rx.recv().map_err(|_| error_worker_detenido())?
    }

    /// Vacía completamente el buffer en el hilo propietario.
    pub fn clear(&self) -> Result<(), MambaError> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.enviar(ComandoReplay::Clear { respuesta: tx })?;
        rx.recv().map_err(|_| error_worker_detenido())?
    }
}

/// Hilo propietario exclusivo de un [`ReplayRingBuffer`].
///
/// Se crea con [`Self::iniciar`], que devuelve el par `(ReplayIngesta, ReplayWorker)`. El worker
/// procesa comandos FIFO hasta [`Self::detener`] o hasta que se destruye en `Drop`.
pub struct ReplayWorker {
    tx: SyncSender<ComandoReplay>,
    hilo: Option<JoinHandle<()>>,
}

impl fmt::Debug for ReplayWorker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplayWorker")
            .field("activo", &self.hilo.is_some())
            .finish_non_exhaustive()
    }
}

impl ReplayWorker {
    /// Construye el ring buffer y lanza el hilo propietario con una cola acotada de comandos.
    pub fn iniciar(
        config: ReplayBufferConfig,
        capacidad_cola: usize,
    ) -> Result<(ReplayIngesta, Self), MambaError> {
        if capacidad_cola == 0 {
            return Err(MambaError::Validacion {
                campo: "replay.capacidad_cola_spsc".to_owned(),
                detalle: "la capacidad de la cola SPSC del Replay debe ser mayor a cero".to_owned(),
            });
        }
        let mut ring = ReplayRingBuffer::nuevo(config)?;
        let (tx, rx) = mpsc::sync_channel::<ComandoReplay>(capacidad_cola);
        let descartes_cola = Arc::new(AtomicU64::new(0));
        let errores_push = Arc::new(AtomicU64::new(0));
        let errores_hilo = Arc::clone(&errores_push);
        let hilo = thread::Builder::new()
            .name("mamba-replay-ring".to_owned())
            .spawn(move || bucle_propietario(&mut ring, &rx, errores_hilo))
            .map_err(|source| MambaError::Io {
                contexto: "lanzar hilo propietario del Replay".to_owned(),
                source,
            })?;
        let ingesta = ReplayIngesta {
            tx: tx.clone(),
            descartes_cola,
            errores_push,
        };
        Ok((
            ingesta,
            Self {
                tx,
                hilo: Some(hilo),
            },
        ))
    }

    fn cerrar(&mut self) -> Result<(), MambaError> {
        let _ = self.tx.send(ComandoReplay::Terminar);
        if let Some(hilo) = self.hilo.take() {
            hilo.join().map_err(|_| MambaError::Replay {
                detalle: "el hilo propietario del Replay terminó con pánico".to_owned(),
            })?;
        }
        Ok(())
    }

    /// Detiene el hilo propietario, vacía el ring (incluidos archivos temporales) y espera su fin.
    pub fn detener(mut self) -> Result<(), MambaError> {
        self.cerrar()
    }
}

impl Drop for ReplayWorker {
    fn drop(&mut self) {
        if let Err(err) = self.cerrar() {
            warn!(error = %err, "Error deteniendo el hilo propietario del Replay en Drop");
        }
    }
}

fn bucle_propietario(
    ring: &mut ReplayRingBuffer,
    rx: &Receiver<ComandoReplay>,
    errores_push: Arc<AtomicU64>,
) {
    while let Ok(comando) = rx.recv() {
        match comando {
            ComandoReplay::Video(packet) => {
                if let Err(err) = ring.push_video(packet) {
                    errores_push.fetch_add(1, Ordering::Relaxed);
                    warn!(error = %err, "No se pudo encolar paquete de video en el Replay");
                }
            }
            ComandoReplay::Audio(packet) => {
                if let Err(err) = ring.push_audio(packet) {
                    errores_push.fetch_add(1, Ordering::Relaxed);
                    warn!(error = %err, "No se pudo encolar paquete de audio en el Replay");
                }
            }
            ComandoReplay::Bookmark { label, respuesta } => {
                let bookmark = ring.add_bookmark(label);
                if respuesta.send(bookmark).is_err() {
                    debug!("El solicitante del bookmark de Replay ya no está esperando");
                }
            }
            ComandoReplay::Stats { respuesta } => {
                let stats = ring.stats();
                if respuesta.send(stats).is_err() {
                    debug!("El solicitante de stats de Replay ya no está esperando");
                }
            }
            ComandoReplay::Dump {
                requested,
                respuesta,
            } => {
                let plan = ring.planificar_dump(requested);
                if respuesta.send(plan).is_err() {
                    debug!("El solicitante del volcado de Replay ya no está esperando");
                }
            }
            ComandoReplay::ActualizarDuracion { secs, respuesta } => {
                let resultado = ring.actualizar_duracion_secs(secs);
                if respuesta.send(resultado).is_err() {
                    debug!("El solicitante de duración de Replay ya no está esperando");
                }
            }
            ComandoReplay::Clear { respuesta } => {
                let resultado = ring.clear();
                if respuesta.send(resultado).is_err() {
                    debug!("El solicitante de clear de Replay ya no está esperando");
                }
            }
            ComandoReplay::Terminar => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mamba_common::config::VideoCodec;
    use mamba_common::constants::HNS_PER_SECOND;
    use mamba_common::types::Hns;
    use std::sync::Barrier;

    fn assert_send<T: Send>() {}
    fn assert_send_sync<T: Send + Sync>() {}

    fn crear_video(idx: u64) -> EncodedVideoPacket {
        let dur = Hns(HNS_PER_SECOND / 30);
        let pts = Hns(i64::try_from(idx).unwrap_or(0) * dur.raw());
        EncodedVideoPacket {
            pts,
            dts: pts,
            duration: dur,
            is_keyframe: idx.is_multiple_of(30),
            codec: VideoCodec::H264,
            data: vec![if idx.is_multiple_of(30) { 0x65 } else { 0x41 }; 128],
            codec_private_data: if idx == 0 {
                Some(vec![0, 0, 0, 1, 0x67])
            } else {
                None
            },
        }
    }

    #[test]
    fn tipos_replay_son_send_y_la_ingesta_sync() {
        assert_send_sync::<ReplayIngesta>();
        assert_send::<ReplayWorker>();
        assert_send::<ReplayRingBuffer>();
        assert_send_sync::<DumpPlan>();
    }

    #[test]
    fn spsc_sin_lock_entrega_todos_los_paquetes_permite_dump_concurrente_y_mueve_el_plan()
    -> Result<(), MambaError> {
        let cfg = ReplayBufferConfig::ram(15);
        let (ingesta, worker) = ReplayWorker::iniciar(cfg, 64)?;
        let barrera = Arc::new(Barrier::new(2));
        let ingesta_productor = ingesta.clone();
        let barrera_productor = Arc::clone(&barrera);
        let total_frames = 40u64 * 30;
        let productor = thread::Builder::new()
            .name("test-productor-replay".to_owned())
            .spawn(move || -> Result<usize, MambaError> {
                barrera_productor.wait();
                let mut aceptados = 0usize;
                for idx in 0..total_frames {
                    let packet = crear_video(idx);
                    loop {
                        if ingesta_productor.try_enviar_video(packet.clone())? {
                            aceptados += 1;
                            break;
                        }
                        thread::yield_now();
                    }
                    if idx.is_multiple_of(30) {
                        let audio = mamba_common::audio::EncodedAudioPacket {
                            track: mamba_common::types::TrackIndex::MASTER,
                            pts: packet.pts,
                            duration: Hns(HNS_PER_SECOND / 10),
                            codec: mamba_common::audio::AudioCodec::AacLc,
                            data: vec![0xAA; 64],
                            codec_private_data: None,
                        };
                        loop {
                            if ingesta_productor.try_enviar_audio(audio.clone())? {
                                break;
                            }
                            thread::yield_now();
                        }
                    }
                }
                Ok(aceptados)
            })
            .map_err(|source| MambaError::Io {
                contexto: "lanzar productor de prueba SPSC".to_owned(),
                source,
            })?;

        barrera.wait();
        let mut planes_ok = 0usize;
        for _ in 0..20 {
            let stats = ingesta.stats()?;
            assert_eq!(stats.disk_writes, 0);
            assert_eq!(
                stats.effective_storage_mode,
                mamba_common::config::ReplayStorageMode::Ram
            );
            if ingesta.solicitar_dump(Some(15)).is_ok() {
                planes_ok += 1;
            }
            thread::yield_now();
        }

        let aceptados = productor.join().map_err(|_| MambaError::Replay {
            detalle: "el productor de prueba SPSC terminó con pánico".to_owned(),
        })??;
        assert_eq!(aceptados, usize::try_from(total_frames).unwrap_or(0));
        assert!(
            planes_ok >= 1,
            "debe poder planificarse un dump durante la captura"
        );

        let stats = ingesta.stats()?;
        assert_eq!(ingesta.errores_push(), 0);
        assert_eq!(stats.discarded_packets, 0);
        assert!(stats.gops_stored >= 1);
        assert!(stats.gops_evicted >= 1);
        assert!(stats.ram_bytes > 0);

        let plan = ingesta.solicitar_dump(Some(15))?;
        let gops_planificados = plan.gops_planificados();
        let resumen = thread::Builder::new()
            .name("test-dump-replay".to_owned())
            .spawn(move || -> Result<crate::ring::DumpResumen, MambaError> {
                let mut gops = 0usize;
                let resumen = plan.for_each_gop(&mut |gop| {
                    gops += 1;
                    assert!(!gop.video.is_empty());
                    assert!(gop.video[0].is_keyframe);
                    Ok(())
                })?;
                assert_eq!(gops, resumen.gops_volcados);
                Ok(resumen)
            })
            .map_err(|source| MambaError::Io {
                contexto: "lanzar ejecutor del plan de volcado".to_owned(),
                source,
            })?
            .join()
            .map_err(|_| MambaError::Replay {
                detalle: "el hilo de volcado de prueba terminó con pánico".to_owned(),
            })??;
        assert!(resumen.gops_volcados >= 1);
        assert!(resumen.gops_volcados <= gops_planificados);
        assert!(resumen.origin_pts.raw() >= 0);

        worker.detener()?;
        Ok(())
    }
}
