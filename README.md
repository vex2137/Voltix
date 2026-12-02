# Voltix

**Version:** `1.0.0`  
**License:** MIT  
**Repository:** `vex2137/Voltix`

Voltix is a native, cross-platform hardware monitoring, diagnostics, and telemetry application built in **Rust** with a **Slint** graphical interface. It provides low-overhead real-time telemetry across **Linux**, **Windows**, and **Android**, alongside Disk & RAM benchmarks, MangoHud Studio, and privilege-separated Linux GPU tuning via `voltixd`.

## Features (`1.0.0`)

- **Real-Time Monitoring Engine**
  - Dedicated background polling thread with monotonic `Instant` timing and configurable intervals (`250 ms` – `5000 ms`, default `1000 ms`).
  - Explicit metric availability states (`Available`, `Unavailable`, `Unsupported`, `PermissionError`) — missing or restricted sensors are never masked as `0`.
  - Bounded 60-second history charts rendered natively with Slint `Path` elements, plus local JSON telemetry snapshot export.
- **CPU, Memory, Storage & Network**
  - **Linux:** `/proc/stat`, `/proc/cpuinfo`, `cpufreq`, CPU `hwmon` temperatures (`coretemp`, `k10temp`, `zenpower`, `cpu_thermal`, `soc_thermal`), `/proc/meminfo` & PSI memory pressure, deduplicated `/proc/mounts` + `statvfs`, `/proc/diskstats` I/O rates, `/proc/net/dev` throughput, and `hwmon` / `thermal_zone` / `power_supply` sensors.
  - **Windows:** Win32 `GetSystemTimes`, registry CPU metadata, `GlobalMemoryStatusEx`, `GetLogicalDrives` / `GetDiskFreeSpaceExW`, `GetIfTable2` network counters, `GetSystemPowerStatus` battery status, and ToolHelp32 process sampling & priority/termination actions.
  - **Android:** Bionic system properties, `libc::uname`, `libc::sysinfo`, `statvfs`, thermal zones, and foreground `BatteryManager`, `ActivityManager`, and `TrafficStats` integration.
- **Multi-Vendor GPU Monitoring & Privilege-Separated Linux Tuning (`voltixd`)**
  - Dynamic **NVIDIA NVML** telemetry (`nvml-wrapper`, loaded at runtime without requiring NVIDIA drivers on non-NVIDIA systems) plus **Linux DRM/hwmon** (`amdgpu`, `i915`, `xe`) and **Windows** NVML + `EnumDisplayDevicesW` fallback.
  - Privilege-separated Linux daemon (`voltixd`) communicating over `/run/voltixd.sock` with `SO_PEERCRED` peer verification and `pkexec` / `systemd` launch support (`assets/systemd/voltixd.service`): power limits, core/memory clock offsets, AMD voltage offset, NVIDIA locked max clock cap, and custom fan curves.
- **Processes, Benchmarks & MangoHud Studio**
  - Virtualized **Processes** view with search, filtering, sorting, resource bars, and process priority/termination actions (Linux & Windows).
  - **Disk & RAM Benchmarks** with writable mount detection, RAII temp-file cleanup, and Sattolo pointer-chasing RAM latency testing.
  - **MangoHud Studio** (Linux) for managing, previewing, and atomically saving MangoHud profiles and clipboard launch options.
- **UI, Themes & Localization**
  - **Modern**, **Professional**, and **Gaming** interface modes, **Dark** / **Light** / **System** themes, and **English (`en`)** & **Polish (`pl`)** localization.

## Technology Stack

- **Language:** Rust (2021 edition)
- **GUI Framework:** Slint (`1.9`, software + `winit` desktop backends, `backend-android-activity-06` on Android)
- **Build System:** Cargo + `slint-build`

## Building & Running

### Linux Desktop (`voltix` & `voltixd`)

Tested on **CachyOS / Arch Linux** (Wayland & X11) and built in CI on **Ubuntu 22.04** (`GLIBC 2.35`).

Install the Rust toolchain and native Slint/windowing dependencies (Arch / CachyOS):

```bash
sudo pacman -S --needed rust cargo base-devel pkgconf fontconfig freetype2 libxkbcommon wayland libx11 libxcursor libxrandr libxi mesa
```

Optional runtime packages:
- `nvidia-utils` (`libnvidia-ml.so.1` for NVIDIA telemetry and `voltixd` tuning)
- `hwdata` (`/usr/share/hwdata/pci.ids` for AMD/Intel PCI device names)
- `wl-clipboard` (Wayland) or `xclip` (X11) for clipboard export
- `polkit` (`pkexec`) for on-demand `voltixd` elevation

Format check, lint, tests, and release build:

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
```

Run Voltix:

```bash
./target/release/voltix
```

For `voltixd` GPU tuning on Linux, either install `voltixd` and `assets/systemd/voltixd.service` or launch it on demand via `pkexec` from the GPU Tuning panel.

### Linux Flatpak (`io.github.vex2137.Voltix`)

Flatpak packaging targets **Freedesktop 25.08** (`org.freedesktop.Platform//25.08`, `org.freedesktop.Sdk//25.08`, `org.freedesktop.Sdk.Extension.rust-stable//25.08`) and grants read-only `/sys` access plus `/run/voltixd.sock` IPC access for host `voltixd` tuning:

```bash
./packaging/flatpak/build-flatpak.sh
```

Or install the release bundle directly:

```bash
flatpak install --user Voltix-1.0.0-x86_64.flatpak
```

### Windows (`x86_64-pc-windows-msvc`)

Build and run `voltix.exe` natively on Windows:

```powershell
cargo clippy --locked --bin voltix -- -D warnings
cargo test --locked --lib
cargo build --locked --release --bin voltix
```

`voltixd` GPU tuning is Linux-only; on Windows, the GPU page displays a localized notice while monitoring remains active.

### Android ARM64 (`com.voltix.monitor`)

- **Target ABI:** `arm64-v8a` (`aarch64-linux-android`), minimum SDK **API 26** (Android 8.0), target SDK **API 35**.
- **Navigation:** Bottom bar (`Dashboard`, `CPU`, `Memory`, `Battery`, `More`) with `GPU`, `Storage`, `Network`, `System`, `Sensors`, `Permissions`, `Settings`, and `About` accessible under `More`.

Build locally (requires Android SDK 35, NDK r27, `cargo-ndk`, and Gradle 8.9):

```bash
rustup target add aarch64-linux-android
cargo ndk -t arm64-v8a -p 26 -o android/app/src/main/jniLibs build --locked --lib --profile android-apk
gradle -p android assembleDebug --no-daemon
```

Release APK builds require a persistent signing keystore via `VOLTIX_ANDROID_KEYSTORE_PATH`, `VOLTIX_ANDROID_STORE_PASSWORD`, `VOLTIX_ANDROID_KEY_ALIAS`, and `VOLTIX_ANDROID_KEY_PASSWORD` (or the CI secrets `VOLTIX_ANDROID_KEYSTORE_BASE64`, `VOLTIX_ANDROID_STORE_PASSWORD`, `VOLTIX_ANDROID_KEY_ALIAS`, and `VOLTIX_ANDROID_KEY_PASSWORD`). When signing secrets are not configured, CI produces an explicitly named `-debug.apk` for testing. See [APK size investigation and verification](docs/ANDROID-APK-SIZE.md).

## Continuous Integration & Releases

GitHub Actions (`.github/workflows/ci.yml`) runs four build jobs and publishes GitHub Releases on `v*` tags with consolidated `SHA256SUMS.txt`:

1. **`linux-build-and-appimage` (`ubuntu-22.04`):** Formatting, Clippy, tests, release build (`voltix` + `voltixd`), AppImage packaging (`Voltix-<version>-x86_64.AppImage`), and `xvfb-run` launch verification.
2. **`linux-flatpak` (`ubuntu-24.04`):** Desktop/AppStream validation, offline vendored Freedesktop `25.08` build, and single-file `.flatpak` bundle export.
3. **`windows-build-and-zip` (`windows-latest`):** Clippy, library tests, release `voltix.exe` build, and `.zip` archive packaging.
4. **`android-arm64-apk` (`ubuntu-latest`):** `cargo-ndk` Clippy and `arm64-v8a` build, Gradle `assembleRelease` (or `assembleDebug` fallback), `apksigner` / `aapt` / `llvm-nm` verification.
5. **`github-release` (`refs/tags/v*`):** Consolidates `SHA256SUMS.txt` and attaches `.AppImage`, `.flatpak`, `.zip`, and `.apk` assets.

## Additional Documentation

- [Control Center sources, API limits, and lifecycle behavior](docs/CONTROL-CENTER.md)
- [MangoHud Studio](docs/MANGOHUD.md)
- [Renderer overrides, process sources, and performance tradeoffs](docs/RENDERER-PROCESSES.md)
- [Android APK size investigation and verification](docs/ANDROID-APK-SIZE.md)

## License

Licensed under the [MIT License](LICENSE).
