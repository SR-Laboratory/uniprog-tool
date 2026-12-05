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
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  RMDir /r "$INSTDIR\plugins"
!macroend
