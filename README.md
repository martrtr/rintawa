<p align="center">
  <img alt="Rintawa banner" src="https://github.com/user-attachments/assets/541ba9ce-2678-4ce4-82ec-5881cd0bfc4a" />
</p>

<div align="center">

**[Architecture](docs/architecture.md)** · **[API guide](docs/engineering/public-api-guide.md)** · **[Contributing](CONTRIBUTING.md)** · **[rtwKit](https://github.com/martrtr/rtwKit)** · **[Discord](https://discord.gg/gAdfJZySPD)** · **[Fluxer](https://fluxer.gg/DK0198jA)**

[![Status](https://img.shields.io/badge/status-early%20development-F59E0B)](docs/architecture.md)
[![Rust](https://img.shields.io/badge/Rust-1.99.1-000000?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-GPL--3.0--only-2563eb)](LICENSE)

</div>

# Rintawa

Rintawa is a local-first runtime for persistent Worlds assembled from immutable
RTW packages. Core owns package execution, owner-scoped permissions, bounded
extension transport and atomic World storage; product behavior and presentation
belong to extension packages.

The runtime provides:

- **Persistent Worlds:** four-table SQLite state, bounded single-writer commands
  and atomic change sets.
- **Composable extensions:** sandboxed WASM execution, exact scoped identities,
  lifecycle cleanup and explicit capabilities.
- **RTW packages:** content-addressed installation, exact activation and portable
  World templates.
- **Extension transport:** bounded request/reply and notification primitives owned
  by the active components rather than a Core UI framework.

The standard web interface and application packages are developed in
[rtwKit](https://github.com/martrtr/rtwKit).

## Status

Rintawa is in early development. The `dev` branch contains the current MVP Core;
the end-to-end character, Chat and AI experience is supplied by compatible
[rtwKit](https://github.com/martrtr/rtwKit) packages. The full `0.0.1` experience
has not been released.
See the [architecture](docs/architecture.md) and [open issues](https://github.com/martrtr/rintawa/issues)
for current progress.

## Install on Windows

[Download Rintawa Setup for Windows x64](https://github.com/martrtr/rintawa/releases/download/updates-dev/RintawaSetup.exe)

## Install on Linux

Run as your regular user on x86-64 Linux with glibc 2.34 or later.

```sh
curl -fsSL https://raw.githubusercontent.com/martrtr/rintawa/dev/install.sh | bash
```

## Install on Android

[Download the debug APK for Android 10+ (ARM64)](https://github.com/martrtr/rintawa/releases/download/updates-dev/Rintawa-arm64-v8a-debug.apk)

## Build

Rust 1.99.1 is specified in `rust-toolchain.toml`. A Nix development shell is also
available.

```sh
git clone https://github.com/martrtr/rintawa.git
cd rintawa
git switch dev
cargo build --locked --release -p rintawa
cargo test --locked --workspace
```

The CLI installs exact RTW artifacts, creates isolated Worlds and starts a
configured composition:

```sh
./target/release/rintawa install ./package.rtw
./target/release/rintawa list
./target/release/rintawa package-install ./TextRoleplay.rtw
./target/release/rintawa template-list
./target/release/rintawa world-create --template sha256:<digest> --approve-runtime-permissions
./target/release/rintawa run
```

Before enabling or replacing an active Host build, Rintawa checks whether
its WASM components can import the functions provided by this Core. If the
check fails, your previous selection and permissions stay in place. You can
still disable or remove a build to recover.

A World can require an exact Host build for an execution target. The CLI
warns on standard error when you disable or replace that build. You can
still recover with `enable` or `install` using the original RTW. The World
keeps its saved requirements until you explicitly update them.

You can approve an extension’s access just for this World or remember it in Home
and all Worlds that use the same build. See [managing permissions](docs/engineering/public-api-guide.md#live-runtime-permission-administration)
to review or revoke saved approvals.

A fresh build does not include a preconfigured graphical experience. The compatible
web runtime, UI and application packages are maintained separately in rtwKit. See
[the architecture](docs/architecture.md) for lifecycle and capability boundaries,
and [the API guide](docs/engineering/public-api-guide.md) for integration interfaces.

For development checks and contribution guidelines, see
[CONTRIBUTING.md](CONTRIBUTING.md).

### Build for Android

The Android launcher runs the Host in a private app process on Android 10 or
newer. Use Back from the embedded shell or long-press the app icon and choose
Launcher to enter recovery. Stop Core before importing RTWs, changing permissions
or disabling extensions. Stopping Core also stops running Worlds. Android can
reclaim the app in the background.

Build from adjacent Rintawa and rtwKit checkouts with matching WIT. The build
uses Gradle 8.11.1, JDK 21, Android SDK 36, NDK 28.2.13676358, Python 3.11+
and the normal rtwKit build dependencies. Set ANDROID_HOME to your SDK.

```sh
rustup target add aarch64-linux-android x86_64-linux-android
(cd ../rtwKit && python3 scripts/recommended.py ../rintawa "$PWD/target/android-assets" --embedded)
gradle -p apps/android :app:assembleDebug -Pkit="$PWD/../rtwKit/target/android-assets"
```

The APK is in `apps/android/app/build/outputs/apk/debug/`. Use
`-Pabi=x86_64` for an Intel emulator. Omit `-Pkit` for an empty installation.
Both builds take the offline loading artwork and Android frontend sources
from rtwKit. Use `-PkitSources=/absolute/path/to/rtwKit` for another checkout.
Only use trusted build sources. The APK installs the bundle on first launch
and preserves an existing Home when replaced. Upgrading the APK requires
the same signing key. Debug builds are for testing.

## Desktop launch

Build both executables and keep them together. Point a desktop shortcut at
`rintawa-launcher` (on Linux set `Terminal=false`). It supervises an optional
native frontend and the Host until exit, including across restarts.

```sh
cargo build --locked --release -p rintawa -p rintawa-launcher
rintawa launcher list
rintawa-launcher --entry headless
```

A fresh Home starts without a window. For a browser or desktop window, install
and approve a [native frontend](docs/engineering/public-api-guide.md#desktop-frontends)
and select its installed instance and component. The frontend decides how to display the interface.
Closing a managed frontend stops the Host and all running Worlds. A missing or
unapproved selection starts Core without a frontend for that launch.

The launcher and CLI share `--home` and `RINTAWA_HOME`. Use
`rintawa-launcher --entry terminal` for a one-time supervised terminal or
`rintawa launcher select headless` to reset the saved choice.
Launch the shortcut again to activate the current frontend. A damaged
preference can be backed up and reset with `rintawa launcher reset`.
On Linux send SIGTERM to the supervisor to stop a headless Host.
`rintawa run` starts the CLI directly, without managed controls.

Self-managed builds can install [signed application updates](docs/engineering/public-api-guide.md#signed-application-updates)
for Core and the launcher together. If interrupted, start the launcher again
to finish installation. Use your distribution's updater for packaged builds.

Distribution builds leave built-in Core replacement disabled by default.
See [native actions](docs/engineering/public-api-guide.md#native-actions)
for explicit grants and signed builds.

## Star History

<a href="https://www.star-history.com/?repos=martrtr%2Frintawa&type=date&legend=bottom-right">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=martrtr/rintawa&type=date&theme=dark&legend=top-left" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=martrtr/rintawa&type=date&legend=top-left" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=martrtr/rintawa&type=date&legend=top-left" />
 </picture>
</a>
