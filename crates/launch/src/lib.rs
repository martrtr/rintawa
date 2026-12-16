//! Typed private pipe protocol between the supervisor and the Host bootstrap.
use rintawa_artifacts::{ArtifactDigest, ArtifactPath};
use serde::{Deserialize, Serialize};

pub const REPLACE_CORE: &str = "rintawa.core.replace";

/// Distributors opt both executables into the same trust domain.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct Policy {
    pub key: [u8; 32],
    pub build: u64,
}
pub fn policy(enabled: bool) -> Option<Policy> {
    if !enabled {
        return None;
    }
    let hex = option_env!("RINTAWA_UPDATE_KEY")?;
    if hex.len() != 64 || !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut key = [0; 32];
    for (i, b) in key.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(Policy {
        key,
        build: option_env!("RINTAWA_BUILD_NUMBER")?.parse().ok()?,
    })
}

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
        policy: Option<Policy>,
    },
    Present(Presentation),
    Prepare {
        ticket: u64,
        digest: ArtifactDigest,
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
