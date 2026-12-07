; AutoRunners NSIS installer (per-user). Build with the makensis from the
; Tauri cache (%LOCALAPPDATA%\tauri\NSIS\makensis.exe) or any NSIS 3.x:
;   makensis /DSRCDIR=C:\Projects\AutoRunners\target\release ^
;            /DOUTFILE=C:\Projects\AutoRunners\target\release\bundle\nsis\AutoRunners_0.1.4_x64-setup.exe ^
;            autorunners.nsi
Unicode true
!include "MUI2.nsh"

!ifndef OUTFILE
  !define OUTFILE "AutoRunners_0.1.4_x64-setup.exe"
!endif
!ifndef SRCDIR
  !define SRCDIR "C:\Projects\AutoRunners\target\release"
!endif

Name "AutoRunners"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\Programs\AutoRunners"
InstallDirRegKey HKCU "Software\AutoRunners" "InstallDir"
RequestExecutionLevel user
SetCompressor /SOLID lzma

VIProductVersion "0.1.4.0"
VIAddVersionKey "ProductName" "AutoRunners"
VIAddVersionKey "ProductVersion" "0.1.4"
VIAddVersionKey "FileVersion" "0.1.4.0"
VIAddVersionKey "CompanyName" "Recharged Ideas"
VIAddVersionKey "FileDescription" "AutoRunners installer"

!define MUI_ABORTWARNING
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN "$INSTDIR\autorunners-gui.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Launch AutoRunners GUI"
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Section "AutoRunners" SecMain
  SetOutPath "$INSTDIR"
  File "${SRCDIR}\autorunnersd.exe"
  File "${SRCDIR}\autorunners.exe"
  File "${SRCDIR}\autorunners-gui.exe"
  WriteUninstaller "$INSTDIR\uninstall.exe"
  CreateDirectory "$SMPROGRAMS\AutoRunners"
  CreateShortcut "$SMPROGRAMS\AutoRunners\AutoRunners.lnk" "$INSTDIR\autorunners-gui.exe"
  CreateShortcut "$SMPROGRAMS\AutoRunners\Uninstall AutoRunners.lnk" "$INSTDIR\uninstall.exe"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\AutoRunners" "DisplayName" "AutoRunners"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\AutoRunners" "DisplayVersion" "0.1.4"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\AutoRunners" "Publisher" "Recharged Ideas"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\AutoRunners" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\AutoRunners" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\AutoRunners" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegStr HKCU "Software\AutoRunners" "InstallDir" "$INSTDIR"
SectionEnd

Section "Uninstall"
  Delete "$INSTDIR\autorunnersd.exe"
  Delete "$INSTDIR\autorunners.exe"
  Delete "$INSTDIR\autorunners-gui.exe"
  Delete "$INSTDIR\uninstall.exe"
  Delete "$SMPROGRAMS\AutoRunners\AutoRunners.lnk"
  Delete "$SMPROGRAMS\AutoRunners\Uninstall AutoRunners.lnk"
  RMDir "$SMPROGRAMS\AutoRunners"
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\AutoRunners"
  DeleteRegKey HKCU "Software\AutoRunners"
SectionEnd
