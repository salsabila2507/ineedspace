; ineedspace Windows installer (NSIS). Per-user install, no admin.
Unicode True
Name "ineedspace"
OutFile "..\dist\ineedspace-Setup-0.1.0.exe"
InstallDir "$LOCALAPPDATA\ineedspace"
RequestExecutionLevel user
SetCompressor /SOLID lzma
Icon "..\assets\icon.ico"
UninstallIcon "..\assets\icon.ico"
Page directory
Page instfiles
Section "ineedspace" SecMain
  SetOutPath "$INSTDIR"
  File "..\dist\windows\ineedspace.exe"
  File "..\README.md"
  CreateShortcut "$DESKTOP\ineedspace.lnk" "$INSTDIR\ineedspace.exe" "" "$INSTDIR\ineedspace.exe" 0
  CreateDirectory "$SMPROGRAMS\ineedspace"
  CreateShortcut "$SMPROGRAMS\ineedspace\ineedspace.lnk" "$INSTDIR\ineedspace.exe" "" "$INSTDIR\ineedspace.exe" 0
  WriteUninstaller "$INSTDIR\uninstall.exe"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ineedspace" "DisplayName" "ineedspace"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ineedspace" "DisplayIcon" "$INSTDIR\ineedspace.exe"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ineedspace" "UninstallString" "$INSTDIR\uninstall.exe"
SectionEnd
Section "Uninstall"
  Delete "$DESKTOP\ineedspace.lnk"
  Delete "$SMPROGRAMS\ineedspace\ineedspace.lnk"
  RMDir "$SMPROGRAMS\ineedspace"
  Delete "$INSTDIR\ineedspace.exe"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ineedspace"
SectionEnd
