#!/usr/bin/env bash
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# Unchecked, since the host's tests read the weights this run replaces.
host=$(nix-build "$here/../default.nix" -A unchecked --no-out-link)
nix-shell -p mbrola sox --run "'$host/bin/voice-vr' visemes \"\$(dirname \"\$(dirname \"\$(command -v mbrola)\")\")/share/mbrola/voices\" '$work' '$here/weights.bin' '$here/scripted'"
