' xyntate watchdog launcher - hidden, no window
Set sh = CreateObject("WScript.Shell")
sh.CurrentDirectory = "C:\Users\fakeg\xyntate"
sh.Run "powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File ""C:\Users\fakeg\xyntate\watchdog.ps1""", 0, False
