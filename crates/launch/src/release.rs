//! Application identity shared by the two executables and advisory package inventory.
use rintawa_artifacts::ArtifactDigest;
use serde::{Deserialize, Serialize};
use std::env;

pub const APPLICATION: &str = "rintawa.application@1";
pub const REPLACE_APPLICATION: &str = "rintawa.application.replace";

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub version: String,
    pub build: u64,
    pub commit: String,
    pub channel: String,
    pub platform: String,
}

impl Identity {
    pub fn valid(&self) -> bool {
        self.build > 0
            && self.commit.len() == 40
            && self
                .commit
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            && [&self.version, &self.platform, &self.channel]
                .into_iter()
                .all(|s| {
                    !s.is_empty()
                        && s.len() <= 64
                        && s.bytes().all(|b| {
                            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+')
                        })
                })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    pub identity: Identity,
    pub core: ArtifactDigest,
    pub launcher: ArtifactDigest,
}

/// A bare digest requests a forward update. Exact replacements bind the caller's
/// chosen identity to a particular archive, regardless of its version scheme.
#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Replacement {
    Newer(ArtifactDigest),
    Exact {
        digest: ArtifactDigest,
        target: Box<Identity>,
    },
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct Policy {
    pub key: [u8; 32],
    pub identity: Identity,
}

pub fn parse_public_key(key: &str) -> Option<[u8; 32]> {
    if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = [0; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&key[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

/// Distributors opt both executables into the same trust domain.
pub fn policy(enabled: bool) -> Option<Policy> {
    if !enabled {
        return None;
    }
    let key = option_env!("RINTAWA_UPDATE_KEY")?;
    let bytes = parse_public_key(key)?;
    let identity = Identity {
        version: env!("CARGO_PKG_VERSION").into(),
        build: option_env!("RINTAWA_BUILD_NUMBER")?.parse().ok()?,
        commit: option_env!("RINTAWA_BUILD_COMMIT")?.into(),
        channel: option_env!("RINTAWA_BUILD_CHANNEL")?.into(),
        platform: format!("{}-{}", env::consts::OS, env::consts::ARCH),
    };
    identity.valid().then_some(Policy {
        key: bytes,
        identity,
    })
}

/// The supervisor probes signed candidates before opening a Home or starting services.
pub fn report_build(role: &str, enabled: bool) -> std::io::Result<bool> {
    let mut args = env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--build-info")) || args.next().is_some()
    {
        return Ok(false);
    }
    serde_json::to_writer(std::io::stdout().lock(), &(role, policy(enabled)))?;
    Ok(true)
}
