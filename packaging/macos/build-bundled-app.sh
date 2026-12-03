#!/bin/bash
# Builds Stream Tube.app and puts libmpv (plus the libraries it needs) inside the
# bundle, so the app does not depend on Homebrew's mpv at runtime.
#
# Kept separate from build-app.sh on purpose: that script comes from upstream and
# changes with it, this wrapper is fork-only.
set -euo pipefail

cd "$(dirname "$0")/../.."

app=$(bash packaging/macos/build-app.sh "$@")
python3 packaging/macos/bundle-mpv.py "$app" >&2

# the bundle changed after build-app.sh signed it, so sign it again
codesign --force --sign - "$app" >&2
codesign --verify --strict "$app"
printf '%s\n' "$app"
