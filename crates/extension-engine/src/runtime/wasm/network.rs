//! WASM network and bounded HTTPS host capabilities.

use std::{
    io::{ErrorKind, Read, Write},
    net::{
        IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream,
        ToSocketAddrs, UdpSocket,
    },
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};

use reqwest::{
    StatusCode,
    blocking::Client as HttpClient,
    header::{CONTENT_TYPE, LOCATION},
    redirect::Policy as RedirectPolicy,
};
use rintawa_sdk::{contracts::ComponentRef, runtime_permissions::RuntimePermission};
use tracing::warn;
use url::{Host as UrlHost, Url};

use crate::runtime::wasm::{
    HttpFetchError, HttpFetchHost, NetworkError, NetworkHost, RuntimePermissionCheck,
    WasmHostState, WitHttpResponse, WitNetworkListener, WitNetworkReadResult,
};

pub(super) enum NetworkHandleKind {
    Listener(TcpListener),
    Stream(TcpStream),
}

pub(super) struct OwnedNetworkHandle {
    pub(super) owner: ComponentRef,
    activation: u64,
    kind: Arc<Mutex<Option<NetworkHandleKind>>>,
    policy: Arc<crate::runtime_permissions::RuntimeCancellation>,
    permission: RuntimePermission,
}

impl WasmHostState {
    /// Transfer only an accepted stream, retaining its original admission token.
    pub(super) fn take_accepted_stream(
        &mut self,
        handle: u64,
        owner: &ComponentRef,
        activation: u64,
    ) -> Option<(
        TcpStream,
        Arc<crate::runtime_permissions::RuntimeCancellation>,
    )> {
        let entry = self.network_handles.get(&handle)?;
        if &entry.owner != owner
            || entry.activation != activation
            || entry.permission != RuntimePermission::LoopbackListen
            || entry.policy.is_cancelled()
        {
            return None;
        }
        let stream = {
            let mut kind = entry.kind.lock().ok()?;
            if !matches!(kind.as_ref(), Some(NetworkHandleKind::Stream(_))) {
                return None;
            }
            let NetworkHandleKind::Stream(stream) = kind.take()? else {
                return None;
            };
            stream
        };
        Some((stream, self.network_handles.remove(&handle)?.policy))
    }

    fn allocate_network_handle(
        &mut self,
        owner: ComponentRef,
        kind: NetworkHandleKind,
        permission: RuntimePermission,
    ) -> Result<u64, NetworkError> {
        let owned_count = self
            .network_handles
            .values()
            .filter(|resource| resource.owner == owner)
            .count();
        if owned_count >= self.max_network_handles {
            return Err(NetworkError::LimitExceeded);
        }

        let handle = self.next_network_handle;
        self.next_network_handle = self
            .next_network_handle
            .checked_add(1)
            .ok_or(NetworkError::Unavailable)?;
        let activation = self
            .execution_context
            .as_ref()
            .ok_or(NetworkError::PermissionDenied)?
            .principal
            .activation;
        let kind = Arc::new(Mutex::new(Some(kind)));
        let cleanup = kind.clone();
        let policy = self
            .runtime_permissions
            .register_resource(
                &owner,
                activation,
                permission,
                Some(Box::new(move || {
                    cleanup.lock().unwrap_or_else(|e| e.into_inner()).take();
                })),
            )
            .map_err(|_| NetworkError::PermissionDenied)?;
        self.network_handles.insert(
            handle,
            OwnedNetworkHandle {
                owner,
                activation,
                kind,
                policy,
                permission,
            },
        );
        Ok(handle)
    }
}

impl NetworkHost for WasmHostState {
    fn take_launch_request(&mut self) -> bool {
        self.network_access_active
            && self
                .runtime_permission_owner(RuntimePermission::LoopbackListen)
                .is_ok()
            && self.active_execution_context().is_ok_and(|ctx| {
                self.transport
                    .contexts
                    .is_launch_owner(ctx, &self.secrets, true)
            })
            && self
                .host_access
                .runtime_context
                .launcher()
                .is_some_and(|access| access.take_activation())
    }
    fn launch_ready(
        &mut self,
        listener: u64,
        fragment: Option<String>,
    ) -> Result<bool, NetworkError> {
        if !self.network_access_active {
            return Err(NetworkError::AccessNotActive);
        }
        let Some(access) = self.host_access.runtime_context.launcher() else {
            return Ok(false);
        };
        let context = self
            .active_execution_context()
            .map_err(|_| NetworkError::AccessNotActive)?;
        if !self
            .transport
            .contexts
            .is_launch_owner(context, &self.secrets, true)
            || self
                .runtime_permission_owner(RuntimePermission::LoopbackListen)
                .ok()
                .as_ref()
                != Some(&context.principal.component())
        {
            return Err(NetworkError::PermissionDenied);
        }
        if fragment.as_ref().is_some_and(|s| {
            s.is_empty()
                || s.len() > 256
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        }) {
            return Err(NetworkError::MessageTooLarge);
        }
        let resource = self
            .network_handles
            .get(&listener)
            .filter(|r| {
                r.owner == context.principal.component()
                    && r.activation == context.principal.activation
            })
            .ok_or(NetworkError::UnknownHandle)?;
        let guard = resource
            .kind
            .lock()
            .map_err(|_| NetworkError::Unavailable)?;
        if resource.policy.revoked.load(Ordering::Acquire) {
            return Err(NetworkError::PermissionDenied);
        }
        let Some(NetworkHandleKind::Listener(socket)) = guard.as_ref() else {
            return Err(NetworkError::WrongKind);
        };
        let port = socket
            .local_addr()
            .map_err(|_| NetworkError::Unavailable)?
            .port();
        access
            .ready(port, fragment)
            .map_err(|_| NetworkError::Unavailable)
    }

    fn listen_loopback(&mut self, port: u16) -> Result<WitNetworkListener, NetworkError> {
        if !self.network_access_active {
            return Err(NetworkError::AccessNotActive);
        }
        let owner = self
            .runtime_permission_owner(RuntimePermission::LoopbackListen)
            .map_err(|error| match error {
                RuntimePermissionCheck::Denied => NetworkError::PermissionDenied,
                RuntimePermissionCheck::Unavailable => NetworkError::Unavailable,
            })?;
        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        let listener = TcpListener::bind(address).map_err(|error| {
            warn!(%address, %error, "Failed to bind WASM loopback listener");
            NetworkError::Unavailable
        })?;
        listener.set_nonblocking(true).map_err(|error| {
            warn!(%address, %error, "Failed to make WASM loopback listener nonblocking");
            NetworkError::Unavailable
        })?;
        let bound_port = listener
            .local_addr()
            .map_err(|error| {
                warn!(%address, %error, "Failed to inspect WASM loopback listener address");
                NetworkError::Unavailable
            })?
            .port();
        let handle = self.allocate_network_handle(
            owner,
            NetworkHandleKind::Listener(listener),
            RuntimePermission::LoopbackListen,
        )?;
        Ok(WitNetworkListener {
            handle,
            port: bound_port,
        })
    }

    fn connect_loopback(&mut self, port: u16) -> Result<u64, NetworkError> {
        if !self.network_access_active {
            return Err(NetworkError::AccessNotActive);
        }
        if port == 0 {
            return Err(NetworkError::InvalidPort);
        }
        let owner = self
            .runtime_permission_owner(RuntimePermission::LoopbackConnect)
            .map_err(|error| match error {
                RuntimePermissionCheck::Denied => NetworkError::PermissionDenied,
                RuntimePermissionCheck::Unavailable => NetworkError::Unavailable,
            })?;
        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        let stream = self.blocking_import(
            Duration::from_millis(self.loopback_connect_timeout_ms),
            NetworkError::Unavailable,
            |timeout| {
                TcpStream::connect_timeout(&address.into(), timeout)
                    .map_err(|_| NetworkError::Unavailable)
            },
        )?;
        stream
            .set_nonblocking(true)
            .map_err(|_| NetworkError::Unavailable)?;
        self.allocate_network_handle(
            owner,
            NetworkHandleKind::Stream(stream),
            RuntimePermission::LoopbackConnect,
        )
    }

    fn accept(&mut self, listener: u64) -> Result<Option<u64>, NetworkError> {
        if !self.network_access_active {
            return Err(NetworkError::AccessNotActive);
        }
        let owner = self
            .current_execution_owner()
            .cloned()
            .ok_or(NetworkError::PermissionDenied)?;
        if self
            .network_handles
            .values()
            .filter(|resource| resource.owner == owner)
            .count()
            >= self.max_network_handles
        {
            return Err(NetworkError::LimitExceeded);
        }
        let accepted = {
            let Some(resource) = self.network_handles.get(&listener) else {
                return Err(NetworkError::UnknownHandle);
            };
            if resource.owner != owner
                || Some(resource.activation)
                    != self
                        .execution_context
                        .as_ref()
                        .map(|context| context.principal.activation)
            {
                return Err(NetworkError::UnknownHandle);
            }
            let kind = resource
                .kind
                .lock()
                .map_err(|_| NetworkError::Unavailable)?;
            if resource.policy.revoked.load(Ordering::Acquire) {
                return Err(NetworkError::PermissionDenied);
            }
            let Some(NetworkHandleKind::Listener(listener)) = kind.as_ref() else {
                return Err(NetworkError::WrongKind);
            };
            match listener.accept() {
                Ok((stream, _)) => Some(stream),
                Err(error) if error.kind() == ErrorKind::WouldBlock => None,
                Err(_) => return Err(NetworkError::Unavailable),
            }
        };
        let Some(stream) = accepted else {
            return Ok(None);
        };
        stream
            .set_nonblocking(true)
            .map_err(|_| NetworkError::Unavailable)?;
        let permission = self.network_handles[&listener].permission;
        let parent = self.network_handles[&listener].policy.clone();
        let handle =
            self.allocate_network_handle(owner, NetworkHandleKind::Stream(stream), permission)?;
        // Revoke followed by regrant between accept and admission must not adopt
        // a stream accepted by the retired listener authorization.
        if parent.revoked.load(Ordering::Acquire) {
            self.network_handles.remove(&handle);
            return Err(NetworkError::PermissionDenied);
        }
        Ok(Some(handle))
    }

    fn read(&mut self, socket: u64, max_bytes: u32) -> Result<WitNetworkReadResult, NetworkError> {
        if !self.network_access_active {
            return Err(NetworkError::AccessNotActive);
        }
        let owner = self
            .current_execution_owner()
            .cloned()
            .ok_or(NetworkError::PermissionDenied)?;
        let requested = usize::try_from(max_bytes).map_err(|_| NetworkError::MessageTooLarge)?;
        if requested > self.max_network_io_bytes {
            return Err(NetworkError::MessageTooLarge);
        }
        let Some(resource) = self.network_handles.get_mut(&socket) else {
            return Err(NetworkError::UnknownHandle);
        };
        if resource.owner != owner
            || Some(resource.activation)
                != self
                    .execution_context
                    .as_ref()
                    .map(|context| context.principal.activation)
        {
            return Err(NetworkError::UnknownHandle);
        }
        let mut kind = resource
            .kind
            .lock()
            .map_err(|_| NetworkError::Unavailable)?;
        if resource.policy.revoked.load(Ordering::Acquire) {
            return Err(NetworkError::PermissionDenied);
        }
        let Some(NetworkHandleKind::Stream(stream)) = kind.as_mut() else {
            return Err(NetworkError::WrongKind);
        };
        if requested == 0 {
            return Ok(WitNetworkReadResult {
                data: Vec::new(),
                eof: false,
            });
        }
        let mut data = vec![0_u8; requested];
        match stream.read(&mut data) {
            Ok(0) => Ok(WitNetworkReadResult {
                data: Vec::new(),
                eof: true,
            }),
            Ok(read) => {
                data.truncate(read);
                Ok(WitNetworkReadResult { data, eof: false })
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => Err(NetworkError::WouldBlock),
            Err(_) => Err(NetworkError::Unavailable),
        }
    }

    fn write(&mut self, socket: u64, data: Vec<u8>) -> Result<u32, NetworkError> {
        if !self.network_access_active {
            return Err(NetworkError::AccessNotActive);
        }
        let owner = self
            .current_execution_owner()
            .cloned()
            .ok_or(NetworkError::PermissionDenied)?;
        if data.len() > self.max_network_io_bytes {
            return Err(NetworkError::MessageTooLarge);
        }
        let Some(resource) = self.network_handles.get_mut(&socket) else {
            return Err(NetworkError::UnknownHandle);
        };
        if resource.owner != owner
            || Some(resource.activation)
                != self
                    .execution_context
                    .as_ref()
                    .map(|context| context.principal.activation)
        {
            return Err(NetworkError::UnknownHandle);
        }
        let mut kind = resource
            .kind
            .lock()
            .map_err(|_| NetworkError::Unavailable)?;
        if resource.policy.revoked.load(Ordering::Acquire) {
            return Err(NetworkError::PermissionDenied);
        }
        let Some(NetworkHandleKind::Stream(stream)) = kind.as_mut() else {
            return Err(NetworkError::WrongKind);
        };
        match stream.write(&data) {
            Ok(written) => u32::try_from(written).map_err(|_| NetworkError::MessageTooLarge),
            Err(error) if error.kind() == ErrorKind::WouldBlock => Err(NetworkError::WouldBlock),
            Err(_) => Err(NetworkError::Unavailable),
        }
    }

    fn close(&mut self, handle: u64) -> Result<(), NetworkError> {
        if !self.network_access_active {
            return Err(NetworkError::AccessNotActive);
        }
        let owner = self
            .current_execution_owner()
            .cloned()
            .ok_or(NetworkError::PermissionDenied)?;
        let Some(resource) = self.network_handles.get(&handle) else {
            return Err(NetworkError::UnknownHandle);
        };
        if resource.owner != owner
            || Some(resource.activation)
                != self
                    .execution_context
                    .as_ref()
                    .map(|context| context.principal.activation)
        {
            return Err(NetworkError::UnknownHandle);
        }
        self.network_handles.remove(&handle);
        Ok(())
    }
}

impl HttpFetchHost for WasmHostState {
    fn get(&mut self, url: String, max_bytes: u32) -> Result<WitHttpResponse, HttpFetchError> {
        if !self.host_access_active {
            return Err(HttpFetchError::AccessNotActive);
        }
        let owner = self
            .runtime_permission_owner(RuntimePermission::HttpFetch)
            .map_err(|error| match error {
                RuntimePermissionCheck::Denied => HttpFetchError::PermissionDenied,
                RuntimePermissionCheck::Unavailable => HttpFetchError::Unavailable,
            })?;

        let activation = self
            .execution_context
            .as_ref()
            .ok_or(HttpFetchError::AccessNotActive)?
            .principal
            .activation;
        let policy = self
            .runtime_permissions
            .register_resource(&owner, activation, RuntimePermission::HttpFetch, None)
            .map_err(|_| HttpFetchError::PermissionDenied)?;
        let limit = (max_bytes as usize).min(self.max_http_fetch_bytes);
        let redirects = self.max_http_redirects;
        let result = self.blocking_import(
            Duration::from_millis(self.http_fetch_timeout_ms),
            HttpFetchError::Unavailable,
            |timeout| bounded_http_get(&url, limit, redirects, timeout),
        );
        if policy.revoked.load(Ordering::Acquire) {
            return Err(HttpFetchError::PermissionDenied);
        }
        result
    }
}
fn bounded_http_get(
    url: &str,
    response_limit: usize,
    max_redirects: usize,
    timeout: Duration,
) -> Result<WitHttpResponse, HttpFetchError> {
    let deadline = std::time::Instant::now() + timeout;
    let mut current = Url::parse(url).map_err(|_| HttpFetchError::InvalidUrl)?;

    for redirect_count in 0..=max_redirects {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(HttpFetchError::Unavailable);
        }
        let client = build_bounded_https_client(&current, remaining)?;
        let response = client
            .get(current.clone())
            .header(reqwest::header::USER_AGENT, "Rintawa/0.0.1")
            .send()
            .map_err(map_http_request_error)?;

        let status = response.status();
        if is_followed_redirect(status) {
            if redirect_count >= max_redirects {
                return Err(HttpFetchError::TooManyRedirects);
            }
            let location = response
                .headers()
                .get(LOCATION)
                .ok_or(HttpFetchError::InvalidUrl)?
                .to_str()
                .map_err(|_| HttpFetchError::InvalidUrl)?;
            current = current
                .join(location)
                .map_err(|_| HttpFetchError::InvalidUrl)?;
            continue;
        }

        if response
            .content_length()
            .is_some_and(|length| length > u64::try_from(response_limit).unwrap_or(u64::MAX))
        {
            return Err(HttpFetchError::ResponseTooLarge);
        }

        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let final_url = current.to_string();
        let mut body = Vec::with_capacity(
            response_limit
                .min(response.content_length().unwrap_or(0) as usize)
                .min(1024 * 1024),
        );
        let read_limit = u64::try_from(response_limit)
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        response
            .take(read_limit)
            .read_to_end(&mut body)
            .map_err(|_| HttpFetchError::Unavailable)?;
        if body.len() > response_limit {
            return Err(HttpFetchError::ResponseTooLarge);
        }

        return Ok(WitHttpResponse {
            status: status.as_u16(),
            final_url,
            content_type,
            body,
        });
    }

    Err(HttpFetchError::TooManyRedirects)
}

pub(super) fn build_bounded_https_client(
    url: &Url,
    timeout: Duration,
) -> Result<HttpClient, HttpFetchError> {
    build_bounded_http_client(url, timeout, false)
}

/// Builds a destination-pinned HTTP client for one validated origin.
///
/// Public HTTPS remains the default. Local HTTP is permitted only when its exact
/// origin was separately granted by the host to the executing component.
pub(super) fn build_bounded_http_client(
    url: &Url,
    timeout: Duration,
    is_local_origin_approved: bool,
) -> Result<HttpClient, HttpFetchError> {
    let pinned = validated_http_destination(url, is_local_origin_approved)?;
    let mut builder = HttpClient::builder()
        .no_proxy()
        .redirect(RedirectPolicy::none())
        .timeout(timeout)
        .connect_timeout(timeout.min(Duration::from_secs(5)));
    if let Some((domain, addresses)) = pinned {
        builder = builder.resolve_to_addrs(domain, &addresses);
    }
    builder.build().map_err(|_| HttpFetchError::Unavailable)
}

/// The cancellable HTTP worker uses the same destination validation and pinning
/// as the synchronous fetch capability.
pub(super) fn build_bounded_async_http_client(
    url: &Url,
    timeout: Duration,
    is_local_origin_approved: bool,
) -> Result<reqwest::Client, HttpFetchError> {
    let pinned = validated_http_destination(url, is_local_origin_approved)?;
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(RedirectPolicy::none())
        .timeout(timeout)
        .connect_timeout(timeout.min(Duration::from_secs(5)));
    if let Some((domain, addresses)) = pinned {
        builder = builder.resolve_to_addrs(domain, &addresses);
    }
    builder.build().map_err(|_| HttpFetchError::Unavailable)
}

fn validated_http_destination(
    url: &Url,
    is_local_origin_approved: bool,
) -> Result<Option<(&str, Vec<SocketAddr>)>, HttpFetchError> {
    if (url.scheme() != "https" && !(url.scheme() == "http" && is_local_origin_approved))
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(HttpFetchError::InvalidUrl);
    }
    let host = url.host().ok_or(HttpFetchError::InvalidUrl)?;
    let port = url
        .port_or_known_default()
        .ok_or(HttpFetchError::InvalidUrl)?;

    match host {
        UrlHost::Domain(domain) => {
            let addresses = (domain, port)
                .to_socket_addrs()
                .map_err(|_| HttpFetchError::Unavailable)?;
            let addresses = addresses.collect::<Vec<_>>();
            select_allowed_destination(&addresses, is_local_origin_approved)?;
            // Retain *all* validated addresses so IPv4-only local runtimes still
            // work when localhost resolves to IPv6 first; never re-resolve DNS.
            Ok(Some((domain, addresses)))
        }
        UrlHost::Ipv4(address) => {
            if !is_allowed_http_destination(IpAddr::V4(address), is_local_origin_approved) {
                return Err(HttpFetchError::ForbiddenDestination);
            }
            Ok(None)
        }
        UrlHost::Ipv6(address) => {
            if !is_allowed_http_destination(IpAddr::V6(address), is_local_origin_approved) {
                return Err(HttpFetchError::ForbiddenDestination);
            }
            Ok(None)
        }
    }
}

/// Rejects the entire DNS answer if *any* resolved address violates the policy.
/// One public answer cannot make a mixed public/private DNS set acceptable.
pub(super) fn select_allowed_destination(
    addresses: &[SocketAddr],
    is_local_origin_approved: bool,
) -> Result<SocketAddr, HttpFetchError> {
    if addresses.is_empty() {
        return Err(HttpFetchError::Unavailable);
    }
    if addresses.iter().any(|address| {
        if is_local_origin_approved {
            !is_loopback_ip(address.ip())
        } else {
            !is_allowed_domain_destination(*address)
        }
    }) {
        return Err(HttpFetchError::ForbiddenDestination);
    }
    Ok(addresses[0])
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(address) => address.is_loopback(),
        IpAddr::V6(address) => address.is_loopback(),
    }
}

fn is_allowed_http_destination(ip: IpAddr, is_local_origin_approved: bool) -> bool {
    if is_local_origin_approved {
        is_loopback_ip(ip)
    } else {
        is_allowed_public_ip(ip)
    }
}

fn is_allowed_domain_destination(address: SocketAddr) -> bool {
    let destination = address.ip();
    let routed_source = if matches!(destination, IpAddr::V4(address) if is_benchmarking_ipv4(address))
    {
        routed_source_ip(address)
    } else {
        None
    };
    is_allowed_domain_destination_with_source(destination, routed_source)
}

pub(super) fn is_allowed_domain_destination_with_source(
    destination: IpAddr,
    routed_source: Option<IpAddr>,
) -> bool {
    if is_allowed_public_ip(destination) {
        return true;
    }

    matches!(
        (destination, routed_source),
        (IpAddr::V4(destination), Some(IpAddr::V4(source)))
            if is_benchmarking_ipv4(destination) && is_benchmarking_ipv4(source)
    )
}

fn routed_source_ip(destination: SocketAddr) -> Option<IpAddr> {
    let bind_address = match destination {
        SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    };
    let socket = UdpSocket::bind(bind_address).ok()?;
    socket.connect(destination).ok()?;
    socket.local_addr().ok().map(|address| address.ip())
}

fn is_benchmarking_ipv4(address: Ipv4Addr) -> bool {
    let [a, b, _c, _d] = address.octets();
    a == 198 && (b == 18 || b == 19)
}

fn is_followed_redirect(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

fn map_http_request_error(error: reqwest::Error) -> HttpFetchError {
    if error.is_timeout() {
        HttpFetchError::Timeout
    } else {
        HttpFetchError::Unavailable
    }
}

pub(super) fn is_allowed_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(address) => is_allowed_public_ipv4(address),
        IpAddr::V6(address) => is_allowed_public_ipv6(address),
    }
}

fn is_allowed_public_ipv4(address: Ipv4Addr) -> bool {
    let [a, b, c, _d] = address.octets();

    if a == 0
        || a == 10
        || a == 127
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224
    {
        return false;
    }

    true
}

fn is_allowed_public_ipv6(address: Ipv6Addr) -> bool {
    if address.is_unspecified() || address.is_loopback() || address.is_multicast() {
        return false;
    }

    let segments = address.segments();
    if (segments[0] & 0xfe00) == 0xfc00
        || (segments[0] & 0xffc0) == 0xfe80
        || (segments[0] & 0xffc0) == 0xfec0
        || (segments[0] == 0x2001 && segments[1] == 0x0db8)
    {
        return false;
    }

    if segments[..5] == [0, 0, 0, 0, 0] && segments[5] == 0xffff {
        let octets = address.octets();
        return is_allowed_public_ipv4(Ipv4Addr::new(
            octets[12], octets[13], octets[14], octets[15],
        ));
    }

    true
}

#[cfg(test)]
mod destination_selection_tests {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    use super::*;

    #[test]
    fn test_should_reject_mixed_public_and_private_dns_answers() {
        let mixed = [
            SocketAddr::from((Ipv4Addr::new(93, 184, 216, 34), 443)),
            SocketAddr::from((Ipv4Addr::new(127, 0, 0, 1), 443)),
        ];
        assert!(matches!(
            select_allowed_destination(&mixed, false),
            Err(HttpFetchError::ForbiddenDestination)
        ));
        let reversed = [mixed[1], mixed[0]];
        assert!(matches!(
            select_allowed_destination(&reversed, false),
            Err(HttpFetchError::ForbiddenDestination)
        ));
    }

    #[test]
    fn test_should_reject_link_local_metadata_or_ipv6_private_dns_answers() {
        for address in [
            SocketAddr::from((Ipv4Addr::new(169, 254, 169, 254), 443)),
            SocketAddr::from((Ipv4Addr::new(10, 0, 0, 1), 443)),
            SocketAddr::from((Ipv6Addr::LOCALHOST, 443)),
            SocketAddr::from(("fe80::1".parse::<Ipv6Addr>().expect("test IPv6"), 443)),
        ] {
            assert!(matches!(
                select_allowed_destination(&[address], false),
                Err(HttpFetchError::ForbiddenDestination)
            ));
        }
    }

    #[test]
    fn test_should_reject_empty_dns_result_without_guessing_destination() {
        assert!(matches!(
            select_allowed_destination(&[], false),
            Err(HttpFetchError::Unavailable)
        ));
    }

    #[test]
    fn test_should_allow_only_all_loopback_dns_answers_for_approved_origin() {
        let v4 = SocketAddr::from((Ipv4Addr::new(127, 0, 0, 1), 11434));
        let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, 11434));
        assert_eq!(
            select_allowed_destination(&[v4, v6], true).expect("loopback DNS accepted"),
            v4
        );
        assert!(matches!(
            select_allowed_destination(
                &[v4, SocketAddr::from((Ipv4Addr::new(192, 168, 1, 1), 11434))],
                true
            ),
            Err(HttpFetchError::ForbiddenDestination)
        ));
        assert!(matches!(
            select_allowed_destination(
                &[
                    v4,
                    SocketAddr::from((Ipv4Addr::new(93, 184, 216, 34), 11434))
                ],
                true
            ),
            Err(HttpFetchError::ForbiddenDestination)
        ));
    }

    #[test]
    fn test_should_never_allow_insecure_public_http_without_local_approval() {
        let url = Url::parse("http://example.com/path").expect("URL should parse");
        assert!(matches!(
            build_bounded_http_client(&url, Duration::from_millis(100), false),
            Err(HttpFetchError::InvalidUrl)
        ));
    }

    #[test]
    fn test_should_never_allow_non_loopback_http_even_with_approval_flag() {
        for url in [
            "http://10.0.0.1:11434/",
            "http://169.254.169.254/",
            "http://192.168.0.2/",
            "http://93.184.216.34:11434/",
        ] {
            assert!(
                matches!(
                    build_bounded_http_client(
                        &Url::parse(url).expect("test URL should parse"),
                        Duration::from_millis(100),
                        true,
                    ),
                    Err(HttpFetchError::ForbiddenDestination)
                ),
                "unexpectedly accepted {url}"
            );
        }
    }
}
