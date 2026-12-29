; makensis /INPUTCHARSET UTF8 scripts\Ghost-Downloader-RS.nsi
; Optional absolute /DINPUT_DIR=... /DOUTPUT_DIR=... (existing folders)
; and optional /DPYTHON_EXE=... (defaults to python.exe).
; /DTEST_ROOT=... requires the private Windows application hive and marker.
; Requires Python 3.13 or later.
Unicode true
RequestExecutionLevel user
ManifestDPIAware true
; Independent blocks let an upgrade skip unchanged Qt/Python files entirely.
SetCompressor zlib
!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "Integration.nsh"
!include "x64.nsh"

!define PRODUCT "Ghost Downloader RS"
!ifndef VERSION
    !define VERSION "0.2.7"
!endif
!ifndef VI_VERSION
    !define VI_VERSION "0.2.7.0"
!endif
!define EXE "Ghost-Downloader-RS.exe"
!ifndef PYTHON_EXE
    !define PYTHON_EXE "python.exe"
!endif
!ifndef INPUT_DIR
    !define INPUT_DIR "..\dist\Ghost-Downloader-RS.dist"
!endif
!ifndef OUTPUT_DIR
    !define OUTPUT_DIR "..\dist"
!endif
!ifndef UPGRADE_EXE
    !define UPGRADE_EXE "..\rust\target\x86_64-pc-windows-msvc\release\setup-upgrade.exe"
!endif
!ifdef TEST_ROOT
    InstallDir "${TEST_ROOT}\Ghost Downloader RS"
    !define STARTUP_KEY "Software\GhostDownloaderRS.Test\Run"
    !define APP_KEY "Software\GhostDownloaderRS.Test\Uninstall\GhostDownloaderRS"
    !define PREFS_KEY "Software\GhostDownloaderRS.Test\Setup"
    !define SCHEME "ghostdownloader-rs-test"
    !define PROTOCOL_KEY "Software\GhostDownloaderRS.Test\Classes\${SCHEME}"
    !define MENU_LINK "${TEST_ROOT}\Menu.lnk"
    !define DESKTOP_LINK "${TEST_ROOT}\Desktop.lnk"
!else
    !ifdef TEST_PROTOCOL
        !error "TEST_PROTOCOL requires TEST_ROOT"
    !endif
    !define STARTUP_KEY "Software\Microsoft\Windows\CurrentVersion\Run"
    InstallDir "$LOCALAPPDATA\Programs\Ghost Downloader RS"
    !define APP_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\GhostDownloaderRS"
    !define PREFS_KEY "Software\GhostDownloaderRS\Setup"
    !define SCHEME "ghostdownloader"
    !define PROTOCOL_KEY "Software\Classes\${SCHEME}"
    !define MENU_LINK "$SMPROGRAMS\${PRODUCT}.lnk"
    !define DESKTOP_LINK "$DESKTOP\${PRODUCT}.lnk"
!endif

Name "${PRODUCT}"
OutFile "${OUTPUT_DIR}\Ghost-Downloader-RS-v${VERSION}-Windows-x64-Setup.exe"
VIProductVersion "${VI_VERSION}"
VIAddVersionKey "ProductName" "${PRODUCT}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "FileDescription" "${PRODUCT} Windows x64 Setup"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "LegalCopyright" "Ghost Downloader RS contributors"
!define MUI_ICON "..\app\assets\installer_logo.ico"
!define MUI_UNICON "..\app\assets\installer_logo.ico"
!define MUI_COMPONENTSPAGE_NODESC
!insertmacro MUI_PAGE_COMPONENTS
!define MUI_PAGE_CUSTOMFUNCTION_PRE DirectoryPre
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "SimpChinese"

!tempfile MANIFEST
!tempfile UPGRADE_INDEX
!execute '"${PYTHON_EXE}" -I -B "build_installer_manifest.py" "${INPUT_DIR}\." "${MANIFEST}" "${OUTPUT_DIR}\." "${UPGRADE_INDEX}"' = 0
!include /CHARSET=UTF8 "${MANIFEST}"
!delfile "${MANIFEST}"

Var IsRepair
Var ExtractOnly
Var ReservedKey
Var NewUninstallerHash
Var OriginalInstall
Var RegisteredDir
Var DesktopChoice
Var ProtocolChoice
!include "Ghost-Downloader-RS.Files.nsh"
!include "Ghost-Downloader-RS.Protocol.nsh"

; Build links privately, then publish without replacing even an existing
; same-name shortcut. Only our own unchanged shortcuts may be removed.
!macro AddLink path id
    ClearErrors
    CreateShortcut "$PLUGINSDIR\${id}.lnk" "$INSTDIR\${EXE}"
    ${IfNot} ${Errors}
        StrCpy $0 "${path}"
        StrCpy $2 "$PLUGINSDIR\${id}.lnk"
        System::Call 'kernel32::CopyFileW(w r2,w r0,i 1) i.r1'
        ${If} $1 != 0
            Call HashFile
            WriteRegStr HKCU "${APP_KEY}" "${id}SHA256" "$1"
        ${EndIf}
    ${EndIf}
!macroend

!macro RemoveLink path id
    ReadRegStr $R0 HKCU "${APP_KEY}" "${id}SHA256"
    ${If} $R0 != ""
    ${AndIf} $R0 != "missing"
        StrCpy $0 "${path}"
        Call un.HashFile
        ${If} $1 == $R0
            !if "${id}" == "Desktop"
                StrCpy $DesktopChoice 1
            !endif
            Delete "$0"
        ${EndIf}
    ${EndIf}
!macroend

!macro ForgetRegistration
    DeleteRegValue HKCU "${APP_KEY}" "UninstallerSHA256"
    DeleteRegValue HKCU "${APP_KEY}" "Payload"
    DeleteRegValue HKCU "${APP_KEY}" "InstallLocation"
    DeleteRegValue HKCU "${APP_KEY}" "DisplayName"
    DeleteRegValue HKCU "${APP_KEY}" "DisplayVersion"
    DeleteRegValue HKCU "${APP_KEY}" "DisplayIcon"
    DeleteRegValue HKCU "${APP_KEY}" "UninstallString"
    DeleteRegValue HKCU "${APP_KEY}" "QuietUninstallString"
    DeleteRegValue HKCU "${APP_KEY}" "NoModify"
    DeleteRegValue HKCU "${APP_KEY}" "NoRepair"
    DeleteRegValue HKCU "${APP_KEY}" "MenuSHA256"
    DeleteRegValue HKCU "${APP_KEY}" "DesktopSHA256"
    DeleteRegValue HKCU "${APP_KEY}" "ProtocolDepth"
    DeleteRegValue HKCU "${APP_KEY}" "PreviousType"
    DeleteRegValue HKCU "${APP_KEY}" "PreviousCommand"
    DeleteRegValue HKCU "${APP_KEY}" "AddedLabel"
    DeleteRegValue HKCU "${APP_KEY}" "AddedURL"
    DeleteRegValue HKCU "${APP_KEY}" "ProtocolRegistered"
    DeleteRegKey /ifempty HKCU "${APP_KEY}"
!macroend

; Reserve the new per-user key before extraction. Never change an existing
; installation into a file-only one. /S needs explicit /PORTABLE to opt in.
Function PrepareRegistration
    StrCmp $ExtractOnly 1 done
    StrCmp $IsRepair 1 done
    System::Call 'advapi32::RegCreateKeyExW(p 0x80000001,w "${APP_KEY}",i 0,p 0,i 0,i 0x2011f,p 0,*p .r1,*i .r2) i.r0'
    StrCmp $0 0 0 denied
    System::Call 'advapi32::RegCloseKey(p r1)'
    StrCmp $2 1 0 conflict
    StrCpy $ReservedKey 1
    ClearErrors
    WriteRegStr HKCU "${APP_KEY}" "InstallLocation" "$INSTDIR"
    IfErrors cleanup
    ReadRegStr $0 HKCU "${APP_KEY}" "InstallLocation"
    StrCmp "$0" "$INSTDIR" done
    cleanup:
        DeleteRegValue HKCU "${APP_KEY}" "InstallLocation"
        DeleteRegKey /ifempty HKCU "${APP_KEY}"
        StrCpy $ReservedKey 0
    denied:
        MessageBox MB_ICONQUESTION|MB_YESNO "Windows 不允许写入卸载信息。是否只解压程序？此模式不创建快捷方式、卸载记录和协议关联。运行目录中的 ${EXE} 即可使用。" /SD IDNO IDYES extract
        SetErrorLevel 3
        Abort
    extract:
        StrCpy $ExtractOnly 1
        Return
    conflict:
        MessageBox MB_ICONSTOP|MB_OK "安装信息已变化，请关闭其他安装程序后重试。" /SD IDOK
        SetErrorLevel 2
        Abort
    done:
FunctionEnd

Function CheckDestination
    Call CheckPath
    StrCmp $ExtractOnly 1 fresh
    System::Call 'advapi32::RegOpenKeyExW(p 0x80000001,w "${APP_KEY}",i 0,i 0x20119,*p .r1) i.r0'
    ${If} $0 = 0
        System::Call 'advapi32::RegCloseKey(p r1)'
        Call CheckOwnership
        StrCpy $IsRepair 1
        !ifdef TEST_ROOT
            ; An isolated registry fixture must never call a real HKCU helper.
            ReadRegStr $0 HKCU "${APP_KEY}" "Payload"
            StrCmp $0 "${PAYLOAD_ID}" 0 conflict
            !insertmacro Payload CheckFile
        !endif
        Return
    ${EndIf}
    StrCmp $0 2 0 conflict
    fresh:
    StrCpy $IsRepair 0
    StrCpy $0 "$INSTDIR"
    Call CheckFolder
    StrCmp $1 -1 safe
    System::Call 'shlwapi::PathIsDirectoryEmptyW(w r0) i.r1'
    StrCmp $1 1 safe
    conflict:
        MessageBox MB_ICONSTOP|MB_OK "目标目录已有其他文件，或程序文件已改变。请选择新的空目录。$\r$\n$0" /SD IDOK
        SetErrorLevel 2
        Abort
    safe:
FunctionEnd

; Extract on the installation volume first. The existing program keeps running
; while the new bundle is verified, and only owned files change names.
Function PrepareUpgrade
    !ifndef TEST_ROOT
        StrCmp $IsRepair 1 0 done
        ClearErrors
        SetOutPath "$PLUGINSDIR"
        File "/oname=setup-upgrade.exe" "${UPGRADE_EXE}"
        File "/oname=payload.json" "${UPGRADE_INDEX}"
        IfErrors failed
        GetTempFileName $0 "$INSTDIR"
        IfErrors failed
        Delete "$0"
        IfErrors failed
        System::Call 'kernel32::CreateDirectoryW(w r0,p 0) i.r1'
        StrCmp $1 1 0 failed
        StrCpy $OriginalInstall $INSTDIR
        StrCpy $INSTDIR $0
        DetailPrint "正在准备覆盖安装，稍后将自动关闭旧版 Ghost Downloader RS。"
        Return
        failed:
            MessageBox MB_ICONSTOP|MB_OK "无法在安装目录中准备升级文件。请检查权限和可用空间。" /SD IDOK
            SetErrorLevel 2
            Abort
        done:
    !endif
FunctionEnd
!delfile "${UPGRADE_INDEX}"

Function DiscardStaging
    SetOutPath "$PLUGINSDIR"
    !insertmacro Payload RollbackFile
    !insertmacro RemoveFolders
    StrCpy $0 "$INSTDIR\Uninstall.exe"
    Call HashFile
    ${If} $NewUninstallerHash != ""
    ${AndIf} $1 == $NewUninstallerHash
        Delete "$0"
    ${EndIf}
    ; Never remove unknown files or retained recovery copies recursively.
    RMDir "$INSTDIR"
    StrCpy $INSTDIR $OriginalInstall
    StrCpy $OriginalInstall ""
FunctionEnd

Section "${PRODUCT} (x64)" Main
    SectionIn RO
    Call CheckDestination
    Call PrepareRegistration
    InitPluginsDir
    Call PrepareUpgrade
    ClearErrors
    SetOutPath "$INSTDIR"
    IfErrors failed
    SetOverwrite off
    !insertmacro CreateFolders
    IfErrors failed
    !insertmacro Payload InstallFile
    ${If} $ExtractOnly = 1
        MessageBox MB_ICONINFORMATION|MB_OK "解压完成。请运行 $INSTDIR\${EXE}。用户设置与任务仍保存在本机个人资料目录。" /SD IDOK
        Goto done
    ${EndIf}
    ${If} $IsRepair = 0
    ${OrIf} $OriginalInstall != ""
        ClearErrors
        WriteUninstaller "$PLUGINSDIR\Uninstall.exe"
        IfErrors failed
        StrCpy $0 "$PLUGINSDIR\Uninstall.exe"
        Call HashFile
        StrCmp $1 "" failed
        StrCmp $1 "missing" failed
        StrCpy $R0 $1
        StrCpy $0 "$INSTDIR\Uninstall.exe"
        StrCpy $2 "$PLUGINSDIR\Uninstall.exe"
        System::Call 'kernel32::CopyFileW(w r2,w r0,i 1) i.r1'
        StrCmp $1 0 failed
        StrCpy $NewUninstallerHash $R0
        Call HashFile
        StrCmp $1 $NewUninstallerHash 0 failed
        ${If} $OriginalInstall != ""
            SetOutPath "$PLUGINSDIR"
            DetailPrint "正在核对旧版、关闭相关进程并替换程序文件..."
            ClearErrors
            ExecWait '"$PLUGINSDIR\setup-upgrade.exe" "$OriginalInstall" "$INSTDIR" "${PAYLOAD_ID}" "$NewUninstallerHash"' $0
            IfErrors upgradeFailed
            StrCmp $0 0 0 upgradeFailed
            Call DiscardStaging
            DetailPrint "已完成覆盖安装，保留原有用户数据。"
            Goto registered
        ${EndIf}
        ClearErrors
        WriteRegStr HKCU "${APP_KEY}" "UninstallerSHA256" "$1"
        WriteRegStr HKCU "${APP_KEY}" "Payload" "${PAYLOAD_ID}"
        WriteRegStr HKCU "${APP_KEY}" "InstallLocation" "$INSTDIR"
        WriteRegStr HKCU "${APP_KEY}" "DisplayName" "${PRODUCT}"
        WriteRegStr HKCU "${APP_KEY}" "DisplayVersion" "${VERSION}"
        WriteRegStr HKCU "${APP_KEY}" "DisplayIcon" '"$INSTDIR\${EXE}"'
        WriteRegStr HKCU "${APP_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
        WriteRegStr HKCU "${APP_KEY}" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
        WriteRegDWORD HKCU "${APP_KEY}" "NoModify" 1
        WriteRegDWORD HKCU "${APP_KEY}" "NoRepair" 1
        IfErrors failed
    ${EndIf}
    registered:
    IfSilent done
    ${If} $IsRepair = 0
        !insertmacro AddLink "${MENU_LINK}" Menu
    ${EndIf}
    Goto done
    upgradeFailed:
        StrCpy $R0 ""
        ClearErrors
        FileOpen $0 "$PLUGINSDIR\upgrade-error.txt" r
        ${IfNot} ${Errors}
            FileRead $0 $R0
            FileClose $0
        ${EndIf}
        Call DiscardStaging
        MessageBox MB_ICONSTOP|MB_OK "无法覆盖安装。请确认程序文件未被修改且未被其他程序占用，然后重试。$\r$\n$R0" /SD IDOK
        SetErrorLevel 2
        Abort
    failed:
        SetOutPath "$TEMP"
        ${If} $OriginalInstall != ""
            Call DiscardStaging
        ${EndIf}
        ${If} $IsRepair = 0
            ${If} $ReservedKey = 1
                !insertmacro ForgetRegistration
            ${EndIf}
            ${If} $NewUninstallerHash != ""
                StrCpy $0 "$INSTDIR\Uninstall.exe"
                Call HashFile
                ${If} $1 == $NewUninstallerHash
                    Delete "$0"
                ${EndIf}
            ${EndIf}
            !insertmacro Payload RollbackFile
            !insertmacro RemoveFolders
            RMDir "$INSTDIR"
        ${EndIf}
        MessageBox MB_ICONSTOP|MB_OK "安装未完成，请检查文件权限、可用空间和文件完整性。" /SD IDOK
        SetErrorLevel 2
        Abort
    done:
SectionEnd

Section /o "创建桌面快捷方式" Desktop
    StrCmp $ExtractOnly 1 done
    IfSilent done
    !insertmacro AddLink "${DESKTOP_LINK}" Desktop
    done:
SectionEnd

!ifdef TEST_PROTOCOL
Section "测试伪协议" Protocol
!else
Section "允许浏览器扩展唤醒 Ghost Downloader RS" Protocol
    IfSilent done
!endif
    StrCmp $ExtractOnly 1 done
    StrCmp $IsRepair 1 done
    Call RegisterProtocol
    done:
SectionEnd

Section /o "仅解压程序（不建快捷方式、不改协议关联）" Extract
SectionEnd

Function .onSelChange
    SectionGetFlags ${Extract} $0
    IntOp $ExtractOnly $0 & ${SF_SELECTED}
    SectionGetFlags ${Desktop} $0
    ${If} $ExtractOnly = 1
        ${If} $0 != ${SF_RO}
            StrCpy $DesktopChoice $0
            SectionGetFlags ${Protocol} $ProtocolChoice
        ${EndIf}
        SectionSetFlags ${Desktop} ${SF_RO}
        SectionSetFlags ${Protocol} ${SF_RO}
    ${ElseIf} $0 = ${SF_RO}
        SectionSetFlags ${Desktop} $DesktopChoice
        SectionSetFlags ${Protocol} $ProtocolChoice
    ${EndIf}
FunctionEnd

Function DirectoryPre
    ${If} $RegisteredDir != ""
    ${AndIf} $INSTDIR == $RegisteredDir
    ${AndIf} $ExtractOnly = 0
        Abort ; An upgrade can only target the registered location.
    ${EndIf}
FunctionEnd

; This macro compiles to nothing in distribution builds. Only the test
; process sees this hive as HKCU. Reject missing or unmarked fixtures.
!macro TestHive
    !ifdef TEST_ROOT
        IfFileExists "${TEST_ROOT}\fixture.hiv" 0 invalidFixture
        System::Call 'advapi32::RegLoadAppKeyW(w "${TEST_ROOT}\fixture.hiv",*p .r9,i 0x2001f,i 0,i 0) i.r0'
        StrCmp $0 0 0 invalidFixture
        System::Call 'advapi32::RegOverridePredefKey(p 0x80000001,p r9) i.r0'
        StrCmp $0 0 0 invalidFixture
        ReadRegStr $0 HKCU "Software\GhostDownloaderRS.Test" "FixturePath"
        StrCmp $0 "${TEST_ROOT}" validFixture
        invalidFixture:
            SetErrorLevel 4
            Abort
        validFixture:
    !endif
!macroend

Function .onInit
    SetShellVarContext current
    SetRegView 64
    !insertmacro TestHive
    StrCpy $LANGUAGE ${LANG_SIMPCHINESE}
    ${IfNot} ${IsNativeAMD64}
        MessageBox MB_ICONSTOP|MB_OK "仅支持 Windows x64。" /SD IDOK
        SetErrorLevel 2
        Abort
    ${EndIf}
    StrCpy $ReservedKey 0
    StrCpy $NewUninstallerHash ""
    StrCpy $OriginalInstall ""
    StrCpy $ExtractOnly 0
    ${GetParameters} $0
    ClearErrors
    ${GetOptions} "$0" "/PORTABLE" $1
    ${IfNot} ${Errors}
        SectionSetFlags ${Extract} ${SF_SELECTED}
        Call .onSelChange
        Return
    ${EndIf}
    ReadRegStr $RegisteredDir HKCU "${APP_KEY}" "InstallLocation"
    ${If} $RegisteredDir != ""
        ${If} $INSTDIR == "$LOCALAPPDATA\Programs\Ghost Downloader RS"
            StrCpy $INSTDIR $RegisteredDir
        ${EndIf}
        SectionSetText ${Main} "原位更新并保留设置  ($RegisteredDir)"
        ; The association may now belong to a different application.
        SectionSetText ${Protocol} ""
        ReadRegStr $R0 HKCU "${APP_KEY}" "DesktopSHA256"
        ${If} $R0 != ""
        ${AndIf} $R0 != "missing"
            StrCpy $0 "${DESKTOP_LINK}"
            Call HashFile
            ${If} $1 == $R0
                IntOp $0 ${SF_SELECTED} | ${SF_RO}
                SectionSetFlags ${Desktop} $0
                SectionSetText ${Desktop} "保留桌面快捷方式"
            ${EndIf}
        ${EndIf}
        Return
    ${EndIf}

    ; Previous choices are suggestions for interactive reinstalls only.
    ; They never authorize an upgrade, silent install or file replacement.
    IfSilent done
    ReadRegStr $0 HKCU "${PREFS_KEY}" "InstallLocation"
    ${If} $0 != ""
    ${AndIf} $INSTDIR == "$LOCALAPPDATA\Programs\Ghost Downloader RS"
        StrCpy $1 $0 2 1
        ${If} $1 == ":\"
            StrCpy $1 $0 3
            System::Call 'kernel32::GetDriveTypeW(w r1) i.r2'
            ${If} $2 = 3
                StrCpy $INSTDIR $0
            ${EndIf}
        ${EndIf}
    ${EndIf}
    ReadRegDWORD $0 HKCU "${PREFS_KEY}" "Desktop"
    ${If} $0 == 1
        SectionSetFlags ${Desktop} ${SF_SELECTED}
    ${EndIf}
    ClearErrors
    ReadRegDWORD $0 HKCU "${PREFS_KEY}" "Protocol"
    ${IfNot} ${Errors}
    ${AndIf} $0 == 0
        SectionSetFlags ${Protocol} 0
    ${EndIf}
    done:
FunctionEnd

Function un.onInit
    SetShellVarContext current
    SetRegView 64
    !insertmacro TestHive
    StrCpy $LANGUAGE ${LANG_SIMPCHINESE}
FunctionEnd

Section "Uninstall"
    Call un.CheckPath
    Call un.CheckOwnership
    ; Check the key and executables before changing either association or files.
    System::Call 'advapi32::RegOpenKeyExW(p 0x80000001,w "${APP_KEY}",i 0,i 0x2011f,*p .r1) i.r0'
    StrCmp $0 0 0 failed
    System::Call 'advapi32::RegCloseKey(p r1)'
    !insertmacro Payload CheckRemoval
    StrCpy $ProtocolChoice 0
    StrCpy $DesktopChoice 0
    Call un.RestoreProtocol
    ReadRegStr $0 HKCU "${STARTUP_KEY}" "GhostDownloaderRS"
    ${If} $0 S== '"$INSTDIR\${EXE}" --silent'
        DeleteRegValue HKCU "${STARTUP_KEY}" "GhostDownloaderRS"
    ${EndIf}
    !insertmacro RemoveLink "${MENU_LINK}" Menu
    !insertmacro RemoveLink "${DESKTOP_LINK}" Desktop
    SetOutPath "$TEMP"
    ClearErrors
    !insertmacro Payload RemoveFile
    !insertmacro RemoveFolders
    ClearErrors
    Delete "$INSTDIR\Uninstall.exe"
    IfErrors failed
    ; Keep only the path and the choices that were still ours at uninstall.
    WriteRegStr HKCU "${PREFS_KEY}" "InstallLocation" "$INSTDIR"
    WriteRegDWORD HKCU "${PREFS_KEY}" "Desktop" $DesktopChoice
    WriteRegDWORD HKCU "${PREFS_KEY}" "Protocol" $ProtocolChoice
    !insertmacro ForgetRegistration
    RMDir "$INSTDIR"
    Goto done
    failed:
        MessageBox MB_ICONSTOP|MB_OK "部分程序文件无法删除。请关闭 Ghost Downloader RS 后重新卸载。" /SD IDOK
        SetErrorLevel 2
        Abort
    done:
SectionEnd
