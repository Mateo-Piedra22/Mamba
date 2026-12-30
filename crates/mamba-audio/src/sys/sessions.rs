//! Enumerador dinámico de sesiones WASAPI (`IAudioSessionManager2`), actividad sonora en vivo
//! (`IAudioMeterInformation`), árbol de procesos Win32 y observadores COM en tiempo real
//! (`IAudioSessionNotification` + `IMMNotificationClient` para hot-swap de dispositivos).

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::mem::size_of;
use std::sync::Arc;

use mamba_common::audio::AudioSessionInfo;
use mamba_common::error::MambaError;
use mamba_common::types::Pid;
use tracing::{info, warn};
use windows::Win32::Foundation::{MAX_PATH, PROPERTYKEY};
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    AudioSessionStateExpired, DEVICE_STATE, EDataFlow, ERole, IAudioSessionControl,
    IAudioSessionControl2, IAudioSessionManager2, IAudioSessionNotification,
    IAudioSessionNotification_Impl, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, eCapture, eCommunications, eConsole,
    eMultimedia, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::core::{Interface, PCWSTR, PWSTR, Ref, Result as WinResult, implement};

use crate::families::{ProcessFamilyResolver, ProcessSnapshot};
use crate::sys::guards::{AudioComGuard, Win32HandleGuard};
use crate::sys::icons::ExeIconCache;

/// Umbral lineal de actividad sonora en vivo (`≈ -60 dBFS`).
const AUDIO_ACTIVITY_THRESHOLD: f32 = 0.001;

/// Contadores atómicos lock-free actualizados por callbacks COM de Windows (sin mutex).
#[derive(Debug, Default)]
pub struct AudioTopologySignals {
    /// Se incrementa cada vez que cambia el dispositivo por defecto (auriculares/micrófono hot-swap).
    pub default_device_generation: AtomicU64,
    /// Se incrementa cada vez que una app abre una nueva sesión WASAPI (ej. `ChromeBrowser`).
    pub session_created_generation: AtomicU64,
}

impl AudioTopologySignals {
    /// Lectura lock-free de la generación actual de dispositivo.
    #[must_use]
    pub fn device_gen(&self) -> u64 {
        self.default_device_generation.load(Ordering::Acquire)
    }

    /// Lectura lock-free de la generación actual de sesiones.
    #[must_use]
    pub fn session_gen(&self) -> u64 {
        self.session_created_generation.load(Ordering::Acquire)
    }
}

/// Callback COM para hot-swap de auriculares, parlantes y micrófonos por defecto.
#[implement(IMMNotificationClient)]
struct MambaDeviceNotificationClient {
    signals: Arc<AudioTopologySignals>,
}

impl IMMNotificationClient_Impl for MambaDeviceNotificationClient_Impl {
    fn OnDeviceStateChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _dwnewstate: DEVICE_STATE,
    ) -> WinResult<()> {
        // Solo se reacciona a cambios del endpoint por defecto (ver OnDefaultDeviceChanged)
        // para evitar tormentas de reinicio por dispositivos ajenos.
        Ok(())
    }

    fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> WinResult<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> WinResult<()> {
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _pwstrdefaultdeviceid: &PCWSTR,
    ) -> WinResult<()> {
        let flujo_relevante = flow == eRender || flow == eCapture;
        let rol_relevante = role == eConsole || role == eMultimedia || role == eCommunications;
        if !flujo_relevante || !rol_relevante {
            return Ok(());
        }
        // Sin logging dentro del callback COM: solo se incrementa la generación atómica.
        self.signals
            .default_device_generation
            .fetch_add(1, Ordering::Release);
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _pwstrdeviceid: &PCWSTR, _key: &PROPERTYKEY) -> WinResult<()> {
        Ok(())
    }
}

/// Callback COM para nuevas sesiones WASAPI creadas dinámicamente (ej. reinicio de NUI FiveM).
#[implement(IAudioSessionNotification)]
struct MambaSessionNotificationClient {
    signals: Arc<AudioTopologySignals>,
}

impl IAudioSessionNotification_Impl for MambaSessionNotificationClient_Impl {
    fn OnSessionCreated(&self, _newsession: Ref<'_, IAudioSessionControl>) -> WinResult<()> {
        self.signals
            .session_created_generation
            .fetch_add(1, Ordering::Release);
        Ok(())
    }
}

/// Guarda RAII que mantiene registrados `IMMNotificationClient` e `IAudioSessionNotification`
/// y los desregistra limpiamente al salir.
pub struct WasapiNotificationWatcher {
    enumerator: IMMDeviceEnumerator,
    device_client: IMMNotificationClient,
    session_manager: Option<IAudioSessionManager2>,
    session_client: Option<IAudioSessionNotification>,
    signals: Arc<AudioTopologySignals>,
}

impl WasapiNotificationWatcher {
    /// Registra listeners en vivo de dispositivos y sesiones WASAPI sobre el endpoint de salida.
    pub fn registrar(signals: Arc<AudioTopologySignals>) -> Result<Self, MambaError> {
        // SAFETY: `MMDeviceEnumerator` es un coclass COM estándar de Windows Vista+.
        let enumerator: IMMDeviceEnumerator = unsafe {
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        }
        .map_err(|e| MambaError::Audio {
            detalle: format!("no se pudo crear IMMDeviceEnumerator: {e}"),
        })?;

        let device_client: IMMNotificationClient = MambaDeviceNotificationClient {
            signals: Arc::clone(&signals),
        }
        .into();

        // SAFETY: `device_client` implementa `IMMNotificationClient` y se desregistra en `Drop`.
        unsafe { enumerator.RegisterEndpointNotificationCallback(&device_client) }.map_err(
            |e| MambaError::Audio {
                detalle: format!("RegisterEndpointNotificationCallback falló: {e}"),
            },
        )?;

        let mut session_manager = None;
        let mut session_client = None;

        // SAFETY: intentamos registrar `IAudioSessionNotification` sobre el dispositivo de salida actual.
        if let Ok(device) = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            && let Ok(mgr) = unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) }
        {
            let client: IAudioSessionNotification = MambaSessionNotificationClient {
                signals: Arc::clone(&signals),
            }
            .into();
            // SAFETY: `client` implementa `IAudioSessionNotification` y se desregistra en `Drop`.
            if unsafe { mgr.RegisterSessionNotification(&client) }.is_ok() {
                // Es necesario enumerar una vez para que WASAPI active las notificaciones de sesión.
                if let Err(err) = unsafe { mgr.GetSessionEnumerator() } {
                    warn!(error = %err, "No se pudo activar el enumerador de sesiones WASAPI");
                }
                session_manager = Some(mgr);
                session_client = Some(client);
                info!(
                    "Listeners WASAPI en vivo registrados (IMMNotificationClient + IAudioSessionNotification)"
                );
            }
        }

        Ok(Self {
            enumerator,
            device_client,
            session_manager,
            session_client,
            signals,
        })
    }

    /// Acceso a los contadores atómicos de eventos de topología.
    #[must_use]
    pub fn signals(&self) -> &Arc<AudioTopologySignals> {
        &self.signals
    }

    /// Re-registra `IAudioSessionNotification` sobre el endpoint de salida por defecto actual
    /// (llamar tras detectar un cambio de `default_device_generation` por hot-swap de auriculares).
    pub fn re_registrar_notificacion_sesiones(&mut self) -> Result<(), MambaError> {
        if let (Some(mgr), Some(client)) = (&self.session_manager, &self.session_client) {
            // SAFETY: ambos objetos fueron registrados previamente en este watcher.
            if let Err(err) = unsafe { mgr.UnregisterSessionNotification(client) } {
                warn!(error = %err, "No se pudo desregistrar IAudioSessionNotification previo");
            }
        }
        self.session_manager = None;
        self.session_client = None;

        // SAFETY: consulta el endpoint de salida por defecto actual.
        let device = unsafe { self.enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            .map_err(|e| MambaError::Audio {
                detalle: format!("GetDefaultAudioEndpoint falló al re-registrar sesiones: {e}"),
            })?;
        // SAFETY: activa IAudioSessionManager2 sobre el endpoint válido.
        let mgr: IAudioSessionManager2 =
            unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|e| MambaError::Audio {
                detalle: format!("IAudioSessionManager2 no disponible al re-registrar: {e}"),
            })?;
        let client: IAudioSessionNotification = MambaSessionNotificationClient {
            signals: Arc::clone(&self.signals),
        }
        .into();
        // SAFETY: `client` implementa la interfaz COM y se conserva en `self` hasta el Drop.
        unsafe { mgr.RegisterSessionNotification(&client) }.map_err(|e| MambaError::Audio {
            detalle: format!("RegisterSessionNotification falló al re-registrar: {e}"),
        })?;
        // SAFETY: enumerar una vez activa las notificaciones de sesión en este manager.
        if let Err(err) = unsafe { mgr.GetSessionEnumerator() } {
            warn!(error = %err, "No se pudo activar el enumerador de sesiones al re-registrar");
        }
        self.session_manager = Some(mgr);
        self.session_client = Some(client);
        info!("IAudioSessionNotification re-registrado tras cambio de dispositivo por defecto");
        Ok(())
    }
}

impl Drop for WasapiNotificationWatcher {
    fn drop(&mut self) {
        if let (Some(mgr), Some(client)) = (&self.session_manager, &self.session_client) {
            // SAFETY: desregistra la notificación registrada previamente en `registrar`.
            if let Err(err) = unsafe { mgr.UnregisterSessionNotification(client) } {
                warn!(error = %err, "Error desregistrando IAudioSessionNotification en Drop");
            }
        }
        // SAFETY: desregistra el cliente de dispositivos registrado previamente en `registrar`.
        if let Err(err) = unsafe {
            self.enumerator
                .UnregisterEndpointNotificationCallback(&self.device_client)
        } {
            warn!(error = %err, "Error desregistrando IMMNotificationClient en Drop");
        }
    }
}

/// Toma una fotografía completa de todos los procesos vivos de Windows con `pid` y `parent_pid`.
pub fn enumerar_procesos_windows() -> Result<Vec<ProcessSnapshot>, MambaError> {
    // SAFETY: `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)` es una API estándar Win32.
    let raw_handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.map_err(|e| {
        MambaError::Audio {
            detalle: format!("CreateToolhelp32Snapshot falló: {e}"),
        }
    })?;
    let guard = Win32HandleGuard(raw_handle);

    let mut entry = PROCESSENTRY32W {
        dwSize: u32::try_from(size_of::<PROCESSENTRY32W>()).unwrap_or(0),
        ..Default::default()
    };

    let mut lista = Vec::with_capacity(256);
    // SAFETY: `guard.raw()` es un handle de snapshot válido y `entry.dwSize` fue inicializado.
    if unsafe { Process32FirstW(guard.raw(), &mut entry) }.is_ok() {
        loop {
            let pid_raw = entry.th32ProcessID;
            if pid_raw != 0 {
                let nul_pos = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let exe_name = String::from_utf16_lossy(&entry.szExeFile[..nul_pos]);
                let parent_pid = if entry.th32ParentProcessID == 0 {
                    None
                } else {
                    Some(Pid(entry.th32ParentProcessID))
                };
                lista.push(ProcessSnapshot {
                    pid: Pid(pid_raw),
                    parent_pid,
                    exe_name,
                    exe_path: None,
                });
            }
            // SAFETY: continuamos recorriendo el mismo snapshot válido.
            if unsafe { Process32NextW(guard.raw(), &mut entry) }.is_err() {
                break;
            }
        }
    }

    Ok(lista)
}

/// Resuelve la ruta completa del binario de un PID mediante `QueryFullProcessImageNameW`.
#[must_use]
pub fn resolver_ruta_proceso(pid: Pid) -> Option<String> {
    if pid.raw() == 0 {
        return None;
    }
    // SAFETY: `PROCESS_QUERY_LIMITED_INFORMATION` funciona sin privilegios de Administrador.
    let handle =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid.raw()) }.ok()?;
    let guard = Win32HandleGuard(handle);

    let mut buf = [0u16; MAX_PATH as usize * 4];
    let mut len = u32::try_from(buf.len()).ok()?;
    // SAFETY: `guard.raw()` es un handle de proceso válido y `buf` tiene capacidad `len`.
    unsafe {
        QueryFullProcessImageNameW(
            guard.raw(),
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .ok()?;

    let slice = buf.get(..(len as usize))?;
    Some(String::from_utf16_lossy(slice))
}

/// Devuelve la hora de creación del proceso en ticks FILETIME (protección contra reutilización de PID).
#[must_use]
pub fn tiempo_creacion_proceso(pid: Pid) -> Option<u64> {
    if pid.raw() == 0 {
        return None;
    }
    // SAFETY: `PROCESS_QUERY_LIMITED_INFORMATION` permite leer tiempos sin privilegios elevados.
    let handle =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid.raw()) }.ok()?;
    let guard = Win32HandleGuard(handle);
    let mut creacion = windows::Win32::Foundation::FILETIME::default();
    let mut salida = windows::Win32::Foundation::FILETIME::default();
    let mut kernel = windows::Win32::Foundation::FILETIME::default();
    let mut usuario = windows::Win32::Foundation::FILETIME::default();
    // SAFETY: los punteros locales son válidos y el handle es de un proceso vivo.
    unsafe {
        GetProcessTimes(
            guard.raw(),
            &mut creacion,
            &mut salida,
            &mut kernel,
            &mut usuario,
        )
    }
    .ok()?;
    Some((u64::from(creacion.dwHighDateTime) << 32) | u64::from(creacion.dwLowDateTime))
}

/// Enumera todas las sesiones de audio activas en el endpoint de reproducción por defecto,
/// enriquece con familia de procesos, actividad sonora en vivo e ícono `.exe` cacheado.
pub fn enumerar_sesiones_wasapi(
    resolver: &ProcessFamilyResolver,
    icon_cache: &mut ExeIconCache,
) -> Result<(Vec<AudioSessionInfo>, Vec<ProcessSnapshot>), MambaError> {
    let _com = AudioComGuard::inicializar()?;
    let mut procesos = enumerar_procesos_windows()?;

    // Resolvemos rutas solo de procesos candidatos de interés o con sesión WASAPI activa
    let mut by_pid_idx: HashMap<Pid, usize> = HashMap::with_capacity(procesos.len());
    for (idx, p) in procesos.iter().enumerate() {
        by_pid_idx.insert(p.pid, idx);
    }

    // Pre-clasificamos una sola vez con índice y caché O(N) reutilizados para todas las sesiones.
    let clasificaciones = resolver.clasificar_procesos(&procesos);

    // SAFETY: instancia estándar de `MMDeviceEnumerator` en hilo con COM inicializado.
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }
    .map_err(|e| MambaError::Audio {
        detalle: format!("no se pudo crear IMMDeviceEnumerator: {e}"),
    })?;

    // SAFETY: consulta el dispositivo de salida predeterminado del sistema.
    let device = match unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) } {
        Ok(d) => d,
        Err(err) => {
            warn!(error = %err, "No se encontró dispositivo de salida de audio por defecto");
            return Ok((Vec::new(), procesos));
        }
    };

    // SAFETY: activa `IAudioSessionManager2` sobre el dispositivo de reproducción válido.
    let mgr: IAudioSessionManager2 =
        unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|e| MambaError::Audio {
            detalle: format!("IAudioSessionManager2 no disponible: {e}"),
        })?;

    // SAFETY: enumera sesiones activas en el endpoint.
    let session_enum = unsafe { mgr.GetSessionEnumerator() }.map_err(|e| MambaError::Audio {
        detalle: format!("GetSessionEnumerator falló: {e}"),
    })?;

    // SAFETY: obtiene cantidad de sesiones activas.
    let count = unsafe { session_enum.GetCount() }.unwrap_or(0);
    let mut sesiones_por_pid: HashMap<Pid, (f32, Option<String>)> = HashMap::new();

    for i in 0..count {
        // SAFETY: `i < count` está dentro de rango del enumerador COM.
        let Ok(ctrl) = (unsafe { session_enum.GetSession(i) }) else {
            continue;
        };
        let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
            continue;
        };
        // SAFETY: consulta el estado de la sesión; descartamos sesiones expiradas/colgadas.
        if let Ok(estado) = unsafe { ctrl.GetState() }
            && estado == AudioSessionStateExpired
        {
            continue;
        }
        // Nota: `IsSystemSoundsSession` devuelve S_OK (sistema) o S_FALSE (normal), y windows-rs
        // mapea ambos a `Ok`, por lo que filtrar por `.is_ok()` descartaba TODAS las sesiones.
        // Los sonidos del sistema tienen PID 0: alcanza con descartar ese caso.
        let pid_raw = unsafe { ctrl2.GetProcessId() }.unwrap_or(0);
        if pid_raw == 0 {
            continue;
        }
        let pid = Pid(pid_raw);

        let peak = ctrl
            .cast::<IAudioMeterInformation>()
            .ok()
            .and_then(|meter| {
                // SAFETY: `GetPeakValue` lee el pico actual en [0.0, 1.0].
                unsafe { meter.GetPeakValue() }.ok()
            })
            .unwrap_or(0.0);

        let display_opt = leer_display_name_sesion(&ctrl);

        sesiones_por_pid
            .entry(pid)
            .and_modify(|(prev_peak, prev_name)| {
                if peak > *prev_peak {
                    *prev_peak = peak;
                }
                if prev_name.is_none() {
                    *prev_name = display_opt.clone();
                }
            })
            .or_insert((peak, display_opt));
    }

    // Completamos `exe_path` para procesos con sesión WASAPI activa o ejecutables FiveM/CEF
    for p in &mut procesos {
        let lower = p.exe_name.to_ascii_lowercase();
        let interesa = sesiones_por_pid.contains_key(&p.pid)
            || lower.contains("fivem")
            || lower.contains("cef");
        if interesa && p.exe_path.is_none() {
            p.exe_path = resolver_ruta_proceso(p.pid);
        }
    }

    let mut resultado = Vec::with_capacity(sesiones_por_pid.len());
    for (pid, (peak, session_name)) in sesiones_por_pid {
        let snap = by_pid_idx
            .get(&pid)
            .and_then(|&idx| procesos.get(idx))
            .cloned()
            .unwrap_or_else(|| {
                let path = resolver_ruta_proceso(pid);
                let exe = path
                    .as_deref()
                    .and_then(|p| std::path::Path::new(p).file_name())
                    .map(|f| f.to_string_lossy().into_owned())
                    .unwrap_or_else(|| format!("proceso-{}.exe", pid.raw()));
                ProcessSnapshot {
                    pid,
                    parent_pid: None,
                    exe_name: exe,
                    exe_path: path,
                }
            });

        let is_internal_excluded = resolver.es_exclusion_interna(&snap.exe_name);
        let matched = match clasificaciones.get(&snap.pid) {
            Some(cached) => cached.clone(),
            None => resolver.clasificar_proceso(&snap, &procesos),
        };
        let icon_b64 = snap
            .exe_path
            .as_deref()
            .and_then(|p| icon_cache.obtener_o_extraer(p))
            .map(|arc| arc.to_string());

        let display_name = matched
            .as_ref()
            .map(|m| m.display_name.clone())
            .or_else(|| session_name.filter(|s| !s.trim().is_empty() && !s.starts_with('@')))
            .unwrap_or_else(|| snap.exe_name.trim_end_matches(".exe").to_owned());

        resultado.push(AudioSessionInfo {
            pid,
            parent_pid: snap.parent_pid,
            exe_name: snap.exe_name,
            exe_path: snap.exe_path,
            display_name,
            icon_b64,
            is_emitting_audio: peak >= AUDIO_ACTIVITY_THRESHOLD,
            peak_level: peak.clamp(0.0, 1.0),
            matched_family: matched.as_ref().map(|m| m.family_id.clone()),
            matched_group: matched.map(|m| m.group),
            is_internal_excluded,
        });
    }

    resultado.sort_by(|a, b| {
        b.is_emitting_audio
            .cmp(&a.is_emitting_audio)
            .then_with(|| a.display_name.cmp(&b.display_name))
            .then_with(|| a.pid.cmp(&b.pid))
    });

    Ok((resultado, procesos))
}

fn leer_display_name_sesion(ctrl: &IAudioSessionControl) -> Option<String> {
    // SAFETY: `GetDisplayName` devuelve un `PWSTR` asignado vía `CoTaskMemAlloc`.
    let raw = unsafe { ctrl.GetDisplayName() }.ok()?;
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` es una cadena UTF-16 terminada en nulo válida hasta `CoTaskMemFree`.
    let texto = unsafe { raw.to_string() }.ok();
    // SAFETY: liberamos la memoria COM devuelta por `GetDisplayName`.
    unsafe { CoTaskMemFree(Some(raw.0.cast())) };
    texto
}
