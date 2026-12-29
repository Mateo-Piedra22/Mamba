//! Enumeración WASAPI de dispositivos de audio de salida (render) y entrada (micrófonos).

use mamba_common::error::MambaError;
use mamba_common::ipc::{AudioDeviceInfo, AudioDevicesResult};
use tracing::warn;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, IMMDevice, IMMDeviceCollection, IMMDeviceEnumerator, MMDeviceEnumerator,
    eCapture, eConsole, eRender,
};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::core::GUID;

use crate::sys::guards::AudioComGuard;

/// `PKEY_Device_FriendlyName` (definido localmente para no requerir feature extra de windows).
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

fn pwstr_a_string_y_liberar(pwstr: windows::core::PWSTR) -> Option<String> {
    if pwstr.is_null() {
        return None;
    }
    // SAFETY: `pwstr` es UTF-16 terminado en nulo asignado por Windows con `CoTaskMemAlloc`.
    let texto = unsafe { pwstr.to_string() }.ok();
    // SAFETY: liberamos la cadena COM devuelta por GetId / PropVariantToStringAlloc.
    unsafe { CoTaskMemFree(Some(pwstr.0.cast())) };
    texto
}

fn id_de_dispositivo(device: &IMMDevice) -> Option<String> {
    // SAFETY: `device` es un IMMDevice válido obtenido del enumerador.
    let raw = unsafe { device.GetId() }.ok()?;
    pwstr_a_string_y_liberar(raw)
}

fn nombre_de_dispositivo(device: &IMMDevice) -> Option<String> {
    // SAFETY: `device` es un IMMDevice válido; STGM_READ abre el property store en lectura.
    let store: IPropertyStore = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    // SAFETY: la clave es una PROPERTYKEY estática válida.
    let clave = PKEY_DEVICE_FRIENDLY_NAME;
    let mut pv = unsafe { store.GetValue(&raw const clave) }.ok()?;
    // SAFETY: `pv` es un PROPVARIANT válido devuelto por GetValue.
    let res = unsafe { PropVariantToStringAlloc(&pv) };
    // SAFETY: liberamos el PROPVARIANT una vez usado.
    let _ = unsafe { PropVariantClear(&mut pv) };
    let raw = res.ok()?;
    pwstr_a_string_y_liberar(raw)
}

fn enumerar_direccion(
    enumerator: &IMMDeviceEnumerator,
    flujo: windows::Win32::Media::Audio::EDataFlow,
    id_default: Option<String>,
) -> Vec<AudioDeviceInfo> {
    // SAFETY: `enumerator` es válido y `flujo` es eRender o eCapture.
    let coleccion: IMMDeviceCollection =
        match unsafe { enumerator.EnumAudioEndpoints(flujo, DEVICE_STATE_ACTIVE) } {
            Ok(c) => c,
            Err(err) => {
                warn!(error = %err, "No se pudieron enumerar endpoints de audio");
                return Vec::new();
            }
        };
    // SAFETY: consulta estándar de cantidad de endpoints.
    let count = unsafe { coleccion.GetCount() }.unwrap_or(0);
    let mut salida = Vec::with_capacity(count as usize);
    for i in 0..count {
        // SAFETY: `i < count` está dentro del rango de la colección COM.
        let Ok(device) = (unsafe { coleccion.Item(i) }) else {
            continue;
        };
        let Some(id) = id_de_dispositivo(&device) else {
            continue;
        };
        let name = nombre_de_dispositivo(&device).unwrap_or_else(|| id.clone());
        let is_default = id_default.as_deref() == Some(id.as_str());
        salida.push(AudioDeviceInfo {
            id,
            name,
            is_default,
        });
    }
    salida
}

/// Enumera los dispositivos de salida y entrada activos del sistema con su nombre legible.
pub fn enumerar_dispositivos_audio() -> Result<AudioDevicesResult, MambaError> {
    let _com = AudioComGuard::inicializar()?;
    // SAFETY: instancia estándar de MMDeviceEnumerator en hilo con COM inicializado.
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }
    .map_err(|e| MambaError::Audio {
        detalle: format!("no se pudo crear IMMDeviceEnumerator: {e}"),
    })?;
    // SAFETY: consulta el endpoint de salida predeterminado.
    let default_out = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
        .ok()
        .and_then(|d| id_de_dispositivo(&d));
    // SAFETY: consulta el endpoint de entrada (micrófono) predeterminado.
    let default_in = unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) }
        .ok()
        .and_then(|d| id_de_dispositivo(&d));

    let outputs = enumerar_direccion(&enumerator, eRender, default_out);
    let inputs = enumerar_direccion(&enumerator, eCapture, default_in);
    Ok(AudioDevicesResult { outputs, inputs })
}
