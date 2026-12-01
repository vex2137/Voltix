#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT_DIR"

VERSION="$(awk -F '"' '/^version = / { print $2; exit }' Cargo.toml)"
BUNDLE_NAME="Voltix-${VERSION}-x86_64.flatpak"

cleanup() {
    rm -rf "$ROOT_DIR/vendor" "$ROOT_DIR/.flatpak-cargo-config.toml"
}
trap cleanup EXIT

echo "==> Vendoring Cargo crates for offline Flatpak build..."
cargo vendor --locked vendor > "$ROOT_DIR/.flatpak-cargo-config.toml"

echo "==> Building Flatpak for io.github.vex2137.Voltix (${VERSION})..."
flatpak-builder \
    --force-clean \
    --repo=flatpak-repo \
    flatpak-build \
    packaging/flatpak/io.github.vex2137.Voltix.yml

echo "==> Exporting single-file Flatpak bundle: ${BUNDLE_NAME}"
flatpak build-bundle \
    flatpak-repo \
    "$BUNDLE_NAME" \
    io.github.vex2137.Voltix \
    --runtime-repo=https://flathub.org/repo/flathub.flatpakrepo

ls -lh "$BUNDLE_NAME"
