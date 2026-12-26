#!/bin/sh
# Per-user Veytron install from the Linux tarball. No admin required.
#
# Layout (side by side, matching the update/rollback pointer model):
#   ~/.local/lib/veytron/versions/<version>/veytron
#   ~/.local/lib/veytron/current -> versions/<version>
#   ~/.local/bin/veytron -> ../lib/veytron/current/veytron
# User data lives in the platform data dir, outside this tree, and is
# never touched by install or uninstall.
#
# Autostart: systemd user service when a user session is available,
# otherwise an XDG autostart entry with an absolute Exec path.
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
version=$(cat "$here/VERSION")
prefix="${VEYTRON_PREFIX:-$HOME/.local}"
lib="$prefix/lib/veytron"
dest="$lib/versions/$version"

mkdir -p "$dest" "$prefix/bin"
cp "$here/bin/veytron" "$dest/veytron"
chmod 0755 "$dest/veytron"
ln -sfn "versions/$version" "$lib/current"
ln -sfn "../lib/veytron/current/veytron" "$prefix/bin/veytron"
echo "installed veytron $version at $dest"

# Autostart.
if command -v systemctl >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; then
    unit_dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
    mkdir -p "$unit_dir"
    sed "s|%h/.local|$prefix|g" "$here/share/veytron.service" > "$unit_dir/veytron.service"
    systemctl --user daemon-reload
    systemctl --user enable veytron.service
    echo "autostart: systemd user service enabled (start with: systemctl --user start veytron)"
else
    autostart_dir="${XDG_CONFIG_HOME:-$HOME/.config}/autostart"
    mkdir -p "$autostart_dir"
    sed "s|%h/.local|$prefix|g" "$here/share/veytron.desktop" > "$autostart_dir/veytron.desktop"
    echo "autostart: XDG autostart entry written to $autostart_dir/veytron.desktop"
fi

# Honest sandbox label: report what this machine actually provides.
"$dest/veytron" doctor || true
echo "run: $prefix/bin/veytron daemon start"
