#!/bin/sh
# Installs streamd for the current user only (no root): the program, its icon, and the
# registrations that make .streamd files, .torrent files and magnet links open in it.
set -eu
here="$(cd "$(dirname "$0")" && pwd)"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
bin="$HOME/.local/opt/streamd"
mkdir -p "$bin" "$data/applications" "$data/mime/packages" "$data/icons/hicolor/256x256/apps" "$HOME/.local/bin"
cp "$here/streamd" "$bin/"
[ -f "$here/libmpv.so.2" ] && cp "$here/libmpv.so.2" "$bin/"
# The wrapper lets the bundled libmpv be found without touching system libraries.
cat > "$HOME/.local/bin/streamd" <<WRAP
#!/bin/sh
LD_LIBRARY_PATH="$bin\${LD_LIBRARY_PATH:+:\$LD_LIBRARY_PATH}" exec "$bin/streamd" "\$@"
WRAP
chmod +x "$HOME/.local/bin/streamd"
sed "s|^Exec=.*|Exec=$HOME/.local/bin/streamd %U|" "$here/streamd.desktop" > "$data/applications/streamd.desktop"
cp "$here/streamd.xml" "$data/mime/packages/streamd.xml"
[ -f "$here/icon.png" ] && cp "$here/icon.png" "$data/icons/hicolor/256x256/apps/streamd.png"
update-mime-database "$data/mime" 2>/dev/null || true
update-desktop-database "$data/applications" 2>/dev/null || true
xdg-mime default streamd.desktop application/x-streamd application/x-bittorrent x-scheme-handler/magnet 2>/dev/null || true
echo "Installed. Run: streamd"
