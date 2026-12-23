//! Explicit owner-declared instance links; no arbitrary UUID/string rewriting.
use crate::templates::{PORTABILITY, PORTABILITY_LIMIT, Portability, invalid};
use crate::{ActivationRecord, HostHome, HostResult};
use rintawa_artifacts::ArtifactPath;
use rintawa_storage::SqliteWorldStorage;
use rintawa_world::{StateChange, WorldTransaction};
use std::collections::BTreeMap;

pub(super) fn valid_path(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= 256
        && path.split('/').skip(1).count() <= 32
        && path.split('/').skip(1).all(|token| {
            !token.is_empty() && {
                let mut bytes = token.bytes();
                while let Some(b) = bytes.next() {
                    if b == b'~' && !matches!(bytes.next(), Some(b'0' | b'1')) {
                        return false;
                    }
                }
                true
            }
        })
}
fn rewrite(
    value: &mut serde_json::Value,
    tokens: &[String],
    mapping: &BTreeMap<String, String>,
) -> HostResult<()> {
    if tokens.is_empty() {
        if value.is_null() {
            return Ok(());
        }
        let old = value
            .as_str()
            .ok_or_else(|| invalid("instance reference must be a string or null"))?;
        let next = mapping
            .get(old)
            .ok_or_else(|| invalid(format!("unresolved portable instance reference {old}")))?;
        *value = serde_json::Value::String(next.clone());
        return Ok(());
    }
    let (token, rest) = tokens.split_first().unwrap();
    if token == "*" {
        let rows = value
            .as_array_mut()
            .ok_or_else(|| invalid("instance-reference wildcard requires an array"))?;
        for row in rows {
            rewrite(row, rest, mapping)?
        }
    } else if let Some(fields) = value.as_object_mut() {
        if let Some(child) = fields.get_mut(token) {
            rewrite(child, rest, mapping)?
        }
    } else {
        return Err(invalid("invalid instance-reference path traversal"));
    }
    Ok(())
}
impl HostHome {
    pub(super) fn rewrite_portable_instances(
        &self,
        storage: &SqliteWorldStorage,
        activations: &[ActivationRecord],
        mapping: &BTreeMap<String, String>,
    ) -> HostResult<()> {
        let mut declarations = BTreeMap::new();
        for activation in activations {
            let mut archive = self.store.open_artifact(&activation.artifact)?;
            let path = ArtifactPath::parse(PORTABILITY)?;
            if !archive.contains(&path) {
                continue;
            }
            let metadata: Portability =
                Portability::parse(&archive.read_with_limit(&path, PORTABILITY_LIMIT)?)
                    .map_err(invalid)?;
            metadata.validate().map_err(invalid)?;
            for declaration in metadata.properties {
                declarations.insert(declaration.key, declaration.instance_refs);
            }
        }
        let state = storage.load_session()?;
        let snapshot = storage.snapshot()?;
        for definition in state.properties().iter() {
            let Some(paths) = declarations
                .get(&definition.key().to_string())
                .filter(|paths| !paths.is_empty())
            else {
                continue;
            };
            let tokens: Vec<Vec<String>> = paths
                .iter()
                .map(|p| {
                    p.split('/')
                        .skip(1)
                        .map(|t| t.replace("~1", "/").replace("~0", "~"))
                        .collect()
                })
                .collect();
            let mut after = None;
            loop {
                let rows = snapshot.find_properties(definition.key(), after, 1)?;
                let Some(row) = rows.first() else { break };
                let mut value = row.data().clone();
                for path in &tokens {
                    rewrite(&mut value, path, mapping)?
                }
                let mut tx = WorldTransaction::new();
                tx.push_change(StateChange::SetProperty {
                    item: row.item(),
                    key: definition.key().clone(),
                    data: value,
                });
                tx.validate(state.properties())
                    .map_err(|e| invalid(e.to_string()))?;
                storage.apply(&tx)?;
                after = Some(row.item());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn only_explicit_instance_fields_are_rewritten() {
        let mut value = json!({"bindings":[{"instanceId":"old","itemId":"old"}],"optional":null});
        let map = BTreeMap::from([("old".into(), "new".into())]);
        rewrite(
            &mut value,
            &["bindings".into(), "*".into(), "instanceId".into()],
            &map,
        )
        .unwrap();
        assert_eq!(value["bindings"][0]["instanceId"], "new");
        assert_eq!(value["bindings"][0]["itemId"], "old");
        assert!(
            rewrite(
                &mut value,
                &["bindings".into(), "*".into(), "itemId".into()],
                &BTreeMap::new()
            )
            .is_err()
        );
        assert!(valid_path("/bindings/*/target/instanceId"));
        assert!(!valid_path("/bad~2escape"));
    }
}
