' xyntate - proxy only, no window. Used for login autostart.
' Everything is resolved from this script's own folder, so the same file works wherever
' xyntate is unpacked (the installer, the zip, a checkout).
Dim fso, sh, here
Set fso = CreateObject("Scripting.FileSystemObject")
Set sh = CreateObject("WScript.Shell")
here = fso.GetParentFolderName(WScript.ScriptFullName)
sh.CurrentDirectory = here
sh.Run """" & here & "\xyntate.exe"" --headless", 0, False
