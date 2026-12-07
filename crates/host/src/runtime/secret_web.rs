//! Native worker boundary for Web secret administration. No value-read operation exists.
use crate::runtime::LocalHostAccess;

#[cfg(test)]
mod tests;
use crate::{SecretReadGrant, SecretStorageError};
use rintawa_extension_engine::{
    HostAccessError, HostAccessResult, LivePolicyTarget, SecretAccess, SecretSlotAuthority,
};
use rintawa_sdk::secrets::{SecretPath, SecretValue};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Default)]
pub(super) struct Operations(Mutex<Book>);
#[derive(Default)]
struct Book {
    next: u64,
    entries: HashMap<u64, Operation>,
}
struct Operation {
    owner: LivePolicyTarget,
    cancelled: Arc<AtomicBool>,
    released: bool,
    result: Arc<Mutex<Option<Result<Value, String>>>>,
    prompt: Option<Arc<Prompt>>,
}
struct Prompt {
    authority: SecretSlotAuthority,
    expires: Instant,
    cancelled: Arc<AtomicBool>,
    binding: AtomicBool,
    outcome: Mutex<Option<&'static str>>,
}
impl Prompt {
    fn check_lifetime(&self) -> HostAccessResult<()> {
        if Instant::now() >= self.expires {
            self.cancelled.store(true, Ordering::Release);
        }
        if self.cancelled.load(Ordering::Acquire) {
            return Err(HostAccessError::Rejected);
        }
        Ok(())
    }
    fn check(&self) -> HostAccessResult<()> {
        self.check_lifetime()?;
        self.authority.validate()
    }
}
#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "kebab-case", deny_unknown_fields)]
enum Request {
    List {
        offset: u32,
    },
    Consumers {
        offset: u32,
    },
    Create {
        label: String,
        value: String,
    },
    Rename {
        id: Uuid,
        revision: u64,
        label: String,
    },
    Replace {
        id: Uuid,
        revision: u64,
        value: String,
    },
    Delete {
        id: Uuid,
        revision: u64,
    },
    Bind {
        target: LivePolicyTarget,
        slot: SecretPath,
        id: Uuid,
    },
    Disconnect {
        grant: SecretReadGrant,
    },
    InspectPrompt {
        prompt: String,
    },
    BindPrompt {
        prompt: String,
        id: Uuid,
    },
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CredentialIntent {
    component_id: String,
    slot: SecretPath,
    credential: CredentialRequest,
}
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case", deny_unknown_fields)]
enum CredentialRequest {
    List {
        offset: u32,
    },
    Create {
        label: String,
        value: String,
        #[serde(default)]
        automatic: bool,
        #[serde(default)]
        display: crate::shared_secrets::SecretDisplay,
    },
    Edit {
        id: Uuid,
        revision: u64,
        label: String,
        value: Option<String>,
        display: Option<crate::shared_secrets::SecretDisplay>,
    },
    Delete {
        id: Uuid,
        revision: u64,
    },
    Select {
        id: Uuid,
    },
    Clear,
}

fn fail(e: HostAccessError) -> String {
    match e {
        HostAccessError::Rejected => "stale",
        HostAccessError::NotFound => "not-found",
        _ => "unavailable",
    }
    .into()
}
fn storage(e: SecretStorageError) -> String {
    match e {
        SecretStorageError::InvalidInput => "invalid-request",
        SecretStorageError::NotFound => "not-found",
        SecretStorageError::RevisionConflict => "revision-conflict",
        SecretStorageError::QuotaExceeded => "quota-exceeded",
        SecretStorageError::DurabilityUnknown => "durability-unknown",
        _ => "unavailable",
    }
    .into()
}
fn page<T: serde::Serialize>(items: Vec<T>, offset: u32) -> Result<Value, String> {
    let total = items.len();
    let offset = offset as usize;
    if offset > total {
        return Err("invalid-request".into());
    }
    let mut rows = Vec::new();
    for item in items.into_iter().skip(offset).take(32) {
        let row = serde_json::to_value(item).map_err(|_| "unavailable")?;
        rows.push(row);
        if serde_json::to_vec(&rows).map_err(|_| "unavailable")?.len() > 56 * 1024 {
            rows.pop();
            break;
        }
    }
    Ok(json!({"items":rows,"nextOffset":offset+rows.len(),"total":total}))
}
impl Operations {
    pub(super) fn shutdown(&self) {
        if let Ok(book) = self.0.lock() {
            for op in book.entries.values() {
                op.cancelled.store(true, Ordering::Release);
            }
        }
    }
}
impl SecretAccess for LocalHostAccess {
    fn begin(
        self: Arc<Self>,
        owner: &LivePolicyTarget,
        request: &str,
        mut prompt: Option<SecretSlotAuthority>,
        cancelled: Arc<AtomicBool>,
    ) -> HostAccessResult<u64> {
        if request.len() > 60 * 1024 {
            return Err(HostAccessError::MessageTooLarge);
        }
        let scoped = if prompt.as_ref().is_some_and(|a| {
            a.required_permission()
                == rintawa_sdk::runtime_permissions::RuntimePermission::CredentialManage
        }) {
            let intent: CredentialIntent =
                serde_json::from_str(request).map_err(|_| HostAccessError::InvalidRequest)?;
            let authority = prompt.as_ref().ok_or(HostAccessError::Rejected)?;
            if intent.component_id != authority.target().component_id
                || intent.slot != *authority.slot()
            {
                return Err(HostAccessError::Rejected);
            }
            Some(intent.credential)
        } else {
            if let Some(authority) = prompt.as_ref() {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct PickerIntent {
                    component_id: String,
                    slot: SecretPath,
                }
                let intent: PickerIntent =
                    serde_json::from_str(request).map_err(|_| HostAccessError::InvalidRequest)?;
                if intent.component_id != authority.target().component_id
                    || intent.slot != *authority.slot()
                {
                    return Err(HostAccessError::Rejected);
                }
            }
            None
        };
        let credential_authority = if scoped.is_some() {
            prompt.take()
        } else {
            None
        };
        let parsed = if prompt.is_none() && scoped.is_none() {
            Some(
                serde_json::from_str::<Request>(request)
                    .map_err(|_| HostAccessError::InvalidRequest)?,
            )
        } else {
            None
        };
        // Bound input validation happens before worker admission and before any storage change.
        if let Some(Request::Create { label, value }) = &parsed
            && (label.is_empty() || label.len() > 128 || value.is_empty() || value.len() > 65536)
        {
            return Err(HostAccessError::InvalidRequest);
        }
        if let Some(Request::Replace { value, .. }) = &parsed
            && (value.is_empty() || value.len() > 65536)
        {
            return Err(HostAccessError::InvalidRequest);
        }
        let result = Arc::new(Mutex::new(None));
        let mut book = self
            .secret_operations
            .0
            .lock()
            .map_err(|_| HostAccessError::Unavailable)?;
        book.entries.retain(|_, op| {
            !op.released
                || op.prompt.as_ref().map_or_else(
                    || !op.result.lock().is_ok_and(|r| r.is_some()),
                    |p| Arc::strong_count(p) > 1,
                )
        });
        if prompt.is_some() {
            if book
                .entries
                .values()
                .filter(|op| op.prompt.is_some())
                .count()
                >= 16
                || book
                    .entries
                    .values()
                    .any(|op| op.prompt.is_some() && op.owner == *owner)
            {
                return Err(HostAccessError::QueueFull);
            }
        } else if book
            .entries
            .values()
            .filter(|op| op.prompt.is_none() && op.owner == *owner)
            .count()
            >= 8
        {
            return Err(HostAccessError::QueueFull);
        }
        book.next = book
            .next
            .checked_add(1)
            .ok_or(HostAccessError::Unavailable)?;
        let handle = book.next;
        let prompt = prompt.map(|authority| {
            Arc::new(Prompt {
                authority,
                expires: Instant::now() + Duration::from_secs(300),
                cancelled: cancelled.clone(),
                binding: AtomicBool::new(false),
                outcome: Mutex::new(None),
            })
        });
        book.entries.insert(
            handle,
            Operation {
                owner: owner.clone(),
                cancelled: cancelled.clone(),
                released: false,
                result: result.clone(),
                prompt,
            },
        );
        drop(book);
        if parsed.is_some() || scoped.is_some() {
            let access = self.clone();
            let owner = owner.clone();
            if std::thread::Builder::new()
                .name("secret-operation".into())
                .spawn(move || {
                    let outcome = if cancelled.load(Ordering::Acquire) {
                        Err("cancelled".into())
                    } else {
                        match (parsed, scoped, credential_authority) {
                            (Some(request), None, None) => {
                                access.perform_secret(&owner, request, &cancelled)
                            }
                            (None, Some(request), Some(authority)) => {
                                access.perform_credential(&authority, request, &cancelled)
                            }
                            _ => Err("invalid-request".into()),
                        }
                    };
                    if let Ok(mut slot) = result.lock() {
                        *slot = Some(outcome);
                    }
                })
                .is_err()
            {
                self.secret_operations
                    .0
                    .lock()
                    .map_err(|_| HostAccessError::Unavailable)?
                    .entries
                    .remove(&handle);
                return Err(HostAccessError::Unavailable);
            }
        }
        Ok(handle)
    }
    fn status(&self, owner: &LivePolicyTarget, handle: u64) -> HostAccessResult<String> {
        let book = self
            .secret_operations
            .0
            .lock()
            .map_err(|_| HostAccessError::Unavailable)?;
        let op = book
            .entries
            .get(&handle)
            .filter(|op| op.owner == *owner && !op.released)
            .ok_or(HostAccessError::NotFound)?;
        let value = if let Some(prompt) = &op.prompt {
            let outcome = *prompt
                .outcome
                .lock()
                .map_err(|_| HostAccessError::Unavailable)?;
            if let Some(outcome) = outcome {
                json!({"status":"completed","result":{"outcome":outcome}})
            } else {
                match prompt.check() {
                    Ok(()) => json!({"status":"pending"}),
                    Err(HostAccessError::Rejected) => {
                        json!({"status":"completed","result":{"outcome":"stale"}})
                    }
                    Err(error) => return Err(error),
                }
            }
        } else {
            match &*op.result.lock().map_err(|_| HostAccessError::Unavailable)? {
                None => json!({"status":"pending"}),
                Some(Ok(result)) => json!({"status":"completed","result":result}),
                Some(Err(code)) => json!({"status":"failed","code":code}),
            }
        };
        let encoded = serde_json::to_string(&value).map_err(|_| HostAccessError::Unavailable)?;
        if encoded.len() > 60 * 1024 {
            return Err(HostAccessError::MessageTooLarge);
        }
        Ok(encoded)
    }
    fn close(&self, owner: &LivePolicyTarget, handle: u64, release: bool) -> HostAccessResult<()> {
        let mut book = self
            .secret_operations
            .0
            .lock()
            .map_err(|_| HostAccessError::Unavailable)?;
        let op = book
            .entries
            .get_mut(&handle)
            .filter(|op| op.owner == *owner)
            .ok_or(HostAccessError::NotFound)?;
        op.cancelled.store(true, Ordering::Release);
        op.released |= release;
        if release
            && (op
                .prompt
                .as_ref()
                .is_some_and(|p| Arc::strong_count(p) == 1)
                || op.result.lock().is_ok_and(|r| r.is_some()))
        {
            book.entries.remove(&handle);
        }
        Ok(())
    }
}
impl LocalHostAccess {
    fn retained_prompt(&self, handle: &str) -> HostAccessResult<Arc<Prompt>> {
        let id = handle
            .parse::<u64>()
            .map_err(|_| HostAccessError::InvalidRequest)?;
        self.secret_operations
            .0
            .lock()
            .map_err(|_| HostAccessError::Unavailable)?
            .entries
            .get(&id)
            .filter(|op| !op.released)
            .and_then(|op| op.prompt.clone())
            .ok_or(HostAccessError::NotFound)
    }
    fn perform_credential(
        &self,
        authority: &SecretSlotAuthority,
        request: CredentialRequest,
        cancelled: &AtomicBool,
    ) -> Result<Value, String> {
        if cancelled.load(Ordering::Acquire) {
            return Err("cancelled".into());
        }
        // Metadata fences can be held by a concurrent settings/model read. Wait only
        // before mutation admission; never replay a storage or binding commit.
        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            if cancelled.load(Ordering::Acquire) {
                return Err("cancelled".into());
            }
            match authority.validate() {
                Ok(()) => break,
                Err(HostAccessError::Unavailable) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(error) => return Err(fail(error)),
            }
        }
        let target = authority.target();
        // Persisted Host identity survives an explicit update of this instance.
        // Neither package IDs nor caller-supplied labels establish collection ownership.
        let shared = authority
            .shared_namespace(!matches!(&request, CredentialRequest::List { .. }))
            .map_err(fail)?;
        let collection = if let Some(namespace) = &shared {
            namespace.clone()
        } else {
            serde_json::to_string(&(
                &target.scope_id,
                &target.instance_id,
                &target.component_id,
                authority.slot(),
            ))
            .map_err(|_| "unavailable")?
        };
        let store = self.secrets.as_ref().ok_or("unavailable")?;
        let check = |id| -> Result<(), String> {
            if store
                .list()
                .map_err(storage)?
                .iter()
                .any(|e| e.id == id && e.collection.as_deref() == Some(&collection))
            {
                Ok(())
            } else {
                Err("not-found".into())
            }
        };
        let selected_entry = || -> Result<Option<Uuid>, String> {
            if let Some(namespace) = &shared {
                return store.selected_in(namespace).map_err(storage);
            }

            Ok(self
                .home()
                .map_err(fail)?
                .list_secret_consumers()
                .map_err(|_| "unavailable")?
                .into_iter()
                .find(|g| {
                    g.scope_id.as_str() == target.scope_id
                        && g.instance_id.as_str() == target.instance_id
                        && g.component_id.as_str() == target.component_id
                        && g.path == *authority.slot()
                })
                .and_then(|g| g.entry_id))
        };
        match request {
            CredentialRequest::List { offset } => {
                let all = store.list().map_err(storage)?;
                let entries: Vec<_> = all
                    .clone()
                    .into_iter()
                    .filter(|e| e.collection.as_deref() == Some(&collection))
                    .collect();
                let selected = selected_entry()?;
                let mut result = page(entries, offset)?;
                result["selected"] = json!(selected);
                result["selectedEntry"] = json!(all.iter().find(|e| Some(e.id) == selected));
                if let Some(items) = result["items"].as_array_mut() {
                    for item in items {
                        item["owned"] = json!(true);
                    }
                }
                Ok(result)
            }
            CredentialRequest::Create {
                label,
                value,
                automatic,
                display,
            } => {
                let entry = store
                    .create_in(
                        &label,
                        &SecretValue::new(value),
                        Some(&collection),
                        automatic,
                        display,
                    )
                    .map_err(storage)?;
                Ok(json!(entry))
            }
            CredentialRequest::Edit {
                id,
                revision,
                label,
                value,
                display,
            } => {
                let value = value.map(SecretValue::new);
                Ok(json!(
                    store
                        .edit_in(
                            id,
                            revision,
                            Some(&label),
                            value.as_ref(),
                            Some(&collection),
                            display,
                        )
                        .map_err(storage)?
                ))
            }
            CredentialRequest::Delete { id, revision } => {
                store
                    .remove_in(id, revision, Some(&collection))
                    .map_err(storage)?;
                Ok(json!({}))
            }
            CredentialRequest::Clear => {
                let namespace = shared.as_deref().ok_or("invalid-request")?;
                if cancelled.load(Ordering::Acquire) {
                    return Err("cancelled".into());
                }
                authority.shared_namespace(true).map_err(fail)?;
                store.clear_in(namespace).map_err(storage)?;
                Ok(json!({}))
            }
            CredentialRequest::Select { id } => {
                // A trusted picker may already have bound a foreign collection entry.
                // Keeping that exact selection is not permission to administer it.
                if selected_entry()? == Some(id) {
                    return Ok(json!({}));
                }
                if let Some(namespace) = &shared {
                    if cancelled.load(Ordering::Acquire) {
                        return Err("cancelled".into());
                    }
                    authority.shared_namespace(true).map_err(fail)?;
                    store.select_in(namespace, id, true).map_err(storage)?;
                    return Ok(json!({}));
                }
                check(id)?;
                self.bind_secret_selection(
                    authority.target(),
                    authority.slot().clone(),
                    id,
                    Some(authority),
                    Some(cancelled),
                )
                .map_err(fail)?;
                Ok(json!({}))
            }
        }
    }

    fn perform_secret(
        &self,
        owner: &LivePolicyTarget,
        request: Request,
        cancelled: &AtomicBool,
    ) -> Result<Value, String> {
        // This is native commit admission: revalidate the actual admin activation and live grant.
        self.policy_control()
            .map_err(fail)?
            .admit_secret_management(owner, cancelled)
            .map_err(fail)?;
        let store = self.secrets.as_ref().ok_or("unavailable")?;
        let value = match request {
            Request::List { offset } => {
                let mut value = page(store.list().map_err(storage)?, offset)?;
                value["backend"] = json!(store.backend_name());
                value
            }
            Request::Consumers { offset } => page(
                self.home()
                    .map_err(fail)?
                    .list_secret_consumers()
                    .map_err(|_| "unavailable")?,
                offset,
            )?,
            Request::Create { label, value } => json!(
                store
                    .create(&label, &SecretValue::new(value))
                    .map_err(storage)?
            ),
            Request::Rename {
                id,
                revision,
                label,
            } => {
                store
                    .edit(id, revision, Some(&label), None)
                    .map_err(storage)?;
                json!({})
            }
            Request::Replace {
                id,
                revision,
                value,
            } => {
                store
                    .edit(id, revision, None, Some(&SecretValue::new(value)))
                    .map_err(storage)?;
                json!({})
            }
            Request::Delete { id, revision } => {
                store.remove(id, revision).map_err(storage)?;
                json!({})
            }
            Request::Bind { target, slot, id } => {
                self.bind_secret_selection(&target, slot, id, None, Some(cancelled))
                    .map_err(fail)?;
                json!({})
            }
            Request::Disconnect { grant } => {
                self.disconnect_secret_consumer(&grant, cancelled)
                    .map_err(fail)?;
                json!({})
            }
            Request::InspectPrompt { prompt } => {
                let prompt = self.retained_prompt(&prompt).map_err(fail)?;
                prompt.check().map_err(fail)?;
                let target = prompt.authority.target();
                let requester = prompt.authority.requester_target();
                let manifest = self
                    .home()
                    .map_err(fail)?
                    .extension_manifest(&requester.artifact.parse().map_err(|_| "stale")?)
                    .map_err(|_| "unavailable")?;
                json!({"target":target,"requester":requester,"slot":prompt.authority.slot(),"packageId":manifest.id,"packageName":manifest.name})
            }
            Request::BindPrompt { prompt, id } => {
                let prompt = self.retained_prompt(&prompt).map_err(fail)?;
                prompt.check_lifetime().map_err(fail)?;
                if prompt.binding.swap(true, Ordering::AcqRel) {
                    return Err("stale".into());
                }
                let result = (|| {
                    if let Some(namespace) = prompt.authority.shared_namespace(true)? {
                        self.secrets
                            .as_ref()
                            .ok_or(HostAccessError::Unavailable)?
                            .select_in(&namespace, id, false)
                            .map_err(|_| HostAccessError::Unavailable)
                    } else {
                        self.bind_secret_selection(
                            prompt.authority.target(),
                            prompt.authority.slot().clone(),
                            id,
                            Some(&prompt.authority),
                            Some(&prompt.cancelled),
                        )
                    }
                })();
                match result {
                    Ok(()) => {
                        *prompt.outcome.lock().map_err(|_| "unavailable")? = Some("bound");
                        json!({})
                    }
                    Err(e) => {
                        prompt.binding.store(false, Ordering::Release);
                        return Err(fail(e));
                    }
                }
            }
        };
        Ok(value)
    }
}
