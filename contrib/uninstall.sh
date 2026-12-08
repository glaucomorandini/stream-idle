#!/usr/bin/env bash
# Removes what install.sh installed. Keeps the config (~/.config/stream-idle),
# the points history (~/.local/state/stream-idle) and the logins: run
# `stream-idled twitch-logout` and `stream-idled kick-logout` first to remove those.
set -euo pipefail

systemctl --user disable --now stream-idled.service 2>/dev/null || true
rm -f "$HOME/.config/systemd/user/stream-idled.service" \
    "$HOME/.local/share/applications/stream-idle.desktop" \
    "$HOME/.local/bin/stream-idle" \
    "$HOME/.local/bin/stream-idled"
systemctl --user daemon-reload

echo "Uninstalled. Config, points history and keyring logins were kept."
