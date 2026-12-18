# LINE_NUX — Intel macOS 14 Build

This port keeps the existing Linux build untouched and adds native macOS equivalents:

| Feature | Linux | macOS |
| --- | --- | --- |
| Display/UI | X11 / Wayland | Native macOS (Cocoa/Winit) |
| Open file / URL | `xdg-open` | `open` |
| Desktop notification | XDG portal / `notify-send` | `osascript` Notification Center |
| Screenshot (`Ctrl+Shift+S`) | XDG portal / GNOME tools | `screencapture -i -x` |
| Clipboard image paste (`Ctrl+V`) | `wl-paste` / `xclip` | AppleScript + optional `pngpaste` |
| Notification sound | `pw-play` / `paplay` / `aplay` | `afplay` |
| Thai font / dark mode | Noto / gsettings | Thonburi / Ayuthaya / Saya + macOS defaults |
| Storage paths | XDG directories | `~/Library/Application Support`, `~/Library/Caches`, `~/Library/Preferences` |

## Requirements on the Intel Mac

1. macOS 14 Sonoma (Intel x86_64).
2. Xcode Command Line Tools:
   ```bash
   xcode-select --install
   ```
3. Rust toolchain:
   ```bash
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   source "$HOME/.cargo/env"
   ```
4. Optional: `pngpaste` for clipboard image paste fallback:
   ```bash
   brew install pngpaste
   ```

## Build the `.app`

From the repository root on the Mac:

```bash
chmod +x packaging/build-macos.sh
./packaging/build-macos.sh
```

The script builds `x86_64-apple-darwin` and creates:

```text
target/macos/LINE_NUX.app
```

Run it:

```bash
open target/macos/LINE_NUX.app
```

Or copy `LINE_NUX.app` to `/Applications`.

## Notes

- First launch may prompt for **Notifications** and **Screen Recording** permission
  (needed for `screencapture`).
- This macOS build was cross-prepared on Linux but must be compiled and tested
  on macOS because Apple frameworks/SDK are required for linking.
- Offline demo mode is still available from Terminal inside the bundle:
  ```bash
  target/macos/LINE_NUX.app/Contents/MacOS/line-nux --mock
  ```
