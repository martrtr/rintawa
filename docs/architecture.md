# Architecture

Rintawa is a local runtime for persistent Worlds composed from immutable extension
packages. Core owns execution, identity, transport and atomic storage. Applications
and interfaces are supplied by extensions such as [rtwKit](https://github.com/martrtr/rtwKit/blob/main/docs/architecture.md).

```mermaid
flowchart LR
    User[User] --> Host[Host]
    Host --> Engine[Extension Engine]
    Engine --> Guest[Extension components]
    Guest -->|requests| Transport[Scoped transport]
    Guest -->|commands| Writer[World writer]
    Writer --> DB[(SQLite)]
    Engine --> CAS[(RTW and asset store)]
    Guest -->|approved I/O| Services[External services]
    classDef runtime fill:#dbeafe,stroke:#2563eb,color:#172554
    classDef data fill:#dcfce7,stroke:#16a34a,color:#14532d
    class Host,Engine,Transport,Writer runtime
    class DB,CAS data
```

[C4 code map](architecture/c4.md) · [Public APIs](engineering/public-api-guide.md)

## Components

| Crate | Responsibility |
| --- | --- |
| [host](../crates/host/src/lib.rs) | Composition profiles, World lifecycle, templates, grants and secrets |
| [extension-engine](../crates/extension-engine/src/lib.rs) | Component loading, Wasmtime, contract resolution and scoped capabilities |
| [sdk](../crates/sdk/src/lib.rs) | Public identifiers, contracts, manifests and capability types |
| [world](../crates/world/src/lib.rs) | Schemas, commands and transaction data |
| [world-runtime](../crates/world-runtime/src/lib.rs) | Single-writer evaluation, snapshots and command results |
| [storage](../crates/storage/src/lib.rs) | SQLite queries, constraints and commits |
| [artifacts](../crates/artifacts/src/lib.rs) | Immutable RTW archives and content-addressed assets |

The [CLI](../apps/rintawa/src/main.rs) creates and operates a Host. The web runtime
and shell are extension packages, rather than built-in Core renderers.

## State and commands

Each World has four tables: `world`, `items`, `property_registry` and `properties`.
Objects and relations share the item namespace. Properties attach schema-validated
JSON to items; feature packages supply the domain schemas.

Host binds schema ownership from installed artifacts. Exclusive ownership is the
default; matching verified artifact/component copies may explicitly share a data
domain. Shared properties have no per-copy row isolation.

Active owners choose public (default) or private reads independently of the
stored schema. Other components can read public keys in their scope. Writes
and cascading deletions still require ownership. Baseline uses a separate
local database when components register data schemas. A separate approval
per source enables public property queries against an active World or Baseline.

Folder and cross-scope grants are local to an exact recipient build, component,
instance and scope. They are checked in addition to runtime permissions and
excluded from templates. See [SDK resource access](../crates/sdk/README.md#reading-another-scope)
for the WASM calls and local administration commands.

A command targets an exact component activation. The World writer evaluates its
System against a scoped snapshot, validates the proposed changes and commits one
SQLite transaction. Queue admission and commit are separate results. Command tickets
are transient; committed World data survives restart.

## Identity and communication

An installed instance can contain several components. A live principal adds an
activation discriminator, which changes when that component restarts. Contracts
select default providers or expose multiple implementations.

The transport supports discovery, exact authoritative calls, exact peer calls and
transient notifications. Recipient identity and scope come from Host. Feature owners
perform their own operation admission in addition to Host capability checks.

## Packages and lifecycle

Installation stores an exact RTW digest. The CLI and authorized Host extensions
can delete an exact archive only when no composition, installed template,
registered runtime consumer or in-progress publication needs it. Older-build
selection and automatic cleanup are Package Manager policy. Activation applies composition and approved
capabilities. Named slots allow multiple copies of one package. Templates remap
explicit instance references and retain portable data; local secret/network grants
are configured separately.

With `composition-read`, a Host template review also returns `sharedBuilds`
for enabled components that need a baseline publisher. Each row contains the
slot, display name and exact baseline artifact, or a null artifact if no
match is available. A different build must be the only enabled selection for
that package and match the entire manifest, including version and permissions,
as well as the portability and contract declarations.

To approve these builds for one new World, include the reviewed array in
`create-from-template-with-permissions` and bind local grants to the selected
digests. Core requires `composition-read` and explicit runtime approval,
rechecks the selection before publication and rejects stale reviews.
Omitting the array or a null artifact leaves the corresponding template
builds unchanged. Shared settings still require an exact live publisher.

The running Host applies baseline selections saved by the CLI or Package Manager.
It unloads disabled or removed instances and starts the selected exact builds.
A provider upgrade that also needs to restart active Host consumers asks for
confirmation in Package Manager. Stop dependent Worlds before changing their
Host providers. Package Manager reports changes that could not be applied.
Shared-artifact group updates within a World require a stopped World.
Stop closes admission and retires owned resources. An external effect already
accepted or a transaction already committed remains effective.
