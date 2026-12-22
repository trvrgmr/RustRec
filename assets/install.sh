#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

BIN_DIR="${HOME}/.local/bin"
APPS_DIR="${HOME}/.local/share/applications"
ICON_DIR="${HOME}/.local/share/icons/hicolor/scalable/apps"
SYSTEMD_DIR="${HOME}/.config/systemd/user"

if [[ ! -x "$PROJECT_DIR/target/release/rustrec" || ! -x "$PROJECT_DIR/target/release/rustrec-gui" ]]; then
    echo "Release ikilileri derleniyor..."
    (cd "$PROJECT_DIR" && cargo build --release --workspace --offline)
fi

mkdir -p "$BIN_DIR" "$APPS_DIR" "$ICON_DIR" "$SYSTEMD_DIR"

install -m 755 "$PROJECT_DIR/target/release/rustrec" "$BIN_DIR/rustrec"
install -m 755 "$PROJECT_DIR/target/release/rustrec-gui" "$BIN_DIR/rustrec-gui"
install -m 644 "$SCRIPT_DIR/rustrec.desktop" "$APPS_DIR/rustrec.desktop"
install -m 644 "$SCRIPT_DIR/rustrec.desktop" "$APPS_DIR/org.local.RustRec.desktop"
install -m 644 "$SCRIPT_DIR/icon.svg" "$ICON_DIR/rustrec.svg"
install -m 644 "$SCRIPT_DIR/rustrec.service" "$SYSTEMD_DIR/rustrec.service"

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$APPS_DIR" >/dev/null 2>&1 || true
fi

if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "${HOME}/.local/share/icons/hicolor" >/dev/null 2>&1 || true
fi

echo "RustRec kuruldu:"
echo "  İkililer : $BIN_DIR/{rustrec,rustrec-gui}"
echo "  Başlatıcı: $APPS_DIR/rustrec.desktop"
echo "  Servis   : $SYSTEMD_DIR/rustrec.service"
echo
echo "Arka plan servisini etkinleştirmek için:"
echo "  systemctl --user daemon-reload && systemctl --user enable --now rustrec.service"
