#!/bin/sh
# scripts/pack-release.sh BINARY OUT: the files of a release, the same bytes for the
# same commit and binary.
set -eu
bin=$1 out=$2
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
name=vramd-v$version-x86_64-linux
SOURCE_DATE_EPOCH=$(git log -1 --format=%ct)
export SOURCE_DATE_EPOCH
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$out" "$stage/$name"
cp "$bin" README.md LICENSE "$stage/$name/"
git archive HEAD examples packaging | tar x -C "$stage/$name"
tar c -C "$stage" --sort=name --owner=0 --group=0 --numeric-owner --mode=go-w \
    --mtime="@$SOURCE_DATE_EPOCH" "$name" | gzip -9n >"$out/$name.tar.gz"
deb=$(VRAMD_DEB_OUT=$stage scripts/build-deb.sh "$bin")
# GitHub renames assets with a "~", which SHA256SUMS would not follow.
cp "$deb" "$out/$(basename "$deb" | tr '~' '-')"
[ ! -f sbom.json ] || cp sbom.json "$out/"
cd "$out"
sha256sum vramd* >SHA256SUMS
