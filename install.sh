#!/bin/sh
# Build and install CryptPad Mount (io.github.think_ly.cryptpad_mount) for the
# current user. No root needed.
#
#   ./install.sh          install binary, icon, app-menu launcher and metainfo
#   ./install.sh --pin    also pin the launcher to the GNOME dock / Ubuntu Dock
#                         (note: GNOME hides pinned apps from "Show Apps")
#   ./install.sh --uninstall
set -eu
cd "$(dirname "$0")"

APP_ID="io.github.think_ly.cryptpad_mount"
DATA="${XDG_DATA_HOME:-$HOME/.local/share}"
CONF="${XDG_CONFIG_HOME:-$HOME/.config}"
BIN="$HOME/.local/bin/cryptpad-mount"
APPS="$DATA/applications"
ICONS="$DATA/icons/hicolor"
DESKTOP="$APPS/$APP_ID.desktop"
ICON="$ICONS/scalable/apps/$APP_ID.svg"
METAINFO="$DATA/metainfo/$APP_ID.metainfo.xml"
AUTOSTART="$CONF/autostart/$APP_ID.desktop"
# Names used by earlier versions (cleaned up on install / uninstall).
OLD_IDS="cryptpad-mount io.github.think-ly.cryptpad-mount"

refresh_menus() {
    command -v update-desktop-database >/dev/null && update-desktop-database -q "$APPS" 2>/dev/null || true
    command -v gtk-update-icon-cache >/dev/null && gtk-update-icon-cache -q -f -t "$ICONS" 2>/dev/null || true
    # KDE: rebuild the menu cache so Kickoff shows it right away.
    for k in kbuildsycoca6 kbuildsycoca5; do
        if command -v "$k" >/dev/null; then "$k" >/dev/null 2>&1 || true; break; fi
    done
    return 0
}

favorites() { gsettings get org.gnome.shell favorite-apps 2>/dev/null || echo "@as []"; }

# Replace or remove a dock favorite: favorite_swap <old.desktop> [<new.desktop>]
favorite_swap() {
    command -v gsettings >/dev/null || return 0
    favs=$(favorites)
    case "$favs" in *"'$1'"*) ;; *) return 0 ;; esac
    if [ -n "${2:-}" ]; then
        new=$(printf '%s' "$favs" | sed "s/'$1'/'$2'/")
    else
        new=$(printf '%s' "$favs" | sed "s/, '$1'//; s/'$1', //; s/'$1'//")
    fi
    gsettings set org.gnome.shell favorite-apps "$new"
}

WAS_AUTOSTART=0
remove_old_names() {
    for old in $OLD_IDS; do
        rm -f "$APPS/$old.desktop" "$ICONS/scalable/apps/$old.svg" "$DATA/metainfo/$old.metainfo.xml"
        if [ -f "$CONF/autostart/$old.desktop" ]; then
            rm -f "$CONF/autostart/$old.desktop"
            WAS_AUTOSTART=1
        fi
        favorite_swap "$old.desktop" "$APP_ID.desktop"
    done
}

if [ "${1:-}" = "--uninstall" ]; then
    "$BIN" quit 2>/dev/null || pkill -x cryptpad-mount 2>/dev/null || true
    # Nothing about the account stays behind
    "$BIN" sign-out || echo "Couldn't remove your key from the keyring: search it for $APP_ID." >&2
    rm -rf "$CONF/cryptpad-mount"
    remove_old_names
    rm -f "$BIN" "$DESKTOP" "$ICON" "$METAINFO" "$AUTOSTART"
    favorite_swap "$APP_ID.desktop"
    refresh_menus
    echo "Uninstalled."
    exit 0
fi

cargo build --release
remove_old_names
mkdir -p "$(dirname "$BIN")" "$APPS" "$(dirname "$ICON")" "$(dirname "$METAINFO")"
install -m 755 target/release/cryptpad-mount "$BIN"
install -m 644 "assets/$APP_ID.svg" "$ICON"
install -m 644 "packaging/$APP_ID.metainfo.xml" "$METAINFO"
# Absolute Exec path: ~/.local/bin is not always on the session's PATH.
sed "s|^Exec=cryptpad-mount|Exec=$BIN|" "packaging/$APP_ID.desktop" > "$DESKTOP"
chmod 644 "$DESKTOP"
# Keep (or migrate) autostart pointing at the installed binary.
if [ -f "$AUTOSTART" ] || [ "$WAS_AUTOSTART" = 1 ]; then
    mkdir -p "$(dirname "$AUTOSTART")"
    sed "s|^Exec=.*|Exec=\"$BIN\" --background|" "$DESKTOP" > "$AUTOSTART"
    echo "X-GNOME-Autostart-enabled=true" >> "$AUTOSTART"
fi
refresh_menus

if [ "${1:-}" = "--pin" ] && command -v gsettings >/dev/null; then
    case "$(favorites)" in
        *"'$APP_ID.desktop'"*) echo "Already pinned to the dock." ;;
        "@as []"|"[]") gsettings set org.gnome.shell favorite-apps "['$APP_ID.desktop']" ;;
        *) gsettings set org.gnome.shell favorite-apps "$(favorites | sed "s/]\$/, '$APP_ID.desktop']/")" ;;
    esac
    echo "Pinned to the dock (GNOME hides pinned apps from \"Show Apps\")."
fi

echo "Installed $APP_ID. Start \"CryptPad Mount\" from your app menu, or run: cryptpad-mount"
