# Development workflow

Start with the [toolchain setup](../CONTRIBUTING.md). Core and
[rtwKit](https://github.com/martrtr/rtwKit) are separate Git repositories.
Core owns the runtime; rtwKit owns the standard GUI and application extensions.

## 1. Core commands

Run from the root of the Core checkout. Rust and Cargo use the pinned toolchain
(1.99.1). The workspace declares version 0.0.1, edition 2024 and minimum Rust
version 1.98 in [Cargo.toml](../Cargo.toml).

```sh
cargo dev-check                  # Fast workspace type checking; no executable linking.
cargo dev-build                  # Incremental debug CLI build.
cargo dev-run                    # Build and start the current installed composition.
cargo dev-test -p rintawa         # Run CLI tests; choose another crate with -p.
cargo app-build                  # Incremental interactive build with optimized dependencies.
cargo app-run                    # Start the interactive build with the installed composition.
cargo build --locked --release -p rintawa # Build the production executable.
./target/release/rintawa --help  # See every native CLI command.
```

The development profile keeps debug artifacts small while allowing incremental
compilation. The `app-dev` profile optimizes dependencies (including Wasmtime)
for interactive guest execution; the first build takes time, later builds reuse
Cargo's caches. Release and test profiles keep their existing settings.

## 2. Install rtwKit

Clone both repositories into one parent directory. From the Core checkout:

```sh
cd ..                                                        # Go to the common parent.
git clone --branch dev https://github.com/martrtr/rtwKit.git   # Clone rtwKit once.
cd rtwKit                                                    # Run Kit commands here.
```

With Nix, enter the rtwKit shell, which supplies Rust, Node, Python and Bash.

```sh
nix develop     # Enter the Kit development environment.
```

Without Nix, use the Core Rust setup plus Node.js 24 or later (CI uses Node 26),
npm, Python 3.11+, Bash and Git. The full local launcher currently targets Linux
and WSL2; Core and the Vite preview can also be developed on macOS.

```sh
npm run setup   # Install exact browser dependencies from package-lock.json.
```

Run setup again when dependency lockfiles change. Use compatible Core and Kit
revisions; development branches may move independently. Set
`RINTAWA_CORE_SOURCE=/absolute/path/to/rintawa` if Core is not next to rtwKit.

## 3. Build and start the complete GUI application

From rtwKit:

```sh
npm run build:kit    # Build Core, changed RTWs and the stock template; no installation.
npm run install:kit  # Build if needed and install the stock kit in a stopped dev home.
npm run dev:app      # Build, install/refresh the complete composition, and run Host.
```

Only the last command is necessary for a first end-to-end launch after setup.
Open the browser URL printed by Core. Keep this terminal running; Ctrl+C stops
Host. The npm commands use `rtwKit/target/dev-home` by default, separate from your
normal Rintawa home. This is disposable build storage; do not keep real data
there. For persistent development data, explicitly choose a dedicated location:

```sh
export RINTAWA_HOME="$HOME/.local/share/rintawa-dev" # Use this same dev home in every terminal.
npm run dev:app                                    # Start the full app with that home.
```

The first build compiles the full stack. Later launches reuse verified immutable
RTWs for unchanged packages, rebuild affected local Rust and shared UI
dependencies, and regenerate the stock template when its inputs change.
`RINTAWA_CORE_PROFILE=release` selects the conventional optimized release binary
instead of the default `app-dev` profile. `RINTAWA_CORE_PROFILE=dev` selects the
ordinary debug profile.

## 4. Work on GUI without restarting Host

In a second rtwKit terminal:

```sh
npm run dev      # Start Vite on loopback; open the React component preview.
npm run typecheck # Check TypeScript across the browser workspaces.
```

The Vite page renders actual shared controls and workspace components with
synthetic props, and links to the real Chat composer fixture. Edit React or CSS
sources and see changes using Fast Refresh/HMR. There is no Host, real World,
credential, or production bridge connection in this preview. Add focused
component fixtures there as needed. The full app remains a sandboxed,
artifact-based integration environment rather than a Vite development server.

When the component is ready, package only the affected extension:

```sh
npm run build:package -- web-ui  # Build the shell RTW; does not rebuild Core or install it.
npm run build:package -- chat    # Build Chat's UI and WASM RTW if its inputs changed.
```

Artifacts appear in `target/local-kit/`. Apply a new baseline GUI build with the
existing Package Manager (Import, then select the new build) or the native CLI:

```sh
npm run dev:cli -- install target/local-kit/web-ui.rtw # Select the exact shell artifact in the dev baseline.
```

The running Host reconciles baseline selection; a changed UI component may
remount or reload, but no full Host restart is inherently required. Stop
dependent Worlds before changing a Host provider when required. For a
World-scoped package, import the RTW and use Package Manager to select the build
for the stopped World. Restart that World, not the whole Host. Do not use the
offline whole-kit refresh on a running home. Some coupled runtime updates still
require coordinated lifecycle changes; the normal permission checks remain in
effect.

## 5. Install and inspect extensions

```sh
npm run dev:cli -- package-install target/local-kit/chat.rtw # Import only; no activation or grants.
npm run dev:cli -- install /path/to/extension.rtw            # Import and select a Host baseline extension.
npm run dev:cli -- list                                     # List baseline selections and digests.
npm run dev:cli -- template-list                            # List available World templates.
npm run dev:cli -- --help                                   # See all Core CLI commands.
```

With only Core, use the same native CLI commands via
`cargo dev-cli --home PATH list` (replace `PATH` with a development home).
Approve any manifest-requested capabilities as appropriate; importing an RTW
does not grant capabilities automatically.

## 6. Checks before submitting

From Core:

```sh
cargo fmt --all --check  # Check formatting.
cargo dev-test           # Run Rust tests.
bash scripts/check.sh    # Run the full Core CI check suite.
```

To enable the existing Git pre-commit hook:

```sh
git config core.hooksPath .githooks # Opt in to the local pre-commit checks.
```

The hook uses Nix when available and rustup otherwise. Nix must have flakes
enabled. The first secret scan downloads and verifies the pinned Gitleaks
binary.

From rtwKit:

```sh
npm run test:bridge       # Run browser bridge and domain/UI tests.
npm run build:web         # Build all production frontend bundles.
bash scripts/check.sh     # Run full Kit checks, including Rust and browser packaging.
```

Test real integrated behavior with `npm run dev:app` after frontend previews.
The release CLI never builds source code or runs the development launcher.
