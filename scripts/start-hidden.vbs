' xyntate - proxy only, no window. Used for login autostart.
Set sh = CreateObject("WScript.Shell")
sh.CurrentDirectory = "C:\Users\fakeg\xyntate"
sh.Run """C:\Users\fakeg\xyntate\xyntate.exe"" --headless", 0, False
