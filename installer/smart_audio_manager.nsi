; Smart Audio Manager — Native Windows 11 NSIS Installer
; Per-user installation (no Administrator privileges required)

!include "MUI2.nsh"

Name "Smart Audio Manager"
OutFile "..\dist\SmartAudioManager-Setup-1.0.0.exe"
InstallDir "$LOCALAPPDATA\Programs\SmartAudioManager"
InstallDirRegKey HKCU "Software\SmartAudioManager" "InstallDir"
RequestExecutionLevel user
Unicode True
SetCompressor /SOLID lzma

!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\SmartAudioManager.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Launch Smart Audio Manager in system tray"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

Section "Smart Audio Manager (Core)" SecCore
  SectionIn RO
  SetOutPath "$INSTDIR"

  ; Gracefully close running instance before replacing binary
  nsExec::ExecToLog 'taskkill /IM SmartAudioManager.exe /F'

  File "..\dist\SmartAudioManager.exe"
  File "..\README.md"
  File "..\ARCHITECTURE.md"

  ; Write installation metadata and Add/Remove Programs (per-user)
  WriteRegStr HKCU "Software\SmartAudioManager" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SmartAudioManager" "DisplayName" "Smart Audio Manager"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SmartAudioManager" "DisplayVersion" "1.0.0"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SmartAudioManager" "Publisher" "Smart Audio Manager"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SmartAudioManager" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SmartAudioManager" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SmartAudioManager" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SmartAudioManager" "NoRepair" 1

  ; Start Menu shortcuts
  CreateDirectory "$SMPROGRAMS\Smart Audio Manager"
  CreateShortCut "$SMPROGRAMS\Smart Audio Manager\Smart Audio Manager.lnk" "$INSTDIR\SmartAudioManager.exe"
  CreateShortCut "$SMPROGRAMS\Smart Audio Manager\Uninstall.lnk" "$INSTDIR\Uninstall.exe"

  WriteUninstaller "$INSTDIR\Uninstall.exe"
SectionEnd

Section "Start Automatically with Windows" SecStartup
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "SmartAudioManager" '"$INSTDIR\SmartAudioManager.exe"'
SectionEnd

Section /o "Desktop Shortcut" SecDesktop
  CreateShortCut "$DESKTOP\Smart Audio Manager.lnk" "$INSTDIR\SmartAudioManager.exe"
SectionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecCore} "Installs the native Rust + Slint Smart Audio Manager binary and documentation."
  !insertmacro MUI_DESCRIPTION_TEXT ${SecStartup} "Launches Smart Audio Manager minimized to the system tray on Windows sign-in."
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} "Creates a shortcut on your Desktop."
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Section "Uninstall"
  nsExec::ExecToLog 'taskkill /IM SmartAudioManager.exe /F'

  Delete "$INSTDIR\SmartAudioManager.exe"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\ARCHITECTURE.md"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"

  Delete "$SMPROGRAMS\Smart Audio Manager\Smart Audio Manager.lnk"
  Delete "$SMPROGRAMS\Smart Audio Manager\Uninstall.lnk"
  RMDir "$SMPROGRAMS\Smart Audio Manager"
  Delete "$DESKTOP\Smart Audio Manager.lnk"

  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "SmartAudioManager"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\SmartAudioManager"
  DeleteRegKey HKCU "Software\SmartAudioManager"
SectionEnd
