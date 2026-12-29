; Only the command must change. Leave existing descriptions, icons, verbs and
; URL Protocol values intact. Remember which keys existed, including empty keys.
!define COMMAND_KEY "${PROTOCOL_KEY}\shell\open\command"
!define URI_COMMAND '"$INSTDIR\${EXE}" "%1"'
!define URI_LABEL "URL:Ghost Downloader RS"
!define /math PROTOCOL_BYTES ${NSIS_MAX_STRLEN} * 2

; Query without expanding environment variables. Fail closed on unsupported
; types, oversize strings or access errors rather than saving a lossy backup.
!macro ReadProtocolValue key name
    System::Call 'advapi32::RegGetValueW(p 0x80000001,w "${key}",w "${name}",i 0x10010006,*i .r1,w .r2,*i ${PROTOCOL_BYTES} r3) i.r0'
!macroend

!macro RememberKey suffix depth
    System::Call 'advapi32::RegOpenKeyExW(p 0x80000001,w "${PROTOCOL_KEY}${suffix}",i 0,i 0x20119,*p .r1) i.r0'
    ${If} $0 = 0
        System::Call 'advapi32::RegCloseKey(p r1)'
        StrCpy $R0 ${depth}
    ${ElseIf} $0 != 2
        Goto skip
    ${EndIf}
!macroend

!macro RemoveProtocolExtras
    ReadRegDWORD $R1 HKCU "${APP_KEY}" "AddedLabel"
    ${If} $R1 = 1
        !insertmacro ReadProtocolValue "${PROTOCOL_KEY}" ""
        ${If} $0 = 0
        ${AndIf} $1 = 1
        ${AndIf} $2 S== "${URI_LABEL}"
            DeleteRegValue HKCU "${PROTOCOL_KEY}" ""
        ${EndIf}
    ${EndIf}
    ReadRegDWORD $R1 HKCU "${APP_KEY}" "AddedURL"
    ${If} $R1 = 1
        !insertmacro ReadProtocolValue "${PROTOCOL_KEY}" "URL Protocol"
        ${If} $0 = 0
        ${AndIf} $1 = 1
        ${AndIf} $2 == ""
            DeleteRegValue HKCU "${PROTOCOL_KEY}" "URL Protocol"
        ${EndIf}
    ${EndIf}
    ClearErrors
    ReadRegDWORD $R0 HKCU "${APP_KEY}" "ProtocolDepth"
    ${IfNot} ${Errors}
        ${If} $R0 < 4
            DeleteRegKey /ifempty HKCU "${COMMAND_KEY}"
        ${EndIf}
        ${If} $R0 < 3
            DeleteRegKey /ifempty HKCU "${PROTOCOL_KEY}\shell\open"
        ${EndIf}
        ${If} $R0 < 2
            DeleteRegKey /ifempty HKCU "${PROTOCOL_KEY}\shell"
        ${EndIf}
        ${If} $R0 < 1
            DeleteRegKey /ifempty HKCU "${PROTOCOL_KEY}"
        ${EndIf}
    ${EndIf}
!macroend

Function RegisterProtocol
    StrCpy $R0 0
    !insertmacro RememberKey "" 1
    !insertmacro RememberKey "\shell" 2
    !insertmacro RememberKey "\shell\open" 3
    !insertmacro RememberKey "\shell\open\command" 4
    !insertmacro ReadProtocolValue "${PROTOCOL_KEY}\shell" ""
    ${If} $0 = 0
        StrCmp $2 "" +2
        StrCmp $2 "open" 0 skip
    ${ElseIf} $0 != 2
        Goto skip
    ${EndIf}
    !insertmacro ReadProtocolValue "${COMMAND_KEY}" "DelegateExecute"
    StrCmp $0 2 0 skip
    !insertmacro ReadProtocolValue "${COMMAND_KEY}" ""
    ${If} $0 = 2
        StrCpy $1 0
        StrCpy $2 ""
    ${ElseIf} $0 != 0
        Goto skip
    ${Else}
        ; Embedded NULs and malformed values cannot round-trip through NSIS.
        StrLen $4 $2
        IntOp $4 $4 + 1
        IntOp $4 $4 * 2
        StrCmp $4 $3 0 skip
    ${EndIf}
    ClearErrors
    WriteRegDWORD HKCU "${APP_KEY}" "ProtocolDepth" $R0
    WriteRegDWORD HKCU "${APP_KEY}" "PreviousType" $1
    WriteRegStr HKCU "${APP_KEY}" "PreviousCommand" "$2"
    IfErrors skip

    !insertmacro ReadProtocolValue "${PROTOCOL_KEY}" ""
    ${If} $0 = 2
        WriteRegDWORD HKCU "${APP_KEY}" "AddedLabel" 1
        IfErrors skip
        WriteRegStr HKCU "${PROTOCOL_KEY}" "" "${URI_LABEL}"
        IfErrors rollback
    ${ElseIf} $0 != 0
        Goto skip
    ${EndIf}
    !insertmacro ReadProtocolValue "${PROTOCOL_KEY}" "URL Protocol"
    ${If} $0 = 2
        WriteRegDWORD HKCU "${APP_KEY}" "AddedURL" 1
        IfErrors rollback
        WriteRegStr HKCU "${PROTOCOL_KEY}" "URL Protocol" ""
        IfErrors rollback
    ${ElseIf} $0 != 0
        Goto rollback
    ${EndIf}
    WriteRegDWORD HKCU "${APP_KEY}" "ProtocolRegistered" 1
    IfErrors rollback
    WriteRegStr HKCU "${COMMAND_KEY}" "" '${URI_COMMAND}'
    IfErrors rollback
    !ifndef TEST_ROOT
        ${NotifyShell_AssocChanged}
    !endif
    Return
    rollback:
        DeleteRegValue HKCU "${APP_KEY}" "ProtocolRegistered"
        !insertmacro RemoveProtocolExtras
    skip:
        DeleteRegValue HKCU "${APP_KEY}" "PreviousType"
        MessageBox MB_ICONEXCLAMATION|MB_OK "未能安全保存原有关联，已跳过浏览器扩展关联。" /SD IDOK
FunctionEnd

Function un.RestoreProtocol
    ClearErrors
    System::Call 'advapi32::RegGetValueW(p 0x80000001,w "${APP_KEY}",w "ProtocolRegistered",i 0x10010,p 0,*i .r1,*i 4) i.r0'
    StrCmp $0 2 done
    StrCmp $0 0 0 failed
    StrCmp $1 1 0 failed
    !insertmacro ReadProtocolValue "${COMMAND_KEY}" ""
    StrCmp $0 2 done
    StrCmp $0 234 done ; ERROR_MORE_DATA, too long to be our command
    StrCmp $0 1630 done ; ERROR_UNSUPPORTED_TYPE
    StrCmp $0 0 0 failed
    StrCmp $1 1 0 done
    StrCmpS $2 '${URI_COMMAND}' 0 done
    StrCpy $ProtocolChoice 1
    ClearErrors
    ReadRegDWORD $R0 HKCU "${APP_KEY}" "PreviousType"
    IfErrors failed
    ReadRegStr $R1 HKCU "${APP_KEY}" "PreviousCommand"
    IfErrors failed
    ${If} $R0 = 0
        DeleteRegValue HKCU "${COMMAND_KEY}" ""
    ${ElseIf} $R0 = 1
        WriteRegStr HKCU "${COMMAND_KEY}" "" "$R1"
    ${ElseIf} $R0 = 2
        WriteRegExpandStr HKCU "${COMMAND_KEY}" "" "$R1"
    ${Else}
        Goto failed
    ${EndIf}
    IfErrors failed
    !insertmacro RemoveProtocolExtras
    !ifndef TEST_ROOT
        ${NotifyShell_AssocChanged}
    !endif
    done:
        Return
    failed:
        MessageBox MB_ICONSTOP|MB_OK "无法恢复原有协议关联。已保留备份，请稍后重新卸载。" /SD IDOK
        SetErrorLevel 2
        Abort
FunctionEnd
