#!/usr/bin/env bash
set -euo pipefail

BIN_DIR="${HOME}/.local/bin"
APPS_DIR="${HOME}/.local/share/applications"
ICON_DIR="${HOME}/.local/share/icons/hicolor/scalable/apps"
SYSTEMD_DIR="${HOME}/.config/systemd/user"

if command -v systemctl >/dev/null 2>&1; then
    systemctl --user disable --now rustrec.service >/dev/null 2>&1 || true
fi

rm -f "$BIN_DIR/rustrec" "$BIN_DIR/rustrec-gui"
rm -f "$APPS_DIR/rustrec.desktop" "$APPS_DIR/org.local.RustRec.desktop"
rm -f "$ICON_DIR/rustrec.svg"
rm -f "$SYSTEMD_DIR/rustrec.service"

if command -v systemctl >/dev/null 2>&1; then
    systemctl --user daemon-reload >/dev/null 2>&1 || true
fi

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$APPS_DIR" >/dev/null 2>&1 || true
fi

echo "RustRec kaldırıldı. Kullanıcı ayarları (~/.config/rustrec) ve klipler (~/Videos) korundu."
