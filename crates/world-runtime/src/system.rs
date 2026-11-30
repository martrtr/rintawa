//! Command System contract used by the world runtime.

use rintawa_sdk::world::SchemaKey;
use rintawa_world::{WorldCommand, WorldTransaction};

use crate::{SystemResult, WorldSnapshot};

/// Deterministic command evaluator for one exact versioned command schema.
///
/// Systems read a pinned, property-owner-scoped snapshot and return one atomic
/// item/property change set. The exact instance owner comes from the registered
/// Host-bound target activation, never a guest-supplied command payload. They must
/// not perform irreversible external side effects during evaluation:
/// the runtime validates the change set and commits it as one SQLite transaction.
/// Any external work belongs outside authoritative command evaluation.
///
/// Implement this at the feature owner boundary. Host activation registers the
/// evaluator with [`crate::WorldRuntimeBuilder::register_system`]; the runtime
/// invokes it on the single writer and owns validation/commit. Consumers submit
/// commands rather than calling `evaluate` to mutate storage. A failed evaluation
/// produces no proposed commit; successful evaluation alone is not commit success.
pub trait WorldSystem: Send + Sync + 'static {
    /// Returns the exact command schema owned by this System.
    fn command_schema(&self) -> &SchemaKey;

    /// Evaluates one command against a fixed snapshot.
    ///
    /// # Errors
    ///
    /// Returns a domain rejection, read failure, or System execution failure.
    fn evaluate(
        &self,
        snapshot: &WorldSnapshot,
        command: &WorldCommand,
    ) -> SystemResult<WorldTransaction>;
}
