# Startup rendering and fallback recovery

YAAS configures Flutter's graphics backend in the native desktop runner before starting the engine, logs graphics diagnostics to `logs/engine.log`, and watches for startup rendering hangs or context creation failures.

## Selecting a renderer

Renderer flags are consumed by the native runner and stripped before forwarding remaining arguments (such as `--portable`) to Dart and Rust. If multiple renderer flags are passed, the last valid flag wins.

### Command-line flags

- `--impeller`: use Impeller.
- `--skia` or `--disable-impeller`: disable Impeller and use Skia.
- `--software`: use CPU software rendering on Linux, Skia with the low-power GPU preference on Windows, or Skia (Metal) on macOS.
- `--renderer=<mode>`: select a mode explicitly by token.

Accepted mode tokens (case-insensitive):

- Impeller: `impeller`, `default`
- Skia: `skia`, `opengl-skia` (`opengl-skia` on Linux and Windows)
- Software / low-power: `software`, `sw`, `cpu`, `low-power` (on macOS, `software`, `sw`, and `cpu` map to `skia`)

### Environment variables

- `YAAS_RENDERER=<mode>`: selects a renderer using the same mode tokens as `--renderer=<mode>`.
- `FLUTTER_LINUX_RENDERER=software` (Linux only): selects `software` mode when no CLI flag or `YAAS_RENDERER` override is present, and disables Impeller alongside it so Flutter Linux uses a Skia software canvas safely.
- `YAAS_SKIP_STARTUP_GUARD=1`: disables the startup watchdog and Linux GLib fatal log interceptor. The startup guard is also automatically disabled when a debugger is attached.

### Persistent configuration (`renderer.txt`)

To persist a renderer choice without launch flags (including across self-updates), place a `renderer.txt` file whose first line contains a mode token (`impeller`, `skia`, or `software`) in either location:

1. Next to the application launcher:
   - Linux: directory containing the `.AppImage` (when `$APPIMAGE` is set) or the `yaas` executable
   - Windows: directory containing `yaas.exe`
   - macOS: parent directory containing `YAAS.app`
2. Inside the app data directory (`_portable_data/renderer.txt` in `--portable` mode on Linux and Windows, or the default OS data directory).

### Resolution precedence

1. CLI flag (`--impeller`, `--skia`, `--disable-impeller`, `--software`, `--renderer=<mode>`)
2. `YAAS_RENDERER` environment variable
3. `FLUTTER_LINUX_RENDERER=software` (Linux only)
4. `renderer.txt` next to the executable / AppImage / `YAAS.app`
5. `renderer.txt` in the app data directory
6. Platform default (`impeller`, except legacy Macs below)

## Platform backends and fallback chains

| Mode | Linux | Windows | macOS |
| --- | --- | --- | --- |
| `impeller` | Impeller (OpenGL) | Impeller (ANGLE/D3D11) | Impeller (Metal) |
| `skia` | Skia (OpenGL) | Skia (D3D11 / auto WARP fallback) | Skia (Metal) |
| `software` | Software (CPU) | Skia (Low-power GPU) | Mapped to Skia (Metal) |

Platform-specific behavior:

- **Linux**: falls back `impeller` → `skia` → `software`. In `impeller` and `skia` modes `FLUTTER_LINUX_RENDERER` is unset; in `software` mode `FLUTTER_LINUX_RENDERER=software` is set and Impeller is disabled.
- **Windows**: falls back `impeller` → `skia` → `software`. The `skia` → `software` (`LowPowerPreference`) fallback step is offered in the recovery dialog only when DXGI reports more than one hardware graphics adapter (for example, hybrid iGPU + dGPU systems), though `--software` or `renderer.txt` can select it on any machine. The Win32 window remains hidden until the first frame is presented.
- **macOS**: falls back `impeller` → `skia`. On macOS 12 (Monterey) and older, or when the Metal device does not support the `mac2` or `apple2` GPU family, YAAS defaults to `skia` (`auto-legacy-mac`) to avoid Metal shader compiler hangs and unsupported feature requirements. Impeller is disabled dynamically via a `FlutterDartProject` subclass so `Info.plist` and bundle code signatures are never modified. Metal hardware acceleration is still required for both modes.

## Startup guard and recovery dialog

Unless `YAAS_SKIP_STARTUP_GUARD=1` is set or a debugger is attached, YAAS monitors startup until the first frame is rasterized:

- **First-frame watchdog**: triggers if no frame is presented within 15 seconds (`FlView` `first-frame` signal on Linux, `SetNextFrameCallback` on Windows, and `yaas/startup` `firstFrameRendered` method channel callback after `waitUntilFirstFrameRasterized` on macOS).
- **Immediate / fast-fail checks**:
  - Linux intercepts fatal GLib startup messages (`Failed to create OpenGL context`, `Failed to realize OpenGL context`, `Failed to create EGL context`, `Failed to setup compositor shaders`, `Failed to start Flutter engine`) and presents the error dialog after 300 ms without waiting for the full timeout.
  - macOS verifies that a Metal device exists and can create a command queue before launching the engine.
  - Windows handles `FlutterWindow::Create` failures immediately.

When a failure occurs, YAAS displays a native dialog offering to:

1. **Switch to the next fallback renderer and restart** (when a fallback mode remains): writes the fallback mode to `renderer.txt` (updating an existing launcher-adjacent `renderer.txt` in place if writable, otherwise writing `<app_data_dir>/renderer.txt`) and relaunches with `--renderer=<fallback>` plus any forwarded user arguments.
2. **Open Error Log**: opens `engine.log` in the system text editor (`Notepad` on Windows, TextEdit / default viewer on macOS, default URI handler / `xdg-open` on Linux).
3. **Quit**.

## Engine log (`logs/engine.log`)

On every launch, YAAS initializes `<app_data_dir>/logs/engine.log` (falling back to `<temp>/yaas-engine.log` if the data directory cannot be opened), truncating the previous session's file and recording:

- UTC timestamp, active renderer, and configuration source (`cli`, `YAAS_RENDERER`, `FLUTTER_LINUX_RENDERER`, path to `renderer.txt`, `auto-legacy-mac`, or `default`)
- Platform display/GPU details:
  - Windows: enumerated DXGI adapters with vendor/device IDs, dedicated VRAM, and flags
  - macOS: OS version and Metal devices (`unified`, `lowPower`, `mac2`, `apple2`)
  - Linux: `XDG_SESSION_TYPE`, `XDG_CURRENT_DESKTOP`, `WAYLAND_DISPLAY`, and `DISPLAY`

When YAAS is launched from a desktop shell without an attached terminal or pipe (for example, GUI stderr pointing to `/dev/null`, `journald`/`launchd` sockets, or an invalid Win32 standard handle), `stderr` is redirected into `engine.log`. On Windows the file handle is opened non-inheritable so helper daemons such as `adb.exe` do not keep `engine.log` locked across restarts. Early Dart/Flutter uncaught errors and pre-`runApp` plugin initialization errors are also written to `stderr` until the first frame completes.
