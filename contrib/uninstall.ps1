# Remove this user's installation, retaining configuration, points history and logins.
$ErrorActionPreference = 'Stop'
$bin = Join-Path $env:LOCALAPPDATA 'Programs\stream-idle'
$gui = Join-Path $bin 'stream-idle.exe'
$daemon = Join-Path $bin 'stream-idled.exe'
if (Get-Process -Name stream-idle -ErrorAction SilentlyContinue | Where-Object Path -eq $gui) {
    throw 'Close the stream-idle window before uninstalling.'
}

$startup = Join-Path ([Environment]::GetFolderPath('Startup')) 'stream-idled.lnk'
$menu = Join-Path ([Environment]::GetFolderPath('Programs')) 'stream-idle.lnk'
Get-Process -Name stream-idled -ErrorAction SilentlyContinue | Where-Object Path -eq $daemon |
    ForEach-Object { $_.Kill(); $_.WaitForExit() }
foreach ($path in $startup, $menu, $gui, $daemon, (Join-Path $bin 'WebView2Loader.dll')) {
    if (Test-Path -LiteralPath $path) { Remove-Item -LiteralPath $path }
}
if ((Test-Path -LiteralPath $bin) -and -not (Get-ChildItem -LiteralPath $bin -Force)) {
    Remove-Item -LiteralPath $bin
}
Write-Host 'Uninstalled. Your configuration, points history and logins were kept.'
