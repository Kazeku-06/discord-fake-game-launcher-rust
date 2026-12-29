# Icons

This directory must contain the app icons before packaging.

Tauri v2 requires the following icon files:

- `32x32.png`
- `128x128.png`
- `128x128@2x.png`
- `icon.icns` (macOS)
- `icon.ico` (Windows)
- `icon.png` (source / Linux)

To generate all sizes from a single high-resolution source image, run:

```sh
cargo tauri icon path/to/source-icon.png
```

This command writes all required sizes into this directory automatically.

Do NOT add placeholder or fake icon files — Tauri's bundler will reject them.
