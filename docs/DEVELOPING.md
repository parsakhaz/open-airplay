# Developing open-airplay

How the pieces fit, how to run each one, how to build the installer, and how to run the tests. The project overview is in the [README](../README.md).

## How it fits together

```
iPhone / Mac ──AirPlay──▶ uxplay.exe (UxPlay 1.74 fork, built-in mDNS, no Bonjour)
                              │ stdout lines (patched: unbuffered + machine-readable PIN)
                              ▼
                     Tauri 2 shell (Rust core + web UI, tray)
                              │ JSON lines over stdin/stdout
                              ▼
                     sender/oap_sender.py (pyatv) ──AirPlay/RAOP──▶ Apple TV / HomePod
```

- `engine/` builds the pinned UxPlay fork (`engine/UXPLAY_PIN`, patches in `engine/patches/`).
- `src-tauri/src/engine.rs`: settings → UxPlay flags, UxPlay output → events (the engine seam).
- `src-tauri/src/supervisor.rs`: runs the engine without a console window, restarts it if it exits.
- `src-tauri/src/sender.rs` + `sender/oap_sender.py`: the pyatv cast sidecar. Each command runs as its own task (a long cast never blocks a scan or another device), `stop` ends a device's cast, every request has a time limit, and failures come back as plain sentences with a `code`. The protocol is described at the top of `oap_sender.py`.
- `design/`: the design system shared with open-airdrop-windows (see below).

## Run it (Windows, development)

Prerequisites: [MSYS2](https://www.msys2.org) at `C:\msys64`, Rust (rustup, MSVC toolchain), Node 24.22.1 LTS, Python 3.10+.

```powershell
# 1. Build the receiver engine (installs MSYS2 packages: gcc, cmake, GStreamer, libplist)
C:\msys64\usr\bin\bash.exe -lc "/c/path/to/open-airplay/engine/build-engine.sh"

# 2. Sender sidecar. The build needs the frozen helper's folder to exist; in development the app runs
#    the Python script, so an empty folder is enough (npm run build-sender fills it for the installer).
python -I -S -m venv sender\.venv
sender\.venv\Scripts\python -I -m pip install --no-deps -r sender\requirements-bootstrap.txt
sender\.venv\Scripts\python -m pip install -r sender\requirements.txt
New-Item -ItemType Directory -Force sender\dist\oap-sender | Out-Null

# 3. Mirror sender (for Mirror screen; needs Go 1.27.3+ and an FFmpeg with ddagrab on PATH)
go build -o bin\open-airplay-sender.exe ./cmd/open-airplay

# 4. App
npm install
npm run dev
```

The sender bootstrap installs hash-verified pip 26.2.2 before downloading other dependencies;
`requirements.txt` pins certifi 2026.10.19 for both development and the frozen sidecar. These are
the [Python incident guidance](https://discuss.python.org/t/information-for-python-users-regarding-emudhra-emsign-ca-certificate-security-incident/109576)
baselines. Rebuild and distribute the sidecar to update installed apps; changing these files does
not update an existing installer or environment.

The sender explicitly supplies a certifi-backed TLS session to pyatv for connections and pairing,
so frozen builds use the same patched CA bundle. With standard Python SSL (no startup-hook overrides),
host-only HTTPS roots are not included; the loopback TLS regressions isolate that boundary.
An installed OS-trust startup hook can additionally apply the host's native verification policy.

A manual launch opens the tray panel and restores the receiving switch as you left it (on the first time). On the iPhone: Control Center → Screen Mirroring → pick the PC's name.
The first launch shows a Windows Firewall prompt for `uxplay.exe`; allow it, or iPhones cannot connect.
On a network set to **Public**, Windows allows the app only if you tick Public in that prompt.

Start at login is on by default. Sign-in launches pass `--autostart`: the app stays in the tray, opens no window and leaves receiving off until you flip the switch. Dev builds never touch the Run entry (it has the same name as the installed app's) unless `OAP_DEV_AUTOSTART=1` is set; to try a boot launch in development, run `npm run tauri dev -- -- --autostart`.

Engine output is logged to `%LOCALAPPDATA%\org.openairplay.app\logs\engine.log`; the cast sidecar's log goes to `sender.log` in the same folder. Each app start moves the previous run's log to `engine.1.log`, and the log also rotates when it reaches 5 MB. Three older files are kept, from `engine.1.log` (newest) to `engine.3.log`. The app runs the engine without UxPlay's `-d`, so the log has no debug output. For that, turn receiving off and run the engine yourself, for example `engine\dist\uxplay.exe -n test-receiver -nh -d` (with `C:\msys64\ucrt64\bin` on `PATH`).

The mirror sender logs to `mirror.log` in the same folder.

Overrides: `OAP_MIRROR_SENDER` (path to the Go mirror sender), `OAP_ENGINE` (path to uxplay.exe), `OAP_MSYS2_ROOT` (default `C:\msys64`), `OAP_PYTHON` (sender interpreter), `OAP_SENDER` (path to a frozen `oap-sender.exe`, used instead of Python and the script; a `.py` path runs under Python, for example `sender/tests/fake_sender.py`, a stand-in with three made-up devices for driving the cast page without hardware).

## Design system

`design/` is the shared look for open-airplay and open-airdrop-windows. It has a neutral, macOS-like style with one blue accent, light and dark themes, and reduced-motion support.

- `design/tokens.css` holds the variables only, all prefixed `--oai-`: colours, type, spacing, radii, shadows, blur materials and motion timings. Light and dark follow `prefers-color-scheme`. You can force a theme with `<html data-theme="light|dark">`.
- `design/components.css` holds the building blocks, as classes prefixed `oai-`:
  - the tray popover: `.oai-popover`, `.oai-popover-head` (`.is-sub` for a sub-page: `.oai-icon-btn` back, `.oai-dico`, `.oai-tt`/`.oai-t`/`.oai-s`), `.oai-list-row`
  - device pages: `.oai-tiles`/`.oai-tile`, `.oai-live`/`.oai-media`, `.oai-linkbtn`, `.oai-field`, `.oai-disclose`, `.oai-group-row`, `.oai-sel` (also around a native `<select>`)
  - controls: `.oai-btn`, `.oai-switch`, `.oai-segmented`, `.oai-input`, grouped settings lists (`.oai-group`, `.oai-row`)
  - feedback: `.oai-card`, `.oai-spinner`, `.oai-banner`
- `design/icon.svg` is the app icon. Regenerate the bundle icons with `npx tauri icon design/icon.svg -o src-tauri/icons`, then delete the mobile and Store variants.

To use it in another app, such as open-airdrop-windows:
1. Copy `design/` in, or reference it as a git subtree.
2. Copy both stylesheets into the web root at build time. This repo does that with `npm run sync-tokens`, which `npm run dev` and `beforeBuildCommand` already run. Keep the copies gitignored.
3. Load them before your own styles: `tokens.css`, then `components.css`, then `app.css`.
4. Use only `--oai-*` variables in app styles, so both apps keep the same look and both themes keep working.

The app has one window built from these pieces: the **tray panel**. It opens above the tray icon, sizes itself to its content, and closes when you click somewhere else, like Windows quick settings. The app's own windows (the mirror video, the UAC prompt, a settings page it opened) don't close it. Esc goes back from a sub-page, then closes it. The mirrored video plays in the engine's own window.

How it stays responsive: the shell publishes `receiver-status` only when the snapshot changes (never for engine log lines), and each snapshot carries a rising `seq` so the UI keeps the newest. The UI renders by region (`ui/app.js`, `patch()`) and only touches a region whose markup changed; inputs are static markup, so typing and clicks survive updates.

### Driving the panel without an iPhone

`src-tauri/examples/fake_engine.rs` stands in for `uxplay.exe`. It prints the lines the shell parses, can storm log lines, and answers `disconnect` on stdin. Its doc comment lists the commands; you send them by appending lines to a control file.

```powershell
cargo build --manifest-path src-tauri/Cargo.toml --example fake_engine
$env:OAP_ENGINE = "$PWD\src-tauri\target\debug\examples\fake_engine.exe"
$env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS = "--remote-debugging-port=9222"   # drive the panel over CDP
npm run dev
Add-Content $env:TEMP\oap-fake-engine.ctl "connect"; Add-Content $env:TEMP\oap-fake-engine.ctl "video 886x1920"
```

If the installed open-airplay is running, a dev build with the same identifier only opens the installed app's panel (single instance). Build with another identifier for testing: `$env:TAURI_CONFIG = '{"identifier":"org.openairplay.app.test"}'`.

## Build the installer (Windows)

```powershell
C:\msys64\usr\bin\bash.exe -lc "/c/path/to/open-airplay/engine/build-engine.sh"   # builds the engine and stages engine/runtime
sender\.venv\Scripts\python -m pip install -r sender\requirements-build.txt
npm run build-sender                                                                # freezes the cast sidecar into sender/dist/oap-sender/
go build -trimpath -ldflags "-s -w" -o engine/runtime/bin/open-airplay-sender.exe ./cmd/open-airplay
C:\msys64\usr\bin\bash.exe -lc "/c/path/to/open-airplay/engine/stage-mirror-sender.sh"   # adds FFmpeg (ddagrab) for it
npm run build                                                                       # -> src-tauri/target/release/bundle/nsis/*-setup.exe
```

- `engine/stage-runtime.sh` (run by `build-engine.sh`) copies `uxplay.exe`, the 17 GStreamer plugins UxPlay's pipelines use, and every DLL they load into `engine/runtime/` (gitignored): `bin/` holds the exe and DLLs, `lib/gstreamer-1.0/` holds the plugins. GStreamer finds the plugins relative to its own DLL, so the installed app needs no MSYS2, no PATH changes and no `GST_PLUGIN_*` variables.
- In a fresh clone `engine/runtime/` does not exist, and Tauri refuses to compile when a bundled resource path is missing. `src-tauri/build.rs` creates it empty so `cargo test` and `cargo check` work without the engine; a release build then warns that the installer would ship without `uxplay.exe`. Run `build-engine.sh` before `npm run build`.
- `src-tauri/tauri.windows.conf.json` (merged on Windows only, so macOS and Linux builds keep their own targets) bundles that folder as `engine/` next to the app and builds a per-machine NSIS installer. The installer asks for administrator rights, because it adds a firewall rule.
- `engine/stage-mirror-sender.sh` adds Mirror screen's pieces to `engine/runtime/bin/`: the Go sender (`open-airplay-sender.exe`, built beforehand with Windows Go as above), MSYS2's `ffmpeg.exe` (it has `ddagrab`), and the few DLLs it needs that the engine runtime doesn't already ship. The app puts that folder first on the sender's PATH, which is how it finds FFmpeg.
- `sender/freeze.py` freezes `oap_sender.py` and pyatv with PyInstaller into `sender/dist/oap-sender/` (gitignored, about 44 MB), which the installer ships as `sender/`. The app runs that exe before falling back to a development venv, so casting works on a PC without Python. It is a folder build, not one file: a one-file exe runs Python as a second process that would outlive Stop. `OAP_SENDER_EXE=... python -m unittest sender.tests.test_sender` runs the protocol tests against the frozen exe.
- `src-tauri/windows/hooks.nsh`: on install, the installer adds two inbound firewall rules: "open-airplay receiver", scoped to `<install dir>\engine\bin\uxplay.exe`, and "open-airplay mirror sender", scoped to `open-airplay-sender.exe` (a TV connects back to the sender for timing). On uninstall, it stops the app, the engine and both senders and removes both rules.
- Size: the runtime is about 174 MB on disk and the installer is about 49 MB. Most of that is MSYS2's FFmpeg, which links every codec library (x265, aom, svt-av1, …) even though UxPlay only decodes H.264/H.265, AAC and ALAC. A minimal FFmpeg build would shrink it a lot; that is a follow-up.
- The installer is unsigned for now (code signing is an ask-first decision), so Windows SmartScreen warns on first run.

## FairPlay desktop mirror sender (Go)

The sender that mirrors this PC's desktop to an Apple TV lives in `cmd/open-airplay` (CLI), `internal/airplay` (protocol: discovery, pairing, FairPlay SAP, encrypted H.264 mirroring, capture) and `internal/daemon`. Its protocol core comes from [doubletake](https://github.com/omarroth/doubletake); provenance is in `NOTICE`. It needs Go 1.27.3+ and an FFmpeg build with `ddagrab` on `PATH`; usage is in the README's quick start.

- `go run ./cmd/open-airplay -list-displays` and `-display 0 -capture-smoke -hwaccel none -no-audio` check capture without contacting a receiver.
- `go run ./cmd/doubletake-test-receiver -listen 127.0.0.1:7000 -profile modern -auth none` is a local receiver fixture for protocol tests. Its `-stats-interval 5s` output counts audio packets: an ALAC mirror sends about 125 per second.
- Mirror audio on Windows is WASAPI loopback capture of an output device (`internal/airplay/audio_capture_windows.go`, COM through `syscall`, no cgo). Device packets are resampled to 44.1 kHz and cut into codec frames by `audio_assembler.go` and `audio_resample.go`, then handed to the existing ALAC / AAC-ELD encoders and the mirror clock. `-list-audio-devices` lists the devices; `go test -tags avsync -run TestManualAVOffset -v ./internal/airplay` measures the audio/video offset with a flash-and-beep clip. That test flashes part of display 0 and plays sound, and needs `ffplay`.
- Validation evidence and limits: `research/mirror-sender-validation.md`; protocol survey: `research/mirror-sender-feasibility.md`.
- The app runs it as `open-airplay-sender.exe -stdio` (renamed because the CLI's default name, `open-airplay.exe`, clashes with the app). The JSON-lines control protocol is in [control-protocol.md](control-protocol.md). Pairing keys live in Windows Credential Manager, shared with the CLI, so a TV paired with either is not asked for a code again.

## Tests

```powershell
npm test        # Rust unit tests (engine seam, supervisor, sender bridge, prefs, doctor) + pyatv sidecar tests
go test ./...   # FairPlay mirror sender
go vet ./...
```
The engine's C tests (window sizing, maximized/full-screen reshow) run inside `engine/build-engine.sh`. On Windows, Tauri's build script needs `engine/runtime/` to exist (it is the installer's engine resource); `build-engine.sh` creates it, or `mkdir engine/runtime` is enough for running the Rust tests. The same goes for `sender/dist/oap-sender/` (made by `npm run build-sender`). CI runs all of these on Windows, plus the Rust check and tests and the Go suite on Linux.

### Go security baseline

Build the mirror sender and CLI helpers with Go 1.27.3 or later. Both CI setup-go steps read this minimum from go.mod. Go 1.27.3 includes the eMudhra incident crypto/x509 fix; existing installed binaries need a separate rebuild and release.

Windows 10/11 remains supported. Go 1.27 raises the minimum for manually built macOS Go tools to macOS 13 Ventura; Linux checks remain in CI. See [Go release history](https://go.dev/doc/devel/release#go1.27.3) and [Go 1.27 ports](https://go.dev/doc/go1.27#ports).
