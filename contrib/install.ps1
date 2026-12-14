# Install for the current Windows user. Also works from the extracted x64 package.
$ErrorActionPreference = 'Stop'

$source = $PSScriptRoot
if (-not (Test-Path -LiteralPath (Join-Path $source 'stream-idled.exe'))) {
    $root = Split-Path $PSScriptRoot
    Push-Location $root
    try {
        cargo build --workspace --release --locked --target x86_64-pc-windows-msvc --target-dir target
        if ($LASTEXITCODE -ne 0) { throw 'Cargo build failed.' }
    } finally {
        Pop-Location
    }
    $source = Join-Path $root 'target\x86_64-pc-windows-msvc\release'
}

$bin = Join-Path $env:LOCALAPPDATA 'Programs\stream-idle'
$gui = Join-Path $bin 'stream-idle.exe'
$daemon = Join-Path $bin 'stream-idled.exe'
if (Get-Process -Name stream-idle -ErrorAction SilentlyContinue | Where-Object Path -eq $gui) {
    throw 'Close the stream-idle window before reinstalling.'
}
New-Item -ItemType Directory -Force -Path $bin | Out-Null
Get-Process -Name stream-idled -ErrorAction SilentlyContinue | Where-Object Path -eq $daemon |
    ForEach-Object { $_.Kill(); $_.WaitForExit() }

foreach ($name in 'stream-idle.exe', 'stream-idled.exe') {
    Copy-Item -LiteralPath (Join-Path $source $name) -Destination $bin -Force
}
# GNU builds use the WebView2 loader DLL. MSVC links the loader statically.
$loader = Join-Path $source 'WebView2Loader.dll'
if (Test-Path -LiteralPath $loader) { Copy-Item -LiteralPath $loader -Destination $bin -Force }

$shell = New-Object -ComObject WScript.Shell
$menu = $shell.CreateShortcut((Join-Path ([Environment]::GetFolderPath('Programs')) 'stream-idle.lnk'))
$menu.TargetPath = $gui
$menu.WorkingDirectory = $bin
$menu.Save()

$startup = $shell.CreateShortcut((Join-Path ([Environment]::GetFolderPath('Startup')) 'stream-idled.lnk'))
$startup.TargetPath = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
$startup.Arguments = '-NoProfile -NonInteractive -WindowStyle Hidden -Command "Start-Process -FilePath (Join-Path $env:LOCALAPPDATA ''Programs\stream-idle\stream-idled.exe'') -ArgumentList run -WindowStyle Hidden"'
$startup.WorkingDirectory = $bin
$startup.Save()

$process = Start-Process -FilePath $daemon -ArgumentList run -WindowStyle Hidden -PassThru
if ($process.WaitForExit(1000)) { throw "Daemon exited during startup. Run `"$daemon`" run for details." }
Write-Host "Installed. Open stream-idle from Start. The daemon runs now and at sign-in."
