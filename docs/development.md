# Development

## Build and checks

Open the repository in VS Code with **Dev Containers: Reopen in Container**.
The Debian-based image includes stable Rust, rustfmt, Clippy, Wayland, Mesa
Vulkan/EGL, SQLite, C/C++ tools, D-Bus utilities, and Noto Color Emoji.
See the [Dockerfile](../.devcontainer/Dockerfile) for native dependencies.
`rust-toolchain.toml` tracks stable; refresh with `rustup update stable`.
TLS uses Rustls and Secret Service uses Rust cryptography; OpenSSL and libdbus
development packages are unnecessary.

```sh
cargo build --locked --bin interconnect
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

For UI changes, use `cargo test --locked --bin interconnect`; shared/backend
changes require the workspace suite. Build before desktop validation. Ignored
native/stress tests are opt-in, documented in the validation guides.
Development/test profiles optimize tiny-skia to keep image redraws responsive.

Keep tests focused on distinct behavior: protocol requests, persistence, cancellation,
stale results, and user interactions. Generic root-size and per-form caret smoke
checks are omitted; shared widget tests cover blinking behavior. Use the interface
validation guides for per-screen layout and Light/Dark acceptance. Software pixel
regression tests and the opt-in history measurements remain separate checks.

[Linux CI](../.github/workflows/linux.yml) builds, formats, tests, and lints.
[macOS CI](../.github/workflows/macos.yml) builds an Apple Silicon release bundle,
checks its signature/icon, and runs the UI/widget tests (including macOS-specific
keyboard bindings) and session lifecycle tests without Keychain access. Linux
tests cannot establish that Command and Control remain distinct on macOS.
These automated checks do not establish native desktop/IME acceptance; use the
[manual keyboard checks](validation/connected-ui.md#macos-keyboard-checks) in demo mode.

Activation fixtures canonicalize profile paths just like startup, including
symlinked ancestors such as macOS's temporary directory. The startup routing test
exercises that aliasing on Linux too, without creating account stores. Emoji
raster tests require one visible color glyph per sequence; any retained invisible
selector glyph must have zero advance and no visible pixels. They use the installed
color emoji font (and skip raster checks when none is available), so Linux/Noto
results do not establish Apple Color Emoji behavior; macOS CI covers that font.

## Matrix SDK revision

The Matrix SDK crates are patched to upstream `main` at
[`190527d7f31d5b5b75b23f3fc03ef9210a4c50ae`](https://github.com/matrix-org/matrix-rust-sdk/commit/190527d7f31d5b5b75b23f3fc03ef9210a4c50ae)
(2026-12-05 snapshot), retaining their `0.20.0` package versions. All SDK patches
in `Cargo.toml` must use the same full revision; commit `Cargo.lock` alongside
revision changes. Cargo fetches upstream into its cache; no SDK sources are vendored.

Enable the SDK's `bundled-sqlite` feature: this snapshot calls
`sqlite3_set_clientdata`, which Debian Bookworm's system SQLite 3.40.1 does not
provide. The first build with system SQLite failed at link time. Bundling supplies
the SQLite version expected by `rusqlite` on Linux and macOS without requiring a
system-library upgrade.

This snapshot includes the timeline cache-lag replay fix
([#7570](https://github.com/matrix-org/matrix-rust-sdk/pull/7570)) and HTTP/2 dead
connection detection
([#7548](https://github.com/matrix-org/matrix-rust-sdk/pull/7548)), plus other
upstream changes since the release. Run the locked build, format, Clippy, and
workspace tests above when changing this pin. Passing automated checks does not
establish that the intermittent missing-message report is fixed: use the
[timeline checks](validation/connected-ui.md#navigation-and-timelines) and
[idle measurements](validation/idle-resources.md) with an authorized test profile.
The snapshot sends HTTP/2 keep-alive pings every 10 seconds, including while idle;
include this network activity when comparing connected idle wakeups.

## Running the client

```sh
cargo run --locked --bin interconnect -- --demo
```

Demo mode uses local data without saved accounts or a Matrix connection. Use it
for UI experiments and screenshots. Without `--demo`, the client resumes its
profile or opens sign-in. Use a dedicated test profile for connected validation;
see [profiles](settings.md#account-profiles) and [UI checks](validation/connected-ui.md).
Do not send test messages or restart an existing connected client without authorization.

Use `cargo run --locked --bin interconnect -- --help` to list startup options.
`--profile work` selects a named profile in the regular data directory;
`--profile-path /path/to/test-profile` selects an explicit directory.

### README screenshots and tours

Use demo data only; capture app content without desktop chrome or unrelated
windows. Install Noto Color Emoji and a CJK font for multilingual samples. Set
Light/Dark in Settings and let each state settle before capturing.

| Asset | Theme | Workflow |
| --- | --- | --- |
| `demo.png` | Light | Studio → Design studio; Alt+T opens a thread. |
| `spaces.gif` | Light | Space picker → Design, then Mobile; keep the conversation open. |
| `keyboard-navigation.gif` | Dark | Room picker → General; Back; account search → quiet; Escape; Forward. |
| `formatting.gif` | Dark | Message formatting; show code and toggle a Markdown/math draft preview. |
| `authentication-verification.gif` | Light | Local sign-in fixture, device selection, SAS comparison, simulated completion. |

Capture at 1440×960; resize GIF app content to 1200×800 with captions below
(1200×876 total). Hold steps for 2–4 seconds, SAS comparison for 5. Use a shared
256-color palette and inspect decoded frames. Keep fixtures/raw captures outside Git.
Existing media predates current code/table controls; see [the guide](messages.md#code-blocks).

For the authentication tour, use a temporary capture-only build outside the
repository: render `Authentication::SignIn` over demo, keep SDK subscriptions off,
and intercept `SubmitPassword` to clear the password and open demo verification.
Use `https://matrix.example.org` and `@jamie:example.org`. Keep the demo's trust/
completion labels and a persistent **LOCAL SIMULATION · NO SERVER CONNECTION**
caption. Restore the normal build afterward. This illustrates UI, not live sign-in,
trust changes, or key retrieval.

Example unsent formatting draft:

```text
**A useful identity**
$$\sum_{n=1}^{\infty} \frac{1}{n^2} = \frac{\pi^2}{6}$$
```

## macOS builds

On a Mac with Rust and Xcode command-line tools:

```sh
./scripts/bundle-macos.sh --release
open target/Interconnect.app --args --demo
```

Omit `--release` for a debug build. Both profiles produce `target/Interconnect.app`
(or under `CARGO_TARGET_DIR`). The script builds and ad-hoc signs the bundle;
it does not launch it. The bundle identifier is `io.github.interconnect.desktop`.
See the [installation guide](../INSTALL.md#macos) for distribution signing limitations.

A debug linker warning about `__eh_frame section too large` can affect unwind
performance; prefer a release build for desktop checks. The transitive Metal
`block` 0.1.6 dependency emits an `uninhabited_static` future-incompatibility
warning. It needs an upstream fix or reviewed backport before Rust rejects it.
Inspect the dependency with
`cargo tree --locked --target aarch64-apple-darwin -i block@0.1.6` and the native
build report with `cargo report future-incompatibilities --package block@0.1.6`.

## Debian package automation

The [Debian workflow](../.github/workflows/debian.yml) builds an amd64 package
on stable and checks installation on stable/testing without launching the client.
See [INSTALL.md](../INSTALL.md) for downloads and APT setup.

### Forgejo publishing

The [publisher](../.github/workflows/forgejo-debian.yml) uses `FORGEJO_REPO_TOKEN`
(`write:package` and organization write access) to upload to `interconnect` at
`git.famkaufmann.info`. APT suites are `main` and `dev`, both with component `main`.

`main` receives published, non-prerelease releases. The tag workflow calls the
publisher directly because `GITHUB_TOKEN`-created releases do not trigger workflows.
Manually published releases must include an amd64 `.deb` asset. `dev` receives
every branch/tag push after installation checks; PRs, schedules, and manual builds
only produce artifacts. Push builds do not cancel one another.

Release versions match the manifest; branch builds use `VERSION+dev.RUN.ATTEMPT.gSHA`.
For example, `0.5.1 < 0.5.1+dev.123.1.gabcdef123456 < 0.5.2`.
Prerelease hyphens become `~`. Duplicate uploads fail with HTTP 409.

Validate packaging changes with `actionlint`, `bash -n`, `dpkg --compare-versions`,
and `dpkg-deb --info`/`--contents`. Uploads and APT updates need a live workflow
run to verify.

### Tagged releases

A pushed version tag, optionally prefixed with `v`, must match `Cargo.toml`.
Tag pushes run the Linux format/test/Clippy checks and macOS build/signature/session
checks. After these and Debian installation checks pass, the workflow creates a GitHub Release
containing an amd64 `.deb`, `interconnect-VERSION-linux-x86_64.tar.gz`,
`Interconnect-macos-arm64.tar.gz`, and `SHA256SUMS` covering all three downloads.
Prerelease versions create prereleases and use Debian `~` ordering. Branch pushes
publish snapshots to the Forgejo `dev` suite without creating GitHub Releases.
The release must not already exist when the release creation job runs.
The release description comes from `docs/releases/vVERSION.md`, where `VERSION`
matches `Cargo.toml`, including any prerelease suffix; see the
[v0.5.1 notes](releases/v0.5.1.md).
All three formats use the [shared notice inventory](../scripts/release-notices.sh);
CI extracts the packages and checks every listed notice against the source file.

See the [installation guide](../INSTALL.md) for release downloads and checksum
verification.

To package an existing local release build:

```sh
cargo build --locked --release --bin interconnect
bash scripts/package-linux-release.sh v0.5.1 target/release/interconnect
```

Use the version matching the manifest. Outputs go to `target/linux-release/`
and `target/debian/`. Direct Debian packaging uses
`scripts/package-debian.sh DEBIAN_VERSION BINARY`; the supplied version is used
unchanged.

Version bumps must update `Cargo.toml`, the root entry in `Cargo.lock`, packaging
examples, release notes at `docs/releases/vVERSION.md`, and both
`CFBundleShortVersionString` and `CFBundleVersion` in `packaging/macos/Info.plist`
(numeric version only, without the prerelease suffix).

### Before tagging

- Run the locked format, build, workspace tests, and Clippy checks above.
- Inspect demo screenshots and Light/Dark layouts at desktop and 640×480 sizes;
  check both renderers where available and measure settled visible/hidden idle use.
- Register and recover encrypted history on fresh dedicated profiles; check the
  recovery key with a second client. Exercise verification in both directions.
- Test native Linux/macOS credential prompts, notifications, clipboard, and file
  picking. Build/fixture success does not establish these platform integrations.
- Package the release binary, inspect archive contents/version/notices, and verify
  checksums. Keep raw validation artifacts and private account data outside Git.

## App logo and desktop icons

Edit [docs/logo.svg](logo.svg), then regenerate checked-in assets:

```sh
python3 scripts/generate-icons.py
```

The generator needs Python 3 and ImageMagick; normal builds do not. The Linux
application ID/desktop entry is `interconnect`; macOS uses the bundled icon.
Keep the SVG background and message-route cutouts transparent. After regeneration,
check transparency in all eight PNG sizes and the PNGs embedded in the macOS ICNS.

## Renderer selection

Settings → Advanced → Graphics applies on the next launch. GPU rendering defaults on,
trying wgpu with tiny-skia startup fallback. Disabling it forces CPU rendering
even if `ICED_BACKEND` requests wgpu. Low-power preference supplies
`WGPU_POWER_PREF=low`, or `high` when disabled; an explicit environment value
(`low`, `high`, `none`) wins. Preferences do not guarantee a device or power budget.

```sh
ICED_BACKEND=tiny-skia cargo run --locked --bin interconnect -- --demo
ICED_BACKEND=wgpu cargo run --locked --bin interconnect -- --demo
```

An explicit `wgpu` requires initialization to succeed. Unset `ICED_BACKEND` for
normal fallback, or use `wgpu,tiny-skia`. Demo ignores saved graphics settings.
`WGPU_BACKEND` chooses an API within wgpu; it does not select tiny-skia.
Device loss after startup does not switch renderers dynamically.

Use `RUST_LOG=iced_wgpu=info` to inspect the selected adapter. llvmpipe/lavapipe
with device type `Cpu` means software rendering through wgpu. Hardware access in
a container requires `/dev/dri` and suitable device/group permissions. Graphics
settings are applied before Tokio/Iced starts, using a Unix re-exec when needed.
See [idle measurements](validation/idle-resources.md) for resource comparisons.

## Running on the host Wayland desktop

For a local Linux host, merge these entries into `.devcontainer/devcontainer.json`:

```json
{
  "mounts": [
    "source=${localEnv:XDG_RUNTIME_DIR}/${localEnv:WAYLAND_DISPLAY},target=/tmp/wayland-host,type=bind"
  ],
  "containerEnv": {
    "XDG_RUNTIME_DIR": "/tmp/matrix-runtime",
    "WAYLAND_DISPLAY": "/tmp/wayland-host"
  },
  "postStartCommand": "install -d -m 700 /tmp/matrix-runtime"
}
```

Keep existing mounts/environment and ensure the container UID matches the host.
Recreate the container if the host replaces its Wayland socket. For GPU access,
add the `/dev/dri` device and appropriate render-group permissions separately.

If Mesa's device-selection layer hangs before opening a window, compare
`vulkaninfo` with `NODEVICE_SELECT=1`; that variable disables the implicit layer.
Try `ICED_BACKEND=tiny-skia` or `WGPU_BACKEND=gl` to isolate graphics issues.
Forwarding the display does not forward D-Bus, portals, credentials, or files.
Browser SSO also needs localhost port **8765** forwarded to the browser's host.

## Using the host Secret Service from the container

Linux account storage needs an unlocked Secret Service provider such as GNOME
Keyring, KWallet, or KeePassXC. Merge this mount/environment with the display setup:

```json
{
  "mounts": [
    "source=${localEnv:XDG_RUNTIME_DIR}/bus,target=/tmp/host-session-bus,type=bind"
  ],
  "containerEnv": {
    "DBUS_SESSION_BUS_ADDRESS": "unix:path=/tmp/host-session-bus"
  }
}
```

Match the host UID. This exposes the host session bus, including notifications
and other services, not only the keyring. No keyring-directory mount is needed.
Check reachability without modifying credentials:

```sh
dbus-send --session --print-reply --dest=org.freedesktop.secrets \
  /org/freedesktop/secrets org.freedesktop.DBus.Peer.Ping
```

## Native macOS account storage

macOS uses Keychain under service `Interconnect`; no D-Bus setup is needed.
Use the native bundle for prompts and notification identity. See
[account checks](validation/connected-ui.md#native-macos-account-storage).

## Attachments and desktop services

Linux file picking uses the desktop portal; macOS uses a native picker.
Container runs need host-selected paths mounted at the same paths inside the
container. See [attachments](messages.md#attachments) for staging and send behavior.

External attachment opening uses `xdg-open` or macOS `open`; temporary files stay
until quit. Drops depend on the [Winit fork](architecture/winit-file-drops.md).
See [notifications](validation/notifications.md) and
[verification](validation/verification.md) for native checks.
