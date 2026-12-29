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
use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use mamba_common::audio::AudioCaptureMode;
use mamba_common::constants::AUDIO_SAMPLE_RATE_HZ;
use mamba_common::error::MambaError;
use mamba_common::types::Pid;
use rtrb::Producer;
use tracing::{debug, warn};
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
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
    BLOB, CLSCTX_ALL, CoCreateInstance, IAgileObject, IAgileObject_Impl,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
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

/// Capturador WASAPI en ejecución sobre su hilo MMCSS `"Pro Audio"`.
pub struct WasapiCaptureHandle {
    stop_flag: Arc<AtomicBool>,
    /// Señal atómica si el endpoint fue invalidado por hot-swap (permite re-inicializar limpio).
    device_invalidated: Arc<AtomicBool>,
    /// Señal atómica si una app externa bloqueó el dispositivo en Exclusive Mode.
    exclusive_mode_conflict: Arc<AtomicBool>,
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

        let stop_w = Arc::clone(&stop_flag);
        let inv_w = Arc::clone(&device_invalidated);
        let exc_w = Arc::clone(&exclusive_mode_conflict);

        let worker = thread::Builder::new()
            .name("mamba-wasapi-cap".to_owned())
            .spawn(move || {
                ejecutar_hilo_wasapi(target, producer, &stop_w, &inv_w, &exc_w, &signals);
            })
            .map_err(|source| MambaError::Io {
                contexto: "lanzar hilo de captura WASAPI".to_owned(),
                source,
            })?;

        Ok(Self {
            stop_flag,
            device_invalidated,
            exclusive_mode_conflict,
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
// que espera sobre el Win32 Event `event_guard`.
unsafe impl Send for SendAudioClient {}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct ProcessLoopbackActivationHandler {
    event: HANDLE,
    result: Arc<Mutex<Option<Result<SendAudioClient, MambaError>>>>,
}

// SAFETY: `event` es un handle Win32 válido mientras dura la espera en `activar_process_loopback`
// y `result` está protegido por `Arc<Mutex<...>>`.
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
        // SAFETY: señala el evento de completado esperado en `activar_process_loopback`.
        let _ = unsafe { SetEvent(self.event) };
        Ok(())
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

    // Construimos PROPVARIANT VT_BLOB apuntando a `params` (vive durante toda la llamada)
    let mut prop = PROPVARIANT::default();
    // SAFETY: inicializamos los campos estándar de unión VT_BLOB de `PROPVARIANT` apuntando
    // a `params` en pila, cuyo tamaño coincide exactamente con `size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>()`.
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
            pBlobData: (&mut params as *mut AUDIOCLIENT_ACTIVATION_PARAMS).cast::<u8>(),
        };
    }

    // SAFETY: crea un evento manual-reset Win32 liberado por `Win32HandleGuard`.
    let event =
        unsafe { CreateEventW(None, true, false, None) }.map_err(|e| MambaError::Audio {
            detalle: format!("CreateEventW falló para Process Loopback: {e}"),
        })?;
    let event_guard = Win32HandleGuard(event);

    let result_slot: Arc<Mutex<Option<Result<SendAudioClient, MambaError>>>> =
        Arc::new(Mutex::new(None));
    let handler: IActivateAudioInterfaceCompletionHandler = ProcessLoopbackActivationHandler {
        event: event_guard.raw(),
        result: Arc::clone(&result_slot),
    }
    .into();

    // SAFETY: `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` es el identificador oficial de Microsoft,
    // `prop` es válido durante la invocación y esperamos explícitamente el evento antes de soltarlo.
    let _op = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&prop),
            &handler,
        )
    }
    .map_err(|e| {
        // Anulamos el blob antes del Drop de PROPVARIANT para no liberar memoria de pila
        limpiar_propvariant_blob_pila(&mut prop);
        MambaError::Audio {
            detalle: format!(
                "ActivateAudioInterfaceAsync falló para PID {}: {e}",
                pid.raw()
            ),
        }
    })?;

    // SAFETY: esperamos hasta 2 segundos la activación asíncrona antes de liberar `params`.
    let wait = unsafe { WaitForSingleObject(event_guard.raw(), 2_000) };
    limpiar_propvariant_blob_pila(&mut prop);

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

fn limpiar_propvariant_blob_pila(prop: &mut PROPVARIANT) {
    // SAFETY: ponemos `vt = VT_EMPTY` (0) y puntero nulo para evitar que `Drop` de `PROPVARIANT`
    // intente liberar con `CoTaskMemFree` un struct que vive en nuestra pila.
    unsafe {
        (*prop.Anonymous.Anonymous).Anonymous.blob = BLOB {
            cbSize: 0,
            pBlobData: std::ptr::null_mut(),
        };
        (*prop.Anonymous.Anonymous).vt = windows::Win32::System::Variant::VT_EMPTY;
    }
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

fn ejecutar_hilo_wasapi(
    target: WasapiCaptureTarget,
    mut producer: Producer<f32>,
    stop_flag: &AtomicBool,
    device_invalidated: &AtomicBool,
    exclusive_mode_conflict: &AtomicBool,
    signals: &AudioTopologySignals,
) {
    let Ok(_com) = AudioComGuard::inicializar() else {
        warn!("No se pudo inicializar COM en hilo de captura WASAPI");
        return;
    };
    let _mmcss = MmcssGuard::entrar_pro_audio().ok();

    let mut last_gen = signals.device_gen();

    while !stop_flag.load(Ordering::Acquire) {
        let (client, is_loopback) = match abrir_audio_client(&target) {
            Ok(pair) => pair,
            Err(err) => {
                debug!(error = %err, ?target, "Esperando disponibilidad de endpoint WASAPI");
                thread::sleep(std::time::Duration::from_millis(120));
                continue;
            }
        };

        let format = crear_formato_f32_48k_stereo();
        let mut flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if is_loopback {
            flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
        }

        // 20 ms de buffer compartido (200_000 HNS)
        // SAFETY: `format.Format` apunta al `WAVEFORMATEXTENSIBLE` válido en pila.
        let init_res = unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                200_000,
                0,
                (&format as *const WAVEFORMATEXTENSIBLE).cast::<WAVEFORMATEX>(),
                None,
            )
        };
        if let Err(err) = init_res {
            if err.code() == AUDCLNT_E_DEVICE_IN_USE {
                exclusive_mode_conflict.store(true, Ordering::Release);
                warn!(
                    ?target,
                    "Conflicto de Modo Exclusivo detectado en dispositivo de audio"
                );
            } else {
                warn!(error = %err, ?target, "IAudioClient::Initialize falló");
            }
            thread::sleep(std::time::Duration::from_millis(200));
            continue;
        }
        exclusive_mode_conflict.store(false, Ordering::Release);

        // SAFETY: crea evento de notificación de paquetes de WASAPI.
        let Ok(ev) = (unsafe { CreateEventW(None, false, false, None) }) else {
            break;
        };
        let ev_guard = Win32HandleGuard(ev);

        // SAFETY: asocia el evento válido al cliente WASAPI antes de `Start`.
        if unsafe { client.SetEventHandle(ev_guard.raw()) }.is_err() {
            break;
        }

        // SAFETY: obtiene la interfaz `IAudioCaptureClient` del cliente inicializado.
        let Ok(capture_client) = (unsafe { client.GetService::<IAudioCaptureClient>() }) else {
            break;
        };

        // SAFETY: inicia la captura de audio.
        if unsafe { client.Start() }.is_err() {
            break;
        }

        // HOT PATH REAL-TIME: cero alocaciones, cero Mutex::lock()
        while !stop_flag.load(Ordering::Acquire) {
            let current_gen = signals.device_gen();
            if current_gen != last_gen
                && !matches!(target, WasapiCaptureTarget::ProcessLoopback { .. })
            {
                // Hot-swap detectado por IMMNotificationClient: re-inicializamos limpiamente
                last_gen = current_gen;
                device_invalidated.store(true, Ordering::Release);
                break;
            }

            // SAFETY: espera evento WASAPI con timeout de 20 ms para reaccionar rápido a stop_flag.
            let _ = unsafe { WaitForSingleObject(ev_guard.raw(), 20) };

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
                        let total_floats = (num_frames as usize).saturating_mul(2);

                        if is_silent || data_ptr.is_null() {
                            for _ in 0..total_floats {
                                if producer.push(0.0).is_err() {
                                    break;
                                }
                            }
                        } else {
                            // SAFETY: WASAPI entrega `num_frames` frames Float32 estéreo (`2 * num_frames` f32)
                            // cuando el formato inicializado fue IEEE Float 32-bit 2ch.
                            let samples = unsafe {
                                std::slice::from_raw_parts(
                                    data_ptr.cast::<c_void>().cast::<f32>(),
                                    total_floats,
                                )
                            };
                            for &s in samples {
                                if producer.push(s).is_err() {
                                    break;
                                }
                            }
                        }

                        // SAFETY: libera exactamente `num_frames` entregados por `GetBuffer`.
                        let _ = unsafe { capture_client.ReleaseBuffer(num_frames) };
                    }
                    Err(err) if err.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                        device_invalidated.store(true, Ordering::Release);
                        break;
                    }
                    Err(_) => {
                        // AUDCLNT_S_BUFFER_EMPTY o sin más paquetes pendientes en este ciclo
                        break;
                    }
                }
            }

            if device_invalidated.swap(false, Ordering::AcqRel) {
                break;
            }
        }

        // SAFETY: detiene el stream WASAPI antes de soltarlo o re-inicializar tras hot-swap.
        let _ = unsafe { client.Stop() };
    }
}
