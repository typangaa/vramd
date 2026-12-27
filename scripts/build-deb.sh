#!/bin/sh
# Build target/vramd_<version>_<arch>.deb from a release binary with dpkg-deb.
#   scripts/build-deb.sh [BINARY]        default target/release/vramd
# Environment: VRAMD_DEB_VERSION overrides the Cargo.toml version (to test upgrades),
# VRAMD_DEB_OUT is the output directory (default target), VRAMD_DEB_MAINTAINER.
# Prints the path of the package.
set -eu
# Directory modes in the package must not depend on the builder's umask.
umask 022

root=$(cd "$(dirname "$0")/.." && pwd)
bin=${1:-$root/target/release/vramd}
[ -x "$bin" ] || { echo "build-deb: no binary at $bin (cargo build --release --locked)" >&2; exit 1; }

# A pre-release like 2.0.0-rc.3 is 2.0.0~rc3 to dpkg, which sorts before 2.0.0.
version=${VRAMD_DEB_VERSION:-$(sed -n 's/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml" | head -n 1 | sed 's/-/~/g; s/~\([a-z]*\)\./~\1/')}
description=$(sed -n 's/^description = "\(.*\)"$/\1/p' "$root/Cargo.toml" | head -n 1)
homepage=$(sed -n 's/^repository = "\(.*\)"$/\1/p' "$root/Cargo.toml" | head -n 1)
maintainer=${VRAMD_DEB_MAINTAINER:-vramd maintainers <$homepage/issues>}
arch=$(dpkg --print-architecture)
out=${VRAMD_DEB_OUT:-$root/target}
mkdir -p "$out"

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
pkg=$stage/pkg
doc=$pkg/usr/share/doc/vramd

install -D -m 755 "$bin" "$pkg/usr/bin/vramd"
for unit in vramd.service vramd-helper.service; do
    install -D -m 644 "$root/packaging/system/$unit" "$pkg/usr/lib/systemd/system/$unit"
done
install -D -m 644 "$root/packaging/system/vramd.sysusers" "$pkg/usr/lib/sysusers.d/vramd.conf"
install -D -m 644 "$root/packaging/debian/config.toml" "$pkg/etc/vramd/config.toml"

# The modprobe file is an example: installing it would be the first step to
# device enforcement, which is off by default.
install -D -m 644 "$root/LICENSE" "$doc/copyright"
install -D -m 644 "$root/README.md" "$doc/README.md"
gzip -9n -c "$root/CHANGELOG.md" >"$stage/changelog.gz"
install -D -m 644 "$stage/changelog.gz" "$doc/changelog.gz"
install -D -m 644 "$root/examples/vramd.toml" "$doc/examples/vramd.toml"
install -D -m 644 "$root/packaging/vramd.service" "$doc/examples/vramd-user.service"
install -D -m 644 "$root/packaging/system/vramd-modprobe.conf" "$doc/examples/vramd-modprobe.conf"

# The Claude Code plugin. Users turn it on themselves, see postinst.
(cd "$root" && git ls-files -z .claude-plugin plugins | xargs -0I{} install -D -m 644 {} "$pkg/usr/share/vramd/{}")

mkdir -p "$pkg/DEBIAN"
for script in postinst prerm postrm; do
    install -m 755 "$root/packaging/debian/$script" "$pkg/DEBIAN/$script"
done
echo /etc/vramd/config.toml >"$pkg/DEBIAN/conffiles"
(cd "$pkg" && find etc usr -type f -print0 | sort -z | xargs -0 md5sum) >"$pkg/DEBIAN/md5sums"
# A static binary needs no libc; another one at least the version it was built with.
libc=$(grep -ao 'GLIBC_2\.[0-9]*' "$bin" | sort -Vu | tail -n 1)
libc=${libc:+libc6 (>= ${libc#GLIBC_}), }
size=$(du -sk --exclude=DEBIAN "$pkg" | cut -f 1)
cat >"$pkg/DEBIAN/control" <<CONTROL
Package: vramd
Version: $version
Architecture: $arch
Maintainer: $maintainer
Installed-Size: $size
Depends: ${libc}systemd
Suggests: nvidia-utils-535 | nvidia-utils-550 | nvidia-utils-570
Section: admin
Priority: optional
Homepage: $homepage
Description: $description
 Installs the multi-user (system mode) daemon and its root helper, and enables
 both services. Jobs keep running across upgrades.
CONTROL

deb=$out/vramd_${version}_$arch.deb
export SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git -C "$root" log -1 --format=%ct)}"
dpkg-deb --build --root-owner-group "$pkg" "$deb" >&2
echo "$deb"
