# Xmemlauncher

Native GNOME / Libadwaita desktop launcher for your local VIctory-xmem checkout, packaged as a Flatpak (`io.github.tim_van_oudheusden.Xmemlauncher` on `org.gnome.Platform//51`).

Rather than bundling Mesa, vkd3d-proton, Proton, or the Rust toolchain inside the Flatpak, Xmemlauncher delegates directly to the scripts inside your VIctory-xmem repository (`./run.sh`, `./build.sh`, `./setup.sh`, `git`, and `systemctl --user`) via `flatpak-spawn --host` while reading and editing `run.conf` safely in place.

## Install or Update

The quickest way is the one-line installer in the main README (`install.sh`), which clones the repository and runs
`./install-launcher.sh` for you. From an existing VIctory-xmem checkout (works both on a fresh clone and after
`git pull`):

```sh
./install-launcher.sh
```

- Downloads the prebuilt `xmemlauncher-x86_64.flatpak` bundle (~87 KB) from the [`xmemlauncher-latest` GitHub Release](https://github.com/lobomfz/VIctory-xmem/releases/tag/xmemlauncher-latest), verifies its SHA-256 checksum, and installs `io.github.tim_van_oudheusden.Xmemlauncher` (`stable`) for your user.
- **Only `flatpak` is required** (no `flatpak-builder` and no GNOME SDK — Flatpak automatically fetches the `org.gnome.Platform//51` runtime from Flathub if needed). If offline and `flatpak-builder` is installed, the script falls back to building from source automatically.
- Updates an older Xmemlauncher in place with `flatpak install --reinstall` (falling back to uninstall + install), keeping its settings, and removes any prior `VictoryLauncher`, legacy `master`-branch or system-wide install so there are no duplicate app-menu entries. It prints the version it updated from and to.
- Records your repository folder in `~/.config/xmemlauncher/launcher.json` (preserving/migrating any prior launcher preferences).
- **Never overwrites, creates, or alters an existing `run.conf`.**

Useful flags:

- `./install-launcher.sh --bundle /path/to/xmemlauncher-x86_64.flatpak` — install from a local `.flatpak` bundle file (offline, no `flatpak-builder`).
- `./install-launcher.sh --from-source` — build and install locally from `launcher/` via `flatpak-builder` (for local launcher development).
- `./install-launcher.sh --make-bundle [path]` — build a distributable `.flatpak` bundle and `.sha256` checksum.
- `./install-launcher.sh --repo /path/to/VIctory-xmem` — record a specific repository checkout path.
- `./install-launcher.sh --check` — verify `flatpak`, runtime, and release bundle URL without modifying anything.
- `./install-launcher.sh --build-only` — test-build from source into `${XDG_CACHE_HOME:-$HOME/.cache}/xmemlauncher-flatpak/` without installing.
- `./install-launcher.sh --uninstall` — remove the user Flatpak (leaving your repo and `run.conf` untouched).

Launch from your desktop application menu as **Xmemlauncher**, or from a terminal:

```sh
flatpak run --user io.github.tim_van_oudheusden.Xmemlauncher
```

## Features

1. **Play, Stop, Branch Switching, Version Rollback & Setup Checks (`Play & Status`)**
   - Starts the game with `./run.sh play` (with an optional **Run Stale Build** fallback if only `victory.exe` predates `HEAD` and drivers match).
   - Stops running sessions cleanly via `systemctl --user stop um-*.scope` with child termination fallback.
   - **Release Branch Switcher (`Release Branch`)**: switch directly from the home screen between `Main (Stable)`, `Test` (GitHub `test` branch), and future channels such as `Unstable` (detected automatically from `origin` once published on GitHub). Fetches safely, handles `--single-branch` clones, fast-forwards without clobbering local commits or `run.conf`, and automatically re-runs setup freshness checks afterwards.
   - **Repeatable Version Rollback (`Revert 1 Commit`)**: steps back one commit at a time (`git checkout --detach HEAD~1`) without modifying your branch, `run.conf`, saves, or caches; previews affected setup/build steps before confirming, remembers your origin branch so **Return to `<branch>`** (or **Return & Pull**) brings you right back, and refuses dirty tracked edits.
   - **Automatic Setup & Readiness Check** right on the home screen (on startup, after Refresh, Pull, Revert, or Return): verifies `GAME=`, Windows SDK & core DLLs (`d3dcompiler_47.dll` SHA-256), patched Mesa RADV (`patches/mesa.patch`, Mesa ref, `RADV_BUILD_ID` vs build options), vkd3d-proton (`patches/vkd3d.patch`, prefix DLL sync), AMD FSR 4 & Frame Generation DLL hashes, `victory.exe` freshness (`victory.source`), shader translator revisions, and GPU pipeline cache keys — with one-click **Run Needed Steps** and per-step buttons directly on the home screen.
   - Detects sessions started outside Xmemlauncher (polling `um-*.scope`), provides a one-click **Open Folder** shortcut to the saves & profile directory (`local/data/7952987A/saves/...`), and streams live output or tails `local/run/last.log`.
2. **Prepare & Build Workflow (`Prepare & Build`)**
   - Shares the same granular setup freshness checks, highlights out-of-date individual components (`mesa`, `vkd3d`, `dlls`, `prefix`) with live status pills, and runs only the minimal missing or out-of-date steps in dependency order.
   - Runs `./setup.sh`, `./setup.sh fsr4`, `./build.sh build`, `./run.sh shaders`, and `./run.sh warm` individually or in sequence with live progress output.
   - Supports running `./setup.sh` and `./build.sh` natively on the host or inside a selected `distrobox` container (for immutable distributions such as Bazzite, Silverblue, and SteamOS).
3. **Plain-English Settings Editor (`Game Settings`)**
   - Parses `run.conf.default`, `presets/*.conf`, and your existing `run.conf`.
   - Scales setting cards proportionally with the window size (small, windowed, or maximized) and keeps selected values on the right side concise and un-truncated while showing full plain-English tradeoff details inside each dropdown popover.
   - Surfaces one-click companion banners when Frame Generation needs companion settings or when running below 4K without Separate 4K HUD Plane (`3840x2160`) enabled.
   - Preserves all comments, blank lines, ordering, custom values, and unknown variables verbatim; never touches `run.conf` until you explicitly click **Save to run.conf**.
4. **Shader & Pipeline Cache Status + Safe Pruning (`Shader & Pipeline Cache`)**
   - Shows binary build freshness, translated shader counts, `known-shaders.bin` / `known-pipelines.bin` / `native-id.bin` status, and every `native-*` pipeline cache directory with `.pso` count and disk usage.
   - Always marks and protects the active pipeline cache folder from deletion, refuses pruning while the game or warming is active, and shows an explicit confirmation listing exact folders and GiB to be freed.
5. **Hardware Detection & Strictly Opt-In Tuning (`Hardware & Tuning`)**
   - Detects GPU model/architecture (AMD RDNA 2 / RDNA 3 / RDNA 4, NVIDIA, Intel), VRAM size, Resizable BAR status, CPU model/cores (including Ryzen X3D and 5800X3D detection), total system RAM, and display resolution.
   - Offers side-by-side hardware-tailored recommendations with plain-English explanations and explicit **Apply Selected** or **Decline & Keep Current** buttons (declining persists per hardware profile so it never nags or overrides your settings).
6. **Non-Destructive Update Checker (Startup + Hourly)**
   - Checks at startup and automatically once every hour (plus a manual **Check Now** button) using read-only `git ls-remote` against your remote tracking branch.
   - Never mutates your working tree or `run.conf`. When behind, offers an optional clean fast-forward pull (`git pull --ff-only`).

7. **Gamescope (`Gamescope`)**
   - Wraps `./run.sh play` as `gamescope <options> -- bash run.sh play` when switched on. Every gamescope option is a dropdown or switch (window mode, output and game resolution, refresh rate, upscaling filter and sharpness, scaling mode, HDR, adaptive sync, tearing, MangoHud, cursor grab, backend), with presets, an extra-arguments field and a live command preview. Stored in `launcher.json` under `gamescope`; shader translation and warming never use it.
8. **Crash & Diagnostic Report (`Play & Status`, red card)**
   - Collects the last session's logs, `run.conf`, readiness, hardware, `vulkaninfo --summary`, kernel GPU messages, recent core dumps, git state and versions into `local/diagnostics/xmem-diagnostic-<UTC>.txt`, with the home folder and user name replaced. Lines that look like errors are listed at the top.
   - **Report on GitHub** opens a prefilled issue on `lobomfz/VIctory-xmem` and shows the file to attach; the dialog also points to a private message to the maintainers on Fluxer.
9. **Install Everything From the Launcher**
   - **Download VIctory xmem…** clones the repository when no checkout is configured.
   - **Missing Programs** (Prepare & Build) reads setup's `install first:` lines and installs the packages with dnf, apt or pacman through `pkexec`, or inside the selected distrobox with its passwordless `sudo`. The program-to-package table is best-effort per distribution.
   - **Create a Build Container** makes a Fedora `development` distrobox and switches builds into it.
   - **Launcher updates**: when the checkout's launcher version is newer than the running one, a banner offers to run `./install-launcher.sh`.

## Flatpak Permissions

Because Xmemlauncher executes your local repository's build and run scripts on the host rather than bundling the graphics/build stack, its Flatpak manifest requests:

- `--talk-name=org.freedesktop.Flatpak` — runs `./run.sh`, `./build.sh`, `./setup.sh`, `git`, `systemctl --user`, `distrobox`, `gamescope`, `pkexec`, `journalctl`, `coredumpctl`, `vulkaninfo`, and `lspci` on the host via `flatpak-spawn --host` (always using argument lists, never `--watch-bus`).
- `--filesystem=host` — reads/edits `run.conf`, inspects `local/cache/` and `target/`, reads Linux `/sys/class/drm` and `/proc`, and stores launcher-only preferences in `~/.config/xmemlauncher/launcher.json`.
- `--share=network`, `--socket=wayland`, `--socket=fallback-x11`, `--share=ipc`, `--device=dri` — standard desktop UI and `git ls-remote` update check.

## Running Unit Tests

All core logic lives in `launcher/victory_launcher/core/` with zero GTK dependencies and runs headlessly with the Python standard library:

```sh
PYTHONPATH=launcher python3 -m unittest discover -s launcher/tests -v
```
