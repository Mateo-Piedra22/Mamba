//! Capturadores nativos WASAPI (Process Loopback por árbol de PID, Modo Exclusión y Micrófono).
//!
//! - Soporta `ActivateAudioInterfaceAsync` con `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK`
//!   (`PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE` y `EXCLUDE_TARGET_PROCESS_TREE`)
//!   en Windows 10 Build 20348+ / Windows 11.
//! - Soporta captura de micrófono (`eCapture`) y fallback de salida clásica (`eRender`).
//! - El loop de captura corre en hilo MMCSS `"Pro Audio"` empujando muestras Float32 estéreo
//!   48 kHz directo al `rtrb::Producer<f32>` sin alocaciones ni `Mutex::lock()`.

use core::ffi::c_void;
use core::mem::size_of;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use mamba_common::audio::AudioCaptureMode;
use mamba_common::constants::AUDIO_SAMPLE_RATE_HZ;
use mamba_common::error::MambaError;
use mamba_common::types::Pid;
use rtrb::Producer;
use tracing::{debug, warn};
use windows::Win32::Foundation::WAIT_OBJECT_0;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_IN_USE,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync,
    IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0, eCapture, eCommunications,
    eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0};
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, IAgileObject, IAgileObject_Impl,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use windows::Win32::System::Variant::{VT_BLOB, VT_EMPTY};
use windows::core::{HRESULT, Interface, Ref, Result as WinResult, implement};

use crate::sys::guards::{AudioComGuard, MmcssGuard, Win32HandleGuard};
use crate::sys::sessions::AudioTopologySignals;

/// Configuración para abrir un capturador WASAPI real en hilo MMCSS `"Pro Audio"`.
#[derive(Debug, Clone)]
pub enum WasapiCaptureTarget {
    /// Captura el árbol de procesos del PID (o excluye ese árbol si `mode == ExcludeTree`).
    ProcessLoopback {
        /// PID raíz deduplicado.
        pid: Pid,
        /// `IncludeTree` / `IncludeTreeRoot` o `ExcludeTree`.
        mode: AudioCaptureMode,
    },
    /// Captura el dispositivo de salida predeterminado (fallback Windows 10 < 20348).
    DefaultRenderLoopback,
    /// Captura el micrófono predeterminado del usuario.
    DefaultMicrophone,
}

/// Estado de salud observable de un capturador WASAPI activo.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CaptureHealth {
    /// El endpoint fue invalidado (hot-swap de audio) y el capturador se está reinicializando.
    pub invalidated: bool,
    /// Una app externa bloqueó el dispositivo en Modo Exclusivo.
    pub exclusive_conflict: bool,
    /// Errores transitorios de captura (`GetBuffer`/`Initialize`/etc.) contabilizados.
    pub capture_errors: u64,
    /// Frames estéreo descartados porque el ring SPSC estaba lleno.
    pub frames_dropped: u64,
    /// Paquetes con `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY`.
    pub discontinuities: u64,
}

/// Capturador WASAPI en ejecución sobre su hilo MMCSS `"Pro Audio"`.
pub struct WasapiCaptureHandle {
    stop_flag: Arc<AtomicBool>,
    /// Señal atómica si el endpoint fue invalidado por hot-swap (no se limpia sola).
    device_invalidated: Arc<AtomicBool>,
    /// Señal atómica si una app externa bloqueó el dispositivo en Exclusive Mode.
    exclusive_mode_conflict: Arc<AtomicBool>,
    capture_errors: Arc<AtomicU64>,
    frames_dropped: Arc<AtomicU64>,
    discontinuities: Arc<AtomicU64>,
    worker: Option<JoinHandle<()>>,
}

impl WasapiCaptureHandle {
    /// Inicia el hilo capturador WASAPI MMCSS `"Pro Audio"` escribiendo al `Producer<f32>` SPSC.
    pub fn iniciar(
        target: WasapiCaptureTarget,
        producer: Producer<f32>,
        signals: Arc<AudioTopologySignals>,
    ) -> Result<Self, MambaError> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let device_invalidated = Arc::new(AtomicBool::new(false));
        let exclusive_mode_conflict = Arc::new(AtomicBool::new(false));
        let capture_errors = Arc::new(AtomicU64::new(0));
        let frames_dropped = Arc::new(AtomicU64::new(0));
        let discontinuities = Arc::new(AtomicU64::new(0));

        let stop_w = Arc::clone(&stop_flag);
        let inv_w = Arc::clone(&device_invalidated);
        let exc_w = Arc::clone(&exclusive_mode_conflict);
        let err_w = Arc::clone(&capture_errors);
        let drop_w = Arc::clone(&frames_dropped);
        let disc_w = Arc::clone(&discontinuities);

        let worker = thread::Builder::new()
            .name("mamba-wasapi-cap".to_owned())
            .spawn(move || {
                ejecutar_hilo_wasapi(
                    target, producer, &stop_w, &inv_w, &exc_w, &err_w, &drop_w, &disc_w, &signals,
                );
            })
            .map_err(|source| MambaError::Io {
                contexto: "lanzar hilo de captura WASAPI".to_owned(),
                source,
            })?;

        Ok(Self {
            stop_flag,
            device_invalidated,
            exclusive_mode_conflict,
            capture_errors,
            frames_dropped,
            discontinuities,
            worker: Some(worker),
        })
    }

    /// Indica si el dispositivo se invalidó (hot-swap de auriculares/micrófono).
    #[must_use]
    pub fn fue_invalidado(&self) -> bool {
        self.device_invalidated.load(Ordering::Acquire)
    }

    /// Indica si se detectó conflicto de Modo Exclusivo en el dispositivo.
    #[must_use]
    pub fn hay_conflicto_exclusivo(&self) -> bool {
        self.exclusive_mode_conflict.load(Ordering::Acquire)
    }

    /// Instantánea consistente del estado de salud de la captura.
    #[must_use]
    pub fn salud(&self) -> CaptureHealth {
        CaptureHealth {
            invalidated: self.device_invalidated.load(Ordering::Acquire),
            exclusive_conflict: self.exclusive_mode_conflict.load(Ordering::Acquire),
            capture_errors: self.capture_errors.load(Ordering::Relaxed),
            frames_dropped: self.frames_dropped.load(Ordering::Relaxed),
            discontinuities: self.discontinuities.load(Ordering::Relaxed),
        }
    }

    /// Detiene ordenadamente el hilo de captura WASAPI.
    pub fn detener(mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WasapiCaptureHandle {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

struct SendAudioClient(IAudioClient);

// SAFETY: `IAudioClient` activado mediante `ActivateAudioInterfaceAsync` en un apartamento
// COM MTA (`IAgileObject`) se transfiere una única vez del callback de completado al hilo
// que espera sobre el Win32 Event compartido.
unsafe impl Send for SendAudioClient {}

/// Evento Win32 compartido entre el hilo que espera y el callback COM asíncrono.
///
/// El callback mantiene un `Arc` del evento: si la espera expira, el evento sigue vivo hasta
/// que Windows libera el handler al completar la activación, evitando `SetEvent` sobre un
/// handle cerrado o reutilizado.
struct SharedActivationEvent(Win32HandleGuard);

// SAFETY: `HANDLE` de evento Win32 es un objeto kernel seguro de usar entre hilos.
unsafe impl Send for SharedActivationEvent {}
// SAFETY: `SetEvent`/`WaitForSingleObject` sobre un evento manual-reset son thread-safe.
unsafe impl Sync for SharedActivationEvent {}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct ProcessLoopbackActivationHandler {
    event: Arc<SharedActivationEvent>,
    result: Arc<Mutex<Option<Result<SendAudioClient, MambaError>>>>,
}

// SAFETY: `event` es un `Arc` de un handle Win32 válido y `result` está protegido por `Arc<Mutex<...>>`.
unsafe impl Send for ProcessLoopbackActivationHandler {}
// SAFETY: acceso exclusivo sincronizado por Win32 Event y Mutex en la fase de inicialización (no hot path).
unsafe impl Sync for ProcessLoopbackActivationHandler {}

impl IAgileObject_Impl for ProcessLoopbackActivationHandler_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for ProcessLoopbackActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        activateoperation: Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> WinResult<()> {
        let outcome = (|| -> Result<SendAudioClient, MambaError> {
            let op = activateoperation
                .as_ref()
                .ok_or_else(|| MambaError::Audio {
                    detalle: "ActivateCompleted recibió operación nula".to_owned(),
                })?;
            let mut hr_res = HRESULT(0);
            let mut unk = None;
            // SAFETY: `op` es una operación COM válida completada por Windows Audio.
            unsafe { op.GetActivateResult(&mut hr_res, &mut unk) }.map_err(|e| {
                MambaError::Audio {
                    detalle: format!("GetActivateResult falló: {e}"),
                }
            })?;
            hr_res.ok().map_err(|e| MambaError::Audio {
                detalle: format!("activación WASAPI Process Loopback rechazada: {e}"),
            })?;
            let iface = unk.ok_or_else(|| MambaError::Audio {
                detalle: "ActivateAudioInterfaceAsync devolvió interfaz nula".to_owned(),
            })?;
            let client = iface
                .cast::<IAudioClient>()
                .map_err(|e| MambaError::Audio {
                    detalle: format!("no se pudo convertir a IAudioClient: {e}"),
                })?;
            Ok(SendAudioClient(client))
        })();

        if let Ok(mut guard) = self.result.lock() {
            *guard = Some(outcome);
        }
        // SAFETY: `self.event` permanece vivo mientras el handler COM exista y señala la espera.
        let _ = unsafe { SetEvent(self.event.0.raw()) };
        Ok(())
    }
}

/// Guarda RAII de un `PROPVARIANT` `VT_BLOB` que apunta a un buffer en pila.
///
/// En `Drop` anula el blob y marca `VT_EMPTY` para que el destructor de `PROPVARIANT` no llame
/// `CoTaskMemFree` sobre memoria de pila.
struct PropVariantBlobGuard {
    prop: PROPVARIANT,
}

impl PropVariantBlobGuard {
    fn nuevo_pila(params: &mut AUDIOCLIENT_ACTIVATION_PARAMS) -> Self {
        let mut prop = PROPVARIANT::default();
        // SAFETY: inicializamos la unión `VT_BLOB` apuntando a `params` (vive en el llamador
        // hasta después del `Drop` de este guard) con el tamaño exacto del struct.
        unsafe {
            let inner = PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: std::mem::zeroed(),
            };
            prop.Anonymous = PROPVARIANT_0 {
                Anonymous: std::mem::ManuallyDrop::new(inner),
            };
            (*prop.Anonymous.Anonymous).Anonymous.blob = BLOB {
                cbSize: u32::try_from(size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>()).unwrap_or(0),
                pBlobData: (params as *mut AUDIOCLIENT_ACTIVATION_PARAMS).cast::<u8>(),
            };
        }
        Self { prop }
    }
}

impl Drop for PropVariantBlobGuard {
    fn drop(&mut self) {
        // SAFETY: ponemos `VT_EMPTY` y blob nulo antes de que corra el Drop de `PROPVARIANT`.
        unsafe {
            (*self.prop.Anonymous.Anonymous).vt = VT_EMPTY;
            (*self.prop.Anonymous.Anonymous).Anonymous.blob = BLOB {
                cbSize: 0,
                pBlobData: std::ptr::null_mut(),
            };
        }
    }
}

/// Abre un `IAudioClient` usando `ActivateAudioInterfaceAsync` en modo Process Loopback.
pub fn activar_process_loopback(pid: Pid, exclude: bool) -> Result<IAudioClient, MambaError> {
    let mode = if exclude {
        PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
    } else {
        PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
    };

    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid.raw(),
                ProcessLoopbackMode: mode,
            },
        },
    };

    // El evento se crea antes del blob y se comparte con el callback COM mediante Arc.
    // SAFETY: crea un evento manual-reset Win32 liberado por `Win32HandleGuard`.
    let event =
        unsafe { CreateEventW(None, true, false, None) }.map_err(|e| MambaError::Audio {
            detalle: format!("CreateEventW falló para Process Loopback: {e}"),
        })?;
    let event_shared = Arc::new(SharedActivationEvent(Win32HandleGuard(event)));

    let prop_guard = PropVariantBlobGuard::nuevo_pila(&mut params);

    let result_slot: Arc<Mutex<Option<Result<SendAudioClient, MambaError>>>> =
        Arc::new(Mutex::new(None));
    let handler: IActivateAudioInterfaceCompletionHandler = ProcessLoopbackActivationHandler {
        event: Arc::clone(&event_shared),
        result: Arc::clone(&result_slot),
    }
    .into();

    // `_op` mantiene viva la operación; Windows también conserva una referencia al handler hasta
    // invocar `ActivateCompleted`, por lo que el evento sigue válido aunque expirase la espera.
    // SAFETY: `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` es el identificador oficial de Microsoft,
    // `prop_guard` es válido durante la invocación y `handler` implementa `IAgileObject`.
    let _op = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&prop_guard.prop),
            &handler,
        )
    }
    .map_err(|e| MambaError::Audio {
        detalle: format!(
            "ActivateAudioInterfaceAsync falló para PID {}: {e}",
            pid.raw()
        ),
    })?;

    // SAFETY: esperamos hasta 2 segundos la activación asíncrona; el handler compartido mantiene
    // el evento vivo si el callback llega tarde.
    let wait = unsafe { WaitForSingleObject(event_shared.0.raw(), 2_000) };
    drop(prop_guard);

    if wait != WAIT_OBJECT_0 {
        return Err(MambaError::Audio {
            detalle: format!(
                "tiempo de espera agotado activando Process Loopback para PID {}",
                pid.raw()
            ),
        });
    }

    result_slot
        .lock()
        .ok()
        .and_then(|mut g| g.take())
        .ok_or_else(|| MambaError::Audio {
            detalle: "ActivateAudioInterfaceAsync concluyó sin resultado".to_owned(),
        })?
        .map(|wrapped| wrapped.0)
}

fn crear_formato_f32_48k_stereo() -> WAVEFORMATEXTENSIBLE {
    let channels = 2u16;
    let bits_per_sample = 32u16;
    let block_align = channels * (bits_per_sample / 8); // 8 bytes
    let avg_bytes_per_sec = AUDIO_SAMPLE_RATE_HZ * u32::from(block_align);

    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: u16::try_from(WAVE_FORMAT_EXTENSIBLE).unwrap_or(0xFFFE),
            nChannels: channels,
            nSamplesPerSec: AUDIO_SAMPLE_RATE_HZ,
            nAvgBytesPerSec: avg_bytes_per_sec,
            nBlockAlign: block_align,
            wBitsPerSample: bits_per_sample,
            cbSize: 22,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: 32,
        },
        dwChannelMask: 0x0000_0003, // SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT
        SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    }
}

fn abrir_audio_client(target: &WasapiCaptureTarget) -> Result<(IAudioClient, bool), MambaError> {
    match target {
        WasapiCaptureTarget::ProcessLoopback { pid, mode } => {
            let exclude = matches!(mode, AudioCaptureMode::ExcludeTree);
            let client = activar_process_loopback(*pid, exclude)?;
            Ok((client, true))
        }
        WasapiCaptureTarget::DefaultRenderLoopback => {
            // SAFETY: instancia estándar de `MMDeviceEnumerator` en hilo COM MTA.
            let enumerator: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(
                    |e| MambaError::Audio {
                        detalle: format!("CoCreateInstance(MMDeviceEnumerator) falló: {e}"),
                    },
                )?;
            // SAFETY: solicita dispositivo de reproducción por defecto.
            let device =
                unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.map_err(|e| {
                    MambaError::Audio {
                        detalle: format!("no hay dispositivo de reproducción por defecto: {e}"),
                    }
                })?;
            // SAFETY: activa `IAudioClient` sobre el endpoint de reproducción.
            let client: IAudioClient =
                unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|e| MambaError::Audio {
                    detalle: format!("Activate(IAudioClient) falló: {e}"),
                })?;
            Ok((client, true))
        }
        WasapiCaptureTarget::DefaultMicrophone => {
            // SAFETY: instancia estándar de `MMDeviceEnumerator`.
            let enumerator: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(
                    |e| MambaError::Audio {
                        detalle: format!("CoCreateInstance(MMDeviceEnumerator) falló: {e}"),
                    },
                )?;
            // SAFETY: intentamos primero micrófono de comunicaciones y luego consola por defecto.
            let device = unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eCommunications) }
                .or_else(|_| unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) })
                .map_err(|e| MambaError::Audio {
                    detalle: format!("no hay micrófono activo detectado en Windows: {e}"),
                })?;
            // SAFETY: activa `IAudioClient` sobre el endpoint de captura de micrófono.
            let client: IAudioClient =
                unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|e| MambaError::Audio {
                    detalle: format!("Activate(IAudioClient mic) falló: {e}"),
                })?;
            Ok((client, false))
        }
    }
}

/// Empuja frames estéreo completos al ring SPSC; nunca corta a mitad de frame L/R.
///
/// Devuelve la cantidad de frames descartados por ring lleno.
fn empujar_frames_estereo(producer: &mut Producer<f32>, samples: &[f32]) -> u64 {
    let total_frames = samples.len() / 2;
    let mut descartados = 0u64;
    for (idx, frame) in samples.chunks_exact(2).enumerate() {
        // Verificar espacio para ambos canales antes de empujar evita desalineación L/R.
        if producer.slots() < 2 {
            descartados = u64::try_from(total_frames - idx).unwrap_or(u64::MAX);
            break;
        }
        let _ = producer.push(frame[0]);
        let _ = producer.push(frame[1]);
    }
    descartados
}

fn empujar_silencio_estereo(producer: &mut Producer<f32>, total_frames: usize) -> u64 {
    let mut descartados = 0u64;
    for idx in 0..total_frames {
        if producer.slots() < 2 {
            descartados = u64::try_from(total_frames - idx).unwrap_or(u64::MAX);
            break;
        }
        let _ = producer.push(0.0);
        let _ = producer.push(0.0);
    }
    descartados
}

fn formato_float_estereo_ptr(fmt: *const WAVEFORMATEX) -> bool {
    if fmt.is_null() {
        return false;
    }
    // SAFETY: `fmt` apunta a un WAVEFORMATEX válido devuelto por WASAPI.
    let wfx = unsafe { &*fmt };
    if wfx.nChannels != 2 || wfx.wBitsPerSample != 32 {
        return false;
    }
    // WAVE_FORMAT_IEEE_FLOAT = 0x0003; WAVE_FORMAT_EXTENSIBLE = 0xFFFE.
    if wfx.wFormatTag == 0x0003 {
        return true;
    }
    if wfx.wFormatTag != 0xFFFE || wfx.cbSize < 22 {
        return false;
    }
    // SAFETY: el formato declaró `WAVE_FORMAT_EXTENSIBLE` con extensión de 22 bytes; el campo
    // `SubFormat` puede estar desalineado dentro del struct empaquetado, se copia con read_unaligned.
    let subformat = unsafe {
        let ext = fmt.cast::<WAVEFORMATEXTENSIBLE>();
        std::ptr::read_unaligned(std::ptr::addr_of!((*ext).SubFormat))
    };
    subformat == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
}

fn inicializar_cliente(client: &IAudioClient, flags: u32) -> Result<(), windows::core::Error> {
    let format = crear_formato_f32_48k_stereo();
    // SAFETY: `format.Format` apunta al `WAVEFORMATEXTENSIBLE` válido en pila.
    let inicial = unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            200_000,
            0,
            (&format as *const WAVEFORMATEXTENSIBLE).cast::<WAVEFORMATEX>(),
            None,
        )
    };
    if inicial.is_ok() {
        return Ok(());
    }
    // Fallback con el formato de mezcla del endpoint si AUTOCONVERTPCM no fue aceptado.
    // SAFETY: `GetMixFormat` devuelve un bloque asignado con `CoTaskMemAlloc`.
    if let Ok(mix_ptr) = unsafe { client.GetMixFormat() }
        && !mix_ptr.is_null()
    {
        let es_compatible = formato_float_estereo_ptr(mix_ptr);
        let mut reintento_ok = false;
        if es_compatible {
            // SAFETY: `mix_ptr` es un WAVEFORMATEX válido del endpoint.
            reintento_ok = unsafe {
                client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, mix_ptr, None)
            }
            .is_ok();
        }
        // SAFETY: libera el bloque devuelto por GetMixFormat.
        unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };
        if reintento_ok {
            return Ok(());
        }
    }
    inicial
}

#[allow(clippy::too_many_arguments)]
fn ejecutar_hilo_wasapi(
    target: WasapiCaptureTarget,
    mut producer: Producer<f32>,
    stop_flag: &AtomicBool,
    device_invalidated: &AtomicBool,
    exclusive_mode_conflict: &AtomicBool,
    capture_errors: &AtomicU64,
    frames_dropped: &AtomicU64,
    discontinuities: &AtomicU64,
    signals: &AudioTopologySignals,
) {
    let Ok(_com) = AudioComGuard::inicializar() else {
        warn!("No se pudo inicializar COM en hilo de captura WASAPI");
        return;
    };
    let _mmcss = MmcssGuard::entrar_pro_audio().ok();

    let mut last_gen = signals.device_gen();
    let mut backoff_ms: u64 = 120;
    let mut intentos_fallidos: u64 = 0;

    while !stop_flag.load(Ordering::Acquire) {
        let (client, is_loopback) = match abrir_audio_client(&target) {
            Ok(pair) => pair,
            Err(err) => {
                loguear_reintento(
                    &mut intentos_fallidos,
                    &mut backoff_ms,
                    &err,
                    &target,
                    false,
                );
                continue;
            }
        };

        let mut flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if is_loopback {
            flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
        }

        if let Err(err) = inicializar_cliente(&client, flags) {
            if err.code() == AUDCLNT_E_DEVICE_IN_USE {
                exclusive_mode_conflict.store(true, Ordering::Release);
                warn!(
                    ?target,
                    "Conflicto de Modo Exclusivo detectado en dispositivo de audio"
                );
            }
            loguear_reintento(
                &mut intentos_fallidos,
                &mut backoff_ms,
                &err,
                &target,
                false,
            );
            continue;
        }
        exclusive_mode_conflict.store(false, Ordering::Release);

        // SAFETY: crea evento de notificación de paquetes de WASAPI.
        let Ok(ev) = (unsafe { CreateEventW(None, false, false, None) }) else {
            capture_errors.fetch_add(1, Ordering::Relaxed);
            loguear_fallo_etapa(
                &mut intentos_fallidos,
                &mut backoff_ms,
                &target,
                "CreateEventW",
            );
            continue;
        };
        let ev_guard = Win32HandleGuard(ev);

        // SAFETY: asocia el evento válido al cliente WASAPI antes de `Start`.
        if let Err(err) = unsafe { client.SetEventHandle(ev_guard.raw()) } {
            capture_errors.fetch_add(1, Ordering::Relaxed);
            loguear_reintento(
                &mut intentos_fallidos,
                &mut backoff_ms,
                &err,
                &target,
                false,
            );
            continue;
        }

        // SAFETY: obtiene la interfaz `IAudioCaptureClient` del cliente inicializado.
        let capture_client = match unsafe { client.GetService::<IAudioCaptureClient>() } {
            Ok(c) => c,
            Err(err) => {
                capture_errors.fetch_add(1, Ordering::Relaxed);
                loguear_reintento(
                    &mut intentos_fallidos,
                    &mut backoff_ms,
                    &err,
                    &target,
                    false,
                );
                continue;
            }
        };

        // SAFETY: inicia la captura de audio.
        if let Err(err) = unsafe { client.Start() } {
            capture_errors.fetch_add(1, Ordering::Relaxed);
            loguear_reintento(
                &mut intentos_fallidos,
                &mut backoff_ms,
                &err,
                &target,
                false,
            );
            continue;
        }

        // Stream activo: reiniciamos backoff y contamos intentos exitosos.
        backoff_ms = 120;
        intentos_fallidos = 0;
        let mut necesita_reinicio = false;

        // HOT PATH REAL-TIME: cero alocaciones, cero Mutex::lock()
        while !stop_flag.load(Ordering::Acquire) {
            let current_gen = signals.device_gen();
            if current_gen != last_gen {
                // Hot-swap de dispositivo por defecto: reabre también Process Loopback para
                // seguir el endpoint de salida actual.
                last_gen = current_gen;
                device_invalidated.store(true, Ordering::Release);
                break;
            }

            // SAFETY: espera evento WASAPI con timeout de 20 ms para reaccionar rápido a stop_flag.
            let _ = unsafe { WaitForSingleObject(ev_guard.raw(), 20) };

            let mut error_lectura = false;
            loop {
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames = 0u32;
                let mut buf_flags = 0u32;

                // SAFETY: `capture_client` está activo y los punteros de salida son locales en pila.
                let res = unsafe {
                    capture_client.GetBuffer(
                        &mut data_ptr,
                        &mut num_frames,
                        &mut buf_flags,
                        None,
                        None,
                    )
                };

                match res {
                    Ok(()) => {
                        if num_frames == 0 {
                            // SAFETY: balancea el `GetBuffer` exitoso.
                            let _ = unsafe { capture_client.ReleaseBuffer(0) };
                            break;
                        }
                        let is_silent = (buf_flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;
                        if (buf_flags & (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32)) != 0 {
                            discontinuities.fetch_add(1, Ordering::Relaxed);
                        }
                        let total_floats = (num_frames as usize).saturating_mul(2);

                        let descartados = if is_silent || data_ptr.is_null() {
                            empujar_silencio_estereo(&mut producer, num_frames as usize)
                        } else {
                            // SAFETY: WASAPI entrega `num_frames` frames Float32 estéreo (`2 * num_frames` f32)
                            // cuando el formato inicializado fue IEEE Float 32-bit 2ch.
                            let samples = unsafe {
                                std::slice::from_raw_parts(
                                    data_ptr.cast::<c_void>().cast::<f32>(),
                                    total_floats,
                                )
                            };
                            empujar_frames_estereo(&mut producer, samples)
                        };
                        if descartados > 0 {
                            frames_dropped.fetch_add(descartados, Ordering::Relaxed);
                        }

                        // SAFETY: libera exactamente `num_frames` entregados por `GetBuffer`.
                        let _ = unsafe { capture_client.ReleaseBuffer(num_frames) };
                    }
                    Err(err) if err.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                        device_invalidated.store(true, Ordering::Release);
                        necesita_reinicio = true;
                        break;
                    }
                    Err(_) => {
                        // AUDCLNT_S_BUFFER_EMPTY o error transitorio: reintenta en el próximo evento.
                        error_lectura = true;
                        break;
                    }
                }
            }

            if error_lectura {
                capture_errors.fetch_add(1, Ordering::Relaxed);
                break;
            }
            if necesita_reinicio {
                break;
            }
        }

        // SAFETY: detiene el stream WASAPI antes de soltarlo o re-inicializar tras hot-swap.
        let _ = unsafe { client.Stop() };
    }
}

fn loguear_reintento<T: std::fmt::Display>(
    intentos: &mut u64,
    backoff_ms: &mut u64,
    err: &T,
    target: &WasapiCaptureTarget,
    es_error_lectura: bool,
) {
    let actual = *intentos;
    *intentos = actual.saturating_add(1);
    // Rate-limit: loguea el primero, y luego cada 8 intentos para no inundar el log.
    if actual == 0 || actual.is_multiple_of(8) {
        if es_error_lectura {
            warn!(error = %err, ?target, intentos = *intentos, "Error transitorio en captura WASAPI");
        } else {
            debug!(error = %err, ?target, intentos = *intentos, "Reintentando apertura WASAPI");
        }
    }
    thread::sleep(Duration::from_millis(*backoff_ms));
    *backoff_ms = (*backoff_ms * 2).min(1_000);
}

fn loguear_fallo_etapa(
    intentos: &mut u64,
    backoff_ms: &mut u64,
    target: &WasapiCaptureTarget,
    etapa: &str,
) {
    let actual = *intentos;
    *intentos = actual.saturating_add(1);
    if actual == 0 || actual.is_multiple_of(8) {
        warn!(
            ?target,
            etapa,
            intentos = *intentos,
            "Fallo transitorio preparando captura WASAPI"
        );
    }
    thread::sleep(Duration::from_millis(*backoff_ms));
    *backoff_ms = (*backoff_ms * 2).min(1_000);
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtrb::RingBuffer;

    #[test]
    fn empujar_frames_no_desalinea_canales_cuando_el_ring_esta_lleno() {
        // Capacidad 3 muestras (no múltiplo de 2 frame estéreo).
        let (mut producer, mut consumer) = RingBuffer::<f32>::new(3);
        let muestra = [0.1f32, 0.2, 0.3, 0.4, 0.5, 0.6];
        let descartados = empujar_frames_estereo(&mut producer, &muestra);
        // Entra 1 frame completo (2 slots); el segundo frame no entra (solo queda 1 slot).
        assert_eq!(descartados, 2);
        let mut leidas = Vec::new();
        while let Ok(v) = consumer.pop() {
            leidas.push(v);
        }
        assert_eq!(leidas.len(), 2);
        assert!((leidas[0] - 0.1).abs() < 1e-6);
        assert!((leidas[1] - 0.2).abs() < 1e-6);
    }
}
