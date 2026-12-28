# stream-idle

stream-idle runs a per-user daemon that collects Twitch and Kick channel points, for up to 8 accounts at once. Open the desktop app to log in, choose channels and see balances. You can close the window while the daemon keeps running.

## Several accounts

The window has one tab per account. Each account has its own Twitch login, Kick login, channels, mode and slots, and the daemon farms all of them at the same time.

- **Add an account:** click **+ Add account**, then **Save and apply**, then log in on the new tab. The login buttons wait until the account is saved.
- **See who is logged in:** the tab title shows the Twitch and Kick accounts, for example `alt1 (name_tv / name)`. The lines at the top of the tab repeat them. If the same Twitch or Kick account is logged in on two tabs, both tabs show a warning.
- **Twitch login for another account:** the browser approves the code for the Twitch account it is signed in to. Sign in to the right account, or use a private window, before you approve.
- **Remove an account:** open its tab and click **Remove account**. This removes it from the config and deletes its logins.
- **From a terminal:** `stream-idled twitch-login --account alt1` (also `twitch-logout`, `kick-login`, `kick-logout`, `rewards` and `redeem`). Without `--account`, these commands use the account `main`. `stream-idled status` lists every account.
- **Upgrading from a single-account version:** the config and the saved logins move to the account `main` on their own. After that, an older version no longer finds the logins.

All accounts connect from the same internet address. Twitch and Kick may treat several accounts watching from one address as linked, or as view botting, and restrict them.

## Windows x64

### Requirements

- 64-bit Windows 10 or 11. Administrator rights are not needed: the app installs for your account only.
- The Microsoft Edge WebView2 Runtime, for the Kick login window. Windows 11 already includes it. On Windows 10, look for **Microsoft Edge WebView2 Runtime** in **Settings > Apps**. If it is missing, [download WebView2](https://developer.microsoft.com/en-us/microsoft-edge/webview2/) and install the Evergreen Runtime.

### Install step by step

1. [Download stream-idle-setup-x64.exe](https://github.com/glaucomorandini/stream-idle/raw/main/dist/stream-idle-setup-x64.exe). The download starts as soon as you click the link. If your browser warns that the file is not commonly downloaded, choose **Keep**.
2. Open the downloaded file. If Windows shows **Windows protected your PC**, click **More info**, then **Run anyway**. Windows shows this because the installer is not code-signed.
3. Click **Install**. When setup finishes, leave **Open stream-idle** ticked and click **Finish**.
4. The stream-idle window opens on the tab of your first account, `main`, with a Twitch column and a Kick column. Later, open it from the Start menu.
5. Log in to Twitch. In the Twitch column, click **Log in**. Your browser opens the Twitch activation page. If it does not, click **Open page**. Sign in to Twitch, enter or confirm the code that the app shows, and approve access.
6. Log in to Kick. In the Kick column, click **Log in** and sign in to Kick in the window that opens. If that window does not work, click **Paste token** and follow the instructions under it.
7. Under **Channels**, type the channels to watch, one per line. You can type names or paste channel links.
8. Click **Save and apply** at the bottom of the window. Changes are not saved until you click it.
9. Close the window when you are done. The daemon keeps collecting points in the background and starts again each time you sign in to Windows.

Setup installs the app to `%LOCALAPPDATA%\Programs\stream-idle`, adds **stream-idle** to the Start menu, adds a `stream-idled` shortcut to your Startup folder, and starts the daemon.

### Check the daemon

Use these commands in PowerShell to check the installed daemon and to apply a hand-edited config.

```powershell
$daemon = "$env:LOCALAPPDATA\Programs\stream-idle\stream-idled.exe"
& $daemon status
& $daemon reload
```

Windows stores the config at `%APPDATA%\stream-idle\config.toml`, points history at `%LOCALAPPDATA%\stream-idle\points.csv`, and logins in Credential Manager, one entry per account and platform.

### Update

Download the new `stream-idle-setup-x64.exe` and run it. Setup closes the app, stops the daemon and replaces the executables. Your config, points history and logins are kept.

### Uninstall

1. To remove your saved logins too, log out of Twitch and Kick on every account tab in the app first.
2. Open **Settings > Apps > Installed apps** (on Windows 10, **Settings > Apps > Apps & features**).
3. Find **stream-idle**, click it (or its **...** menu), and choose **Uninstall**.

This removes the app, the daemon and both shortcuts. It keeps your config and points history. To remove those as well, delete the `%APPDATA%\stream-idle` and `%LOCALAPPDATA%\stream-idle` folders.

### Troubleshooting

- **Windows protected your PC** when setup opens: click **More info**, then **Run anyway**.
- The Kick login window stays blank or does not open: install the WebView2 Runtime (see Requirements).
- The app window does not open: a message shows the error, and `%LOCALAPPDATA%\stream-idle\gui-error.log` keeps it. The window also opens on a VDI or remote desktop without a GPU, but it draws more slowly there.
- Points stop growing: run `& "$env:LOCALAPPDATA\Programs\stream-idle\stream-idled.exe" status` in PowerShell. If the daemon is not running, sign out of Windows and back in, or run setup again.

### ZIP and PowerShell install

[stream-idle-windows-x64.zip](https://github.com/glaucomorandini/stream-idle/raw/main/dist/stream-idle-windows-x64.zip) holds the same programs with `install.ps1` and `uninstall.ps1`. Use it if you cannot run setup.

1. Right-click the ZIP, choose **Properties**, tick **Unblock** if it is there, and click **OK**.
2. Right-click the ZIP, choose **Extract All…**, and click **Extract**.
3. Open PowerShell in the extracted folder (Windows 11: right-click an empty spot and choose **Open in Terminal**; Windows 10: Shift + right-click and choose **Open PowerShell window here**).
4. Run `powershell -ExecutionPolicy Bypass -File .\install.ps1`. To uninstall, close the window and run `powershell -ExecutionPolicy Bypass -File .\uninstall.ps1` from the same folder.

For a portable session without installing, run `.\stream-idled.exe run` in that folder and open `stream-idle.exe` from it. Press Ctrl+C in PowerShell to stop the daemon.

### Build from source on Windows

Install stable Rust with the x64 MSVC toolchain, the Visual Studio **Desktop development with C++** workload, and NASM on PATH. From the repository root, run `.\contrib\install.ps1` in PowerShell. It builds the release executables and installs them for your account. [Rust for Windows](https://rustup.rs/) · [Native build requirements](https://aws.github.io/aws-lc-rs/requirements/windows.html).

## Linux

Run `bash contrib/install.sh` to build and install the desktop launcher and systemd user service. Check the daemon with `stream-idled status` and follow its logs with `journalctl --user -u stream-idled -f`. Run `bash contrib/uninstall.sh` to uninstall.
