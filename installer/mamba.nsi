; =============================================================================
; MAMBA — Instalador Oficial NSIS para Windows 10/11 (x64)
; =============================================================================
; Características:
; - Sin privilegios de administrador (instala en %LOCALAPPDATA%\Programs\Mamba).
; - Compresión LZMA sólida (objetivo <= 15 MB).
; - Chequeo de Microsoft Edge WebView2 Evergreen (solo descarga si faltara).
; - Acceso directo en Menú Inicio y Escritorio + opción "Iniciar con Windows".
; - Desinstalador limpio registrado en Agregar o quitar programas (HKCU).
; - Modo silencioso (/S) compatible con Auto-Updater Ed25519 (cierra procesos
;   previos, reemplaza binarios y relanza Mamba para mostrar "Qué hay de nuevo").
; =============================================================================

Unicode True
SetCompressor /SOLID lzma
SetCompressorDictSize 32

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "FileFunc.nsh"

!ifndef MAMBA_VERSION
  !define MAMBA_VERSION "1.0.0"
!endif
!ifndef MAMBA_VERSION_NUMERIC
  ; Cuatro componentes numéricos obligatorios para VIProductVersion (sanitizado de -rc/-beta)
  !define MAMBA_VERSION_NUMERIC "1.0.0.0"
!endif
!ifndef MAMBA_STAGE_DIR
  !define MAMBA_STAGE_DIR "..\dist-release\stage"
!endif
!ifndef MAMBA_OUT_FILE
  !define MAMBA_OUT_FILE "..\dist-release\Mamba-Setup-${MAMBA_VERSION}-x64.exe"
!endif
!ifndef MAMBA_ICON
  !define MAMBA_ICON "..\assets\icons\mamba-app.ico"
!endif

!define APP_NAME "Mamba"
!define APP_PUBLISHER "Mamba Contributors"
!define APP_URL "https://github.com/Mateo-Piedra22/Mamba"
!define UNINSTALL_REG_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\Mamba"
!define RUN_REG_KEY "Software\Microsoft\Windows\CurrentVersion\Run"
!define WEBVIEW2_GUID "{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"
!define WEBVIEW2_URL "https://go.microsoft.com/fwlink/p/?LinkId=2124703"

Name "${APP_NAME} ${MAMBA_VERSION}"
OutFile "${MAMBA_OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\Mamba"
InstallDirRegKey HKCU "${UNINSTALL_REG_KEY}" "InstallLocation"
RequestExecutionLevel user
BrandingText "Mamba v${MAMBA_VERSION} — Grabador Local Zero-Copy"

VIProductVersion "${MAMBA_VERSION_NUMERIC}"
VIAddVersionKey /LANG=1034 "ProductName" "Mamba"
VIAddVersionKey /LANG=1034 "CompanyName" "${APP_PUBLISHER}"
VIAddVersionKey /LANG=1034 "FileDescription" "Instalador de Mamba — Grabador e Instant Replay para Windows"
VIAddVersionKey /LANG=1034 "FileVersion" "${MAMBA_VERSION}"
VIAddVersionKey /LANG=1034 "ProductVersion" "${MAMBA_VERSION}"
VIAddVersionKey /LANG=1034 "LegalCopyright" "MIT License — Mamba Contributors"

; Interfaz Moderna (MUI2)
!define MUI_ABORTWARNING
!define MUI_ICON "${MAMBA_ICON}"
!define MUI_UNICON "${MAMBA_ICON}"
!define MUI_FINISHPAGE_RUN "$INSTDIR\mamba-daemon.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Iniciar Mamba en segundo plano (System Tray)"
!define MUI_FINISHPAGE_SHOWREADME ""
!define MUI_FINISHPAGE_SHOWREADME_NOTCHECKED
!define MUI_FINISHPAGE_SHOWREADME_TEXT "Abrir Mamba Studio ahora"
!define MUI_FINISHPAGE_SHOWREADME_FUNCTION LanzarMambaStudio

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "..\LICENSE"
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "Spanish"

; -----------------------------------------------------------------------------
; Funciones auxiliares
; -----------------------------------------------------------------------------
Function DetenerProcesosMamba
  ; Primero pedimos un cierre ordenado (finaliza grabaciones activas y borra mamba.lock)
  nsExec::ExecToLog '"$INSTDIR\mamba-daemon.exe" --shutdown'
  Pop $0
  nsExec::ExecToLog 'taskkill /IM mamba-ui.exe /F /T'
  Pop $0
  ; Solo forzamos el daemon si el cierre ordenado no terminó a tiempo
  nsExec::ExecToLog 'taskkill /IM mamba-daemon.exe /F /T'
  Pop $0
  Sleep 300
FunctionEnd

Function un.DetenerProcesosMamba
  nsExec::ExecToLog '"$INSTDIR\mamba-daemon.exe" --shutdown'
  Pop $0
  nsExec::ExecToLog 'taskkill /IM mamba-ui.exe /F /T'
  Pop $0
  nsExec::ExecToLog 'taskkill /IM mamba-daemon.exe /F /T'
  Pop $0
  Sleep 300
FunctionEnd

Function VerificarOInstalarWebView2
  ; Windows 11 y Windows 10 actualizado ya incluyen Microsoft Edge WebView2.
  ReadRegStr $0 HKLM "SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\${WEBVIEW2_GUID}" "pv"
  ${If} $0 != ""
    DetailPrint "WebView2 Runtime detectado (HKLM WOW6432Node v$0)."
    Return
  ${EndIf}

  ReadRegStr $0 HKLM "SOFTWARE\Microsoft\EdgeUpdate\Clients\${WEBVIEW2_GUID}" "pv"
  ${If} $0 != ""
    DetailPrint "WebView2 Runtime detectado (HKLM v$0)."
    Return
  ${EndIf}

  ReadRegStr $0 HKCU "Software\Microsoft\EdgeUpdate\Clients\${WEBVIEW2_GUID}" "pv"
  ${If} $0 != ""
    DetailPrint "WebView2 Runtime detectado (HKCU v$0)."
    Return
  ${EndIf}

  DetailPrint "WebView2 Runtime no detectado. Descargando Evergreen Bootstrapper..."
  nsExec::ExecToLog 'powershell -NoProfile -ExecutionPolicy Bypass -Command "[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; Invoke-WebRequest -Uri ''${WEBVIEW2_URL}'' -OutFile ''$TEMP\MicrosoftEdgeWebview2Setup.exe'' -UseBasicParsing"'
  Pop $1
  ${If} $1 == 0
    IfFileExists "$TEMP\MicrosoftEdgeWebview2Setup.exe" 0 +5
      DetailPrint "Instalando Microsoft Edge WebView2 Evergreen..."
      nsExec::ExecToLog '"$TEMP\MicrosoftEdgeWebview2Setup.exe" /silent /install'
      Pop $2
      Delete "$TEMP\MicrosoftEdgeWebview2Setup.exe"
  ${Else}
    DetailPrint "Aviso: no se pudo descargar WebView2 automáticamente (requiere internet). Mamba Daemon seguirá funcionando en Tray."
  ${EndIf}
FunctionEnd

Function LanzarMambaStudio
  ; Garantiza que el daemon esté corriendo y con el Named Pipe escuchando antes de abrir la UI.
  IfFileExists "$LOCALAPPDATA\Mamba\mamba.lock" esperar_ui
  IfFileExists "$INSTDIR\portable_data\mamba.lock" esperar_ui
    Exec '"$INSTDIR\mamba-daemon.exe"'
    StrCpy $3 0
  bucle_espera_lock:
    IfFileExists "$LOCALAPPDATA\Mamba\mamba.lock" esperar_ui
    IfFileExists "$INSTDIR\portable_data\mamba.lock" esperar_ui
    IntOp $3 $3 + 1
    IntCmp $3 40 esperar_ui
    Sleep 250
    Goto bucle_espera_lock
  esperar_ui:
  ; Pequeña espera para que el servidor IPC termine de aceptar conexiones
  Sleep 150
  Exec '"$INSTDIR\mamba-ui.exe"'
FunctionEnd

; -----------------------------------------------------------------------------
; Secciones de Instalación
; -----------------------------------------------------------------------------
Section "Mamba Core (Obligatorio)" SecCore
  SectionIn RO

  Call DetenerProcesosMamba

  SetOutPath "$INSTDIR"
  File "${MAMBA_STAGE_DIR}\mamba-daemon.exe"
  File "${MAMBA_STAGE_DIR}\mamba-ui.exe"
  File "${MAMBA_STAGE_DIR}\LICENSE"
  File "${MAMBA_STAGE_DIR}\CHANGELOG.md"

  SetOutPath "$INSTDIR\profiles"
  File "${MAMBA_STAGE_DIR}\profiles\app_families.toml"

  SetOutPath "$INSTDIR"
  Call VerificarOInstalarWebView2

  ; Accesos directos en Menú Inicio: lanzan el daemon con --open-ui para garantizar arranque
  CreateDirectory "$SMPROGRAMS\Mamba"
  CreateShortcut "$SMPROGRAMS\Mamba\Mamba Studio.lnk" "$INSTDIR\mamba-daemon.exe" "--open-ui" "$INSTDIR\mamba-ui.exe" 0
  CreateShortcut "$SMPROGRAMS\Mamba\Mamba (Segundo Plano).lnk" "$INSTDIR\mamba-daemon.exe" "" "$INSTDIR\mamba-daemon.exe" 0
  CreateShortcut "$SMPROGRAMS\Mamba\Desinstalar Mamba.lnk" "$INSTDIR\Uninstall.exe"

  ; Generar desinstalador
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  ; Calcular tamaño instalado para Agregar o quitar programas
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0

  ; Registrar en HKCU (sin requerir privilegios de administrador)
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "DisplayVersion" "${MAMBA_VERSION}"
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "Publisher" "${APP_PUBLISHER}"
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "URLInfoAbout" "${APP_URL}"
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "DisplayIcon" "$INSTDIR\mamba-ui.exe,0"
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINSTALL_REG_KEY}" "EstimatedSize" "$0"
  WriteRegDWORD HKCU "${UNINSTALL_REG_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_REG_KEY}" "NoRepair" 1

  ; En instalación silenciosa (/S del Auto-Updater), relanzar daemon y UI para mostrar Novedades
  IfSilent 0 +3
    Exec '"$INSTDIR\mamba-daemon.exe"'
    Exec '"$INSTDIR\mamba-ui.exe"'
SectionEnd

Section "Acceso directo en el Escritorio" SecDesktop
  CreateShortcut "$DESKTOP\Mamba Studio.lnk" "$INSTDIR\mamba-daemon.exe" "--open-ui" "$INSTDIR\mamba-ui.exe" 0
SectionEnd

Section "Iniciar Mamba automáticamente con Windows" SecAutostart
  WriteRegStr HKCU "${RUN_REG_KEY}" "Mamba" '"$INSTDIR\mamba-daemon.exe"'
SectionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecCore} "Instala mamba-daemon.exe (System Tray sin WebView2), mamba-ui.exe (Studio UI bajo demanda) y perfiles FiveM."
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} "Crea un acceso directo a Mamba Studio en el Escritorio."
  !insertmacro MUI_DESCRIPTION_TEXT ${SecAutostart} "Inicia únicamente mamba-daemon.exe al encender Windows (~6-15 MB RAM, 0 MB WebView2)."
!insertmacro MUI_FUNCTION_DESCRIPTION_END

; -----------------------------------------------------------------------------
; Desinstalador Limpio
; -----------------------------------------------------------------------------
Section "Uninstall"
  Call un.DetenerProcesosMamba

  DeleteRegValue HKCU "${RUN_REG_KEY}" "Mamba"
  DeleteRegKey HKCU "${UNINSTALL_REG_KEY}"

  Delete "$DESKTOP\Mamba Studio.lnk"
  RMDir /r "$SMPROGRAMS\Mamba"

  Delete "$INSTDIR\mamba-daemon.exe"
  Delete "$INSTDIR\mamba-ui.exe"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\CHANGELOG.md"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir /r "$INSTDIR\profiles"
  RMDir "$INSTDIR"

  IfSilent +4 0
    MessageBox MB_YESNO|MB_ICONQUESTION "¿Querés eliminar también la configuración y base de datos local (%LOCALAPPDATA%\Mamba)?$\r$\n(Tus clips en Vídeos NO se eliminarán.)" /SD IDNO IDNO +2
      RMDir /r "$LOCALAPPDATA\Mamba"
SectionEnd
