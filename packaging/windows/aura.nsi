; Aura — Windows installer (NSIS 3, per-user, no admin prompt).
;
; Build the app first:
;   cargo build --release -p aura-app
; Then compile from the repository root:
;   makensis packaging\windows\aura.nsi
;
; Output: packaging\dist\Aura-<version>-setup.exe
;
; The install lands in %LOCALAPPDATA%\Programs\Aura, registers an uninstaller in
; Add/Remove Programs, a Start Menu shortcut, an optional Desktop shortcut, and
; (optionally) the .aura project file association. The optional DeepFilterNet
; backend lives in a tools\ folder beside Aura.exe and is left empty here; the
; Cleanup model list downloads it on demand.

Unicode true
SetCompressor /SOLID lzma
SetCompressorDictSize 32

!define APP_NAME        "Aura"
!define APP_EXE         "Aura.exe"
!define APP_PUBLISHER   "Aura"
!define APP_URL         "https://github.com/AzadKshitij/Aura"
!define APP_ID          "Aura"
!ifndef VERSION
  !define VERSION "0.0.1"
!endif
; NSIS resolves relative paths from this script's directory, so `..\..` is the
; repository root whether makensis was given a relative or absolute script path.
!define ROOT       "..\.."
!define BUILT_EXE  "${ROOT}\target\release\aura-app.exe"
!define ICON       "${ROOT}\crates\aura-app\assets\aura.ico"
!define OUT_DIR    "${ROOT}\packaging\dist"

Name "${APP_NAME} ${VERSION}"
OutFile "${OUT_DIR}\${APP_NAME}-${VERSION}-setup.exe"
InstallDir "$LOCALAPPDATA\Programs\${APP_NAME}"
InstallDirRegKey HKCU "Software\${APP_ID}" "InstallDir"
RequestExecutionLevel user
ShowInstDetails show
ShowUninstDetails show

VIProductVersion "${VERSION}.0"
VIAddVersionKey /LANG=1033 "ProductName"     "${APP_NAME}"
VIAddVersionKey /LANG=1033 "ProductVersion"  "${VERSION}"
VIAddVersionKey /LANG=1033 "FileDescription" "${APP_NAME} Setup"
VIAddVersionKey /LANG=1033 "FileVersion"     "${VERSION}.0"
VIAddVersionKey /LANG=1033 "CompanyName"     "${APP_PUBLISHER}"
VIAddVersionKey /LANG=1033 "LegalCopyright"  "MIT License"

!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"

!define MUI_ABORTWARNING
!define MUI_ICON   "${ICON}"
!define MUI_UNICON "${ICON}"
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "Launch ${APP_NAME}"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

Section "${APP_NAME} (required)" SEC_CORE
  SectionIn RO
  SetOutPath "$INSTDIR"
  SetOverwrite try
  File "/oname=${APP_EXE}" "${BUILT_EXE}"

  ; Optional external backend lives here; the app also creates it on demand.
  CreateDirectory "$INSTDIR\tools"

  WriteUninstaller "$INSTDIR\Uninstall.exe"

  ; App Paths, so `Aura` resolves from Run and the shell.
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\App Paths\${APP_EXE}" "" "$INSTDIR\${APP_EXE}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\App Paths\${APP_EXE}" "Path" "$INSTDIR"

  WriteRegStr HKCU "Software\${APP_ID}" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\${APP_ID}" "Version" "${VERSION}"

  ; Add/Remove Programs entry.
  !define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_ID}"
  WriteRegStr   HKCU "${UNINST_KEY}" "DisplayName"     "${APP_NAME}"
  WriteRegStr   HKCU "${UNINST_KEY}" "DisplayVersion"  "${VERSION}"
  WriteRegStr   HKCU "${UNINST_KEY}" "DisplayIcon"     "$INSTDIR\${APP_EXE}"
  WriteRegStr   HKCU "${UNINST_KEY}" "Publisher"       "${APP_PUBLISHER}"
  WriteRegStr   HKCU "${UNINST_KEY}" "URLInfoAbout"    "${APP_URL}"
  WriteRegStr   HKCU "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr   HKCU "${UNINST_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr   HKCU "${UNINST_KEY}" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoRepair" 1
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKCU "${UNINST_KEY}" "EstimatedSize" "$0"

  ; Start Menu shortcut. The icon must be the installed exe (which carries the
  ; embedded icon), never the build-time ${ICON} path: that string is resolved
  ; at compile time for MUI_ICON, but written literally into the .lnk here,
  ; where it points nowhere on the user's machine.
  CreateDirectory "$SMPROGRAMS\${APP_NAME}"
  CreateShortcut "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0
  CreateShortcut "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk" "$INSTDIR\Uninstall.exe" "" "$INSTDIR\Uninstall.exe" 0
SectionEnd

Section "Desktop shortcut" SEC_DESKTOP
  CreateShortcut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0
SectionEnd

Section ".aura project files" SEC_ASSOC
  WriteRegStr HKCU "Software\Classes\.aura" "" "Aura.Project"
  WriteRegStr HKCU "Software\Classes\Aura.Project" "" "Aura project"
  WriteRegStr HKCU "Software\Classes\Aura.Project\DefaultIcon" "" "$INSTDIR\${APP_EXE},0"
  WriteRegStr HKCU "Software\Classes\Aura.Project\shell\open\command" "" '"$INSTDIR\${APP_EXE}" --open-project "%1"'
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
SectionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SEC_CORE}    "The Aura application and its uninstaller."
  !insertmacro MUI_DESCRIPTION_TEXT ${SEC_DESKTOP} "Put a shortcut on the Desktop."
  !insertmacro MUI_DESCRIPTION_TEXT ${SEC_ASSOC}   "Open .aura project files in Aura."
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Section "Uninstall"
  ; Shortcuts.
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk"
  RMDir  "$SMPROGRAMS\${APP_NAME}"
  Delete "$DESKTOP\${APP_NAME}.lnk"

  ; File association and App Paths.
  DeleteRegKey HKCU "Software\Classes\.aura"
  DeleteRegKey HKCU "Software\Classes\Aura.Project"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\App Paths\${APP_EXE}"

  ; Our own settings key and the Add/Remove Programs entry.
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_ID}"
  DeleteRegKey HKCU "Software\${APP_ID}"

  ; Files. Leave `%APPDATA%\Aura` (settings, imports) and Documents recordings alone:
  ; uninstalling the program never deletes a person's takes.
  Delete "$INSTDIR\${APP_EXE}"
  Delete "$INSTDIR\Uninstall.exe"

  ; Only remove tools\ when the user never installed a model into it.
  RMDir "$INSTDIR\tools"
  RMDir "$INSTDIR"
SectionEnd
