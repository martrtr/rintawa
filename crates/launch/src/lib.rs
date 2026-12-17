//! Typed private pipe protocol between the supervisor and the Host bootstrap.
use rintawa_artifacts::{ArtifactDigest, ArtifactPath};
use serde::{Deserialize, Serialize};

mod installation;
mod release;
pub use installation::{Installation, PENDING};
pub use release::{
    APPLICATION, Identity, Policy, REPLACE_APPLICATION, Release, Replacement, parse_public_key,
    policy, report_build,
};

#[derive(Serialize, Deserialize)]
pub struct Frontend {
    pub id: String,
    pub digest: ArtifactDigest,
    pub executable: ArtifactPath,
    pub resources: Vec<ArtifactPath>,
    pub helpers: Vec<ArtifactPath>,
    pub wait_for_ready: bool,
}

/// Only these messages can reach the selected component.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Presentation {
    Started { shell: bool },
    Endpoint { port: u16, fragment: Option<String> },
    Activate,
}

#[derive(Serialize, Deserialize)]
pub enum Command {
    Launch {
        terminal: bool,
        frontend: Option<Frontend>,
        policy: Option<Box<Policy>>,
    },
    Present(Presentation),
    Prepare {
        ticket: u64,
        replacement: Replacement,
    },
    Discard {
        ticket: u64,
    },
    Restart,
    Install {
        ticket: u64,
    },
}

#[derive(Serialize, Deserialize)]
pub enum Reply {
    Start {
        updates: bool,
    },
    Activate,
    Prepared {
        ticket: u64,
        result: Result<u64, String>,
    },
}
