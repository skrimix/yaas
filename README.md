# YAAS

YAAS is a cross-platform desktop application for sideloading applications and managing Meta Quest headsets. Built with a Material Design 3 UI (Flutter) and a Rust core.

## Downloads

[Windows](https://github.com/skrimix/yaas/releases/download/nightly/YAAS-windows-x64.zip) | [Linux](https://github.com/skrimix/yaas/releases/download/nightly/YAAS-linux-x86_64.AppImage) | [MacOS](https://github.com/skrimix/yaas/releases/download/nightly/YAAS-macos.zip)

## Screenshots

![](./screenshots/1_home.png)
![](./screenshots/2_app_management.png)
![](./screenshots/3_download_apps.png)
![](./screenshots/4_app_details.png)
![](./screenshots/5_tasks_list.png)
![](./screenshots/6_downloads_list.png)


## Portable Mode

On Linux and Windows, you can enable portable mode:

```bash
./yaas --portable
```

In portable mode, application data is stored alongside the app in `_portable_data`.


## Data Storage

YAAS uses the following data directories by default:

- macOS: `~/Library/Application Support/io.github.skrimix.yaas`
- Linux: `$XDG_DATA_HOME/YAAS` or `$HOME/.local/share/YAAS`
- Windows: `%APPDATA%\YAAS`

## Rendering & Troubleshooting

YAAS uses Flutter's Impeller renderer by default (automatically falling back to Skia on older Macs) and includes a startup watchdog that offers to switch renderers if graphics initialization fails.

You can also override the renderer manually via CLI flags, environment variables, or a `renderer.txt` file:

- Flags: `--impeller`, `--skia` (`--disable-impeller`), `--software`, or `--renderer=<impeller|skia|software>`
- Environment: `YAAS_RENDERER=<impeller|skia|software>` (plus `FLUTTER_LINUX_RENDERER=software` on Linux), `YAAS_SKIP_STARTUP_GUARD=1` to disable first-frame watchdog
- Persistent file: place `renderer.txt` containing `impeller`, `skia`, or `software` next to the executable / `.AppImage` / `YAAS.app` or inside the data directory
- Startup diagnostics and GUI `stderr` output are written to `logs/engine.log` inside the data directory

See [`docs/rendering.md`](docs/rendering.md) for platform backends, fallback chains, and precedence details.

## License

This project is licensed under the MIT License. See `LICENSE` for details.

The screenshots use [Breeze icons](https://develop.kde.org/frameworks/breeze-icons/)
for window controls. The icons are copyright KDE and licensed under the GNU LGPL
version 3 or later.
