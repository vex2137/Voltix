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

echo "==> Checking Freedesktop 25.08 runtime/SDK and Rust extension..."
if ! flatpak info org.freedesktop.Sdk.Extension.rust-stable//25.08 >/dev/null 2>&1; then
    echo "Installing org.freedesktop.{Platform,Sdk,Sdk.Extension.rust-stable}//25.08 from Flathub..."
    flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
    flatpak install --user -y flathub \
        org.freedesktop.Platform//25.08 \
        org.freedesktop.Sdk//25.08 \
        org.freedesktop.Sdk.Extension.rust-stable//25.08
fi

echo "==> Vendoring Cargo crates for offline Flatpak build..."
cargo vendor --locked vendor > "$ROOT_DIR/.flatpak-cargo-config.toml"

echo "==> Building Flatpak for io.github.vex2137.Voltix (${VERSION})..."
flatpak-builder \
    --user \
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
