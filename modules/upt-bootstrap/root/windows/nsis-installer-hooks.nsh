; Installer hooks for the plugin tree.
;
; The plugins directory is written by every build, and each build leaves its
; own hashed asset names inside it. The uninstaller only knows the files its
; own install list names, so older assets stay behind and the directory then
; survives as a non-empty leftover. Both ends are handled here: the tree is
; cleared before a new install copies over it, and removed after an uninstall
; has taken its own files away.

!macro NSIS_HOOK_PREINSTALL
  RMDir /r "$INSTDIR\plugins"
  ; An install from before the mock was kept out of the bundle left this test
  ; double in the application directory; the new install list no longer names
  ; it, so it has to be taken away explicitly.
  Delete "$INSTDIR\sidecar_mock.exe"
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  RMDir /r "$INSTDIR\plugins"
!macroend
