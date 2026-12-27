; Only the protected machine installation owns the observer service.
Var HitodeObserverRestart
Var HitodeObserverState

; Query the numeric SERVICE_STATUS.dwCurrentState. Neither localized sc.exe
; output nor acceptance of a stop or start request proves a state transition.
; State 0 means missing and -1 means unknown.
!macro HITODE_QUERY_OBSERVER
  StrCpy $HitodeObserverState -1
  System::Call 'advapi32::OpenSCManagerW(p 0, p 0, i 1) p.r2'
  ${If} $2 <> 0
    System::Call 'advapi32::OpenServiceW(p r2, w "HitodeSaveObserver", i 4) p.r3 ?e'
    Pop $4
    ${If} $3 <> 0
      System::Alloc 28
      Pop $4
      ${If} $4 <> 0
        System::Call 'advapi32::QueryServiceStatus(p r3, p r4) i.r5'
        ${If} $5 <> 0
          System::Call '*$4(i .r5, i .r6)'
          StrCpy $HitodeObserverState $6
        ${EndIf}
        System::Free $4
      ${EndIf}
      System::Call 'advapi32::CloseServiceHandle(p r3)'
    ${ElseIf} $4 == 1060
      StrCpy $HitodeObserverState 0
    ${EndIf}
    System::Call 'advapi32::CloseServiceHandle(p r2)'
  ${EndIf}
!macroend

!macro HITODE_WARN_OBSERVER message
  DetailPrint "${message}"
  IfSilent +2
  MessageBox MB_OK|MB_ICONEXCLAMATION "${message}"
!macroend

; Service state 4 is running. Verify it even when sc reports already running.
!macro HITODE_START_OBSERVER
  nsExec::Exec '"$SYSDIR\sc.exe" start HitodeSaveObserver'
  Pop $0
  StrCpy $1 50
  ${Do}
    !insertmacro HITODE_QUERY_OBSERVER
    ${If} $HitodeObserverState != 2
      ${ExitDo}
    ${EndIf}
    Sleep 200
    IntOp $1 $1 - 1
  ${LoopWhile} $1 > 0
  ${If} $HitodeObserverState != 4
    !insertmacro HITODE_WARN_OBSERVER "Hitode Save Observer did not start (code $0, state $HitodeObserverState). Run the check in Windows companion. Folder detection remains available."
  ${EndIf}
!macroend

; Restore a service that we stopped if Restart Manager cancels the operation.
!macro HITODE_RESTORE_OBSERVER
  ${If} $HitodeObserverRestart == 1
    !insertmacro HITODE_START_OBSERVER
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
    StrCpy $HitodeObserverRestart 0
    StrCpy $1 50
    ${Do}
      !insertmacro HITODE_QUERY_OBSERVER
      ${If} $HitodeObserverState == 0
      ${OrIf} $HitodeObserverState == 1
        ${ExitDo}
      ${ElseIf} $HitodeObserverState == -1
        ${ExitDo}
      ${ElseIf} $HitodeObserverState == 4
      ${OrIf} $HitodeObserverState == 7
        nsExec::Exec '"$SYSDIR\sc.exe" stop HitodeSaveObserver'
        Pop $0
        ${If} $0 == 0
          StrCpy $HitodeObserverRestart 1
        ${ElseIf} $0 != 1061
        ${AndIf} $0 != 1062
          ${ExitDo}
        ${EndIf}
      ${EndIf}
      Sleep 200
      IntOp $1 $1 - 1
    ${LoopWhile} $1 > 0
    !insertmacro HITODE_QUERY_OBSERVER
    ${If} $HitodeObserverState != 0
    ${AndIf} $HitodeObserverState != 1
      !insertmacro HITODE_WARN_OBSERVER "Could not confirm that Hitode Save Observer stopped (state $HitodeObserverState). Close Hitode and retry."
      SetErrorLevel 1
      Abort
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
    ${If} $0 == 1073
      nsExec::Exec '"$SYSDIR\sc.exe" config HitodeSaveObserver binPath= "\"$INSTDIR\${MAINBINARYNAME}.exe\" --save-observer-service" start= auto obj= "NT AUTHORITY\LocalService"'
      Pop $0
    ${EndIf}
    ${If} $0 == 0
      !insertmacro HITODE_START_OBSERVER
    ${Else}
      !insertmacro HITODE_WARN_OBSERVER "Hitode Save Observer could not be configured (code $0). Use Windows companion for temporary authorization or folder detection."
    ${EndIf}
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro HITODE_STOP_OBSERVER
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ; The launcher uses its bundle ID, unlike Tauri's default login entry.
  ; Preserve updates and entries belonging to another installation.
  ${If} $UpdateMode <> 1
    ReadRegStr $0 HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "${BUNDLEID}"
    ${If} $0 == '"$INSTDIR\${MAINBINARYNAME}.exe" --background'
      DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "${BUNDLEID}"
    ${EndIf}
  ${EndIf}
  ${If} $MultiUser.InstallMode == "AllUsers"
  ${AndIf} $INSTDIR == "$PROGRAMFILES64\Hitode"
    nsExec::Exec '"$SYSDIR\sc.exe" delete HitodeSaveObserver'
    Pop $0
    !insertmacro HITODE_QUERY_OBSERVER
    ${If} $HitodeObserverState != 0
      !insertmacro HITODE_WARN_OBSERVER "Could not confirm removal of Hitode Save Observer (code $0, state $HitodeObserverState). Check Windows Services after restarting Windows."
    ${EndIf}
  ${EndIf}
!macroend
