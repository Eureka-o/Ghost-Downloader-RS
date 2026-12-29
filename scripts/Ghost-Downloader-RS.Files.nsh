; Both halves use the same compiled manifest. $0 is the path, $1 the result,
; $2..$9 scratch. Never treat an access error as a missing file.
!macro CheckFolder relative
    StrCpy $0 "$INSTDIR\${relative}"
    Call ${prefix}CheckFolder
!macroend

!macro FileFunctions prefix
Function ${prefix}CheckFolder
    System::Call 'kernel32::GetFileAttributesW(w r0) i.r1 ?e'
    Pop $2
    ${If} $1 = -1
        ${If} $2 = 2
        ${OrIf} $2 = 3
            Return
        ${EndIf}
    ${Else}
        IntOp $2 $1 & 0x410 ; directory, never a reparse point
        ${If} $2 = 0x10
            Return
        ${EndIf}
    ${EndIf}
    MessageBox MB_ICONSTOP|MB_OK "目录不可访问，或包含重解析点。$\r$\n$0" /SD IDOK
    SetErrorLevel 2
    Abort
FunctionEnd

Function ${prefix}CheckPath
    !ifdef TEST_ROOT
        StrCmp "$INSTDIR" "${TEST_ROOT}\Ghost Downloader RS" 0 invalid
    !endif
    StrLen $0 $INSTDIR
    IntCmp $0 ${MAX_ROOT} 0 0 invalid
    StrCpy $0 $INSTDIR 2 1
    StrCmp $0 ":\" 0 invalid
    ; The NSIS long-name resolver fails if the target doesn't exist yet.
    System::Call 'kernel32::GetFullPathNameW(w "$INSTDIR",i ${NSIS_MAX_STRLEN},w .r0,p 0) i.r1'
    StrCmp $1 0 invalid
    StrCmp $0 $INSTDIR 0 invalid
    StrCpy $1 $INSTDIR 3
    StrCmp $1 $INSTDIR invalid
    System::Call 'kernel32::GetDriveTypeW(w r1) i.r2'
    IntCmp $2 3 0 invalid invalid
    loop:
        Call ${prefix}CheckFolder
        ${GetParent} "$0" $0
        StrLen $1 $0
        IntCmp $1 2 done invalid loop
    invalid:
        MessageBox MB_ICONSTOP|MB_OK "请选择本地固定磁盘上路径较短的新目录。" /SD IDOK
        SetErrorLevel 2
        Abort
    done:
    !insertmacro CheckFolders
FunctionEnd

; CryptoAPI SHA-256. A missing path returns "missing". An unreadable file,
; directory or link never matches a digest, even if its target would match.
Function ${prefix}HashFile
    System::Call 'kernel32::GetFileAttributesW(w r0) i.r2 ?e'
    Pop $3
    StrCpy $1 ""
    ${If} $2 = -1
        ${If} $3 = 2
        ${OrIf} $3 = 3
            StrCpy $1 "missing"
        ${EndIf}
        Return
    ${EndIf}
    IntOp $2 $2 & 0x410
    StrCmp $2 0 0 done
    System::Call 'kernel32::CreateFileW(w r0,i 0x80000000,i 1,p 0,i 3,i 0x08200000,p 0) p.r2'
    StrCmp $2 -1 done
    System::Call 'advapi32::CryptAcquireContextW(*p .r3,p 0,p 0,i 24,i 0xf0000000) i.r9'
    StrCmp $9 0 close
    System::Call 'advapi32::CryptCreateHash(p r3,i 0x800c,p 0,i 0,*p .r4) i.r9'
    StrCmp $9 0 release
    System::Alloc 262144
    Pop $5
    StrCmp $5 0 destroy
    read:
        System::Call 'kernel32::ReadFile(p r2,p r5,i 262144,*i .r6,p 0) i.r9'
        StrCmp $9 0 free
        StrCmp $6 0 finish
        System::Call 'advapi32::CryptHashData(p r4,p r5,i r6,i 0) i.r9'
        StrCmp $9 0 free read
    finish:
        System::Call 'advapi32::CryptGetHashParam(p r4,i 2,p r5,*i 32,i 0) i.r9'
        StrCmp $9 0 free
        System::Call 'crypt32::CryptBinaryToStringW(p r5,i 32,i 0x4000000c,w .r7,*i 65) i.r9'
        StrCmp $9 0 free
        StrCpy $1 $7
    free:
        System::Free $5
    destroy:
        System::Call 'advapi32::CryptDestroyHash(p r4)'
    release:
        System::Call 'advapi32::CryptReleaseContext(p r3,i 0)'
    close:
        System::Call 'kernel32::CloseHandle(p r2)'
    done:
FunctionEnd

Function ${prefix}CheckOwnership
    ReadRegStr $0 HKCU "${APP_KEY}" "InstallLocation"
    StrCmp $0 $INSTDIR 0 invalid
    ReadRegStr $0 HKCU "${APP_KEY}" "Payload"
    !if "${prefix}" == "un."
        StrCmp $0 "${PAYLOAD_ID}" 0 invalid
    !else
        ; The upgrade helper will reconstruct and verify the installed payload.
        StrLen $1 $0
        StrCmp $1 64 0 invalid
    !endif
    ReadRegStr $0 HKCU "${APP_KEY}" "UninstallString"
    StrCmp $0 '"$INSTDIR\Uninstall.exe"' 0 invalid
    StrCpy $0 "$INSTDIR\Uninstall.exe"
    Call ${prefix}HashFile
    StrCmp $1 "" invalid
    StrCmp $1 "missing" invalid
    ReadRegStr $2 HKCU "${APP_KEY}" "UninstallerSHA256"
    StrCmp $1 $2 0 invalid
    Return
    invalid:
        MessageBox MB_ICONSTOP|MB_OK "无法确认 Ghost Downloader RS 的安装位置或版本。未更改已有安装。" /SD IDOK
        SetErrorLevel 2
        Abort
FunctionEnd
!macroend

!insertmacro FileFunctions ""
!insertmacro FileFunctions "un."

!macro CheckFile relative digest
    StrCpy $0 "$INSTDIR\${relative}"
    Call HashFile
    StrCmp $1 "missing" +2
    StrCmp $1 "${digest}" 0 conflict
!macroend

!macro InstallFile relative digest
    StrCpy $1 ""
    ${If} $OriginalInstall != ""
        ; A match only skips extraction. The helper independently verifies the
        ; registered bundle and checks these files again after shutdown.
        StrCpy $0 "$OriginalInstall\${relative}"
        Call HashFile
    ${EndIf}
    ${If} $1 != "${digest}"
        ClearErrors
        File "/oname=$INSTDIR\${relative}" "${INPUT_DIR}\${relative}"
        ${If} $OriginalInstall == ""
            StrCpy $0 "$INSTDIR\${relative}"
            Call HashFile
            StrCmp $1 "${digest}" 0 failed
        ${Else}
            IfErrors failed
        ${EndIf}
    ${EndIf}
!macroend

; Only use inside our empty new destination or private upgrade staging folder.
!macro RollbackFile relative digest
    StrCpy $0 "$INSTDIR\${relative}"
    Call HashFile
    ${If} $1 == "${digest}"
        Delete "$0"
    ${EndIf}
!macroend

; An unreadable or in-use program file should leave the installation intact.
!macro CheckRemoval relative digest
    StrCpy $0 "$INSTDIR\${relative}"
    Call un.HashFile
    StrCmp $1 "" failed
    ${If} $1 == "${digest}"
        System::Call 'kernel32::CreateFileW(w r0,i 0x10000,i 7,p 0,i 3,i 0x00200000,p 0) p.r2'
        StrCmp $2 -1 failed
        System::Call 'kernel32::CloseHandle(p r2)'
    ${EndIf}
!macroend

!macro RemoveFile relative digest
    StrCpy $0 "$INSTDIR\${relative}"
    Call un.HashFile
    StrCmp $1 "" failed
    ${If} $1 == "${digest}"
        ClearErrors
        Delete "$0"
        IfErrors failed
    ${EndIf}
!macroend
