# Rintawa SDK

`rintawa-sdk` defines the public Rust contracts for Rintawa extensions.

Version 0.0.1 deliberately establishes only the portable foundation:

- typed extension, component, contribution, and target identifiers;
- serializable manifest and contribution descriptors;
- component lifecycle and registration traits;
- a logging API and common error type.

The SDK does not contain an Extension Engine, Wasmtime, React, state/storage/AI
APIs, permission enforcement, dependency resolution, or a System scheduler. It
only defines capability requests in public data contracts: secret-read patterns
and coarse runtime permissions. A request never grants access by itself; only the
Rintawa host can approve a concrete component principal and serve the capability.
Enforcement, resource ownership, scheduling, and network implementation remain
host or engine responsibilities.

## Runtime targets

A component's `target` answers only **how that component is executed**. Product
roles and composition semantics are expressed separately through versioned
contracts. Core permanently provides the root WASM execution target:

```toml
id = "chat"
name = "Chat"
version = "0.0.1"
sdk = "^0.0"

[[components]]
id = "runtime"
kind = "runtime"
target = "rintawa.runtime.wasm-component@1"
entry = "runtime.wasm"
```

WIT is the built-in WASM ABI. The Rust [`Component`] trait remains the ergonomic
author-facing interface; Wasmtime belongs to the Extension Engine, never to this
SDK. Additional execution targets are not hard-coded product features: the
bootstrap architecture is designed so extensions can provide new versioned
targets.

The experimental Portable UI SDK model, World-presentation and UI Layer
WIT interfaces have been removed during the architecture rebuild.
Older RTWs compiled against them are incompatible. There is no UI compatibility
shim. General extension interaction is available through the embedded Zenoh
transport and `rintawa:engine@0.0.2`; the browser UI protocol is still separate.
Query handlers receive the attested immediate caller, while `runtime-context`
exposes the executing principal/scope and selected contract providers. Native
transport wrappers take the SDK's `ComponentPrincipal`, obtained from the Engine
for a live activation. A retained principal is invalid after stop/restart.

Presentation technology is likewise outside this SDK. A shell, UI layer, TUI,
3D frontend, or Web frontend should advertise the role it provides through
versioned contracts independently of its execution target. For example, the
platform-owned `rintawa.host.shell@1` binding selects the primary Host Shell; it
does not imply Web, React, an Android Activity, or any specific runtime.

## Runtime capability requests

A component may request coarse host capabilities in its manifest:

```toml
[[components]]
id = "runtime"
kind = "runtime"
target = "rintawa.runtime.wasm-component@1"
entry = "runtime.wasm"

[components.permissions]
runtime = ["background-task", "loopback-listen", "loopback-connect"]
```

These values are requests, not grants. Host policy approves an exact component
principal separately. `background-task` maps to cooperative host-pumped work;
it is not a guest thread. The current network boundary is deliberately narrower
than general network access: `loopback-listen` and `loopback-connect` expose
bounded host-owned TCP handles restricted to the local loopback interface. They
do not grant DNS, arbitrary outbound sockets, filesystem access, or raw OS file
descriptors.

Execution through another runtime provider does not inherit that provider's
runtime permissions. Delegated components execute under their own principal.

## World model contracts

`rintawa_sdk::world` defines the feature-neutral World contract shared by the
authoritative runtime and extensions:

- opaque UUIDv7 identifiers: `WorldId`, `ItemId`, `CommandId` and `PrincipalId`;
- versioned schema keys (`SchemaId@version`) and the `SchemaKind` categories
  `Property` and `Command`;
- item and property records where every object and relation is an item, and all
  extension data is a versioned property value on an item.

`rintawa_sdk::world_system` defines the bounded service transport for ordinary
extension Systems. A System returns one atomic item/property change set and no
post-COMMIT signal or event proposal. No dedicated World Projection or World signal
transport is part of this MVP. Property read policy is selected on each activation, separately
from the immutable schema. Properties are **public by default**, including for
existing extensions. Other extensions in the same scope can read them immediately.
For owner-only data call
`world-registration.set-property-visibility("example.notes@1", private)`
during registration after declaring that property, or use
`WorldSchemaContribution::with_visibility(PropertyVisibility::Private)`.
Review old definitions before deployment. Keep credentials in the secret APIs.

Only the active owner can modify values. Components of one instance share authority,
as do verified co-owners of an explicitly shared definition. A private value is
visible only in that domain. Deleting an item is rejected if the SQLite cascade
would erase foreign properties. Commands still target an exact activation.

### Reading another scope

Baseline (`host`) and Worlds (`world:<uuid>`) use the same local `world-data`
interface. Request `scoped-property-read` in the component manifest and obtain
both a runtime grant and a separate approval per source. An example for a Baseline
component, with `$digest` set to the installed RTW digest and `$source` to a World scope:

```sh
rintawa grant-runtime example.reader backend scoped-property-read
rintawa access properties example.reader backend "$digest" "$source"
```

Use `--scope world:<uuid>` on both commands for a World recipient. Select
`host` as source to read public Baseline properties. Use `published-properties.sources`
to list approvals, `find-properties` to page by exact key (up to 256 results)
and `read` for up to 64 item IDs and 64 exact keys. Cross-scope batches omit
item records. A stopped source or one without a data runtime is unavailable.
Reactivating a compatible owner with the same public keys restores access.
No access to commands, preferences or credentials is implied. During System
evaluation use only the local pinned snapshot. Perform external reads in an
ordinary callback before submitting a command.

### User-approved files

Request `file-access` and obtain the runtime grant. In an ordinary WASM callback
call `files.request-directory(modify)`, then `poll-directory` on subsequent turns.
Desktop Host prompts for one folder and confirms its permissions. The Linux
confirmation dialog requires Zenity. A cancelled
selection grants nothing. Alternatively, administer exact builds locally:

```sh
rintawa grant-runtime example.patcher backend file-access
rintawa access folder example.patcher backend "$digest" --modify
rintawa access list
rintawa access revoke "$approval_id"
```

The default is read only. `--modify` adds creation, replacement, renaming and
nonrecursive deletion. For trusted builds only, `access all-files` requires
`--trust-this-build` and covers local filesystem roots under the current OS account.
This includes sensitive application data. Treat unrestricted modification as
native code trust. There is no elevation or program launcher. Android has no
directory picker backend here and rejects unrestricted access.

Use `files.roots` to discover opaque IDs. Pass slash-separated relative UTF-8
paths and an empty path for the root. Links, special files and multiply linked
files cannot be opened. Page `list-directory` in batches of 1–256 names. Use
`metadata` and bounded `read-at` calls. To patch a file, use `begin-write`,
`append` chunks, then `finish` to publish by sibling rename, or `abort`.
Failed appends invalidate the write. At most 16 writes can be pending per store.
Access is rechecked on each operation, including publication. Already admitted
calls can finish. Abandoned temporary files are removed on normal teardown.

Both kinds of resource approval are local to the recipient scope, instance,
component and exact artifact. A new recipient build needs separate approval.
The selected Host shell with `runtime-policy-write` can confirm an individual source with
`runtime-policy.approve-property-source`, review redacted approvals and revoke them
via `runtime-policy.list-resource-approvals` and `revoke-resource`.

The model is intentionally reduced: one World per database with four tables, no durable
command ledger or receipts, no event log or replay, no jobs/outbox, and no actor control
grants. The World runtime-signal bridge has been retired. Property names are flat identifiers, and
`player`/`npc` are ordinary extension properties with no Core ownership semantics.

## Guest command completion

WASM `world-data.submit` returns a ticket after queue admission. Keep it and use
`poll` on a later short callback: pending is not a COMMIT acknowledgement. Terminal
committed/failed consumes the ticket. `close` releases receiver/quota without
cancelling work. Up to 16 unconsumed tickets belong to one exact activation; stop,
trap and reload invalidate them. Unavailable can mean the outcome is unknown;
re-read known item IDs instead of automatically retrying a mutation. The Core
stores no durable command receipt. Hosted World-data remains unavailable.

## Lifecycle

The Extension Engine owns creation, ordering, rollback, and cleanup. A
component only registers its capabilities and participates in the lifecycle:

```rust
use rintawa_sdk::prelude::*;

pub struct ChatRuntime {
    id: ComponentId,
}

impl ChatRuntime {
    pub fn new() -> Self {
        Self {
            id: ComponentId::from("runtime"),
        }
    }
}

impl Component for ChatRuntime {
    fn id(&self) -> &ComponentId {
        &self.id
    }

    fn register(&mut self, ctx: &mut dyn RegistrationContext) -> ExtensionResult<()> {
        ctx.register(ContributionDescriptor::new(
            "chat.system",
            ContributionKind::system(),
        ))?;
        Ok(())
    }
}
```

The first engine milestone is intentionally small: parse this manifest,
register a component, observe its registered contributions, start it, and
remove those contributions after `stop` during deactivation.

[`Component`]: https://docs.rs/rintawa-sdk/latest/rintawa_sdk/traits/trait.Component.html
