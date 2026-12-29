# ADR-0001 — Arquitectura Dual-Process (`mamba-daemon` + `mamba-ui`) y Pipeline GPU Zero-Copy

- **Estado**: Aceptado
- **Fecha**: 2026-12-29
- **Fase**: M0 / M1

---

## 1. Contexto
Mamba debe superar a Medal.tv y Ombra ofreciendo una interfaz de estudio moderna y al mismo tiempo mantener un consumo mínimo mientras se juega FiveM (≤ 15 MB RAM idle, < 1.5 % CPU grabando, 0 % de impacto perceptible en FPS) y 100 % de compatibilidad con sistemas anti-cheat.

## 2. Decisión
1. **Separar la aplicación en dos binarios**:
   - `mamba-daemon.exe` (Rust puro, residente en System Tray, sin WebView2).
   - `mamba-ui.exe` (Tauri v2 + React 19 + Tailwind v4), lanzado bajo demanda y finalizado por completo al cerrar la ventana.
2. **Comunicación por Windows Named Pipe (`\\.\pipe\mamba-control-v1-*`) + Shared Memory lock-free** para medidores VU a 60 Hz.
3. **Pipeline de video 100 % Zero-Copy en GPU** (`WGC`/`DXGI` → `ID3D11VideoProcessor`/HLSL → `NVENC`/`AMF`/`QSV` vía Media Foundation Async MFT con `IMFDXGIDeviceManager`) escribiendo en **Fragmented MP4 (`fMP4`)** crash-safe.

## 3. Alternativas Consideradas
- **Tauri v2 monolítico ocultando WebView2 en tray**: Descartado. Retiene 80–150 MB de RAM y procesos auxiliares de GPU mientras jugás.
- **Tauri v2 destruyendo y recreando WebView2 dentro del mismo proceso**: Descartado. Riesgo histórico de fugas de handles COM/WebView2 tras muchos ciclos y ausencia de aislamiento de crashes frente a la grabación activa.
- **UI nativa pura (Win32 / ImGui / Slint)**: Descartado para v1.0. Menor velocidad para construir un Trimmer multi-pista con waveforms, biblioteca rica y visor editorial de changelogs; Dual-Process logra el mismo consumo en juego (0 MB UI) con mejor UX al abrir el estudio.
- **Hooking DirectX (`IDXGISwapChain::Present`)**: Prohibido. Inseguro frente a anti-cheats (FiveM Adhesive, EAC, BattlEye, Vanguard).

## 4. Consecuencias e Invariantes
- **Positivas**: 0 MB de WebView2 durante el juego, aislamiento total ante fallos de UI, arranque en tray < 80 ms, 0 bytes de frames sin comprimir transferidos a RAM del CPU.
- **Trade-offs**: Requiere contrato IPC estricto (cubierto por SSOT en `crates/mamba-common` + `scripts/verificar-ipc.mjs`) y latencia de apertura de UI ~250 ms al invocarla desde el tray.
- **Verificación**: Benchmarks automatizados de ciclo abrir/cerrar UI (20x sin drops), RAM daemon ≤ 15 MB idle y test de corte abrupto (`taskkill /F`) sobre `fMP4`.
