#!/bin/sh
# Makes the installer for Ubuntu and Debian from the finished program:
#   packaging/deb.sh          → dist/skibidi-rizz-db_<version>_amd64.deb
# Needs dist/skibidi-rizz-db and dist/THIRD-PARTY-LICENSES.txt. The program should be built
# against glibc 2.31, or it won't start on older systems.
set -eu
umask 022
cd "$(dirname "$0")/.."

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
built=$(dist/skibidi-rizz-db --version)
if [ "$built" != "skibidi-rizz-db $version" ]; then
    echo "dist/skibidi-rizz-db is \"$built\", but Cargo.toml says $version. Build it again first." >&2
    exit 1
fi

root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
chmod 755 "$root"
doc=$root/usr/share/doc/skibidi-rizz-db

install -D -m 755 dist/skibidi-rizz-db "$root/usr/bin/skibidi-rizz-db"
install -D -m 644 packaging/skibidi-rizz-db.desktop "$root/usr/share/applications/skibidi-rizz-db.desktop"
install -D -m 644 assets/skibidi-rizz-db.svg "$root/usr/share/icons/hicolor/scalable/apps/skibidi-rizz-db.svg"
install -D -m 644 LICENSE "$doc/copyright"
install -D -m 644 dist/THIRD-PARTY-LICENSES.txt "$doc/THIRD-PARTY-LICENSES.txt"
# Packages have a changelog format of their own; the real one is on the project page.
gzip -9n > "$doc/changelog.gz" <<LOG
skibidi-rizz-db ($version) stable; urgency=medium

  * See https://github.com/ss-joy/skibidi-rizz-db/blob/main/CHANGELOG.md

 -- ss-joy <ss-joy@users.noreply.github.com>  $(LC_ALL=C date -R -r CHANGELOG.md)
LOG

mkdir "$root/DEBIAN"
cat > "$root/DEBIAN/control" <<CONTROL
Package: skibidi-rizz-db
Version: $version
Architecture: amd64
Maintainer: ss-joy <ss-joy@users.noreply.github.com>
Installed-Size: $(du -sk --apparent-size "$root/usr" | cut -f 1)
Depends: libc6 (>= 2.31), libgcc-s1, libxcb1, libxkbcommon0, libxkbcommon-x11-0, libegl1
Recommends: libvulkan1, mesa-vulkan-drivers, xdg-desktop-portal
Suggests: gnome-keyring
Section: database
Priority: optional
Homepage: https://github.com/ss-joy/skibidi-rizz-db
Description: fast desktop client for SQLite, PostgreSQL and MySQL
 Browse tables of any size, sort and filter them, edit cells, run queries,
 create tables, and import and export CSV files.
CONTROL

deb=dist/skibidi-rizz-db_${version}_amd64.deb
# Debian 11 and Ubuntu 20.04 can't unpack the newer zstd format.
dpkg-deb --root-owner-group -Zxz --build "$root" "$deb.new" > /dev/null
mv "$deb.new" "$deb"
echo "$deb"
