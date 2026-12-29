# Guía de Contribución (`CONTRIBUTING.md`)

¡Gracias por tu interés en construir **Mamba**! Antes de escribir código, leé [AGENTS.md](AGENTS.md) y los documentos técnicos en `docs/`.

---

## 1. Requisitos del Entorno de Desarrollo (Windows 10/11 x64)

- **Windows 10 Build 20348+** o **Windows 11** (necesario para WASAPI Process Loopback y pruebas reales de WGC).
- **Rust**: `rustup` con toolchain estable (`MSVC x86_64-pc-windows-msvc`, MSRV `1.85+`), `rustfmt` y `clippy`.
- **Build Tools de Visual Studio 2022** (carga de trabajo *Desarrollo para el escritorio con C++* + Windows 11 SDK).
- **Node.js `>= 22.22.2`** (ver `.nvmrc` / `.node-version`) y **`pnpm`** (`corepack enable`).
- **Opcional para empaquetado**: NSIS 3.x (para generar `Mamba-Setup-x64.exe`) y `cargo-audit`.

---

## 2. Flujo de Trabajo y Ramas

- Trabajá siempre en una rama dedicada desde `main`:
  - `feat/<tema>`, `fix/<tema>`, `perf/<tema>`, `docs/<tema>`.
- Seguí **Conventional Commits en español (`es-AR`)**:
  - `feat(m1): implementar pipeline zero-copy d3d11 con wgc`
  - `perf(audio): reducir latencia del resampler en modo pro-split`
  - `fix(mux): asegurar cierre limpio del ultimo fragmento fmp4`
  - `docs(roadmap): marcar fase m1 completada`

---

## 3. Reglas Clave Antes de Abrir un PR

1. **Cero regresiones de rendimiento**: respetá los presupuestos de RAM, CPU y frames perdidos de [docs/02-ARCHITECTURE.md](docs/02-ARCHITECTURE.md).
2. **Calidad estricta**:
   - Sin `.unwrap()`, `.expect()`, `panic!`, `dbg!` ni `todo!` en Rust.
   - Sin `any`, colores literales fuera de `styles/tokens.css`, `console.log` ni `useState` a 60 Hz en TypeScript/React.
3. **Documentación viva**: si cambiás un comando IPC, una tabla SQLite o una opción visible, actualizá el `.md` correspondiente y agregá la línea en [CHANGELOG.md](CHANGELOG.md).
4. **Verificación completa**: ejecutá todos los comandos de la Sección 7 de [AGENTS.md](AGENTS.md) y verificá que pasen con `0` warnings.
