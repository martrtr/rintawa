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

`selected-providers` answers a default-role question. `resolve-provider` checks an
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
