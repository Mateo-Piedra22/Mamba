# Política de Seguridad de Mamba (`SECURITY.md`)

La seguridad, la privacidad local y la compatibilidad total con sistemas anti-cheat son pilares no negociables de **Mamba**.

---

## 1. Garantías de Diseño

- **100 % Local-First y Cero Telemetría**: Mamba no requiere cuentas, no envía métricas de uso, no sube grabaciones ni lee datos personales. La única comunicación de red opcional es la consulta de actualizaciones a GitHub Releases (desactivable por completo en Ajustes).
- **100 % Anti-Cheat Safe**: Mamba **nunca** inyecta DLLs, no hookea DirectX/Vulkan (`IDXGISwapChain::Present`) ni lee memoria de FiveM ni de ningún otro juego. Utiliza exclusivamente APIs públicas y documentadas de Windows (`Windows.Graphics.Capture`, `DXGI Desktop Duplication`, `WASAPI Process Loopback`, `DirectComposition`).
- **Aislamiento IPC Local**: La comunicación entre `mamba-daemon.exe` y `mamba-ui.exe` se realiza mediante Named Pipes y Shared Memory con ámbito por sesión de usuario (`SID`), sin abrir puertos TCP ni exponer servicios en red.
- **Actualizador Verificado Criptográficamente**: Toda actualización descargada desde GitHub Releases se valida mediante **SHA-256** y firma digital **Ed25519** (con clave pública embebida en el binario compilado) antes de ejecutarse.
- **Protección de Credenciales de Add-ons**: Si el usuario habilita add-ons opcionales con credenciales (ej. S3/Cloudflare R2 o Webhooks), los secretos se cifran usando **Windows DPAPI (`CurrentUser`)** / Credential Manager y jamás se almacenan en texto plano ni dentro de `config.toml`.
- **Seguridad de Memoria y UI**: Crates de lógica pura compilados con `#![forbid(unsafe_code)]`; superficie `unsafe` estrictamente aislada en wrappers RAII de Win32/COM; UI sin `dangerouslySetInnerHTML`, sin permisos Tauri excesivos y con CSP estricta.

---

## 2. Versiones Soportadas

| Versión | Soporte de Seguridad |
| :--- | :---: |
| `1.x` (última estable) | Soportada |
| `< 1.0` (desarrollo / alpha / beta) | Mejora continua en `main` |

---

## 3. Cómo Reportar una Vulnerabilidad

Si encontrás un fallo de seguridad (por ejemplo en el verificador Ed25519 del actualizador, en el aislamiento de permisos de Named Pipes, en el manejo de rutas de archivos o en la ejecución de add-ons):

1. **No abras un Issue público** con detalles explotables.
2. Usá **GitHub Security Advisories** (*Pestaña Security → Report a vulnerability*) en el repositorio oficial.
3. Incluí:
   - Versión de Mamba y build de Windows (`winver`).
   - Pasos claros para reproducir el problema o prueba de concepto mínima.
   - Impacto estimado.

Responderemos dentro de las **72 horas** con evaluación, plan de mitigación y crédito en el `CHANGELOG.md` si así lo deseás.
