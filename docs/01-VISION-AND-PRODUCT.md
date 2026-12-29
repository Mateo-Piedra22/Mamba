# 01 — Visión de Producto, Posicionamiento y Alcance

> **Mamba** es un grabador de pantalla/juegos e *Instant Replay* **100 % local, ultra-ligero, cero-bloat y diseñado desde el primer día para dominar FiveM** (y cualquier otro juego o aplicación en Windows 10/11).

---

## 1. El Problema que Resuelve Mamba

Los grabadores actuales obligan al usuario a elegir entre **bloatware pesado** o **complejidad técnica excesiva**:

1. **Medal.tv / Outplayed**: Ejecutan runtimes pesados tipo Electron/Chromium constantemente en segundo plano, requieren cuenta, empujan feeds sociales y subidas cloud, consumen **300–700 MB de RAM** en reposo y provocan micro-stutters en juegos sensibles al CPU como **FiveM** (que ya satura el hilo principal del motor RAGE).
2. **Ombra**: Excelente filosofía minimalista local y liviana, pero carece de resolución inteligente de audio multi-proceso (crítico para FiveM), mixer visual avanzado con DSP de micrófono en tiempo real, escalado/corrección de resoluciones estiradas (4:3 PvP), editor multi-pista post-grabación y ecosistema de complementos modulares.
3. **OBS Studio**: Potente, pero requiere configurar manualmente múltiples fuentes de audio en beta, no ofrece biblioteca visual de clips ni recortador instantáneo integrado, ni compresor 1-click para Discord, ni gestión automática de espacio en disco, ni perfiles "plug & play" para FiveM.
4. **NVIDIA ShadowPlay / AMD ReLive**: Atados a un fabricante, cuentas obligatorias (NVIDIA App), audio limitado a 2 pistas (sin separación por aplicación: te graba Spotify, notificaciones de Windows y Discord mezclados con el juego).

### El Problema Específico de FiveM (Nuestra Ventaja Injusta)
FiveM no es un proceso único: **emite audio desde al menos dos familias de procesos simultáneamente**:
- `FiveM_*GTAProcess.exe` (ej. `FiveM_b2944_GTAProcess.exe`, `FiveM_b3095_GTAProcess.exe`, `FiveM_b3258_GTAProcess.exe`): motor del juego, autos, disparos, voz de proximidad nativa (`pma-voice` / Mumble).
- `FiveM_*ChromeBrowser.exe` / subprocesos CEF: interfaces NUI, teléfonos in-game, radios de autos (`xsound` / YouTube / Spotify embebidos), pantallas de carga, alertas de dispatch.

Los grabadores tradicionales capturan solo el proceso principal (perdiendo radios/teléfonos/NUI) o capturan todo el escritorio (mezclando notificaciones, Chrome, música o Discord). **Mamba resuelve esto de raíz mediante su motor de _Smart Process Families_**.

---

## 2. Principios Rectores (No Negociables)

| Principio | Traducción Técnica |
| :--- | :--- |
| **Cero Impacto en FPS** | Captura GPU *zero-copy* (`ID3D11Texture2D` → encoder hardware NVENC/AMF/QSV). El frame nunca pisa la RAM del CPU. Sin inyección de DLLs (100 % seguro frente a anti-cheats). |
| **Cero UI en Segundo Plano** | Arquitectura **Dual-Process**: el daemon de grabación (`mamba-daemon.exe`) es Rust nativo puro sin WebView. Al cerrar la ventana, la UI se termina por completo (**0 MB de WebView2 mientras jugás**). |
| **Local-First & Privacidad Total** | Sin cuentas, sin telemetría, sin subidas forzadas, sin marcas de agua. Todos tus archivos son `.mp4` / `.mkv` estándar en tu disco. |
| **Audio Quirúrgico Multi-Pista** | Captura selectiva por aplicación/familia de procesos (WASAPI Process Loopback) con **hasta 6 pistas simultáneas** en el mismo archivo + Track 1 Master Mix para reproducción instantánea en cualquier reproductor. |
| **A Prueba de Crashes** | Muxing nativo en **Fragmented MP4 (`fMP4`)** o MKV. Si FiveM crashea o se corta la luz tras 2 horas grabando, el archivo sigue siendo 100 % reproducible. |
| **Estudio Instantáneo Integrado** | Biblioteca local, recorte *lossless* en <0.5 s, remix de pistas de audio post-grabación (muteá Discord después de grabar), y compresión 1-click para Discord (10 MB / 25 MB) copiada directo al portapapeles. |
| **Modular y Sin Bloat** | El núcleo es minúsculo. Funciones extra (subida a webhook/S3, subtítulos locales, auto-clip por logs de FiveM) viven como **Add-ons opt-in** descargables solo si los activás. |

---

## 3. Matriz Competitiva: Mamba vs. Competencia

| Característica | **Mamba (Objetivo)** | **Ombra** | **Medal.tv** | **OBS Studio** | **ShadowPlay** |
| :--- | :---: | :---: | :---: | :---: | :---: |
| **RAM en reposo (jugando)** | **~12–25 MB** *(sin buffer)* | ~15–30 MB | 350–700+ MB | 180–400 MB | 120–250 MB |
| **CPU en grabación 1080p60** | **< 0.8 %** | ~0.5–1.5 % | 4–10 % | 2–5 % | ~1 % |
| **100 % Local / Sin cuenta** | **Sí** | Sí | No | Sí | Parcial (NV App) |
| **Auto-detección FiveM Dual-Audio** | **Nativo (Unificado o Split)** | No | Parcial | Manual (2 fuentes) | No |
| **Audio por App (Discord, Spotify, etc.)** | **Sí (Familias + Exclusión)** | Básico | Sí (pesado) | Sí (Beta manual) | No |
| **Pistas simultáneas (Master + Stems)** | **Hasta 6 pistas** | Hasta 3 | Limitado | Hasta 6 | Máx. 2 |
| **DSP Micrófono (RNNoise + Gate + Comp)** | **Nativo en tiempo real** | No | Básico | Filtros manuales | RTX Voice externo |
| **Corrección Stretched Res (4:3 → 16:9)** | **1-Click GPU Shader** | No | No | Manual | No |
| **Instant Replay + Escalado a Full Rec** | **Sí (Prepend Buffer)** | Sí | Sí | No nativo | No |
| **Marcadores / Bookmarks en vivo** | **Sí (Hotkey + Timeline)** | No | Sí | Plugin | No |
| **Crash-Safe (fMP4 / MKV)** | **Sí (nativo fMP4)** | Sí | Parcial | Sí (MKV/Hybrid MP4) | No (corrompe MP4) |
| **Trimmer Lossless + Remix Post-Audio** | **Sí (integrado)** | Trimmer básico | Editor pesado | No | No |
| **Compresor 1-Click Discord + Clipboard** | **Sí (GPU 10/25/50 MB)** | No | Link cloud | No | No |
| **Anti-Cheat Safe (Sin DLL Hook)** | **100 % (WGC / DXGI)** | Sí | Inyecta overlay | Hook en GameCap | Driver |
| **Auto-Updater + Changelogs Visuales** | **Sí (Ed25519 + UI rica)** | Básico | Forzado | Manual/Popup | NVIDIA App |

---

## 4. Perfiles de Usuario y Casos de Uso Clave

### A. Jugador de FiveM Roleplay (Caso Primario)
- Juega sesiones de 2 a 6 horas en servidores RP con `pma-voice`, teléfonos NUI y radios de auto.
- Necesita **Instant Replay de 2 a 5 minutos** para guardar escenas memorables o pruebas de reportes (anti-rol / RDM / bugs), y grabación completa para eventos importantes.
- Quiere escuchar **FiveM Juego + FiveM NUI** limpios, tener su **Micrófono** con supresión de ruido (sin teclado mecánico) y poder **mutear Discord** en post-producción si estaba en llamada con amigos fuera de rol.
- Necesita compartir un clip de 45 segundos en el Discord del servidor en menos de 5 segundos (**recorte rápido + botón "Para Discord 10 MB" + `Ctrl+V`**).

### B. Jugador de FiveM PvP / FPS Competitivos (Valorant, CS2, Rust, Fortnite)
- Prioridad absoluta: **0.0 % de input lag y 0 FPS perdidos**.
- A menudo juega en resoluciones estiradas (`1440x1080`, `1280x960`, `1280x1024`) y quiere que sus clips salgan limpios en `16:9` sin barras negras.
- Graba a **1080p/1440p 60–120 FPS** con codec **HEVC / AV1 CQP** para máxima nitidez en movimiento rápido.
- Usa hotkeys rápidos: `F8` guardar clip, `F7` marcar kill/momento, `Alt+F9` iniciar/detener grabación completa.

### C. Grabador General Local (Tutoriales, Dev, Discord, Apps)
- Quiere grabar una ventana específica o monitor entero con audio exclusivo de esa app + su voz, eligiendo resolución, bitrate, FPS y volúmenes por canal sin abrir el pesado OBS.

---

## 5. Catálogo Completo de Funcionalidades

### Nivel 1 — Core de Grabación de Video
- **Captura Dual Zero-Copy**:
  - **Modo Ventana / Juego (WGC — Windows Graphics Capture)**: captura directa de la ventana objetivo (funciona en Borderless, Windowed y Win11 Flip Fullscreen, incluso con Alt-Tab, sin inyectar DLLs y ocultando el borde amarillo de Windows 11).
  - **Modo Monitor / Pantalla Completa (DXGI Desktop Duplication)**: respaldo ultra-veloz para juegos en Exclusive Fullscreen o grabación de escritorio.
  - **Auto-Detección de Juegos**: escanea procesos activos contra una base local de juegos (con FiveM prioritario) y arma automáticamente el buffer de Instant Replay o inicia grabación según perfil.
- **Control Total de Calidad**:
  - Resoluciones: Nativa, 4K (2160p), 1440p, 1080p, 900p, 720p, o personalizada (`WxH`).
  - **Modo Aspect Ratio / Stretched Fix**: *Nativo*, *Estirar a 16:9 (FiveM PvP)*, *Fit con Letterbox*, *Crop inteligente*.
  - Framerate: `30`, `60`, `90`, `120`, `144`, `240` FPS (o sincronizado al monitor).
  - Codecs Hardware: **H.264 (AVC)**, **H.265 (HEVC)**, **AV1** (RTX 40/50, RX 7000+, Intel Arc).
  - Control de Tasa: **CQP** (calidad constante recomendada para local, slider `14–32`), **VBR** (target + max bitrate), **CBR** (bitrate fijo `4–150 Mbps`).
  - Rango de color y espacio: Rec.709 (Limited/Full) + **HDR a SDR Tone-Mapping en GPU** (evita clips lavados/quemados cuando jugás con Windows Auto-HDR activado).
  - Captura de cursor: On / Off / Solo en modo escritorio.

### Nivel 2 — Motor de Audio Inteligente (Especialidad FiveM)
- **Smart Process Families**: agrupación automática de ejecutables relacionados (`FiveM_GTAProcess` + `FiveM_ChromeBrowser`, `Discord*`, navegadores, etc.).
- **FiveM Unified vs. Pro-Split**:
  - *Unified*: un solo canal "FiveM" que captura ambos procesos sin cortes.
  - *Pro-Split*: dos faders independientes (`FiveM Juego/Voz` y `FiveM NUI/Radios`) con mute individual.
- **Selector de Apps en Vivo**: lista de aplicaciones abiertas con ícono real del `.exe` y medidor VU verde en tiempo real para identificar instantáneamente qué app está sonando.
- **Modo Exclusión ("Todo excepto...")**: graba el audio del sistema *excluyendo* Spotify o Discord con un click.
- **Hasta 6 Pistas Simultáneas**: Track 1 = Master Mix listo para reproducir + Tracks 2–6 = Stems aislados.
- **DSP Profesional de Micrófono (Tiempo Real, <0.2 % CPU)**:
  - **RNNoise** (supresión neuronal de ruido de teclado/ventilador, 100 % local).
  - **Noise Gate** (umbral de apertura/cierre + release suave).
  - **Compresor de voz** (nivela susurros y gritos).
  - **Limitador True-Peak (-1 dBFS)** (evita clipping/saturación).
  - **Sync con Push-to-Talk / Mute Hotkey**: opción de grabar el micrófono solo cuando apretás tu tecla de hablar en FiveM (`N`, `Caps`, botón lateral del mouse) o siempre abierto.

### Nivel 3 — Modos de Grabación Inteligentes
- **Instant Replay (Buffer Circular)**: `15 s` a `15 min` en RAM comprimida (GOP ring buffer) o modo híbrido NVMe (0 RAM extra). Guardado instantáneo (<100 ms) sin re-codificar.
- **Grabación Completa**: manual o automática al abrir juego.
- **Escalar Replay a Grabación Completa ("Prepend Buffer")**: si pasa algo increíble y empezás a grabar tarde, Mamba antepone automáticamente los últimos `X` segundos del Replay Buffer al inicio de tu grabación continua.
- **Marcadores / Bookmarks (`F7`)**: inserta capítulos timestamped en los metadatos del clip con feedback visual/sonoro discreto.
- **Capturas de Pantalla (`F11`)**: PNG lossless o WebP/AVIF ultra-liviano en un click.

### Nivel 4 — Estudio Local, Biblioteca y Gestión de Disco
- **Biblioteca Rápida**: tarjetas con thumbnails generados en GPU, filtros por juego (FiveM, Valorant, Escritorio...), favoritos, búsqueda, duración, tamaño y resolución.
- **Recortador Instantáneo (Trimmer)**:
  - **Exportación Lossless (Stream Copy)**: corta en keyframes sin recodificar (<0.5 s).
  - **Exportación Precisa (Frame-Exact GPU)**: recorte exacto al fotograma + opción de aplicar nuevo volumen/mute a cada pista grabada.
- **Compresor 1-Click para Discord**: presets `8 MB`, `10 MB` (Nitro Free), `25 MB`, `50 MB`, `100 MB` — calcula el bitrate exacto, comprime por GPU en segundos y **copia el archivo al portapapeles de Windows** (`Ctrl+V` directo en Discord).
- **Stitcher Rápido**: uní 2 o más clips en orden en un solo video.
- **Gestor de Almacenamiento (Auto-Prune)**: límite de cuota (ej. `50 GB` o `30 días`) con limpieza automática FIFO de clips no protegidos/no favoritos.
- **Perfiles por Juego**: ajustes independientes para FiveM (ej. 1080p60 CQP 20 + Split Audio + 2 min Replay) vs. Valorant (1440p120 + Stretched 4:3 Fix + 45 s Replay).

### Nivel 5 — UX, HUD, Actualizador y Changelogs
- **HUD Pill Cero-Hook**: cápsula minimalista translúcida opcional (DirectComposition, click-through, nunca toca DirectX del juego) con estado `REC / REPLAY`, cronómetro, estado de mic y toasts de confirmación.
- **Feedback Sonoro Personalizable**: sutiles sonidos de confirmación (clip guardado, inicio/fin REC, bookmark) con volumen propio y **automáticamente excluidos de la grabación**.
- **Estimador de Consumo en Vivo**: muestra en Ajustes cuántos `GB/hora` de disco, `MB` de RAM de buffer y carga estimada de encoder usará tu configuración *antes* de guardarla.
- **Auto-Updater Nativo In-App**: descargas desde GitHub Releases firmadas con Ed25519, actualización silenciosa o bajo demanda, **bloqueo inteligente mientras grabás** (se instala al cerrar o al quedar inactivo).
- **Changelogs Formateados en la App**: modal y sección dedicada de "Novedades" con diseño editorial, badges por categoría (`Nuevo`, `FiveM`, `Rendimiento`, `Corrección`), historial completo de versiones y notas técnicas desplegables.

---

## 6. Alcance Inicial (v1.0) vs. Expansiones (Add-ons)

| Incluido en v1.0 (Core Local) | Post-v1.0 (Add-ons Opt-In, ver `07-ADDONS-AND-EXTENSIONS.md`) |
| :--- | :--- |
| Captura WGC + DXGI Zero-Copy + NVENC/AMF/QSV | Subida opcional a Webhook Discord / S3 / Cloudflare R2 |
| Audio Multi-Proceso WASAPI + FiveM Smart Group + 6 pistas | Auto-Clipper por Logs locales de FiveM (RP/Killfeed sin hook) |
| DSP Micrófono (RNNoise, Gate, Compressor, Limiter) | Subtítulos automáticos offline (Whisper local GPU) |
| Instant Replay + Full Rec + Prepend + Bookmarks | Integración Stream Deck / WebSocket API local |
| Biblioteca + Trimmer + Remix de pistas + Discord Compress | Monitor de telemetría FPS / Frametime en archivo adjunto |
| Instalador `.exe` + Auto-Updater + Changelogs in-app | Modo Picture-in-Picture / Webcam ligera opcional |
