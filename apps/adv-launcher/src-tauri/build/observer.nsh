; The privileged installer registers only the machine-wide, protected image.
; Never point a Windows service at the per-user install or a custom folder.
!macro HITODE_STOP_OBSERVER
  ${If} $MultiUser.InstallMode == "AllUsers"
  ${AndIf} $INSTDIR == "$PROGRAMFILES64\Hitode"
    nsExec::Exec '"$SYSDIR\sc.exe" stop HitodeSaveObserver'
    Pop $0
    ${If} $0 == 0
      Sleep 1200
    ${EndIf}
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro HITODE_STOP_OBSERVER
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ${If} $MultiUser.InstallMode == "AllUsers"
  ${AndIf} $INSTDIR == "$PROGRAMFILES64\Hitode"
    nsExec::Exec '"$SYSDIR\sc.exe" create HitodeSaveObserver binPath= "\"$INSTDIR\${MAINBINARYNAME}.exe\" --save-observer-service" start= auto obj= "NT AUTHORITY\LocalService" DisplayName= "Hitode Save Observer"'
    Pop $0
    ${If} $0 == 0
    ${OrIf} $0 == 1073
      nsExec::Exec '"$SYSDIR\sc.exe" start HitodeSaveObserver'
      Pop $0
    ${EndIf}
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro HITODE_STOP_OBSERVER
  ${If} $MultiUser.InstallMode == "AllUsers"
  ${AndIf} $INSTDIR == "$PROGRAMFILES64\Hitode"
    nsExec::Exec '"$SYSDIR\sc.exe" delete HitodeSaveObserver'
    Pop $0
  ${EndIf}
!macroend
