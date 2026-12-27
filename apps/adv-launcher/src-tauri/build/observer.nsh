; The privileged installer registers only the machine-wide, protected image.
; Never point a Windows service at the per-user install or a custom folder.
Var HitodeObserverRestart

; Restart a service we stopped if Restart Manager cancels the operation.
!macro HITODE_RESTORE_OBSERVER
  ${If} $HitodeObserverRestart == 1
    nsExec::Exec '"$SYSDIR\sc.exe" start HitodeSaveObserver'
    Pop $0
  ${EndIf}
!macroend

Function .onInstFailed
  !insertmacro HITODE_RESTORE_OBSERVER
FunctionEnd

Function un.onUninstFailed
  !insertmacro HITODE_RESTORE_OBSERVER
FunctionEnd

!macro HITODE_STOP_OBSERVER
  ${If} $MultiUser.InstallMode == "AllUsers"
  ${AndIf} $INSTDIR == "$PROGRAMFILES64\Hitode"
    ; A successful stop request may still leave the image in use. Wait
    ; for the service to leave its pending state before updating the image.
    StrCpy $1 40
    ${Do}
      nsExec::Exec '"$SYSDIR\sc.exe" stop HitodeSaveObserver'
      Pop $0
      ${If} $0 == 0
        StrCpy $HitodeObserverRestart 1
      ${ElseIf} $0 != 1061
        ${ExitDo}
      ${EndIf}
      Sleep 200
      IntOp $1 $1 - 1
    ${LoopWhile} $1 > 0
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
    ${If} $0 == 1073
      nsExec::Exec '"$SYSDIR\sc.exe" config HitodeSaveObserver binPath= "\"$INSTDIR\${MAINBINARYNAME}.exe\" --save-observer-service" start= auto obj= "NT AUTHORITY\LocalService"'
      Pop $0
    ${EndIf}
    ${If} $0 == 0
      nsExec::Exec '"$SYSDIR\sc.exe" start HitodeSaveObserver'
      Pop $0
    ${EndIf}
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro HITODE_STOP_OBSERVER
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $MultiUser.InstallMode == "AllUsers"
  ${AndIf} $INSTDIR == "$PROGRAMFILES64\Hitode"
    nsExec::Exec '"$SYSDIR\sc.exe" delete HitodeSaveObserver'
    Pop $0
  ${EndIf}
!macroend
