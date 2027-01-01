#!/bin/sh
# Builds the Linux release artifacts (Baseline v3.2,
# docs/07-product/packaging-and-update.md: deb + signed tar.gz;
# signing is a separate release-pipeline step, see packaging/README.md).
#
#   dist/veytron-<version>-linux-<arch>.tar.gz   per-user, no admin
#   dist/veytron_<version>_<deb-arch>.deb        system install (dpkg-deb)
#   dist/SHA256SUMS                              hashes of both
#
# Usage: packaging/linux/build-linux.sh [version] [binary]
# Defaults: version from crates/veytron-cli/Cargo.toml, binary from
# target/release/veytron (built with cargo --release --locked if absent).
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
version=${1:-$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/crates/veytron-cli/Cargo.toml" | head -1)}
binary=${2:-"$root/target/release/veytron"}
arch=$(uname -m)
case "$arch" in
    x86_64) deb_arch=amd64 ;;
    aarch64) deb_arch=arm64 ;;
    *) deb_arch=$arch ;;
esac

if [ ! -x "$binary" ]; then
    (cd "$root" && cargo build --release --locked -p veytron-cli)
fi

dist="$root/dist"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$dist"

# --- tarball (per-user) -------------------------------------------------
name="veytron-$version-linux-$arch"
mkdir -p "$stage/$name/bin" "$stage/$name/share"
cp "$binary" "$stage/$name/bin/veytron"
cp "$root/packaging/linux/install.sh" "$stage/$name/install.sh"
cp "$root/packaging/linux/veytron.service" "$stage/$name/share/veytron.service"
cp "$root/packaging/linux/veytron.desktop" "$stage/$name/share/veytron.desktop"
cp "$root/packaging/polkit/org.veytron.reauth.policy" "$stage/$name/share/org.veytron.reauth.policy"
echo "$version" > "$stage/$name/VERSION"
[ -f "$root/LICENSE" ] && cp "$root/LICENSE" "$stage/$name/LICENSE" || true
chmod 0755 "$stage/$name/bin/veytron" "$stage/$name/install.sh"
tar -czf "$dist/$name.tar.gz" -C "$stage" "$name"
echo "tarball: $dist/$name.tar.gz"

# --- deb (system install) ------------------------------------------------
if command -v dpkg-deb >/dev/null 2>&1; then
    deb_root="$stage/deb"
    mkdir -p "$deb_root/DEBIAN" "$deb_root/usr/bin" \
        "$deb_root/usr/lib/systemd/user" "$deb_root/usr/share/doc/veytron" \
        "$deb_root/usr/share/polkit-1/actions"
    cp "$binary" "$deb_root/usr/bin/veytron"
    chmod 0755 "$deb_root/usr/bin/veytron"
    sed 's|%h/.local/lib/veytron/current/veytron|/usr/bin/veytron|' \
        "$root/packaging/linux/veytron.service" \
        > "$deb_root/usr/lib/systemd/user/veytron.service"
    cp "$root/packaging/polkit/org.veytron.reauth.policy" \
        "$deb_root/usr/share/polkit-1/actions/org.veytron.reauth.policy"
    [ -f "$root/LICENSE" ] && cp "$root/LICENSE" "$deb_root/usr/share/doc/veytron/copyright" || true
    cat > "$deb_root/DEBIAN/control" <<EOF
Package: veytron
Version: $version
Section: utils
Priority: optional
Architecture: $deb_arch
Maintainer: Veytron contributors
Description: Veytron local-first agent runtime
 Local-first, LLM-optional runtime where a user-designated main agent
 orchestrates registered agents, models and tools under policy and
 audit. Linux sandbox baseline is Landlock; run 'veytron doctor' for
 the sandbox level actually available on the machine.
EOF
    chmod 0755 "$deb_root" "$deb_root/DEBIAN"
    dpkg-deb --build --root-owner-group "$deb_root" \
        "$dist/veytron_${version}_${deb_arch}.deb" >/dev/null
    echo "deb: $dist/veytron_${version}_${deb_arch}.deb"
else
    echo "dpkg-deb not found: skipping .deb (tarball still built)" >&2
fi

(cd "$dist" && sha256sum veytron-* veytron_* 2>/dev/null | sort -u > SHA256SUMS)
cat "$dist/SHA256SUMS"
