#!/usr/bin/env bash
set -euo pipefail

# Build a native Intel (x86_64) macOS 14+ LINE_NUX.app bundle.
# Run this script on a Mac with Xcode Command Line Tools + Rust installed.

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
CARGO_TOML="$ROOT_DIR/Cargo.toml"
APP_NAME="LINE_NUX"
TARGET="${MACOS_TARGET:-x86_64-apple-darwin}"

extract_pkg_field() {
    local field="$1"
    awk -v key="$field" '
        /^\[package\]/ { in_pkg = 1; next }
        /^\[/ { in_pkg = 0 }
        in_pkg && $0 ~ "^[[:space:]]*" key "[[:space:]]*=" {
            sub(/^[^=]*=[[:space:]]*"/, "", $0)
            sub(/".*$/, "", $0)
            print $0
            exit
        }
    ' "$CARGO_TOML"
}

if [[ "$(uname -s)" != "Darwin" ]]; then
    echo "Error: macOS .app bundles must be built on macOS (this script is intended for your Intel Mac)." >&2
    exit 1
fi

if ! command -v cargo >/dev/null 2>&1; then
    echo "Error: Rust/Cargo not found. Install Rust from https://rustup.rs and Xcode Command Line Tools first." >&2
    exit 1
fi

VERSION="$(extract_pkg_field "version")"
if [[ -z "$VERSION" ]]; then
    echo "Error: Failed to read package version from $CARGO_TOML" >&2
    exit 1
fi

if command -v rustup >/dev/null 2>&1; then
    if ! rustup target list --installed | grep -qx "$TARGET"; then
        echo "==> Installing Rust target $TARGET..."
        rustup target add "$TARGET"
    fi
fi

echo "==> Building LINE_NUX $VERSION for $TARGET (macOS 14+ Intel)..."
cargo build --release --target "$TARGET" --manifest-path "$CARGO_TOML"

BIN_PATH="$ROOT_DIR/target/$TARGET/release/line-nux"
if [[ ! -f "$BIN_PATH" ]]; then
    echo "Error: Built binary not found at $BIN_PATH" >&2
    exit 1
fi

BUNDLE="$ROOT_DIR/target/macos/${APP_NAME}.app"
CONTENTS="$BUNDLE/Contents"
rm -rf "$BUNDLE"
mkdir -p "$CONTENTS/MacOS" "$CONTENTS/Resources"

echo "==> Creating app bundle at $BUNDLE..."
install -m 755 "$BIN_PATH" "$CONTENTS/MacOS/line-nux"

sed "s/__VERSION__/${VERSION}/g" \
    "$ROOT_DIR/packaging/macos/Info.plist" > "$CONTENTS/Info.plist"
printf 'APPL????' > "$CONTENTS/PkgInfo"

# Compile the Swift UserNotifications bridge so clicking a notification activates
# LINE_NUX and opens the corresponding chat. Falls back to osascript if unavailable.
NOTIFY_SWIFT="$ROOT_DIR/packaging/macos/notify_bridge.swift"
if [[ -f "$NOTIFY_SWIFT" ]] && command -v swiftc >/dev/null 2>&1; then
    echo "==> Compiling macOS notification bridge..."
    mkdir -p "$CONTENTS/Frameworks"
    if [[ "$TARGET" == arm64* ]]; then
        SWIFT_TARGET="arm64-apple-macosx14.0"
    else
        SWIFT_TARGET="x86_64-apple-macosx14.0"
    fi
    if swiftc -emit-library -O -module-name LineNuxNotify -target "$SWIFT_TARGET" \
        "$NOTIFY_SWIFT" -framework UserNotifications -framework AppKit \
        -o "$CONTENTS/Frameworks/libline_nux_notify.dylib"; then
        echo "==> Created notification bridge"
    else
        echo "Warning: failed to compile notification bridge; clickable notifications disabled" >&2
        rm -rf "$CONTENTS/Frameworks"
    fi
fi

# Generate AppIcon.icns from the existing PNG icon when macOS icon tools are present.
ICON_SRC="$ROOT_DIR/packaging/line-nux.png"
if [[ -f "$ICON_SRC" ]] && command -v sips >/dev/null 2>&1 && command -v iconutil >/dev/null 2>&1; then
    ICONSET_DIR="$(mktemp -d)/AppIcon.iconset"
    mkdir -p "$ICONSET_DIR"
    for size in 16 32 128 256 512; do
        sips -z "$size" "$size" "$ICON_SRC" --out "$ICONSET_DIR/icon_${size}x${size}.png" >/dev/null 2>&1 || true
        sips -z "$((size * 2))" "$((size * 2))" "$ICON_SRC" \
            --out "$ICONSET_DIR/icon_${size}x${size}@2x.png" >/dev/null 2>&1 || true
    done
    if iconutil -c icns "$ICONSET_DIR" -o "$CONTENTS/Resources/AppIcon.icns" >/dev/null 2>&1; then
        echo "==> Created AppIcon.icns"
    else
        rm -f "$CONTENTS/Resources/AppIcon.icns"
    fi
    rm -rf "$(dirname "$ICONSET_DIR")"
fi

# Ad-hoc sign so macOS can launch the locally built app without signing identities.
if command -v codesign >/dev/null 2>&1; then
    if [[ -f "$CONTENTS/Frameworks/libline_nux_notify.dylib" ]]; then
        codesign --force --sign - "$CONTENTS/Frameworks/libline_nux_notify.dylib" >/dev/null 2>&1 || true
    fi
    codesign --force --deep --sign - "$BUNDLE" >/dev/null 2>&1 || true
fi

echo
echo "==> Successfully built: $BUNDLE"
echo "    Architecture: $TARGET (Intel x86_64)"
echo "    Minimum macOS: 14.0 (Sonoma)"
echo
echo "Run it with:"
echo "    open \"$BUNDLE\""
echo "or launch LINE_NUX from Finder / Applications."
echo
echo "Tip: first launch may ask for Notification and Screen Recording permissions."
echo "     If copied from another Mac/internet, run:"
echo "     xattr -dr com.apple.quarantine \"$BUNDLE\""
