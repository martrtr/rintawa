# Development workflow

Core runs the Host. [rtwKit](https://github.com/martrtr/rtwKit) supplies the GUI,
extensions and stock World template. For a fresh checkout, complete the
[one-time setup](#one-time-setup) first.

## Everyday development

### 1. Start the full app

Start in the Core checkout. If another Host is using the same home, stop it
with Ctrl+C in its terminal before starting a new session.

```sh
# Move from Core to the sibling Kit checkout.
cd ../rtwKit
```

```sh
# Nix users only — enter the Kit shell once per new terminal.
nix develop
```

```sh
# Build Core and changed packages, start Host and watch both checkouts.
npm run dev:app
```

This single command handles the full build and installation. The first run
builds all stock RTWs. Later runs verify cached archives, rebuild packages
affected by source or dependency changes, and regenerate the template when
its inputs change. The launcher reads the [persistent home](#persistent-storage)
from Core's `.env` on each start.

### 2. Open the GUI in a window

Keep Host running in the first terminal. Open the URL it prints in a browser,
or run the following command in a **second terminal** with Chromium installed.
Use the port printed by Host if it differs from the default.

```sh
# Open the local GUI in a standalone Chromium window without tabs or an address bar.
chromium --app="http://127.0.0.1:44719/"
```

If Host prints a private launch URL, open that full link directly from the
terminal in your browser. Keep the private token out of shell history.

### 3. Edit and test

Keep `npm run dev:app` running and save your changes. The launcher groups
rapid saves and retries a failed build on the next edit. During a rebuild,
the last working Host stays available.

| Change | What happens on save |
| --- | --- |
| Shell React or CSS in `rtwKit/packages/web-ui/` | The launcher rebuilds the shell and installs it live. The window reloads when the new shell activates. Host keeps running. Unsaved page state can reset. |
| Extension, shared Kit code or template | The launcher rebuilds affected packages and the template as needed. When artifacts change, it stops Host, refreshes the home and restarts Host. |
| Core Rust in `rintawa/apps/` or `rintawa/crates/` | Cargo runs an incremental build. The launcher restarts Host using the same home. |
| Core `.env` or launcher scripts | Stop with Ctrl+C and rerun `npm run dev:app`. |
| npm dependencies or `package-lock.json` | Stop the launcher, repeat [dependency installation](#install-browser-dependencies), then start again. |

After a restart the window tries to reconnect. If needed, reopen the URL
printed by Host. Live shell updates require the default shell to remain
selected and enabled. For React Fast Refresh with sample data, use the
[standalone preview](#use-vite-fast-refresh).

### 4. End the session

Close the GUI window, then press Ctrl+C in the Host terminal. Closing the
window alone leaves Host running. If you started Vite, stop it with Ctrl+C
in its own terminal.

## Optional development modes

### Run without watching

Stop the watcher first. Use this mode for the manual package commands below.

```sh
# Build and launch once. Later edits wait for a manual build.
npm run dev:app -- --no-watch
```

### Use Vite Fast Refresh

```sh
# Start the standalone React preview in a separate Kit terminal.
npm run dev
```

Edit a component used by the preview or its CSS and save. Vite updates the
page automatically. The preview uses synthetic data for shared controls,
workspace components and the Chat composer fixture. Use the packaged GUI
for real Worlds, permissions and bridge behavior.

### Update the running shell

Leave Host running. In another Kit terminal using the same home, run both
commands in order. The second command runs only after a successful build.

```sh
# Package the shell, then select that exact RTW in the Host baseline.
npm run build:package -- web-ui &&
  npm run dev:cli -- install target/local-kit/web-ui.rtw
```

Reload the GUI window. Host applies the new baseline selection while running.
Package Manager can also import and select the new build. Provider changes
may require stopping dependent Worlds or confirming a consumer restart.

### Update a World extension

```sh
# Build Chat's UI and WASM, then import the archive into the local library.
npm run build:package -- chat &&
  npm run dev:cli -- package-install target/local-kit/chat.rtw
```

Stop the affected World. In Package Manager, select the new Chat build for
that World, review requested permissions, then start the World again.
Importing alone leaves the active selection and grants unchanged.

## One-time setup

### Development directory layout

Clone both repositories side by side under any parent directory. The Kit
launcher looks for Core at `../rintawa`. This example uses `~/Projects/` and
the persistent home configured in [Persistent storage](#persistent-storage).

```text
~/
├── Projects/
│   ├── rintawa/                  # Core repository — run Cargo commands here
│   │   ├── .env                  # Local RINTAWA_HOME setting (Git-ignored)
│   │   ├── apps/rintawa/         # Host CLI
│   │   ├── crates/               # Runtime, storage and extension engine
│   │   └── target/app-dev/       # Generated interactive Core build
│   └── rtwKit/                   # Kit repository — run npm commands here
│       ├── packages/             # GUI shell, web runtime and extensions
│       ├── web/                  # Shared UI, domain and bridge libraries
│       ├── scripts/              # Development launcher and Vite preview
│       └── target/
│           ├── local-kit/        # Generated RTWs and World template
│           └── dev-home/         # Fallback home when no home is configured
└── .local/share/rintawa/         # Persistent home selected in .env
    ├── artifacts/                # Installed packages
    ├── profiles/                 # Host configuration
    └── worlds/<world-id>/        # Per-World configuration and SQLite database
```

### Get the repositories

Follow the [Core toolchain setup](../CONTRIBUTING.md). From the Core checkout,
clone Kit alongside it if needed. Choose compatible revisions of both repositories.

```sh
# Clone Kit into a sibling directory and enter it after the clone succeeds.
git clone --branch dev https://github.com/martrtr/rtwKit.git ../rtwKit &&
  cd ../rtwKit
```

If Core is elsewhere, set its path in each Kit terminal.

```sh
# Optional — replace the example with the absolute path to your Core checkout.
export RINTAWA_CORE_SOURCE=/absolute/path/to/rintawa
```

### Install browser dependencies

The full launcher supports Linux and WSL2. Core and the Vite preview also
support macOS. With Nix, enter the Kit shell from the rtwKit root.

```sh
# Load the Kit toolchain, including Rust, Node.js, Python and Bash.
nix develop
```

For a native setup, use the Core Rust toolchain plus Node.js 24 or later
(CI uses 26), npm, Python 3.11+, Bash and Git.

```sh
# Install the browser dependencies pinned in package-lock.json.
npm run setup
```

### Persistent storage

To keep Worlds and settings outside the build directory, add this line to
the Git-ignored `rintawa/.env` before the first launch. Replace the example
with a literal absolute path. The launcher creates the home if needed.

```dotenv
# Choose the directory that holds your profiles, extensions and Worlds.
RINTAWA_HOME=/home/your-user/.local/share/rintawa
```

The Kit launcher reads this file automatically. Home selection follows this
order, highest priority first.

1. An explicit `--home PATH` argument.
2. An exported `RINTAWA_HOME` in the current terminal.
3. `RINTAWA_HOME` in the Core checkout's `.env`.
4. The npm default, `rtwKit/target/dev-home`, which build cleanup can remove.

The full launcher writes extension selections to the chosen home. Host stores
baseline settings in `profiles/baseline.toml` and World data in
`worlds/<world-id>/world.sqlite`. Switching homes selects another set of data.

For direct Cargo commands, enable the direnv shell hook and review Core's
`.envrc`. Run this from the Core root after the initial checkout or an
`.envrc` change.

```sh
# Allow direnv to load the Core toolchain and local .env when entering Core.
direnv allow
```

Return to [everyday development](#everyday-development) to start the GUI.

## Optional Kit commands

Run each example independently from rtwKit.

```sh
# Build Core, RTWs and the stock template without installing or starting Host.
npm run build:kit
```

```sh
# Build and refresh a stopped home, then exit.
npm run install:kit
```

```sh
# Build one RTW in target/local-kit/ without installing it.
npm run build:package -- web-ui
```

```sh
# Import and select a Host extension. Replace the path with your RTW.
npm run dev:cli -- install /path/to/extension.rtw
```

```sh
# Show active and disabled baseline selections with their digests.
npm run dev:cli -- list
```

```sh
# List installed World templates.
npm run dev:cli -- template-list
```

```sh
# List saved Worlds in the selected home.
npm run dev:cli -- world-list
```

```sh
# Show all native CLI commands and options.
npm run dev:cli -- --help
```

## Core-only development

Run these commands independently from the Core root. Cargo run shortcuts
start the composition already installed in the selected home. Use
`npm run dev:app` in Kit to refresh the stock packages.

```sh
# Check the Rust workspace without linking an executable.
cargo dev-check
```

```sh
# Build the incremental debug CLI.
cargo dev-build
```

```sh
# Build and start the debug Host.
cargo dev-run
```

```sh
# Build the interactive profile with optimized dependencies, including Wasmtime.
cargo app-build
```

```sh
# Build and start the interactive Host.
cargo app-run
```

```sh
# Inspect a specific home with the native CLI. Replace the example path.
cargo dev-cli --home /absolute/path/to/rintawa-data list
```

```sh
# Build the release executable and confirm it starts.
cargo build --locked --release -p rintawa &&
  ./target/release/rintawa --help
```

The Kit launcher defaults to the incremental `app-dev` profile. Set
`RINTAWA_CORE_PROFILE=release` or `RINTAWA_CORE_PROFILE=dev` for a different
Core profile. The workspace declares its edition and minimum Rust version in
[Cargo.toml](../Cargo.toml). The pinned compiler is in
[rust-toolchain.toml](../rust-toolchain.toml).

## Checks before submitting

Choose focused checks while editing. Each repository also has a full CI script.

### From Core

```sh
# Check Rust formatting.
cargo fmt --all --check
```

```sh
# Run just the CLI crate's tests.
cargo dev-test -p rintawa
```

```sh
# Run the Rust workspace tests.
cargo dev-test
```

```sh
# Run the full Core CI suite, including the secret scan.
bash scripts/check.sh
```

```sh
# Optional — enable pre-commit checks once for this clone.
git config core.hooksPath .githooks
```

The hook uses Nix when available and rustup otherwise. Nix requires flakes.
The first secret scan downloads and verifies the pinned Gitleaks binary.

### From rtwKit

```sh
# Check TypeScript across browser workspaces.
npm run typecheck
```

```sh
# Run bridge, domain and UI tests.
npm run test:bridge
```

```sh
# Build all production frontend bundles.
npm run build:web
```

```sh
# Run the full Kit CI suite, including Rust and browser packaging.
bash scripts/check.sh
```
