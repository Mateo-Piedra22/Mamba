# 06 — Empaquetado `.exe`, Actualizador Automático In-App y Changelogs

Este documento define cómo **Mamba** se compila, empaqueta en un instalador Windows `.exe` profesional, se publica en GitHub Releases y se actualiza automáticamente dentro de la app con changelogs ricos y formateados.

---

## 1. Artefactos de Distribución (GitHub Releases)

Cada tag `vX.Y.Z` publicado en GitHub genera automáticamente:

| Artefacto | Descripción | Tamaño Objetivo |
| :--- | :--- | :---: |
| `Mamba-Setup-X.Y.Z-x64.exe` | **Instalador NSIS moderno** (sin privilegios de admin por defecto: instala en `%LOCALAPPDATA%\Programs\Mamba`, registra acceso directo, desinstalador limpio y opción "Iniciar con Windows"). | **≤ 15 MB** |
| `Mamba-Portable-X.Y.Z-x64.zip` | **Versión Portable** (guarda `config.toml` y DB en `./portable_data/`, ideal para pendrive o pruebas sin instalar). | **≤ 14 MB** |
| `latest.json` | Manifiesto oficial leído por el Auto-Updater de Mamba (incluye versión, URLs, firma **Ed25519**, SHA-256 y changelog estructurado). | < 10 KB |
| `SHA256SUMS.txt` | Hashes verificables de todos los binarios publicados. | < 1 KB |

> **WebView2 Runtime**: Windows 11 y Windows 10 actualizado ya incluyen Microsoft Edge WebView2 preinstalado. El instalador NSIS verifica su presencia y solo descarga el *Evergreen Bootstrapper* (~1.7 MB) si faltara, manteniendo el instalador de Mamba diminuto.

---

## 2. Arquitectura del Auto-Updater In-App (`crates/mamba-updater`)

El actualizador de Mamba está diseñado para ser **100 % seguro, transparente y respetuoso con tus partidas**:

```mermaid
stateDiagram-v2
    [*] --> Idle
    Idle --> Checking: Al iniciar (+ cada 6h si activo) o manual
    Checking --> UpToDate: version remota <= actual
    Checking --> UpdateAvailable: nueva versión válida
    UpdateAvailable --> Downloading: Auto-descarga o click usuario
    Downloading --> Verifying: Descarga completa
    Verifying --> VerificationFailed: Firma Ed25519 o SHA-256 inválida
    Verifying --> ReadyToInstall: Firma Ed25519 + SHA-256 OK ✓
    ReadyToInstall --> DeferredWait: Usuario grabando o jugando FiveM
    DeferredWait --> Applying: Grabación detenida / juego cerrado
    ReadyToInstall --> Applying: Usuario pulsa "Reiniciar e Instalar"
    Applying --> [*]: Cierra daemon/UI → ejecuta instalador silencioso (/S) → relanza Mamba + muestra Changelog
```

### Reglas de Seguridad y Comportamiento del Updater
1. **Nunca Interrumpe una Grabación**:
   - Si `mamba-daemon` está en estado `Recording` o con un juego fullscreen activo, **jamás fuerza un reinicio**. Muestra un badge discreto en la UI y espera a que termines o a que presiones *"Reiniciar e Instalar"*.
2. **Verificación Criptográfica Doble (Zero Trust)**:
   - La clave pública **Ed25519** está embebida en el binario compilado (`mamba-updater`).
   - La clave privada vive exclusivamente en **GitHub Actions Secrets** (`MAMBA_SIGNING_PRIVATE_KEY`).
   - Antes de ejecutar cualquier instalador descargado, Mamba verifica tanto el `SHA-256` del archivo como la firma `Ed25519` del manifiesto. Si falla, borra el archivo temporal y aborta con alerta.
3. **Canales de Actualización**:
   - `Estable` (por defecto): solo releases probados (`v1.x.y`).
   - `Beta / Pre-release` (opt-in en Ajustes): para probar mejoras experimentales de FiveM o encoders antes del lanzamiento general.
4. **Control Total del Usuario**:
   - Modos configurables: *Descargar automáticamente e instalar al cerrar*, *Solo notificar (yo elijo cuándo bajar)*, o *Manual (cero peticiones de red en segundo plano)*.
5. **Rollback Seguro**:
   - Antes de sobreescribir `config.toml` o migrar el esquema de SQLite, Mamba guarda un respaldo automático (`backup-vX.Y.Z/`) para permitir volver a la versión anterior sin perder clips ni perfiles.

---

## 3. Esquema de `latest.json` y Changelogs Ricos In-App

Para que Mamba muestre **changelogs hermosos, categorizados y nativos** (no un muro de texto plano), GitHub Actions genera `latest.json` a partir de un bloque estructurado (o frontmatter/secciones en `CHANGELOG.md`):

```json
{
  "version": "1.2.0",
  "channel": "stable",
  "pub_date": "2026-06-15T18:00:00Z",
  "min_os_build": 19041,
  "headline": "FiveM Pro-Split Audio + Compresión 1-Click para Discord",
  "highlights": [
    "Separación automática de FiveM Juego y FiveM NUI/Radios en dos faders independientes.",
    "Nuevo botón 'Para Discord 10 MB' que comprime en GPU y copia directo al portapapeles."
  ],
  "sections": [
    {
      "category": "fivem",
      "label": "FiveM",
      "items": [
        {
          "title": "Re-enganche automático de FiveM_ChromeBrowser",
          "detail": "Al cambiar de servidor o reiniciar NUI, el audio de radios y teléfono vuelve en <150 ms sin reiniciar la grabación."
        }
      ]
    },
    {
      "category": "feature",
      "label": "Nuevo",
      "items": [
        {
          "title": "Compresor 1-Click para Discord (8 / 10 / 25 / 50 MB)",
          "detail": "Calcula bitrate óptimo y copia el archivo listo para Ctrl+V."
        }
      ]
    },
    {
      "category": "perf",
      "label": "Rendimiento",
      "items": [
        {
          "title": "Menor uso de RAM en reposo",
          "detail": "Optimización de buffers IPC reduce el daemon en tray a 14 MB.",
          "metric_badge": "-4.2 MB RAM"
        }
      ]
    },
    {
      "category": "fix",
      "label": "Correcciones",
      "items": [
        {
          "title": "Fix de recorte con HDR activado",
          "detail": "Resuelve brillo excesivo al exportar clips grabados con Windows Auto-HDR."
        }
      ]
    }
  ],
  "platforms": {
    "windows-x86_64": {
      "url": "https://github.com/Mateo-Piedra22/Mamba/releases/download/v1.2.0/Mamba-Setup-1.2.0-x64.exe",
      "portable_url": "https://github.com/Mateo-Piedra22/Mamba/releases/download/v1.2.0/Mamba-Portable-1.2.0-x64.zip",
      "sha256": "<HEX_SHA256>",
      "signature": "<BASE64_ED25519_SIGNATURE>",
      "size_bytes": 12845056
    }
  }
}
```

### Cómo se renderiza en la UI de Mamba
- **Banner Superior de Versión**: Muestra `v1.2.0`, fecha localizada, el `headline` y los `highlights` destacados en tarjetas obsidian con acento esmeralda.
- **Pills de Categoría**:
  - `fivem` → Pill violeta (`--mamba-fivem`)
  - `feature` → Pill esmeralda (`--mamba-venom`)
  - `perf` → Pill ámbar/verde con `metric_badge` monospace (`-4.2 MB RAM`)
  - `fix` → Pill celeste (`--mamba-info`)
- **Historial Completo Offline**: Mamba cachea `changelog-history.json` localmente tras cada actualización para que puedas revisar todos los cambios pasados incluso sin internet.
- **Post-Update "Qué hay de nuevo"**: Al abrir la UI por primera vez después de actualizarse, muestra el modal de novedades de la versión recién instalada con botón *"Entendido"* (desactivable en Ajustes).

---

## 4. Pipeline CI/CD en GitHub Actions (Diseño Listo para Activar)

### Workflow 1: `ci.yml` (en cada Push / Pull Request)
1. **Rust Check & Lint**: `cargo fmt --check`, `cargo clippy --workspace -- -D warnings`, `cargo test --workspace` (runner `windows-latest`).
2. **Frontend Check**: `pnpm install --frozen-lockfile`, `pnpm typecheck`, `pnpm lint`, `pnpm build`.
3. **Verificación de Tamaño**: valida que los binarios en modo `release` (`lto = "fat"`, `codegen-units = 1`, `strip = true`, `opt-level = "s"` o `3`) respeten el presupuesto de tamaño.

### Workflow 2: `release.yml` (al hacer push de tag `v*.*.*`)
1. Compila `mamba-daemon.exe` y `mamba-ui.exe` en `windows-latest` (MSVC x86_64, perfil `release` con LTO).
2. Genera íconos `.ico` desde `assets/brand/mamba-app-icon.svg`.
3. Empaqueta `Mamba-Setup-X.Y.Z-x64.exe` con **NSIS** y `Mamba-Portable-X.Y.Z-x64.zip`.
4. (Opcional futuro) Firma Authenticode del `.exe` (via Azure Trusted Signing / SignPath para proyectos Open Source — elimina advertencias de Windows SmartScreen).
5. Firma los hashes con la llave privada **Ed25519**, construye `latest.json` extrayendo las secciones de `CHANGELOG.md` y publica todo en **GitHub Releases**.
