#!/usr/bin/env bash
# Build and install Tododay as a Flatpak from this working tree.
#
#   ./build_flatpak.sh            build + install for the current user
#   ./build_flatpak.sh --bundle   also write tododay.flatpak (to copy onto a phone)
#
# Needs: flatpak, flatpak-builder, and the GNOME 51 SDK:
#   flatpak install --user flathub org.gnome.Sdk//51 org.gnome.Platform//51 \
#     org.freedesktop.Sdk.Extension.rust-stable//26.08
# After changing Cargo.lock, regenerate the vendored crate list:
#   python3 flatpak-cargo-generator.py Cargo.lock -o generated-sources.json
# (from https://github.com/flatpak/flatpak-builder-tools/tree/master/cargo)
set -euo pipefail
cd "$(dirname "$(readlink -f "$0")")"

APP_ID="io.github.woidboy.Tododay"
flatpak-builder --user --install --force-clean --repo=repo build-dir "$APP_ID.yml"

if [[ "${1:-}" == "--bundle" ]]; then
    flatpak build-bundle repo tododay.flatpak "$APP_ID"
    echo "Wrote tododay.flatpak — install on the phone with: flatpak install --user tododay.flatpak"
fi
