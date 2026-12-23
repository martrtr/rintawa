//! Framing and TLS are provided by Tungstenite. Resolve once and connect
//! directly to the checked socket addresses, keeping the URI host for TLS.
use crate::runtime::wasm::websocket::{
    Client, Error, Event, Frame, Incoming, Permission, Result, Server, incoming,
};
use crate::runtime::wasm::{
    HttpFetchError, WitHttpHeader, WitHttpResponseHead, http_request::is_forbidden_header,
    network::select_allowed_destination,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use std::{net::TcpStream, time::Duration};
use tokio::sync::mpsc;
use tokio::{
    io::AsyncWriteExt,
    net::{self, TcpStream as Stream},
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    tungstenite::{
        Error as WsError,
        client::IntoClientRequest,
        handshake::{
            machine::TryParse,
            server::{Request, create_response, write_response},
        },
        http::{HeaderMap, HeaderName, HeaderValue, Response, header::SEC_WEBSOCKET_PROTOCOL},
        protocol::{Role, WebSocketConfig},
    },
};
use url::{Host as UrlHost, Url};

const MAX_HEADERS: usize = 64;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
type Wire = WebSocketStream<MaybeTlsStream<Stream>>;

pub(super) enum Start {
    Client {
        request: Request,
        host: String,
        port: u16,
        local: bool,
    },
    Server(TcpStream, Upgrade),
}
pub(super) struct Upgrade {
    head: WitHttpResponseHead,
    bytes: Vec<u8>,
}

fn add_headers(headers: &mut HeaderMap, extra: Vec<WitHttpHeader>) -> Result<()> {
    if extra.len() > MAX_HEADERS
        || extra
            .iter()
            .map(|h| h.name.len() + h.value.len())
            .sum::<usize>()
            > MAX_HEADER_BYTES
    {
        return Err(Error::InvalidHeader);
    }
    for item in extra {
        let name =
            HeaderName::from_bytes(item.name.as_bytes()).map_err(|_| Error::InvalidHeader)?;
        if is_forbidden_header(&name)
            || name.as_str().starts_with("sec-websocket-")
            || headers.contains_key(&name)
        {
            return Err(Error::InvalidHeader);
        }
        headers.insert(
            name,
            HeaderValue::from_str(&item.value).map_err(|_| Error::InvalidHeader)?,
        );
    }
    Ok(())
}
fn protocol(value: &str) -> Result<()> {
    HeaderName::from_bytes(value.as_bytes())
        .map(|_| ())
        .map_err(|_| Error::InvalidHeader)
}
pub(super) fn client(request: Client) -> Result<(Start, Option<Permission>)> {
    if request.url.len() > 8192 {
        return Err(Error::InvalidUrl);
    }
    let url = Url::parse(&request.url).map_err(|_| Error::InvalidUrl)?;
    if !matches!(url.scheme(), "ws" | "wss")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::InvalidUrl);
    }
    let port = url
        .port_or_known_default()
        .filter(|p| *p != 0)
        .ok_or(Error::InvalidUrl)?;
    let host = url.host().ok_or(Error::InvalidUrl)?;
    let local = match host {
        UrlHost::Domain(d) => d == "localhost",
        UrlHost::Ipv4(ip) => ip.is_loopback(),
        UrlHost::Ipv6(ip) => ip.is_loopback(),
    };
    let extra = if local {
        Some(Permission::LoopbackConnect)
    } else if url.scheme() == "ws" {
        Some(Permission::WebsocketInsecure)
    } else {
        None
    };
    let mut req = url
        .as_str()
        .into_client_request()
        .map_err(|_| Error::InvalidUrl)?;
    add_headers(req.headers_mut(), request.headers)?;
    if !request.protocols.is_empty() {
        if request.protocols.len() > MAX_HEADERS
            || request.protocols.iter().map(String::len).sum::<usize>() > MAX_HEADER_BYTES
        {
            return Err(Error::InvalidHeader);
        }
        for (i, name) in request.protocols.iter().enumerate() {
            protocol(name)?;
            if request.protocols[..i].contains(name) {
                return Err(Error::InvalidHeader);
            }
        }
        req.headers_mut().insert(
            SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_str(&request.protocols.join(", "))
                .map_err(|_| Error::InvalidHeader)?,
        );
    }
    let host = match host {
        UrlHost::Ipv6(ip) => ip.to_string(),
        other => other.to_string(),
    };
    Ok((
        Start::Client {
            request: req,
            host,
            port,
            local,
        },
        extra,
    ))
}
fn head<B>(response: &Response<B>) -> Result<WitHttpResponseHead> {
    let map = response.headers();
    if map.len() > MAX_HEADERS
        || map
            .iter()
            .map(|(n, v)| n.as_str().len() + v.len())
            .sum::<usize>()
            > MAX_HEADER_BYTES
    {
        return Err(Error::MessageTooLarge);
    }
    let mut headers = Vec::new();
    for (name, value) in map {
        headers.push(WitHttpHeader {
            name: name.to_string(),
            value: value.to_str().map_err(|_| Error::InvalidHeader)?.to_owned(),
        });
    }
    Ok(WitHttpResponseHead {
        status: response.status().as_u16(),
        headers,
    })
}
pub(super) fn prepare_upgrade(input: Server) -> Result<Upgrade> {
    if input.request.len() > MAX_HEADER_BYTES {
        return Err(Error::MessageTooLarge);
    }
    let (used, request) = Request::try_parse(&input.request)
        .map_err(|_| Error::Protocol)?
        .ok_or(Error::Protocol)?;
    let h = request.headers();
    if used != input.request.len()
        || !h
            .get("sec-websocket-key")
            .is_some_and(|k| STANDARD.decode(k).is_ok_and(|v| v.len() == 16))
        || h.contains_key("transfer-encoding")
        || h.contains_key("content-length")
        || [
            "host",
            "sec-websocket-key",
            "sec-websocket-version",
            "upgrade",
        ]
        .iter()
        .any(|k| h.get_all(*k).iter().count() != 1)
    {
        return Err(Error::Protocol);
    }
    let mut response = create_response(&request).map_err(|_| Error::Protocol)?;
    if let Some(name) = input.protocol {
        protocol(&name)?;
        if !h
            .get_all(SEC_WEBSOCKET_PROTOCOL)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .any(|v| v.trim() == name)
        {
            return Err(Error::Protocol);
        }
        response.headers_mut().insert(
            SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_str(&name).map_err(|_| Error::InvalidHeader)?,
        );
    }
    add_headers(response.headers_mut(), input.headers)?;
    let mut bytes = Vec::new();
    write_response(&mut bytes, &response).map_err(|_| Error::Protocol)?;
    Ok(Upgrade {
        bytes,
        head: head(&response)?,
    })
}
fn failure(err: WsError) -> Error {
    match err {
        WsError::Capacity(_) => Error::MessageTooLarge,
        WsError::Io(_) | WsError::ConnectionClosed | WsError::AlreadyClosed => Error::Disconnected,
        WsError::Tls(_) => Error::Tls,
        _ => Error::Protocol,
    }
}

async fn open(start: Start, limit: usize) -> Result<(Option<Wire>, WitHttpResponseHead)> {
    let config = WebSocketConfig::default()
        .read_buffer_size(16 * 1024)
        .write_buffer_size(0)
        .max_message_size(Some(limit))
        .max_frame_size(Some(limit.max(125)));
    match start {
        Start::Server(raw, upgrade) => {
            let mut stream = Stream::from_std(raw).map_err(|_| Error::Unavailable)?;
            stream
                .write_all(&upgrade.bytes)
                .await
                .map_err(|_| Error::Disconnected)?;
            let ws =
                Wire::from_raw_socket(MaybeTlsStream::Plain(stream), Role::Server, Some(config))
                    .await;
            Ok((Some(ws), upgrade.head))
        }
        Start::Client {
            host,
            port,
            local,
            request,
        } => {
            let addresses: Vec<_> = net::lookup_host((host.as_str(), port))
                .await
                .map_err(|_| Error::Unavailable)?
                .collect();
            select_allowed_destination(&addresses, local).map_err(|e| match e {
                HttpFetchError::ForbiddenDestination => Error::ForbiddenDestination,
                _ => Error::Unavailable,
            })?;
            let stream = Stream::connect(addresses.as_slice())
                .await
                .map_err(|_| Error::Unavailable)?;
            let tls = request.uri().scheme_str() == Some("wss");
            match client_async_tls_with_config(request, stream, Some(config), None).await {
                Ok((ws, response)) => Ok((Some(ws), head(&response)?)),
                Err(WsError::Http(response)) => Ok((None, head(&response)?)),
                Err(WsError::Io(err)) if tls && err.kind() == std::io::ErrorKind::InvalidData => {
                    Err(Error::Tls)
                }
                Err(err) => Err(failure(err)),
            }
        }
    }
}

pub(super) async fn run(
    start: Start,
    limit: usize,
    deadline: Duration,
    mut commands: mpsc::Receiver<Frame>,
    events: &Incoming,
) -> Result<()> {
    let (wire, response) = timeout(deadline, open(start, limit))
        .await
        .map_err(|_| Error::Timeout)??;
    let Some(mut wire) = wire else {
        let _ = events.send(Ok(Event::Rejected(response))).await;
        return Ok(());
    };
    if events.send(Ok(Event::Opened(response))).await.is_err() {
        return Ok(());
    }
    let close_deadline = tokio::time::sleep(CLOSE_TIMEOUT);
    tokio::pin!(close_deadline);
    let mut closing = false;
    loop {
        tokio::select! {
            _ = &mut close_deadline, if closing => return Err(Error::Timeout),
            frame = commands.recv(), if !closing => {
                let Some(frame) = frame else { return Ok(()) };
                closing = frame.is_close();
                timeout(Duration::from_secs(30), wire.send(frame))
                    .await.map_err(|_| Error::Timeout)?.map_err(failure)?;
                if closing {
                    close_deadline.as_mut().reset(tokio::time::Instant::now() + CLOSE_TIMEOUT);
                }
            }
            frame = wire.next() => {
                let Some(frame) = frame else { return Ok(()) };
                let frame = frame.map_err(failure)?;
                let close = frame.is_close();
                if close || frame.is_ping() {
                    match timeout(CLOSE_TIMEOUT, wire.flush()).await.map_err(|_| Error::Timeout)? {
                        Ok(()) | Err(WsError::ConnectionClosed) => {}
                        Err(err) => return Err(failure(err)),
                    }
                }
                let event = Event::Received(incoming(frame)?);
                if events.send(Ok(event)).await.is_err() || close {
                    return Ok(());
                }
            }
        }
    }
}
