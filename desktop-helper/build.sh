#!/bin/sh
# Builds and signs "Meshtop Desktop.app", the helper `meshtop desktop stream` talks to.
#   desktop-helper/build.sh [output directory, default desktop-helper/dist]
#
# macOS remembers the Screen Recording and Accessibility switches by the app's code signature. An
# ad hoc signature changes with every build and the switches turn off again, so the app is signed
# with one certificate for every build: MESHTOP_SIGN_IDENTITY (an identity codesign can already
# find), or the cert.p12 and p12-password in MESHTOP_SIGNING_DIR.
#
# Entitlements come from entitlements.plist. Apple's com.apple.developer.persistent-content-capture
# (it ends the recording prompt macOS repeats every 30 days) is a restricted one: macOS refuses to
# start the app unless it is signed with a Developer ID identity and carries the provisioning
# profile that grants it, given here as MESHTOP_PROVISION_PROFILE.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
out=${1:-$here/dist}
app="$out/Meshtop Desktop.app"
version=$(sed -nE 's/^version = "([^"]+)"/\1/p' "$here/../Cargo.toml" | head -n 1)

cd "$here"
swift build -c release --arch arm64 --arch x86_64
products=$(swift build -c release --arch arm64 --arch x86_64 --show-bin-path)
# Updated in place: a bundle that is removed and put back loses its row in System Settings.
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
# Renamed into place, so a helper that is running keeps the file it was started from.
cp "$products/MeshtopDesktop" "$app/Contents/MacOS/MeshtopDesktop.new"
mv -f "$app/Contents/MacOS/MeshtopDesktop.new" "$app/Contents/MacOS/MeshtopDesktop"
sed "s/@VERSION@/$version/g" Info.plist > "$app/Contents/Info.plist"

iconset=$(mktemp -d)/AppIcon.iconset
mkdir -p "$iconset"
swift "$here/icon.swift" "$iconset/icon_512x512@2x.png"
for size in 16 32 128 256 512; do
  sips -z $size $size "$iconset/icon_512x512@2x.png" --out "$iconset/icon_${size}x${size}.png" >/dev/null
  sips -z $((size * 2)) $((size * 2)) "$iconset/icon_512x512@2x.png" --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/AppIcon.icns"

identity=${MESHTOP_SIGN_IDENTITY:-}
signing=${MESHTOP_SIGNING_DIR:-$HOME/.claude/secrets/canarycode-signing}
if [ -z "$identity" ] && [ -f "$signing/cert.p12" ]; then
  work=$(mktemp -d)
  keychain="$work/signing.keychain-db"
  # Other builds add and remove their own keychains at the same time, so this edits the current
  # search list instead of restoring a snapshot that would drop theirs.
  other_keychains() {
    security list-keychains -d user | sed -e 's/^ *"//' -e 's/"$//' | grep -vxF "$keychain" | tr '\n' ' '
  }
  cleanup() {
    # shellcheck disable=SC2046
    security list-keychains -d user -s $(other_keychains)
    security delete-keychain "$keychain" 2>/dev/null || true
  }
  trap cleanup EXIT
  trap 'exit 1' INT TERM HUP
  keychain_password=$(openssl rand -hex 16)
  security create-keychain -p "$keychain_password" "$keychain"
  security set-keychain-settings -lut 3600 "$keychain"
  security unlock-keychain -p "$keychain_password" "$keychain"
  security import "$signing/cert.p12" -k "$keychain" -P "$(cat "$signing/p12-password")" -T /usr/bin/codesign >/dev/null
  security set-key-partition-list -S apple-tool:,apple: -s -k "$keychain_password" "$keychain" >/dev/null
  # shellcheck disable=SC2046
  security list-keychains -d user -s "$keychain" $(other_keychains)
  # Not `-v`: macOS lists a self-signed certificate as untrusted, and codesign still uses it.
  identity=$(security find-identity -p codesigning "$keychain" | sed -nE 's/^ *1\) ([0-9A-F]{40}) .*/\1/p' | head -n 1)
  [ -n "$identity" ] || { echo "No code signing identity in $signing/cert.p12." >&2; exit 1; }
fi

if [ -n "${MESHTOP_PROVISION_PROFILE:-}" ]; then
  cp "$MESHTOP_PROVISION_PROFILE" "$app/Contents/embedded.provisionprofile"
fi
if [ -z "$identity" ]; then
  echo "No signing identity: signing ad hoc. The privacy switches will turn off at the next build." >&2
  identity=-
fi
# The hardened runtime keeps other programs of this account from loading code into the app (a
# DYLD_INSERT_LIBRARIES launch) and recording the screen under its switches.
codesign --force --options runtime --sign "$identity" --identifier dev.formalsnake.meshtop.desktop \
  --entitlements "$here/entitlements.plist" "$app"
codesign --verify --strict "$app"
codesign -d --verbose "$app" 2>&1 | grep -q 'flags=.*runtime' || { echo "The app is not signed with the hardened runtime." >&2; exit 1; }
codesign -d -r- "$app" 2>&1 | sed -n 's/^designated => /requirement: /p'
echo "$app"
