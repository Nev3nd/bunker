!ifndef SRCDIR
!define SRCDIR "."
!endif
!ifndef VERSION
!define VERSION "0.0.0"
!endif
!ifndef OUTFILE
!define OUTFILE "bunker-setup.exe"
!endif

Name "Bunker ${VERSION}"
OutFile "${OUTFILE}"
InstallDir "$PROGRAMFILES64\Bunker"
RequestExecutionLevel admin

Page directory
Page instfiles
UninstPage uninstConfirm
UninstPage instfiles

Section "Bunker"
  SetOutPath "$INSTDIR"
  File "${SRCDIR}\bunker.exe"
  WriteUninstaller "$INSTDIR\uninstall.exe"
  CreateShortcut "$SMPROGRAMS\Bunker.lnk" "$INSTDIR\bunker.exe"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\Bunker" "DisplayName" "Bunker ${VERSION}"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\Bunker" "DisplayVersion" "${VERSION}"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\Bunker" "UninstallString" "$\"$INSTDIR\uninstall.exe$\""
SectionEnd

Section "Uninstall"
  Delete "$INSTDIR\bunker.exe"
  Delete "$INSTDIR\uninstall.exe"
  Delete "$SMPROGRAMS\Bunker.lnk"
  RMDir "$INSTDIR"
  DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\Bunker"
SectionEnd
