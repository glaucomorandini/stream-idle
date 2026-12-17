# stream-idle

stream-idle runs a per-user daemon that collects Twitch and Kick channel points. Open the desktop app to log in, choose channels and see balances. You can close the window while the daemon keeps running.

## Windows x64

### Requirements

- 64-bit Windows 10 or 11. Administrator rights are not needed: the app installs for your account only.
- The Microsoft Edge WebView2 Runtime, for the Kick login window. Windows 11 already includes it. On Windows 10, look for **Microsoft Edge WebView2 Runtime** in **Settings > Apps**. If it is missing, [download WebView2](https://developer.microsoft.com/en-us/microsoft-edge/webview2/) and install the Evergreen Runtime.

### Install step by step

1. [Download stream-idle-windows-x64.zip](https://github.com/glaucomorandini/stream-idle/raw/main/dist/stream-idle-windows-x64.zip). The download starts as soon as you click the link.
2. Unblock the ZIP. Right-click it, choose **Properties**, tick **Unblock** at the bottom of the **General** tab, and click **OK**. If there is no **Unblock** box, skip this step. Without it, Windows blocks the install script and SmartScreen warns you each time the app starts.
3. Right-click the ZIP, choose **Extract All…**, and click **Extract**. Keep the extracted folder: it holds `uninstall.ps1`.
4. Open PowerShell in the extracted folder.
   - Windows 11: right-click an empty spot in the folder and choose **Open in Terminal**.
   - Windows 10: hold Shift, right-click an empty spot in the folder, and choose **Open PowerShell window here**.
5. Run the installer:

   ```powershell
   powershell -ExecutionPolicy Bypass -File .\install.ps1
   ```

   `-ExecutionPolicy Bypass` lets this one script run without changing your system's script policy. When it finishes, it prints `Installed. Open stream-idle from Start. The daemon runs now and at sign-in.`
6. Open **stream-idle** from the Start menu. The window has a Twitch column and a Kick column.
7. Log in to Twitch. In the Twitch column, click **Log in**. Your browser opens the Twitch activation page. If it does not, click **Open page**. Sign in to Twitch, enter or confirm the code that the app shows, and approve access.
8. Log in to Kick. In the Kick column, click **Log in** and sign in to Kick in the window that opens. If that window does not work, click **Paste token** and follow the instructions under it.
9. Under **Channels**, type the channels to watch, one per line. You can type names or paste channel links.
10. Click **Save and apply** at the bottom of the window. Changes are not saved until you click it.
11. Close the window when you are done. The daemon keeps collecting points in the background and starts again each time you sign in to Windows.

The installer copies the app to `%LOCALAPPDATA%\Programs\stream-idle`, adds **stream-idle** to the Start menu, adds a `stream-idled` shortcut to your Startup folder, and starts the daemon.

### Check the daemon

Use these commands in PowerShell to check the installed daemon and to apply a hand-edited config.

```powershell
$daemon = "$env:LOCALAPPDATA\Programs\stream-idle\stream-idled.exe"
& $daemon status
& $daemon reload
```

Windows stores the config at `%APPDATA%\stream-idle\config.toml`, points history at `%LOCALAPPDATA%\stream-idle\points.csv`, and logins in Credential Manager.

### Update

Close the stream-idle window. Then repeat steps 1 to 5 with the new ZIP. The installer stops the old daemon and replaces the executables. Your config, points history and logins are kept.

### Uninstall

1. To remove your saved logins too, log out of Twitch and Kick in the app first.
2. Close the stream-idle window.
3. Open PowerShell in the extracted folder and run:

   ```powershell
   powershell -ExecutionPolicy Bypass -File .\uninstall.ps1
   ```

This removes the app, the daemon and both shortcuts. It keeps your config and points history. To remove those as well, delete the `%APPDATA%\stream-idle` and `%LOCALAPPDATA%\stream-idle` folders.

### Troubleshooting

- `running scripts is disabled on this system`: you ran `.\install.ps1` directly. Use the full command from step 5.
- **Windows protected your PC** when the app opens: click **More info**, then **Run anyway**. To avoid this, unblock the ZIP (step 2) before you extract it, then reinstall.
- `Close the stream-idle window before reinstalling.`: close the app window and run the installer again.
- `Daemon exited during startup.`: run `& "$env:LOCALAPPDATA\Programs\stream-idle\stream-idled.exe" run` to see the error.
- The Kick login window stays blank or does not open: install the WebView2 Runtime (see Requirements).

### Run without installing

For a portable session, open PowerShell in the extracted folder and run `.\stream-idled.exe run`. Then open `stream-idle.exe` from the same folder. Press Ctrl+C in PowerShell to stop the daemon.

### Build from source on Windows

Install stable Rust with the x64 MSVC toolchain, the Visual Studio **Desktop development with C++** workload, and NASM on PATH. From the repository root, run `.\contrib\install.ps1` in PowerShell. It builds the release executables and installs them for your account. [Rust for Windows](https://rustup.rs/) · [Native build requirements](https://aws.github.io/aws-lc-rs/requirements/windows.html).

## Linux

Run `bash contrib/install.sh` to build and install the desktop launcher and systemd user service. Check the daemon with `stream-idled status` and follow its logs with `journalctl --user -u stream-idled -f`. Run `bash contrib/uninstall.sh` to uninstall.
