; Termix NSIS installer for SignPath Foundation release flow
; Inner PE files are already signed by SignPath. This installer is signed in a
; second SignPath request, so there are no local !finalize commands here.
; No embedded uninstaller is written: every PE inside the installer is signed.

!ifndef APP_VERSION
!define APP_VERSION "0.1.0.0"
!endif

Name "Termix"
OutFile "..\output\Termix-Store-Setup.exe"
InstallDir "$LOCALAPPDATA\Programs\Termix"
InstallDirRegKey HKCU "Software\Termix" "InstallDir"
RequestExecutionLevel user
SetCompressor /SOLID lzma
SilentInstall silent
SilentUninstall silent

VIProductVersion "${APP_VERSION}"
VIAddVersionKey "ProductName" "Termix"
VIAddVersionKey "FileDescription" "Termix - SSH / SFTP / FTP workspace"
VIAddVersionKey "FileVersion" "${APP_VERSION}"
VIAddVersionKey "ProductVersion" "${APP_VERSION}"
VIAddVersionKey "CompanyName" "Termix"

Section "Install"
  SetOutPath "$INSTDIR"
  SetOverwrite ifnewer
  File "staging\Termix.exe"
  File "staging\TermixSetup.exe"
  File "staging\termix_shellext.dll"

  ; Register the Copy Hook drag extension silently.
  ExecWait '"$INSTDIR\TermixSetup.exe" --install --quiet --yes' $0

  CreateDirectory "$SMPROGRAMS\Termix"
  CreateShortcut "$SMPROGRAMS\Termix\Termix.lnk" "$INSTDIR\Termix.exe" "" "$INSTDIR\Termix.exe" 0

  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Termix" "DisplayName" "Termix"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Termix" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Termix" "Publisher" "Termix"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Termix" "UninstallString" '"$INSTDIR\TermixSetup.exe" --uninstall --quiet --yes'
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Termix" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Termix" "NoRepair" 1
  WriteRegStr HKCU "Software\Termix" "InstallDir" "$INSTDIR"
SectionEnd

Section "Uninstall"
  ExecWait '"$INSTDIR\TermixSetup.exe" --uninstall --quiet --yes' $0
  Delete "$SMPROGRAMS\Termix\Termix.lnk"
  RMDir "$SMPROGRAMS\Termix"
  Delete "$INSTDIR\Termix.exe"
  Delete "$INSTDIR\TermixSetup.exe"
  Delete "$INSTDIR\termix_shellext.dll"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Termix"
  DeleteRegKey HKCU "Software\Termix"
SectionEnd
