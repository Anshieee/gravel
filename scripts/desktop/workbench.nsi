Unicode true
Name "T3 Code (Workbench)"
OutFile "Workbench-Setup.exe"
InstallDir "$LOCALAPPDATA\Programs\Workbench"
InstallDirRegKey HKCU "Software\Workbench" "InstallDir"
RequestExecutionLevel user

Page directory
Page instfiles
UninstPage uninstConfirm
UninstPage instfiles

Section "Install"
  SetOutPath "$INSTDIR"
  File "workbench.exe"
  File "workbench-desktop.exe"
  File "t3-brand-LICENSE.txt"
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  CreateShortcut "$SMPROGRAMS\T3 Code (Workbench).lnk" "$INSTDIR\workbench-desktop.exe" "--managed-local"
  WriteRegStr HKCU "Software\Workbench" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Workbench" "DisplayName" "T3 Code (Workbench)"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Workbench" "DisplayVersion" "WORKBENCH_VERSION"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Workbench" "UninstallString" '"$INSTDIR\Uninstall.exe"'
SectionEnd

Section "Uninstall"
  Delete "$SMPROGRAMS\T3 Code (Workbench).lnk"
  Delete "$INSTDIR\workbench.exe"
  Delete "$INSTDIR\workbench-desktop.exe"
  Delete "$INSTDIR\t3-brand-LICENSE.txt"
  Delete "$INSTDIR\Uninstall.exe"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Workbench"
  DeleteRegKey HKCU "Software\Workbench"
  RMDir "$INSTDIR"
SectionEnd
