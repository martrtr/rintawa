# Contributing to Rintawa

1. [Nix flake](#nix-flake) — one development shell for NixOS, Linux, and macOS.
2. [Rustup without Nix](#rustup-without-nix) — native tools on Linux or macOS, or Ubuntu under WSL2 on Windows.
3. [Development workflow](docs/development.md) — Core, rtwKit, full GUI, extension installation, and tests.

Run the commands from the root of a full Git clone. The CI secret scan reads the
entire Git history. For an existing shallow clone, run `git fetch --unshallow`.

## Nix flake

With Nix installed, enter the development shell on x86_64 or ARM64:

```sh
# Enter the reproducible Core development shell.
nix develop
```

Check which Rust compiler the shell provides.

``` sh
# Confirm the pinned compiler is active.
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
  `sudo apt install build-essential git curl python3 lld pkg-config libwayland-dev`.
- **Fedora** — run `sudo dnf install gcc gcc-c++ make git curl python3 lld pkgconf-pkg-config wayland-devel`.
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
rustc -vV           # Compiler, host target and LLVM version.
cargo --version     # Cargo package manager.
git --version       # Source control.
gcc --version       # Native compiler (if installed).
clang --version     # Alternative native compiler (if installed).
pkg-config --version # Native library discovery (if installed).
cmake --version     # Native build tooling (if installed).
sqlite3 --version   # Optional SQLite command-line tool.
```

</details>

## Next: build and develop

Once Rust is available, continue with the [development workflow](docs/development.md).
It includes commands for building Core, installing rtwKit, running the full app,
working on React UI with Vite, building individual RTWs and running checks.
