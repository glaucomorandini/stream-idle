#!/usr/bin/env bash
# Builds stream-idle and installs it for the current user:
#   ~/.local/bin/stream-idle, ~/.local/bin/stream-idled
#   ~/.config/systemd/user/stream-idled.service   (enabled and (re)started)
#   ~/.local/share/applications/stream-idle.desktop (app launcher entry)
# Config, points history and logins (OS keyring) are kept across reinstalls.
set -euo pipefail

cd "$(dirname "$0")/.."
bin="$HOME/.local/bin"

cargo build --release

install -d -m 700 "$HOME/.config/stream-idle" "$HOME/.local/state/stream-idle"
install -d "$bin" "$HOME/.config/systemd/user" "$HOME/.local/share/applications"
install -m 755 target/release/stream-idle target/release/stream-idled "$bin/"
install -m 644 contrib/stream-idled.service "$HOME/.config/systemd/user/stream-idled.service"
sed "s|@BIN@|$bin|" contrib/stream-idle.desktop.in >"$HOME/.local/share/applications/stream-idle.desktop"
chmod 644 "$HOME/.local/share/applications/stream-idle.desktop"

systemctl --user daemon-reload
systemctl --user enable stream-idled.service
systemctl --user restart stream-idled.service

echo "Installed. The daemon runs now and at every login."
echo "  window:  stream-idle (or from the app launcher)"
echo "  status:  stream-idled status"
echo "  logs:    journalctl --user -u stream-idled -f"
