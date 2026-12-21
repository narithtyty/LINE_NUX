#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
CARGO_TOML="$ROOT_DIR/Cargo.toml"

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

PKG_NAME="$(extract_pkg_field "name")"
PKG_VERSION="$(extract_pkg_field "version")"
ARCH="$(dpkg --print-architecture)"

if [[ -z "$PKG_NAME" || -z "$PKG_VERSION" ]]; then
    echo "Error: Failed to extract package name or version from $CARGO_TOML" >&2
    exit 1
fi

echo "==> Building release binary for ${PKG_NAME} ${PKG_VERSION} (${ARCH})..."
cargo build --release --manifest-path "$CARGO_TOML"

BIN_PATH="$ROOT_DIR/target/release/$PKG_NAME"
if [[ ! -f "$BIN_PATH" ]]; then
    echo "Error: Built binary not found at $BIN_PATH" >&2
    exit 1
fi

STAGE="$ROOT_DIR/target/debian/stage"
rm -rf "$STAGE"
mkdir -p "$STAGE/DEBIAN"
chmod 0755 "$STAGE" "$STAGE/DEBIAN"

echo "==> Staging package files in $STAGE..."
install -Dm755 "$BIN_PATH" "$STAGE/usr/bin/$PKG_NAME"
if command -v strip >/dev/null 2>&1; then
    strip --strip-unneeded "$STAGE/usr/bin/$PKG_NAME"
fi
install -Dm644 "$ROOT_DIR/packaging/line-nux.desktop" "$STAGE/usr/share/applications/line-nux.desktop"
install -Dm644 "$ROOT_DIR/packaging/line-nux.svg" "$STAGE/usr/share/icons/hicolor/scalable/apps/line-nux.svg"
install -Dm644 "$ROOT_DIR/packaging/line-nux.png" "$STAGE/usr/share/icons/hicolor/256x256/apps/line-nux.png"

TMP_SHLIBS_DIR="$(mktemp -d)"
cleanup() {
    rm -rf "$TMP_SHLIBS_DIR"
}
trap cleanup EXIT

SHLIB_DEPS=""
if command -v dpkg-shlibdeps >/dev/null 2>&1; then
    mkdir -p "$TMP_SHLIBS_DIR/debian"
    cat > "$TMP_SHLIBS_DIR/debian/control" <<EOF
Source: ${PKG_NAME}

Package: ${PKG_NAME}
Architecture: any
EOF
    SHLIB_OUTPUT="$(cd "$TMP_SHLIBS_DIR" && dpkg-shlibdeps -O "$STAGE/usr/bin/$PKG_NAME" 2>/dev/null || true)"
    SHLIB_DEPS="$(printf '%s\n' "$SHLIB_OUTPUT" | sed -n 's/^shlibs:Depends=//p' | head -n 1)"
fi

if [[ -z "$SHLIB_DEPS" ]]; then
    SHLIB_DEPS="libc6, libgcc-s1"
fi

INSTALLED_SIZE="$(du -sk "$STAGE/usr" | awk '{print $1}')"

cat > "$STAGE/DEBIAN/control" <<EOF
Package: ${PKG_NAME}
Version: ${PKG_VERSION}
Section: net
Priority: optional
Architecture: ${ARCH}
Installed-Size: ${INSTALLED_SIZE}
Maintainer: PKSoftTech <dev@pksofttech.local>
Depends: ${SHLIB_DEPS}
Recommends: fonts-noto-core, fonts-noto-color-emoji, xdg-desktop-portal, libnotify-bin, wl-clipboard | xclip
Description: Native Ubuntu LINE Desktop Messenger (Rust + egui)
 LINE_NUX is a lightweight native desktop LINE client for Ubuntu/Linux
 built with Rust and egui, featuring Letter Sealing E2EE, SQLite FTS5
 local search, multi-chat tabs, full-color OS emoji, screenshot crop,
 system tray, desktop notifications and Light/Dark/System themes.
EOF
chmod 0644 "$STAGE/DEBIAN/control"

cat > "$STAGE/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q /usr/share/applications || true
fi

if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor || true
fi

exit 0
EOF
chmod 0755 "$STAGE/DEBIAN/postinst"

cat > "$STAGE/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q /usr/share/applications || true
fi

if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor || true
fi

exit 0
EOF
chmod 0755 "$STAGE/DEBIAN/postrm"

OUT_DEB="$ROOT_DIR/target/debian/${PKG_NAME}_${PKG_VERSION}_${ARCH}.deb"
echo "==> Building Debian package: $OUT_DEB"
dpkg-deb --build --root-owner-group "$STAGE" "$OUT_DEB"

DEB_SIZE_HUMAN="$(du -h "$OUT_DEB" | awk '{print $1}')"
DEB_SIZE_BYTES="$(stat -c '%s' "$OUT_DEB")"
echo "==> Successfully built: $OUT_DEB ($DEB_SIZE_HUMAN / ${DEB_SIZE_BYTES} bytes)"
