# Public API guide

Rustdoc answers “what does this type/method guarantee?”; this guide answers “where
does it fit and which API should I use?”. The [C4 model](../architecture/c4.md)
shows code boundaries.

## Choose the correct layer

| Developer | Interface |
| --- | --- |
| Native Host integrator | HostHome/HostRuntime for lifecycle; SDK identity and policy types |
| Native System implementation | WorldSystem, scoped WorldSnapshot and WorldTransaction |
| WASM extension author | engine.wit imports/exports and owner service protocols |
| Browser extension author | rtwKit Client/DomainClient and contribution contracts |

[Host](../../crates/host/src/lib.rs) · [System](../../crates/world-runtime/src/system.rs) ·
[WIT](../../crates/extension-engine/wit/engine.wit) ·
[Browser Client](https://github.com/martrtr/rtwKit/blob/main/web/bridge/src/index.ts).

## Desktop frontends

A frontend is an optional process component of an installed Host extension.
It runs with the user's OS privileges. Installing the RTW, enabling a World
or granting WASM permissions never approves this code.

Declare the component in the extension manifest. This reserved target requires
an entry, no guest permissions and `required = false`.

```toml
[[components]]
id = "desktop"
kind = "runtime"
target = "rintawa.runtime.native@1"
required = false
entry = "native/desktop.toml"
```

The entry is relative to the extension manifest. The TOML descriptor is
limited to 16 KiB. All file paths below are relative to the descriptor.
Use Rust OS and architecture names. A matching ABI suffix (`gnu`, `musl`
or `msvc`) takes precedence over an OS–architecture key.

```toml
name = "Example desktop"
wait-for-ready = true
[platforms.linux-x86_64]
executable = "bin/linux/frontend"
helpers = ["bin/linux/worker"]
resources = ["assets/menu.json"]
[platforms.windows-x86_64]
executable = "bin/windows/frontend.exe"
resources = ["bin/windows/example.dll", "assets/menu.json"]
```

Run `rintawa install example.rtw` and review the reported instance and digest.
The optional `--digest` check guards against a different build being selected
by the time an installer or operator issues approval.

```sh
rintawa launcher approve INSTANCE desktop --digest sha256:HEX --trust-native-code
rintawa launcher select INSTANCE/desktop
rintawa launcher list
rintawa launcher revoke INSTANCE desktop
```

Approval binds the exact instance, component and archive in this Home. Disabled,
removed and replaced builds cannot start. A new build requires fresh approval.
Revoking does not kill a running process. The CLI stores approvals and action
bindings in `native-trust.json`. Selection lives in `startup.json`. Use
`rintawa launcher reset` to move a damaged selection aside without changing trust.

The supervisor reserves the session, then starts a hidden Core bootstrap.
Core acquires the Home and checks the installed component before any native
frontend code runs. The supervisor extracts only the declared files for this
platform (512 MiB combined) into a temporary working directory under Home.
For a non-executable Home filesystem set `RINTAWA_FRONTEND_DIR` to an existing
private, executable directory. On Unix only the main executable and helpers
receive execute permission. The component inherits display variables and
`RINTAWA_HOME`. Arguments after `--` follow the same component and build
across restarts. A changed target does not receive them.

Set `wait-for-ready = true` to delay Host activation until the component writes
`ready\n` to stdout and flushes it within 30 seconds. By default startup
continues after spawning. An unavailable entry or failed readiness handshake
falls back to headless Core. One component owns any further process ordering.

Read one JSON value per line on stdin. `{"started":{"shell":true}}` reports
Host startup and whether a shell is present. An optional endpoint looks like
`{"endpoint":{"port":44719,"fragment":null}}`. Use the actual loopback port.
Never log private fragments. A second shortcut launch sends `"activate"` to
the running frontend, which can focus its window. Exit on EOF. Closing the
frontend requests Host shutdown. After the Host exits the supervisor allows
three seconds for the frontend to stop. An abnormal exit is reported.

Embedded Hosts can supply `LauncherAccess` and `NativeActionAccess` independently
to `HostRuntime::start_with_services`. Only the selected Host shell or its bound
execution target with loopback permission can offer a live listener via
`network.launch-ready`. A false result indicates standalone or terminal mode.
`network.take-launch-request` consumes a coalesced reopen request and permits a
fresh endpoint. Automatic renewals do not repeatedly launch a UI.

Only the selected shell with `runtime-policy-write` may control startup.
`runtime-policy.launcher-settings` returns optional typed choices with the current
selection, all available ID/name pairs in `approved`, and stale IDs.
Standalone mode returns none. Present the supplied choices and pass one of
their IDs to `select-launcher(entry, restart)`. Desktop includes `headless`,
`terminal` and approved `INSTANCE/COMPONENT` entries. Embedded platforms may
supply different built-ins. Use `stop-launcher()` for orderly shutdown.

## Native actions

A Host component needs both the runtime permission `native-action` and an
administrator binding for its exact instance, component, RTW digest and action.
World components cannot use these bindings. Reapprove each new build. Grant
only dedicated handlers that validate their input. They run with the user's OS
privileges and can access user data. Custom handlers also work in `rintawa run`.

```sh
rintawa grant-runtime INSTANCE diagnostics native-action
rintawa native grant INSTANCE diagnostics example.inspect --program /opt/example/inspect --digest sha256:HEX
rintawa native list
rintawa native revoke INSTANCE diagnostics example.inspect
```

Check `runtime-policy.native-action-available(name)`, call
`begin-native-action(name, input)` once and poll `poll-native-action(ticket)`
for an optional JSON response. Tickets belong to one activation and expire
30 seconds after the execution deadline. The CLI admits at most eight jobs and one per activation
and action. A custom program receives a single JSON document on stdin and
must exit successfully with one JSON document on stdout. External programs
receive absolute paths in `RINTAWA_ACTION_CORE` and `RINTAWA_ACTION_HOME`.
The default execution timeout is 30 seconds. Set `--timeout-seconds 600`
with `native grant --program` for long tasks (1 to 1800 seconds). Changing
this deadline invalidates pending authorizations for that binding.
Each document is limited to 16 KiB. The guest supplies no program path,
arguments or elevation request. Revocation and deactivation cancel outstanding
work. They cannot undo completed effects or terminate detached descendants.

### Host build information

During an active runtime callback, `runtime-context.build-info()` returns the
running version and platform. The commit, channel and build number are optional
distribution metadata. They convey no authority to perform an update.

### Signed application updates

Externally managed installations use the default build flags. For a writable
self-managed installation, build both binaries from the same checkout with
`--features self-update` and set these variables at compile time.

* `RINTAWA_UPDATE_KEY` contains the 64 hex digits of the Ed25519 public key.
  Keep the private key outside the installation.
* `RINTAWA_BUILD_NUMBER` is a positive decimal u64. Increase it for ordinary updates.
* `RINTAWA_BUILD_COMMIT` is the full lowercase 40-digit Git commit ID.
* `RINTAWA_BUILD_CHANNEL` identifies the source channel, such as `main` or `dev`.

Run each executable with only `--build-info` to inspect its role and policy.
The second array element is null when updates are unavailable. Both programs
must report the same policy. Ordinary updates keep the same public key.

On pushes to `dev` and `main`, CI builds Linux and Windows x86_64 executables,
checks their reported policies on native runners and publishes signed RTWs
after both builds and workspace checks pass. The shared CI workflow run number
is the build number across both channels. Preserve that sequence when changing CI.
Set the repository variable `RINTAWA_UPDATE_KEY` and the PEM secret
`RINTAWA_SIGNING_KEY` in the branch-restricted `application-signing` environment.
Keep a separate secure backup of the signing key.

Use `https://github.com/martrtr/rintawa/releases/download/updates-<channel>/<platform>.json`
for the current build, e.g. `updates-dev/windows-x86_64.json`. The release tag is
fixed. Use the index identity for the commit and fetch `<sha256>.rtw` from the
same release, omitting the digest prefix. The index is advisory. Check the
archive digest, signature, identity and both executable hashes before installation.
Refresh the index if a cached archive has expired.

For a static HTTPS mirror, run `python3 scripts/application_feed.py build --repo .
--binaries target/release --key /private/signing.pem --output feed` on the native
platform with trusted binaries, a full checkout, Python 3.11+ and OpenSSL.
Publish `archives/` before `<channel>/<platform>.json` with HTTP Range support.

Bind the reserved handler with
`rintawa native grant INSTANCE COMPONENT rintawa.application.replace`.
The action takes a stored `rintawa.application@1` RTW. A JSON string containing
its digest requests a higher build signed by the current distributor. An object
`{"digest":"sha256:…","target":{…}}` requests an exact replacement. Supply the
entire `identity` object shown below as `target`. An authorized caller can
select any channel and build, including an older or patched build. Review the
target with the user before submitting it. Older builds may be unable to open
newer data.

For exact replacements the installation owner may also add Ed25519 public
keys to `rintawa-trusted-keys.txt` beside the launcher. Use one 64-digit hex
public key per line in a regular UTF-8 file up to 4096 bytes. Each listed
publisher can supply both executables for every Home of this installation.
Only add publishers you trust to run code on your machine. Both binaries must
embed the key that signed them. That key becomes the new distribution key.
Keep the original public key if you want to authorize a return to that
distribution. Keep the selected key available through the entire restart.
Removing a line cannot revoke a key embedded in the running pair.

The entry must be `release.json` (up to 4096 bytes). Copy the exact identity
from the build information and supply the full lowercase SHA-256 digests.

```json
{
  "identity": {
    "version": "0.0.1", "build": 2, "channel": "main",
    "commit": "0123456789abcdef0123456789abcdef01234567",
    "platform": "linux-x86_64"
  },
  "core": "sha256:<64 hex digits>",
  "launcher": "sha256:<64 hex digits>"
}
```

Include `bin/rintawa` and `bin/rintawa-launcher` (append `.exe` on Windows),
up to 512 MiB combined. Sign the bytes of `rintawa.application@1` followed
by one LF and the exact entry bytes. Store the raw 64-byte Ed25519 signature
in `signature.ed25519`.

Beginning the action authorizes verification and installation. Polling only
reads the outcome. Stop other Homes and standalone CLI sessions first.
Before shutdown the launcher checks the signature, platform, requested identity
or build constraint, both hashes and both programs' reported roles and policies. Refusals
leave the Host running and report `busy`, `signature`, `platform`, `version`,
`identity` or `invalid`. Closing the panel does not cancel an accepted request.

After authorization is rechecked and all Worlds and the Host exit cleanly,
the launcher checks for changes and publishes a pending update beside the
executables. It replaces Core first and itself last, then starts the new pair.
Windows uses a temporary copy of the launcher while replacing the running
image. If interrupted, start the launcher to finish the pending update.
The CLI blocks normal startup while the record exists. A damaged record
requires manual repair. There is no automatic rollback.

## World command lifecycle

Host registers runtime command schemas and their exact executing components in
WorldRuntimeBuilder, then starts one writer. A registered System implements
`command_schema` and `evaluate`; it reads permitted data and proposes a transaction.
It does not own the commit. WorldRuntime validates output before Storage applies it.

Native callers submit `target` separately from `WorldCommand`. The returned ticket
means admission to the queue. `wait` blocks; `try_wait` observes without blocking.
A committed outcome is authoritative; disconnect/unknown is not evidence of no effect.
Dropping the observation does not undo a command. Guest code uses the Host import
which binds its true executor; it cannot grant itself Administrative origin by JSON.

Inspect [runtime](../../crates/world-runtime/src/runtime.rs),
[command](../../crates/world/src/command.rs),
[System](../../crates/world-runtime/src/system.rs) and
[transaction](../../crates/world/src/transaction.rs). Runnable examples of authority
and failure behavior are in [runtime tests](../../crates/world-runtime/tests/runtime_authority_test.rs)
and [headless extension acceptance](../../crates/host/tests/execution_composition_test.rs).

## Identity, resolution and invocation

`ComponentRef` names an installed instance/component. `ComponentPrincipal` adds
an activation discriminator. Configuration stores stable references; admitted operations capture a principal.
Their tokens remain bound to that activation. Schema identity, package digest, selected role and permission are
separate checks.

`selected-providers` answers a default-role question. A missing optional
contract or a role with no providers returns an empty list. A configured but
unavailable preference or a failed eligibility check remains an error.
`resolve-provider` checks an
explicit eligible live provider. Neither authorizes its domain operations.
Sourced discovery identifies the responder. Directed authoritative/peer calls choose
the recipient before application data is delivered; checking a reply after broadcast
is not equivalent. See [contract types](../../crates/sdk/src/contracts.rs) and
[transport](../../crates/extension-engine/src/transport/polled.rs).

## Sharing is a trusted Host decision

WorldRuntime's shared-owner arguments carry a Host-validated decision. The runtime
is not an RTW provenance verifier. Host/Engine must establish same verified artifact
and declaring component before granting shared schema access. Native callers are trusted to supply the validated decision. Shared schemas
create one data trust domain rather than per-copy row isolation.

## WebSockets

Use the nonblocking `websocket` imports from a component task. For an outbound
connection, declare and obtain `websocket-connect`. Public `wss://` uses trusted
TLS roots. Public `ws://` also requires `websocket-insecure`, since anyone on
the transport path could see or alter messages. Local endpoints require
`loopback-connect` in addition to `websocket-connect`. Private networks,
mixed public/private DNS results and redirects are rejected.

1. Call `connect` with the URL, optional handshake headers and subprotocols.
   The host manages framing, upgrade headers and certificate checks. Do not
   include a password or fragment in the URL.
2. Poll until `opened`, checking the response and negotiated subprotocol.
   A rejected HTTP upgrade reports the response head. A pending event means
   yield until the next task tick.
3. Send and receive complete text or binary messages. Retry only a
   `would-block` send. Success means queued locally. Ping and pong events are
   visible and the host replies to ping and close automatically.
4. Send a close message to finish gracefully, poll until the end, and release
   the handle with `close`. Calling `close` early aborts outstanding work.

For a local server use `network.accept` with `loopback-listen`. Read the
complete HTTP request head and validate the route, Host, Origin and application
credentials. Reject unwanted requests over TCP. Pass the accepted stream,
exact header bytes and selected response headers and protocol to `upgrade`.
Success transfers ownership to the returned WebSocket handle.

The handshake deadline is 1–120000 ms. The message limit is 1 byte to 4 MiB.
Control payloads fit 125 bytes, including the two-byte close code if supplied.
Queues, workers and aggregate buffer capacity are bounded. Handles belong to
one component activation. Revocation, teardown and execution failure cancel
operations even if the guest stops polling.

## Time and private component keys

Use `host.unix-millis()` for signed timestamps. Use `host.monotonic-millis()`
for elapsed time because the wall clock can change. Neither is available in
a deterministic World System snapshot.

With `component-secret`, `secrets.get-or-create(slot)` atomically creates or
returns 32 random bytes in the Home vault. Use a stable ASCII slot name of
1–64 letters, digits, dots, underscores or hyphens. The vault allows 16 slots
per component identity and 4096 per Home. The scope, instance and component
identify the owner across restarts and upgrades. A replacement with the same
identity and permission can read existing keys. Revoking the permission
blocks access and keeps the key. These keys are separate from shared credentials
and direct secret paths. Keep them out of UI messages, preferences and logs.


## Local package files

Host components with `composition-read` can call `artifact-store.read-rtw-file`
with an exact digest, canonical archive path and byte bound. Each read verifies
the archive and returns complete bytes within Host limits. The API reads arbitrary
small documents and binary files; consumers interpret their contents. It does not
activate a package or access files outside the RTW. Package bytes are not secret
storage. World-scoped components cannot use this administrative interface.

## Live runtime permission administration

Browser extensions request access through `ui.request-permissions`. The trusted
shell inspects the target with `live-component-policy` and sends the approved
`target` and `delta` to `apply-live-change`.

The selected Host shell with `runtime-policy-write` can also approve runtime
access before first start. Call `begin-selection` with JSON `{scopeId, selections}`.
Poll the returned ticket with `poll-selection` from the same shell activation.
Only true confirms completion. Preflight runs after the callback returns. Only one
request can be pending. A new submission replaces the previous result. On
timeout, inspect the selection before trying again. Select `host` or
one stopped World. Each of the 1–64 entries contains `subject`, `slot` (null in
Host), exact `artifact` digest, `previous` and `grants`. Use null for an absent
selection or `{instanceId, artifact, enabled}` for the expected selection.
Each grant is a `{componentId, permission}` pair requested by that artifact.
Show the scope, builds and rights before confirmation. A stale selection or
invalid grant rejects the entire group. Matching local permissions and enabled
states are retained. New selections start enabled. The profile is saved once
before live reconciliation. Check baseline status for pending restarts.
This operation cannot create reusable grants, native bindings or secret paths.

Before stopping Worlds or splitting an update across several saves, submit
the full Host group with `checkOnly: true`. Include `updateRequirements: true`
if the update will move World pins. This Host-only check validates the exact
selections, grants and new active WASM imports. When moving pins, it also checks
the required components in saved profiles, including running Worlds. A true
poll result confirms only the check. It saves no profiles or permissions and
reserves nothing. Stop on failure, including rejection by an older Core.
Omit `checkOnly` to apply. Each save checks again and can fail independently.

For a coordinated Host update, include `updateRequirements: true` in the
`begin-selection` object. Explain the effect on Worlds during review. Stop
all Worlds and wait for pending transitions before applying. Each World
that requires an enabled Host build being replaced moves to its new exact
digest. The provider must retain its component ID, kind and target. The
required execution target stays pinned and is checked again at World start.
A busy World or incompatible component rejects the update. The Host writes
each affected composition atomically and attempts to restore prior writes
on save failure. After an interrupted process, check both World and Host
profiles before retrying. Omitting the option leaves World pins unchanged.

For a Host component declaring `native-action`, `builtinActions` lists the
built-in actions supported by the running supervisor. This is independent of
approval. To grant one, show the instance, component, exact RTW digest and
action for explicit confirmation. Only the selected Host shell may then send
`{target, approveBuiltin}` to `apply-live-change`, with the action name as
`approveBuiltin`. The exact live target must already hold `native-action`.
This replaces any older binding for that action on this component. External
commands remain administrator-only.

For an active Host component with native access, the snapshot also includes
`nativeActions`, a map of action names to opaque fingerprints of the approved
bindings. Only the selected Host shell with `runtime-policy-write` may carry
these forward. Show the exact current and replacement builds, and get consent
for the named actions. After the replacement is active, inspect it again and
send `{target, previousArtifact, nativeActions}` to `apply-live-change` as a
separate decision. Use the new exact target and the old approved fingerprints.
Revoked or changed bindings, other instances, other components and stale
activations are rejected. This cannot register an executor or approve a native
launcher entry. Submit new requested runtime rights separately as a delta.

Approval applies to the current instance by default. With explicit consent,
`reuseAcrossScopes: true` shares runtime permissions and exact loopback origins
with the same component and build in Home and all Worlds. Credential bindings
and direct secret access stay local. Revoking a shared approval preserves any
independent local approval.

List saved approvals with `rintawa list-reusable-permissions`. To revoke one,
stop the Host and run `rintawa revoke-reusable-permissions sha256:<digest> <component>`.

## Temporary resource transfer

`user-resources.import-resource` and its streaming upload still create ordinary
unclaimed HostRuntime-local resources. Use `import-transient-resource(bytes,
mediaType, name)` when an extension creates temporary content for another
component and its producer activation should own cleanup until handoff. The
reference and permissions are the same: import needs `user-resource-import`;
read, release and take need `user-resource-read`. Before take, the exact
reference is a transferable bearer rather than a private or enumerable object.

A successful `take-resource` atomically rekeys the ref and transfers cleanup
to the acquiring activation, without copying bytes. The replacement is private
to that activation and cannot be taken again. Retiring the producer (including
traps), or revoking its effective import permission, sweeps only untaken
transients. Retiring the recipient, or revoking its effective read permission,
sweeps only its acquisitions. Concurrent take and producer cleanup are ordered
by the broker: the old ref is invalid after either transition. No cleanup can
release a replacement belonging to a different activation.

The direct transient call is bounded by the Host's existing configurable WASM
per-call artifact-import budget (32 MiB by default); reads use the same byte
budget and guest memory limits. A separate HostRuntime transient pool bounds
retained payload allocations to 128 MiB and 128 references, including acquired
transients. It does not consume or change the ordinary user-resource pool.
This is ephemeral content transfer, not unlimited bulk storage. For larger
persistent immutable content, use the asset-store streaming upload interface
and exchange its immutable asset reference. Neither temporary resource kind
is persisted.

## Scoped credentials

`secret-prompt` requests the trusted Host picker. `credentials` provides direct,
write-only `list`, `create`, `edit`, `delete` and `select` actions through the same
bounded begin/status/cancel/release lifecycle. Direct actions require a separate
`credential-manage` grant. Neither permission grants global `secret-manage` access.

Host admits only a live sibling's manifest-covered slot. Its collection belongs to
`scope + installed instance + consuming component + slot`; package names establish
no authority. An explicit update of that installed instance preserves its collection.
Other copies and Worlds have independent collections. Sharing uses the trusted
picker and an exact consumer binding. A borrowed selected entry appears as read-only
metadata; it cannot be edited, deleted or used to enumerate the source collection.

An ordinary backend with an explicit `published-preference` and
`shared-credential-read` grant can also declare manifest-covered
`shared.global.*` and `shared.local.*` slots. Their collections and selected
entries are owned by the exact verified baseline publisher, not individual
consumers. Global slots share a selection across scopes; local slots use the
authenticated caller scope. No per-instance secret binding is created.
Settings mutations require their own `credential-manage` or `secret-prompt`
grant and the World backend's published-write grant. The shared-slot `clear`
action disconnects a selection without removing its saved value.

Entry metadata contains ID, label, revision and an optional display suffix. Values
cannot be read back through either UI API. Disclosure is off by default; creation
may specify `display: {suffixChars: 1..4}`. Replacement preserves that policy unless
explicitly changed. Enabling disclosure requires supplying the value; a hint never
reveals the entire value. Names, formats and consumer types do not determine masking.

Create and select commit separately. Unknown mutations must be reconciled, never
replayed. Credentials stay outside World data, preferences, browser storage, logs
and exports. `Client.credential(componentId, slot, action)` exposes typed actions;
`Client.requestSecret(componentId, slot)` opens the trusted shared-key picker.

## Published preferences

`read-local-published-preference` and `compare-exchange-local-published-preference`
use the baseline publisher and its grants. Each scope stores its own value.
Portable World exports exclude preferences.

For exchange without a baseline, declare `published-preference` on a WASM backend.
The Host reserves the `world-publication:` key prefix in World preferences.

- `publish-world-preference(value)` stores up to 64 KiB of non-secret text in the
  current World. Pass `none` to withdraw it. Requires `published-preference-write`.
- `read-world-publication(world-id)` requires `world-session-read` and
  `published-preference-read`. The source may be stopped. Reading requires one
  enabled instance of the same artifact and component with a write grant.
  Missing, disabled or ambiguous publishers return no value.

## API reference

Build from the rintawa root:

```sh
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
```

The generated entry points are `target/doc/rintawa_host/index.html` and
`target/doc/rintawa_world_runtime/index.html`. Guest imports are specified by WIT;
[browser and execution protocols](https://github.com/martrtr/rtwKit/blob/main/docs/architecture.md)
are maintained in rtwKit.

### Cooperative transport-ready tasks

`runtime-tasks.spawn-transport-pump(interval-ms)` is an opt-in alternative
to `spawn-periodic`, with the same background-task permission, interval
limits, quota, ownership, cancellation and lifecycle. Its periodic fallback
is unchanged; a newly visible queued incoming query or terminal-ready
outgoing result for the exact activation can additionally schedule one
callback in a runtime sweep. Leaving a ready handle unconsumed does not
repeatedly wake the task. An extra callback does not postpone the fallback.
There is no guest thread, guaranteed wake latency, new payload exposure or
change to transport delivery semantics.
