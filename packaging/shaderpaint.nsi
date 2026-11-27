; The installer, and the other half of `shaderpaint_core::update` (ported from MatterLess's matterless.nsi).
;
; The updater checks this file's signature and runs it with `/P /UPDATE /R /ARGS`. Those are not NSIS switches
; (Tauri's template invented them; kept so both apps' updaters speak the same), so they are read here by hand. `/S`
; is NSIS's own and is honoured too.
;
;   /P      passive: get on with it without asking anything
;   /UPDATE replacing a build, not arriving on a clean machine
;   /R      start the new build when finished
;   /ARGS   what to start it with (the updater passes nothing after it)
;
; Per user, under %LOCALAPPDATA%: an update installs without a UAC prompt.
;
; Built by the release workflow, and by hand:
;
;   makensis /DVERSION=0.1.0 /DPAYLOAD=target\release\shaderpaint.exe /DDXC=third_party\dxc ^
;            /DOUTFILE=ShaderPaint-0.1.0-setup.exe packaging\shaderpaint.nsi
;
; DXC (dxcompiler.dll, dxil.dll and its licence) goes next to the exe, where the app looks for it, and so does the
; licence of the Lucide icons the app's font carries (ISC, with an MIT notice for the icons derived from Feather).

Unicode true

!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"

!ifndef VERSION
  !error "VERSION is required: makensis /DVERSION=0.1.0 ..."
!endif
!ifndef PAYLOAD
  !error "PAYLOAD is required: the shaderpaint.exe to install"
!endif
!ifndef DXC
  !error "DXC is required: the folder holding dxcompiler.dll and dxil.dll (scripts\fetch-dxc.ps1)"
!endif
!ifndef OUTFILE
  !define OUTFILE "ShaderPaint-${VERSION}-setup.exe"
!endif

!define APP "ShaderPaint"
!define EXE "shaderpaint.exe"
!define PUBLISHER "Gaetan Deturche"
; Where Windows lists what is installed: under HKCU because this install is
!define ARP "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP}"

Name "${APP}"
OutFile "${OUTFILE}"
RequestExecutionLevel user
InstallDir "$LOCALAPPDATA\Programs\${APP}"
; A second install goes where the first one did: an update, not a second copy
InstallDirRegKey HKCU "Software\${APP}" "InstallDir"
SetCompressor /SOLID lzma
BrandingText "${APP} ${VERSION}"

; Four parts: what Windows shows in the file's properties
VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "${APP}"
VIAddVersionKey "FileDescription" "${APP} setup"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "CompanyName" "${PUBLISHER}"
VIAddVersionKey "LegalCopyright" "MIT"

!define MUI_ICON "..\crates\shaderpaint\assets\shaderpaint.ico"
!define MUI_UNICON "..\crates\shaderpaint\assets\shaderpaint.ico"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\${EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "Open ${APP}"

!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

; Whether the updater sent us, and what it asked for afterwards
Var Updating
Var Restart
Var Arguments

Function .onInit
  ${GetParameters} $R0

  ; Passive and update both mean "nobody is watching": the user already said yes in the app
  ClearErrors
  ${GetOptions} $R0 "/P" $R1
  ${IfNot} ${Errors}
    SetSilent silent
  ${EndIf}

  ClearErrors
  ${GetOptions} $R0 "/UPDATE" $R1
  ${IfNot} ${Errors}
    StrCpy $Updating 1
    SetSilent silent
  ${EndIf}

  ClearErrors
  ${GetOptions} $R0 "/R" $R1
  ${IfNot} ${Errors}
    StrCpy $Restart 1
  ${EndIf}

  ClearErrors
  ${GetOptions} $R0 "/ARGS" $R1
  ${IfNot} ${Errors}
    StrCpy $Arguments $R1
  ${EndIf}
FunctionEnd

; Waits for the build being replaced to let go of its file (the app starts this then exits; its IntelliSense worker,
; the same exe, stops with it). Deleting the file is the test: it fails while the exe is mapped. Half a minute, then
; on regardless: `File` below then fails loudly rather than hanging with no window.
Function WaitForTheOldBuild
  StrCpy $0 0
  wait:
    ClearErrors
    Delete "$INSTDIR\${EXE}"
    ${IfNot} ${Errors}
      Return
    ${EndIf}
    IntOp $0 $0 + 1
    ${If} $0 >= 60
      DetailPrint "the running build is still holding its own file"
      Return
    ${EndIf}
    DetailPrint "waiting for the running build to close"
    Sleep 500
    Goto wait
FunctionEnd

Section "${APP}"
  SetOutPath "$INSTDIR"
  Call WaitForTheOldBuild
  File "/oname=${EXE}" "${PAYLOAD}"
  File "${DXC}\dxcompiler.dll"
  File "${DXC}\dxil.dll"
!if /FileExists "${DXC}\LICENSE-MS.txt"
  File "/oname=DXC-LICENSE-MS.txt" "${DXC}\LICENSE-MS.txt"
!endif
!if /FileExists "${DXC}\LICENSE-LLVM.txt"
  File "/oname=DXC-LICENSE-LLVM.txt" "${DXC}\LICENSE-LLVM.txt"
!endif
  File "/oname=LUCIDE-LICENSE.txt" "..\crates\shaderpaint\assets\LUCIDE-LICENSE"
  WriteUninstaller "$INSTDIR\uninstall.exe"

  ; Rewritten on an update so a moved install doesn't leave one pointing at nothing
  CreateShortcut "$SMPROGRAMS\${APP}.lnk" "$INSTDIR\${EXE}" "" "$INSTDIR\${EXE}" 0

  WriteRegStr HKCU "Software\${APP}" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\${APP}" "Version" "${VERSION}"

  WriteRegStr HKCU "${ARP}" "DisplayName" "${APP}"
  WriteRegStr HKCU "${ARP}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${ARP}" "Publisher" "${PUBLISHER}"
  WriteRegStr HKCU "${ARP}" "DisplayIcon" "$INSTDIR\${EXE}"
  WriteRegStr HKCU "${ARP}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${ARP}" "UninstallString" "$\"$INSTDIR\uninstall.exe$\""
  WriteRegStr HKCU "${ARP}" "QuietUninstallString" "$\"$INSTDIR\uninstall.exe$\" /S"
  WriteRegDWORD HKCU "${ARP}" "NoModify" 1
  WriteRegDWORD HKCU "${ARP}" "NoRepair" 1
  ; In KiB, as the Programs list expects
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKCU "${ARP}" "EstimatedSize" "$0"
SectionEnd

; Started last, and only when asked. `Exec`, not `ExecShell`: the new build inherits nothing of this installer's
Function .onInstSuccess
  ${If} $Restart == 1
    ${If} $Arguments == ""
      Exec "$\"$INSTDIR\${EXE}$\""
    ${Else}
      Exec "$\"$INSTDIR\${EXE}$\" $Arguments"
    ${EndIf}
  ${EndIf}
FunctionEnd

Section "Uninstall"
  Delete "$INSTDIR\${EXE}"
  Delete "$INSTDIR\dxcompiler.dll"
  Delete "$INSTDIR\dxil.dll"
  Delete "$INSTDIR\DXC-LICENSE-MS.txt"
  Delete "$INSTDIR\DXC-LICENSE-LLVM.txt"
  Delete "$INSTDIR\LUCIDE-LICENSE.txt"
  Delete "$INSTDIR\uninstall.exe"
  ; Only if empty: anything else there is the user's
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\${APP}.lnk"
  DeleteRegKey HKCU "${ARP}"
  DeleteRegKey HKCU "Software\${APP}"
  ; Recovery files (%LOCALAPPDATA%\ShaderPaint\Recovery) are the user's unsaved work: left alone
SectionEnd
