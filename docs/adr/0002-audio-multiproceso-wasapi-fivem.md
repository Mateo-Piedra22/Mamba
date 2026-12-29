# ADR-0002 — Motor de Audio Multi-Proceso WASAPI y _Smart Process Families_ para FiveM

- **Estado**: Aceptado
- **Fecha**: 2026-12-29
- **Fase**: M2

---

## 1. Contexto
FiveM reproduce audio simultáneamente desde múltiples ejecutables hermanos (`FiveM_*GTAProcess.exe` para motor/voz RP y `FiveM_*ChromeBrowser.exe` para NUI, teléfonos y radios). Capturar un solo PID deja el clip incompleto; capturar todo el escritorio mezcla música, alertas y Discord impidiendo silenciar fuentes en post-producción.

## 2. Decisión
1. Utilizar **WASAPI Process Loopback** (`ActivateAudioInterfaceAsync` + `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`) guiado por un **Process Family Resolver** declarativo cuya única fuente de verdad es `profiles/app_families.toml`.
2. Agrupar automáticamente los procesos de FiveM con deduplicación por árbol padre-hijo y re-enganche dinámico (`< 150 ms`), soportando **Modo Unificado** y **Modo Pro-Split**.
3. Mezclar internamente en Float32 48 kHz sobre hilo MMCSS `Pro Audio` lock-free (cero alocaciones/mutex) alineado a reloj QPC (`Hns(i64)`), generando **Track 1 = Master Mix obligatorio** + **Tracks 2..6 = Stems aislados**.

## 3. Alternativas Consideradas
- **Requerir VB-Audio Virtual Cable / VoiceMeeter**: Descartado. Fricción de instalación, complejidad para usuarios finales y latencia adicional.
- **Escribir solo pistas separadas sin Track 1 Master Mix**: Descartado. Discord, Windows Media Player y navegadores solo reproducen la pista 1, haciendo que los clips parezcan mudos al compartirlos directamente.

## 4. Consecuencias e Invariantes
- **Positivas**: Experiencia plug & play real para FiveM, compatibilidad universal al arrastrar `.mp4` a Discord y libertad total de remix post-grabación en el Trimmer.
- **Trade-offs**: Requiere Windows 10 Build 20348+ / Windows 11 para Process Loopback (en builds anteriores se degrada automáticamente a captura de dispositivo clásico con aviso claro en UI).
- **Verificación**: Tests unitarios del matcher multi-build (`b2802`–`b3258` + `ChromeBrowser`), prueba de drift `< 10 ms` en 60 min y verificación de 6 pistas en `fMP4`.
