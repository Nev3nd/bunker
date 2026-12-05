#!/usr/bin/env bash
# Install the launcher for this checkout's most recent successful release build.
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
cargo build --locked --release --workspace --target-dir "$root/target"
bin_dir="$HOME/.local/bin"
data_dir=${XDG_DATA_HOME:-"$HOME/.local/share"}
applications="$data_dir/applications"
icons="$data_dir/icons/hicolor/scalable/apps"
mkdir -p "$bin_dir" "$applications" "$icons"
for bin in bunker bunker-server; do
    dest="$bin_dir/$bin"
    if [[ -e "$dest" || -L "$dest" ]]; then
        if [[ ! -L "$dest" || $(readlink -- "$dest") != "$root/target/release/$bin" ]]; then
            printf 'Existing launcher or binary at %s\n' "$dest" >&2
            exit 1
        fi
    fi
done
for bin in bunker bunker-server; do
    dest="$bin_dir/$bin"
    if [[ ! -L "$dest" ]]; then
        ln -s -- "$root/target/release/$bin" "$dest"
    fi
done
install -m 0644 "$root/assets/bunker.svg" "$icons/bunker.svg"
python3 - "$bin_dir/bunker" "$applications/bunker.desktop" <<'PY'
import os
import pathlib
import sys
import tempfile

exe, target = sys.argv[1:]
exe = exe.replace("\\", "\\\\").replace('"', '\\"').replace("`", "\\`").replace("$", "\\$").replace("%", "%%")
target = pathlib.Path(target)
with tempfile.NamedTemporaryFile(mode="w", dir=target.parent, delete=False) as entry:
    entry.write(f"""[Desktop Entry]
Type=Application
Name=Bunker
Comment=Voice rooms
Comment[ru]=Голосовые комнаты
Exec="{exe}" %u
Icon=bunker
Terminal=false
StartupWMClass=bunker
Categories=Network;Chat;
MimeType=x-scheme-handler/bunker;
""")
os.chmod(entry.name, 0o644)
os.replace(entry.name, target)
PY
if command -v update-desktop-database >/dev/null; then
    update-desktop-database "$applications"
fi
"$bin_dir/bunker" --version
