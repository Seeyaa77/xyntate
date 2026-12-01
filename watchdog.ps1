# xyntate watchdog - keep proxy on 127.0.0.1:20129 alive
$ErrorActionPreference = 'SilentlyContinue'
$root   = 'C:\Users\fakeg\xyntate'
$exe    = Join-Path $root 'xyntate.exe'
$log    = Join-Path $root 'watchdog.log'
$port   = 20129
$gap    = 15      # seconds between checks
$grace  = 8       # seconds to let a fresh instance bind

function Log($msg) {
    $line = "[{0}] {1}" -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $msg
    Add-Content -Path $log -Value $line
}

function Test-Port {
    foreach ($h in @('127.0.0.1', '::1')) {
        try {
            $c = New-Object System.Net.Sockets.TcpClient
            $ok = $c.ConnectAsync($h, $port).Wait(1500)
            if ($ok -and $c.Connected) { $c.Close(); return $true }
            $c.Close()
        } catch { }
    }
    return $false
}

# single instance guard
$me = $PID
$other = Get-CimInstance Win32_Process -Filter "Name='powershell.exe'" |
         Where-Object { $_.ProcessId -ne $me -and $_.CommandLine -like '*watchdog.ps1*' }
if ($other) { Log "watchdog already running (pid $($other.ProcessId -join ',')), exiting"; exit 0 }

Log "watchdog up (pid $me), checking port $port every ${gap}s"

while ($true) {
    if (-not (Test-Port)) {
        Log "port $port DOWN -> restarting xyntate"
        $p = Start-Process -FilePath $exe -ArgumentList '--headless' -WorkingDirectory $root -WindowStyle Hidden -PassThru
        Log "spawned pid $($p.Id)"
        Start-Sleep -Seconds $grace
        if (Test-Port) { Log "recovered, port $port UP" } else { Log "still DOWN after restart" }
    }
    Start-Sleep -Seconds $gap
}
