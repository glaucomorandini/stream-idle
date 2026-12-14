# stream-idle

stream-idle runs a per-user daemon that collects Twitch and Kick channel points. Open the desktop app to log in, choose channels and see balances. You can close the window while the daemon keeps running.

## Windows x64

Extract the Windows ZIP, open PowerShell in the extracted folder, and run

```powershell
.\install.ps1
```

Open **stream-idle** from Start. The installer starts the daemon immediately and creates a Startup shortcut for future sign-ins. The embedded Kick login uses the Microsoft Edge WebView2 Evergreen Runtime. [Download WebView2](https://developer.microsoft.com/en-us/microsoft-edge/webview2/).

For a portable session, run `.\stream-idled.exe run` in PowerShell and open `stream-idle.exe` from the same extracted folder. Ctrl+C stops the foreground daemon.

Use these commands to check the installed daemon and apply a hand-edited config.

```powershell
$daemon = "$env:LOCALAPPDATA\Programs\stream-idle\stream-idled.exe"
& $daemon status
& $daemon reload
```

Windows stores the config at `%APPDATA%\stream-idle\config.toml`, points history at `%LOCALAPPDATA%\stream-idle\points.csv`, and logins in Credential Manager. To uninstall, close the window and run `.\uninstall.ps1` from the extracted folder. To remove saved logins too, log out before uninstalling.

### Build from source on Windows

Install stable Rust with the x64 MSVC toolchain, the Visual Studio **Desktop development with C++** workload, and NASM on PATH. From the repository root, run `.\contrib\install.ps1` in PowerShell. It builds the release executables and installs them for your account. [Rust for Windows](https://rustup.rs/) · [Native build requirements](https://aws.github.io/aws-lc-rs/requirements/windows.html).

## Linux

Run `bash contrib/install.sh` to build and install the desktop launcher and systemd user service. Check the daemon with `stream-idled status` and follow its logs with `journalctl --user -u stream-idled -f`. Run `bash contrib/uninstall.sh` to uninstall.
