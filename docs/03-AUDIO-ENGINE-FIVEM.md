# 03 — Motor de Audio Multi-Proceso y Solución Nativa para FiveM

El motor de audio (`crates/mamba-audio`) es el mayor diferenciador técnico de **Mamba**. Está construido directamente sobre **Windows WASAPI** moderno (Windows 10 Build 20348+ / Windows 11) sin requerir cables virtuales externos (VB-Cable, VoiceMeeter ni drivers de kernel).

---

## 1. El Desafío Real de FiveM (Audio en 2+ Programas a la Vez)

Cuando jugás FiveM, el sonido que escuchás **no proviene de un solo `.exe`**:

| Proceso / Familia | Ejemplos de Ejecutables Reales | Qué Sonido Emite |
| :--- | :--- | :--- |
| **Motor de Juego (RAGE / CitizenFX)** | `FiveM_GTAProcess.exe`, `FiveM_b2802_GTAProcess.exe`, `FiveM_b2944_GTAProcess.exe`, `FiveM_b3095_GTAProcess.exe`, `FiveM_b3258_GTAProcess.exe` | Motores, disparos, ambiente, interfaz nativa GTA, voz de proximidad **pma-voice / Mumble / TokoVOIP**. |
| **Subsistema Web / NUI (Chromium CEF)** | `FiveM_ChromeBrowser.exe`, `FiveM_b*_ChromeBrowser.exe`, subprocesos `CefSharp` / Chromium lanzados bajo `%LOCALAPPDATA%\FiveM\` | Teléfonos in-game (LB-Phone, Quasar, GCPhone), radios de autos (`xsound`, YouTube/Spotify embebido), pantallas de carga, alertas policiales/dispatch, sonidos HTML5 de menús NUI. |
| **Procesos Auxiliares** | `FiveM.exe`, `FiveM_SteamChild.exe`, `FiveM_ROSLauncher.exe` | Lanzador raíz (generalmente no reproduce audio directamente, pero puede ser padre del árbol). |

### Por qué fallan los grabadores comunes con FiveM
1. **Si apuntan por PID único a la ventana activa (`FiveM_b3095_GTAProcess.exe`)**: `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE` solo captura ese proceso y sus hijos. Como `FiveM_ChromeBrowser.exe` frecuentemente es un proceso **hermano** (lanzado por `FiveM.exe` o `CitizenFX`, no hijo directo de `GTAProcess`), **todos los sonidos NUI, teléfonos y radios desaparecen del video**.
2. **Si el servidor cambia de build o reinicia el proceso NUI**: El PID cambia dinámicamente y las capturas estáticas quedan mudas hasta reiniciar el grabador.
3. **Si graban "Todo el Escritorio"**: Mezclan alertas de Windows, YouTube de fondo, Spotify y llamadas de Discord imposibles de separar después.

---

## 2. Solución de Mamba: _Smart Process Family Resolver_

En lugar de atar un canal de audio a un único PID estático, Mamba introduce el concepto de **Audio Source Group (Familia de Procesos)** supervisado en tiempo real.

```mermaid
flowchart TD
    WATCH["Process & Audio Session Watcher\n(IAudioSessionManager2 + Win32 Process Events)"] --> MATCH{"Process Family Matcher"}

    MATCH -->|"Regla: FiveM Game\n^FiveM.*GTAProcess\.exe$"| G1["WASAPI Loopback Stream A\n(FiveM Juego + Voz RP)"]
    MATCH -->|"Regla: FiveM NUI\n^FiveM.*ChromeBrowser\.exe$"| G2["WASAPI Loopback Stream B\n(FiveM Radios / Teléfono / NUI)"]
    MATCH -->|"Regla: Discord\n^Discord(PTB|Canary)?\.exe$ + Tree"| G3["WASAPI Loopback Stream C\n(Discord Voz)"]
    MATCH -->|"Apps Elegidas por Usuario\n(Spotify, Chrome, etc.)"| G4["WASAPI Loopback Stream D\n(Otras Apps)"]
    MIC["WASAPI Capture (Default / Elegido)\nMicrófono Usuario"] --> DSP["DSP Chain\nRNNoise → Gate → Comp → Limiter"]

    G1 --> MIX["Lock-Free Audio Matrix Mixer\n(Float32 48kHz Stereo, QPC Sync)"]
    G2 --> MIX
    G3 --> MIX
    G4 --> MIX
    DSP --> MIX

    MIX --> T1["Track 1: MASTER MIX\n(Compatible 100% Discord/WMP)"]
    MIX --> T2["Track 2: FiveM Juego"]
    MIX --> T3["Track 3: FiveM NUI / Radios"]
    MIX --> T4["Track 4: Micrófono"]
    MIX --> T5["Track 5: Discord"]
    MIX --> T6["Track 6: Extra Apps / Música"]
```

### Cómo funciona bajo el capó (Cero cortes y Cero duplicados)
1. **Descubrimiento Dinámico de Sesiones (`IAudioSessionManager2` + `IAudioSessionNotification`)**:
   - Mamba escucha las sesiones de audio activas en el endpoint de reproducción por defecto (y monitorea cambios de dispositivo por defecto con `IMMNotificationClient`, ej. si desconectás auriculares o cambiás a parlantes).
   - Para cada PID con sesión de audio activa (o proceso recién creado), resuelve:
     - Nombre del ejecutable (`QueryFullProcessImageNameW`).
     - Ruta del binario (permite detectar subprocesos dentro de `...\FiveM.app\...`).
     - Árbol padre-hijo (evita capturar dos veces un proceso hijo si su padre ya está incluido con `INCLUDE_TARGET_PROCESS_TREE`!).
2. **Modos para FiveM (Elegible con 1 Click)**:
   - **Modo Unificado (Recomendado para simplicidad)**: Mamba abre dos capturadores WASAPI Process Loopback simultáneos (`*GTAProcess*` + `*ChromeBrowser*`) y los suma en fase perfecta (QPC aligned) dentro del canal único **"FiveM"** en el mixer. Si `ChromeBrowser` se reinicia al cambiar de servidor, Mamba se re-engancha automáticamente en **< 150 ms**.
   - **Modo Pro-Split (Control Quirúrgico)**: Mamba expone dos sub-faders vinculados bajo el grupo **FiveM**:
     - `FiveM · Juego y Voz` (ej. `100 %` → Track 2)
     - `FiveM · NUI y Radios` (ej. `65 %` → Track 3)
     - Así podés bajar la radio del auto o la música de carga *en la grabación* sin tocar el volumen con el que jugás, o mutearla en post-edición.
3. **Resolución Inteligente de Discord y Navegadores (Electron / Chromium)**:
   - Discord (`Discord.exe`, `DiscordPTB.exe`, `DiscordCanary.exe`, `Vesktop.exe`) y Chrome/Edge/Brave/Spotify renderizan el audio en procesos hijos (Utility Audio Service / Renderer).
   - Mamba identifica el **PID raíz real de la familia** (o todos los PIDs hoja con sesión activa deduplicados por árbol) y activa `ActivateAudioInterfaceAsync` con `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK` y `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`.
4. **Modo Exclusión ("Todo el Sistema EXCEPTO...")**:
   - Usando `PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE`, el usuario puede elegir grabar *todo el audio del PC* excluyendo explícitamente `Mamba` (para que jamás se graben los sonidos de feedback de Mamba), o excluyendo Spotify / Discord para evitar copyright DMCA o charlas privadas.
5. **Auto-Exclusión de Sonidos de Mamba**:
   - El PID de `mamba-daemon.exe` y `mamba-ui.exe` siempre se excluye por diseño cuando se usa captura de escritorio completo, evitando ecos o grabación de alertas internas.

---

## 3. Reglas Integradas de Familias de Procesos (`profiles/app_families.toml`)

El motor incluye un archivo declarativo extensible (actualizable sin recompilar):

```toml
[[family]]
id = "fivem-game"
display_name = "FiveM · Juego y Voz"
group = "fivem"
exe_regex = "(?i)^FiveM(_b\\d+)?_GTAProcess\\.exe$"
mode = "include_tree"

[[family]]
id = "fivem-nui"
display_name = "FiveM · NUI / Radios"
group = "fivem"
exe_regex = "(?i)^FiveM(_b\\d+)?_ChromeBrowser\\.exe$"
path_contains = "FiveM"
mode = "include_tree"

[[family]]
id = "discord"
display_name = "Discord"
group = "comms"
exe_regex = "(?i)^(Discord(PTB|Canary)?|Vesktop|ArmCord)\\.exe$"
mode = "include_tree_root"

[[family]]
id = "spotify"
display_name = "Spotify"
group = "music"
exe_regex = "(?i)^Spotify\\.exe$"
mode = "include_tree_root"
```

Además, el usuario puede crear **Familias Personalizadas** (ej. agrupar `TeamSpeak` + `SaltyChat` o `FiveM` + `Soundpad`) con dos clicks en el selector de aplicaciones.

---

## 4. Arquitectura Multi-Pista (Hasta 6 Pistas en MP4 / MKV)

Todos los canales se procesan internamente en **Float32 Stereo a 48,000 Hz** (estándar universal de video y Discord/WASAPI).

| Pista | Nombre por Defecto | Contenido | Propósito |
| :---: | :--- | :--- | :--- |
| **Track 1** | `Master Mix` | Suma balanceada de todas las fuentes habilitadas (con los volúmenes del mixer de Mamba + limitador master -0.5 dBFS) | **Reproducción inmediata** en Windows Media Player, VLC, Discord, WhatsApp y navegadores (estos siempre reproducen solo Track 1). |
| **Track 2** | `Game` | FiveM Juego (`GTAProcess`) o juego activo | Edición limpia del gameplay. |
| **Track 3** | `Game NUI` | FiveM Browser (`ChromeBrowser`) *(opcional: fusionable con Track 2)* | Mutear/atenuar radios con copyright o NUI ruidoso post-grabación. |
| **Track 4** | `Microphone` | Voz del usuario (post-DSP o Raw configurable) | Editar, corregir o silenciar tu propia voz en el clip. |
| **Track 5** | `Comms / Discord` | Discord / TeamSpeak aislado | Silenciar amigos hablando fuera de rol antes de subir un clip RP. |
| **Track 6** | `Extra Apps` | Spotify, navegador u otra app elegida | Separar música de fondo. |

> **Ahorro de tamaño inteligente**: Solo se codifican y escriben las pistas derivadas de los canales activos del mezclador (por defecto: Track 1 Master + Track 2 Juego + Track 4 Mic + Track 5 Discord) más Track 1 Master Mix siempre presente. El bitrate por pista es configurable en la tabla soportada por el AAC MFT de Windows (`96 / 128 / 160 / 192 kbps` AAC-LC real; un bitrate fuera de tabla se rechaza con error tipado). Opus no está expuesto en producción: se eliminó el packetizer sintético y `crear_codificador_pista` devuelve error explícito para Opus. 4 pistas a 160 kbps suman solo `0.64 Mbps` (~4 % del bitrate total de un video 1080p60).

---

## 5. Cadena DSP de Micrófono y Master (Tiempo Real, Cero Alocaciones)

Todo el procesamiento DSP corre en un hilo de audio de alta prioridad (**MMCSS `Pro Audio`** vía `AvSetMmThreadCharacteristicsW`) con buffers pre-asignados (cero `malloc`/`Vec::push` en el audio callback):

1. **Pre-Gain & DC Blocker** (filtro paso alto `80 Hz` opcional para eliminar golpes de escritorio y zumbido de corriente).
2. **Supresión de Ruido Neuronal (RNNoise — `nnnoiseless`)**:
   - Opera en frames de `480 samples` (10 ms a 48 kHz).
   - Elimina clicks de teclado mecánico, ventiladores de GPU y ruido de fondo de habitación con **< 0.15 % de CPU**.
   - Control deslizante de intensidad (*Dry/Wet Mix* `0–100 %`) para evitar voz robótica.
3. **Noise Gate Inteligente**:
   - Umbral de apertura (`-45 dBFS` por defecto) y cierre con histéresis (`-50 dBFS`), attack `5 ms`, hold `120 ms`, release `180 ms`.
4. **Compresor Vocal Suave**:
   - Ratio `3:1`, threshold `-18 dBFS`, makeup gain automático -> mantiene tu voz clara tanto si susurrás de noche como si gritás en un tiroteo de FiveM.
5. **Limitador de pico de muestra (`-1.0 dBFS`)**:
   - `SamplePeakLimiter` (alias histórico `TruePeakLimiter`) limita el pico de muestra sin sobremuestreo ni detección inter-muestra; garantiza el techo en el muestreo PCM del archivo, no true-peak reconstruido.
6. **Sincronización Push-to-Talk / Push-to-Mute**:
   - Permite vincular la misma tecla que usás en FiveM (ej. `N`, `Caps Lock`, `Mouse4`) para que Mamba solo capture tu micrófono mientras la mantenés presionada (+ *release tail* configurable de `300 ms` para no cortar la última sílaba). El PTT respeta modificadores, ignora auto-repeticiones y exige un KeyUp real.
7. **Medidores VU en Memoria Compartida**:
   - Cada canal calcula RMS + Peak + Clip indicator cada `20 ms` (**50 Hz**, dos bloques de 10 ms) con protocolo seqlock y escribe en la región `SharedMemory`. Si la UI está cerrada, nadie lee esa memoria y el costo es mínimo.

---

## 6. Prevención de Desincronización (A/V Drift) y Casos Borde

| Caso Borde en Windows | Estrategia de Mamba |
| :--- | :--- |
| **App muda al iniciar grabación** | WASAPI Process Loopback puede no emitir paquetes mientras la app está en silencio. Mamba usa un reloj maestro de mezcla a `48 kHz` (bloques de 10 ms = 480 samples): si un ring buffer de fuente está vacío, inyecta silencio digital (`0.0`) alineado a QPC -> **cero desfase temporal**. |
| **Reloj de hardware distinto (Mic USB 44.1 kHz vs. Auriculares 48 kHz)** | Resampler polifásico ligero (`rubato` o resampler lineal/sinc SIMD) + control PI de deriva (micro-ajuste de ratio `±0.2 %` si el nivel del buffer se aleja del objetivo, con anti-windup y reset al reanudar) -> sincronización milimétrica incluso en grabaciones de 6 horas. |
| **Desconexión de auriculares / cambio de salida en vivo** | `IMMNotificationClient::OnDefaultDeviceChanged` detecta el cambio y re-inicializa limpiamente el endpoint en caliente sin detener la grabación ni corromper el archivo; el watcher de sesiones se re-registra en el nuevo endpoint. |
| **Modo Exclusivo en app externa** | Si una app bloquea el dispositivo en Exclusive Mode, `CaptureHealth` lo detecta y se propaga por IPC (`ListAudioSessionsResult.health`, `DaemonStatus.audio_health`, `event.warning` con `AUDIO_HEALTH`) y la vista Audio muestra un aviso no intrusivo con acción sugerida. |
| **Windows 10 < Build 20348 (sin Process Loopback)** | Detección automática de versión de OS al inicio (`ntdll!RtlGetVersion` / `GetVersionExW`): degrada elegantemente a captura por dispositivo WASAPI clásico e informa en UI qué actualización de Windows habilita la captura por aplicación. |

---

## 7. Arquitectura de Implementación (`crates/mamba-audio` — Fase M2)

El crate `crates/mamba-audio` sigue estrictamente Arquitectura Hexagonal y aislamiento `unsafe` en `sys/`:
- `families.rs`: `ProcessFamilyResolver` (SSOT desde `profiles/app_families.toml` + overrides en `app_families_user.toml`), deduplicación transitiva de árbol padre-hijo (`deduplicar_arbol_procesos`), soporte FiveM Unificado / Pro-Split, Modo Exclusión con auto-exclusión interna y `RebindPlan` para re-enganche `< 150 ms`.
- `dsp.rs`: Static Pipeline (`MicDspChain`: High-Pass 80 Hz Butterworth en `f64` → `nnnoiseless` RNNoise con dry/wet → Noise Gate con histéresis → Compresor vocal → Push-to-Talk con release tail → `SamplePeakLimiter` `-1.0 dBFS`) y limitador por stem/master (`-0.5 dBFS`) en Track 1 y stems.
- `resampler.rs`: `AntiDriftResampler` Hermite cúbico de 4 puntos con lazo PI post-consumo sintonizado en ms (`30 ms` escalado por tasa de fuente en `8..=192 kHz`), drift `< 10 ms` y `0` underruns verificados en simulación continua de 60 min con `+150 ppm`, e inyección de silencio digital con reset al reanudar.
- `mixer.rs`: `AudioMatrixMixer` lock-free Float32 Stereo 48 kHz sobre ring buffers SPSC (`rtrb`), controles atómicos (`AtomicChannelControl`), matriz de 6 pistas con limitador por stem, retiro de fuentes (`quitar_fuente`) y publicación VU **50 Hz** con seqlock sobre `VuSharedBlock`.
- `audio_encoder.rs`, `engine.rs`, `session.rs`: puertos hexagonales (`AudioTrackEncoder`, `AudioSessionEnumerator`, `VuSharedSink`), `AudioEngine` para IPC `audio.*` (pistas activas derivadas de los canales, recarga en caliente de `app_families_user.toml`, controles en vivo limpiados al cambiar modo FiveM) y `ActiveAudioRecording` en hilo MMCSS `"Pro Audio"` con reloj QPC/Hns (`AudioClock`) y handshake síncrono de pistas reales.
- `sys/`: `guards.rs` (RAII COM/MMCSS/MF/Win32), `sessions.rs` (`IAudioSessionManager2` + `IAudioMeterInformation` filtrado por estado + `IMMNotificationClient` + `IAudioSessionNotification` re-registrable, rutas de exe resueltas), `icons.rs` (PNG DEFLATE real vía `flate2`, máscara/24bpp, caché LRU por `mtime` con `Arc<str>`), `loopback.rs` (`ActivateAudioInterfaceAsync` Process Loopback seguro con guard RAII de `PROPVARIANT`, captura frame-atómica y salud observable) y `aac_mft.rs` (codificador nativo Windows Media Foundation AAC-LC MFT con renegociación de `STREAM_CHANGE`, `AudioSpecificConfig` real y validación de bitrate).
