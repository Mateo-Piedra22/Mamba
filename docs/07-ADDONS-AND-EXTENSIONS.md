# 07 — Ecosistema de Add-ons, Extensiones e Ideas de Alto Valor

Para mantener el núcleo de **Mamba** diminuto, rápido y sin bloatware (fiel a la filosofía local-first), todas las funcionalidades complementarias se diseñan como **Add-ons Opt-In** desactivados por defecto que el usuario puede habilitar con 1 click desde la pestaña `Add-ons`.

---

## 1. Arquitectura de Add-ons (Zero-Overhead si no los usás)

- **Principio "Pay Only For What You Use"**: Un add-on desactivado ocupa **0 KB de RAM y 0 % de CPU**.
- **Dos niveles de extensibilidad**:
  1. **Add-ons Oficiales Integrados (Feature Modules)**: módulos ligeros ya auditados (como *Discord Compress*, *FiveM Log Bookmarks*, *WebSocket API*) que solo instancian sus hilos/hooks al habilitarse.
  2. **Add-ons Externos / Descargables (Sidecar / WASM)**: paquetes con `manifest.json` firmado que se descargan bajo demanda a `%LOCALAPPDATA%\Mamba\addons\` (ej. modelos locales de Whisper para subtítulos, que pesan ~150 MB y jamás deberían inflar el instalador principal de Mamba).

### Manifiesto de Add-on (`addon.json`)
```json
{
  "id": "mamba.fivem-log-bookmarks",
  "name": "FiveM Smart Log Bookmarks",
  "version": "1.0.0",
  "author": "Mamba Team",
  "min_mamba_version": "1.0.0",
  "permissions": ["read_fivem_logs", "create_bookmark", "trigger_replay"],
  "runtime": "native-module",
  "estimated_ram_mb": 1.2
}
```

---

## 2. Catálogo de Add-ons y Mejoras Propuestas

### 1. FiveM Smart Log Bookmarks *(Anti-Cheat Safe — Sin Hooks)*
- **Qué hace**: Lee en modo solo-lectura el archivo de log local del cliente de FiveM (`%LOCALAPPDATA%\FiveM\FiveM.app\logs\CitizenFX_log_*.log`) buscando eventos configurables por el usuario (ej. conexión a servidor, desconexión, crashes de recursos, keywords personalizadas de chat/consola o eventos que un servidor RP exponga en consola).
- **Por qué es genial**: Coloca **marcadores automáticos (`⚑`)** en tu grabación o etiqueta el clip con el nombre del servidor FiveM donde estabas jugando — **sin leer memoria ni tocar el proceso de FiveM**.

### 2. Discord 1-Click Share & Auto-Compress *(Incluido en Core / Extendido)*
- **Qué hace**: Presets exactos (`8 MB`, `10 MB` Nitro Free, `25 MB` Boost Lv2, `50 MB`, `100 MB`). Calcula el bitrate video+audio exacto (`target_bytes * 0.96 / duration_sec`), codifica con tu GPU en pocos segundos y copia el archivo directo al portapapeles de Windows (`CF_HDROP`) para pegar en Discord con `Ctrl+V`.
- **Extra**: Opción de **envío directo a un Discord Webhook propio** (ej. canal privado `#mis-clips` de tu banda/facción en FiveM).

### 3. Self-Hosted / Custom Cloud Uploader (S3, Cloudflare R2, Catbox, SFTP)
- **Qué hace**: Si algún día querés compartir clips largos por link sin pagar Medal Pro ni subir a servidores de terceros, configurás tu propio bucket **Cloudflare R2** (10 GB gratis/mes, egress gratuito) o servidor propio → 1 click en Mamba sube el clip y te copia el enlace directo al portapapeles.
- **Privacidad**: Tus credenciales viven cifradas en el **Windows Credential Manager**, nunca en texto plano.

### 4. Subtítulos Locales Automáticos (Whisper.cpp / GPU Offline)
- **Qué hace**: Descarga opcional de un modelo Whisper ligero (`small` / `medium` cuantizado) que corre 100 % local en tu GPU sobre la **Pista 4 (Micrófono)** y/o **Pista 5 (Discord)** para generar subtítulos `.srt` o quemarlos en un clip corto para TikTok/Shorts/Reels (vertical `9:16` con reencuadre rápido).

### 5. Modo Vertical 9:16 Rápido (Shorts / Reels / TikTok)
- **Qué hace**: En el Trimmer, un toggle `16:9 → 9:16` con dos presets ultra rápidos:
  - *Center Crop* (ideal para tiroteos / POV FiveM).
  - *Blur Background* (video completo centrado con fondo desenfocado en GPU).

### 6. Control Remoto Local (Stream Deck / Celular / WebSocket API)
- **Qué hace**: Expone un servidor WebSocket local en `127.0.0.1:47890` (desactivado por defecto, protegido por token local) para controlar Mamba desde **Elgato Stream Deck**, **Touch Portal**, scripts de PowerShell o una mini-app web en tu celular dentro de tu Wi-Fi local (iniciar REC, guardar Replay, mutear Discord, poner Bookmarks).

### 7. Exportador de Pistas Separadas ("Stems para Editores")
- **Qué hace**: Con 1 click exporta un clip en formato compatible inmediato con **DaVinci Resolve / Adobe Premiere / CapCut** o extrae cada pista de audio como `.wav` / `.flac` independiente + archivo de capítulos EDL/XML con tus Bookmarks ya colocados en la línea de tiempo del editor.

### 8. Perfiles Inteligentes por Escena + Auto-Pausa en Alt-Tab
- **Qué hace**:
  - **Protección de Privacidad en Alt-Tab**: Si minimizás FiveM para revisar WhatsApp Web, tu banco o Discord privado, Mamba puede pausar automáticamente la captura (o congelar el último frame de FiveM / mostrar una placa negra) para que **jamás se filtre información privada en un clip**.
  - **Auto-organización de carpetas**: Guarda automáticamente en `Clips/<Juego>/<YYYY-MM>/<Fecha>_<Servidor>_<Tag>.mp4`.

### 9. Indicador de Audio "Mic Muted Warning"
- **Qué hace**: Si empezás a hablar fuerte en tu micrófono físico mientras el canal de Mic en Mamba está muteado (error clásico que arruina clips de 1 hora), el HUD Pill muestra un aviso sutil: *"🎙 Tu micrófono está silenciado en Mamba"*.
