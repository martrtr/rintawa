//! Host-controlled runtime permissions requested by extension components.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

/// Coarse runtime capability that a component may request from the host.
///
/// A manifest request never grants access by itself. The host must explicitly
/// approve the exact permission for the concrete component principal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimePermission {
    /// Allows requesting a trusted secret picker; grants no secret administration.
    SecretPrompt,
    /// Read or generate private random secrets scoped to this component.
    ComponentSecret,
    /// Allows write-only management of a sibling slot’s own credential collection.
    CredentialManage,
    /// Allows baseline administration of shared secret metadata, input and bindings.
    SecretManage,
    /// Allows owner-scoped cooperative background task scheduling.
    BackgroundTask,
    /// Reads published baseline settings or, with world-session-read, matching World publications.
    PublishedPreferenceRead,
    /// Reads a shared credential slot of the exact verified baseline publisher.
    SharedCredentialRead,
    /// Updates matching baseline settings or publishes the current World’s own value.
    PublishedPreferenceWrite,
    /// Allows binding a TCP listener only on the local loopback interface.
    LoopbackListen,
    /// Allows opening a TCP connection only to the local loopback interface.
    LoopbackConnect,
    /// Allows bounded outbound HTTPS GET requests through the host HTTP client.
    HttpFetch,
    /// Allows bounded asynchronous outbound HTTPS requests with explicit host grants.
    HttpRequest,
    /// Open outbound WebSockets. Local endpoints also require loopback-connect.
    WebsocketConnect,
    /// Allow cleartext public WebSockets in addition to websocket-connect.
    WebsocketInsecure,
    /// Allows importing validated RTW bytes into the local immutable artifact store.
    ArtifactImport,
    /// Allows importing bounded immutable raw assets into the local asset store.
    AssetImport,
    /// Allows reading known exact refs from the installation-wide immutable asset CAS.
    AssetRead,
    /// Allows creating bounded ephemeral user-selected resources for semantic import workflows.
    UserResourceImport,
    /// Allows reading exact opaque ephemeral resources explicitly passed to the component.
    UserResourceRead,
    /// Allows reading the persistent world catalog and runtime lifecycle status.
    WorldSessionRead,
    /// Allows creating worlds and requesting active/inactive world lifecycle transitions.
    WorldSessionWrite,
    /// Allows reading the selected host composition without mutating it.
    CompositionRead,
    /// Allows changing exact artifact selections and enabled state in host composition.
    CompositionWrite,
    /// Allows inspecting requested/granted runtime permission policy for baseline components.
    RuntimePolicyRead,
    /// Allows granting/revoking requested runtime permissions for exact baseline components.
    RuntimePolicyWrite,
    /// Invoke only separately authorized actions bound to this exact Host component.
    NativeAction,
    /// Use only separately approved filesystem roots, with their exact rights.
    FileAccess,
    /// Read public properties only from additional scopes explicitly approved by the Host.
    ScopedPropertyRead,
}

impl fmt::Display for RuntimePermission {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SecretManage => formatter.write_str("secret-manage"),
            Self::ComponentSecret => formatter.write_str("component-secret"),
            Self::SecretPrompt => formatter.write_str("secret-prompt"),
            Self::CredentialManage => formatter.write_str("credential-manage"),
            Self::PublishedPreferenceRead => formatter.write_str("published-preference-read"),
            Self::SharedCredentialRead => formatter.write_str("shared-credential-read"),
            Self::PublishedPreferenceWrite => formatter.write_str("published-preference-write"),
            Self::BackgroundTask => formatter.write_str("background-task"),
            Self::LoopbackListen => formatter.write_str("loopback-listen"),
            Self::LoopbackConnect => formatter.write_str("loopback-connect"),
            Self::HttpFetch => formatter.write_str("http-fetch"),
            Self::WebsocketConnect => formatter.write_str("websocket-connect"),
            Self::WebsocketInsecure => formatter.write_str("websocket-insecure"),
            Self::HttpRequest => formatter.write_str("http-request"),
            Self::ArtifactImport => formatter.write_str("artifact-import"),
            Self::AssetImport => formatter.write_str("asset-import"),
            Self::AssetRead => formatter.write_str("asset-read"),
            Self::UserResourceImport => formatter.write_str("user-resource-import"),
            Self::UserResourceRead => formatter.write_str("user-resource-read"),
            Self::WorldSessionRead => formatter.write_str("world-session-read"),
            Self::WorldSessionWrite => formatter.write_str("world-session-write"),
            Self::CompositionRead => formatter.write_str("composition-read"),
            Self::CompositionWrite => formatter.write_str("composition-write"),
            Self::RuntimePolicyRead => formatter.write_str("runtime-policy-read"),
            Self::ScopedPropertyRead => formatter.write_str("scoped-property-read"),
            Self::FileAccess => formatter.write_str("file-access"),
            Self::NativeAction => formatter.write_str("native-action"),
            Self::RuntimePolicyWrite => formatter.write_str("runtime-policy-write"),
        }
    }
}

/// Error returned when textual runtime permission policy is not recognized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePermissionParseError(String);

impl fmt::Display for RuntimePermissionParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown runtime permission `{}`", self.0)
    }
}

impl std::error::Error for RuntimePermissionParseError {}

impl FromStr for RuntimePermission {
    type Err = RuntimePermissionParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "secret-manage" => Ok(Self::SecretManage),
            "component-secret" => Ok(Self::ComponentSecret),
            "secret-prompt" => Ok(Self::SecretPrompt),
            "credential-manage" => Ok(Self::CredentialManage),
            "published-preference-read" => Ok(Self::PublishedPreferenceRead),
            "shared-credential-read" => Ok(Self::SharedCredentialRead),
            "published-preference-write" => Ok(Self::PublishedPreferenceWrite),
            "background-task" => Ok(Self::BackgroundTask),
            "loopback-listen" => Ok(Self::LoopbackListen),
            "loopback-connect" => Ok(Self::LoopbackConnect),
            "http-fetch" => Ok(Self::HttpFetch),
            "websocket-connect" => Ok(Self::WebsocketConnect),
            "websocket-insecure" => Ok(Self::WebsocketInsecure),
            "http-request" => Ok(Self::HttpRequest),
            "artifact-import" => Ok(Self::ArtifactImport),
            "asset-import" => Ok(Self::AssetImport),
            "asset-read" => Ok(Self::AssetRead),
            "user-resource-import" => Ok(Self::UserResourceImport),
            "user-resource-read" => Ok(Self::UserResourceRead),
            "world-session-read" => Ok(Self::WorldSessionRead),
            "world-session-write" => Ok(Self::WorldSessionWrite),
            "composition-read" => Ok(Self::CompositionRead),
            "composition-write" => Ok(Self::CompositionWrite),
            "runtime-policy-read" => Ok(Self::RuntimePolicyRead),
            "scoped-property-read" => Ok(Self::ScopedPropertyRead),
            "file-access" => Ok(Self::FileAccess),
            "native-action" => Ok(Self::NativeAction),
            "runtime-policy-write" => Ok(Self::RuntimePolicyWrite),
            _ => Err(RuntimePermissionParseError(value.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_prompt_is_an_explicit_round_trippable_permission() {
        assert_eq!(RuntimePermission::SecretManage.to_string(), "secret-manage");
        assert_eq!("secret-manage".parse(), Ok(RuntimePermission::SecretManage));
        assert_eq!(RuntimePermission::SecretPrompt.to_string(), "secret-prompt");
        assert_eq!("secret-prompt".parse(), Ok(RuntimePermission::SecretPrompt));
    }

    #[test]
    fn test_should_reject_retired_user_content_permissions() {
        for name in ["user-content-read", "user-content-write"] {
            assert!(name.parse::<RuntimePermission>().is_err());
        }
    }

    #[test]
    fn test_should_round_trip_async_http_request_permission() {
        assert_eq!(RuntimePermission::HttpRequest.to_string(), "http-request");
        assert_eq!(
            "http-request".parse::<RuntimePermission>(),
            Ok(RuntimePermission::HttpRequest)
        );
        assert_eq!(RuntimePermission::HttpFetch.to_string(), "http-fetch");
    }

    #[test]
    fn test_should_round_trip_asset_permissions() {
        assert_eq!(RuntimePermission::AssetRead.to_string(), "asset-read");
        assert_eq!(
            "asset-read".parse::<RuntimePermission>(),
            Ok(RuntimePermission::AssetRead)
        );
        assert_eq!(RuntimePermission::AssetImport.to_string(), "asset-import");
        assert_eq!(
            "asset-import".parse::<RuntimePermission>(),
            Ok(RuntimePermission::AssetImport)
        );
    }

    #[test]
    fn test_should_round_trip_user_resource_permissions() {
        for permission in [
            RuntimePermission::UserResourceImport,
            RuntimePermission::UserResourceRead,
        ] {
            let text = permission.to_string();
            assert_eq!(text.parse::<RuntimePermission>(), Ok(permission));
        }
    }
    #[test]
    fn test_should_round_trip_world_session_permissions() {
        for permission in [
            RuntimePermission::WorldSessionRead,
            RuntimePermission::WorldSessionWrite,
        ] {
            let text = permission.to_string();
            assert_eq!(text.parse::<RuntimePermission>(), Ok(permission));
        }
    }
}
