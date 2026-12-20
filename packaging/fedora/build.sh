#!/usr/bin/env bash
# Fedora counterpart of `makepkg -si`: builds an RPM from this checkout's HEAD
# and installs it with its dependencies. Run `git pull && ./build.sh` to update.
set -euo pipefail
cd "$(dirname "$0")"
name=paw2
repo=$(git rev-parse --show-toplevel)
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$repo/Cargo.toml" | head -n 1)
pkgver="$version.r$(git -C "$repo" rev-list --count HEAD).g$(git -C "$repo" rev-parse --short=7 HEAD)"
top="$PWD/rpmbuild"

mkdir -p "$top/SOURCES"
git -C "$repo" archive --prefix="$name-$pkgver/" -o "$top/SOURCES/$name-$pkgver.tar.gz" HEAD
sudo dnf install -y rpm-build
sudo dnf builddep -y "$name.spec"
rpmbuild -bb --define "_topdir $top" --define "pkgver $pkgver" "$name.spec"
sudo dnf install -y "$top"/RPMS/*/"$name-$pkgver"-*.rpm
