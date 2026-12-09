# Contributing to Rintawa

1. [Nix flake](#nix-flake) — one development shell for NixOS, Linux, and macOS.
2. [Rustup without Nix](#rustup-without-nix) — native tools on Linux or macOS, or Ubuntu under WSL2 on Windows.
3. [Build and check Core](#build-and-check-core) — the same commands for either setup.

Run the commands from the root of a full Git clone. The CI secret scan reads the
entire Git history. For an existing shallow clone, run `git fetch --unshallow`.

## Nix flake

With Nix installed, enter the development shell on x86_64 or ARM64:

```sh
nix develop
```

Check which Rust compiler the shell provides.

``` sh
rustc --version
```

If Nix asks you to enable experimental features, use
`nix --extra-experimental-features 'nix-command flakes' develop`.
The shell reads the compiler version, Rust components, and WASM target from
[rust-toolchain.toml](rust-toolchain.toml) and includes the linker and check tools.
If you already use nix-direnv, run `direnv allow` once for automatic entry.

## Rustup without Nix

Install the native build and check tools for your platform:

- **Ubuntu, Debian, or Ubuntu under WSL2** — run
  `sudo apt install build-essential git curl python3 lld`.
- **Fedora** — run `sudo dnf install gcc gcc-c++ make git curl python3 lld`.
- **macOS** — install the compiler and Git with `xcode-select --install`.
  With Homebrew, run `brew install bash python lld` and ensure
  `$(brew --prefix)/bin` is on your PATH before `/bin`. The checks use Bash 4 or newer.

If you already have rustup, skip the installation block. Otherwise use the
[official rustup installer](https://rustup.rs/):

```sh
# Let the repository select the toolchain on first use.
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- --default-toolchain none
# Make the Rust commands available in this terminal.
. "$HOME/.cargo/env"
```

From the repository root, run `rustc --version`. Rustup installs the pinned
toolchain, Clippy, rustfmt, and the `wasm32-unknown-unknown` target on first use.

Core builds SQLite from bundled source through `rusqlite`, so the native build
needs a C compiler and can skip the system SQLite library and CLI. [Workspace dependencies](Cargo.toml)

<details>
<summary>Working native Linux setup reported by a contributor</summary>

Use these versions for comparison when troubleshooting a native build.

| Tool | Reported version |
|---|---|
| Rust and Cargo | 1.99.1, targeting `x86_64-unknown-linux-gnu` |
| LLVM used by rustc | 23.1.1 |
| GCC / Clang | 16.2.1 / 23.1.5 |
| Git | 2.56.1 |
| pkg-config / CMake | 3.0.11 / 4.5.1 |
| SQLite CLI | 3.54.1 |

Run from the repository root to compare installed versions:

```sh
rustc -vV   # Includes the host target and LLVM version.
cargo --version
git --version
gcc --version
clang --version
pkg-config --version
cmake --version
sqlite3 --version
```

</details>

## Build and check Core

Both setups should report **rustc 1.99.1**. The [workspace manifest](Cargo.toml)
declares package version **0.0.1**, Rust edition **2024**, and minimum Rust
version **1.98**.

Build the Core CLI in release mode using the dependencies in Cargo.lock, then
print its help to confirm the binary starts.

```sh
cargo build --locked --release -p rintawa
```
```sh
./target/release/rintawa --help # runs executable 
```

For local development, use either a workspace shortcut or its direct Cargo command.

| Action | Shortcut | Direct command |
|---|---|---|
| Build the debug CLI | `cargo dev-build` | `cargo build --locked -p rintawa` |
| Build the debug CLI if needed and start the runtime | `cargo dev-run` | `cargo run --locked -p rintawa -- run` |

Before opening a pull request, run `bash scripts/check.sh`. This is the CI entry
point for the secret scanner self-test and scan, Rust style and formatting checks,
WASM SDK check, Clippy, workspace tests, and documentation build. The first
secret scan downloads the pinned Gitleaks binary and verifies its checksum.

To run the checks before every commit, enable the repository hook once per clone:

```sh
git config core.hooksPath .githooks
```

The hook uses Nix when available and rustup otherwise. If you enable the hook on
a Nix installation, enable `nix-command` and `flakes` in your Nix configuration.
