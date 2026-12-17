//! Contract tests over real loopback connections.
use super::super::{NetworkError, NetworkHost, WitHttpHeader, http_request::test_execute_as};
use super::*;
use rintawa_sdk::types::{ComponentId, ExtensionInstanceId};
use std::{
    io::Read,
    net::{TcpListener, TcpStream},
    thread,
    time::Instant,
};

fn principal(name: &str) -> ComponentRef {
    ComponentRef::new(ExtensionInstanceId::new(name), ComponentId::new("backend"))
}
fn state(rights: &[Permission]) -> WasmHostState {
    let mut s = WasmHostState::new(ComponentId::new("backend"));
    let owner = principal("test");
    for &right in rights {
        s.runtime_permissions.grant(owner.clone(), right).unwrap();
    }
    test_execute_as(&mut s, owner);
    s.network_access_active = true;
    s
}
fn limits() -> Options {
    Options {
        handshake_timeout_ms: 3000,
        max_message_bytes: 1024,
    }
}
fn request(url: &str) -> Client {
    Client {
        url: url.into(),
        headers: vec![WitHttpHeader {
            name: "X-Example".into(),
            value: "fixture".into(),
        }],
        protocols: vec!["chat.v1".into(), "chat.v2".into()],
    }
}
fn wait<T>(mut check: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(v) = check() {
            return v;
        }
        assert!(
            start.elapsed() < Duration::from_secs(6),
            "socket event timeout"
        );
        thread::sleep(Duration::from_millis(2));
    }
}
fn next(s: &mut WasmHostState, id: u64) -> Result<Event> {
    wait(|| match s.poll(id) {
        Ok(Event::Pending) => None,
        other => Some(other),
    })
}
fn pair(s: &mut WasmHostState) -> (u64, u64) {
    let listener = s.listen_loopback(0).unwrap();
    let client = s
        .connect(
            request(&format!("ws://127.0.0.1:{}/bridge", listener.port)),
            limits(),
        )
        .unwrap();
    assert!(matches!(
        s.send(client, Message::Text("early".into())),
        Err(Error::InvalidState)
    ));
    let stream = wait(|| s.accept(listener.handle).unwrap());
    NetworkHost::close(s, listener.handle).unwrap();
    let mut input = vec![];
    wait(|| {
        let read = match s.read(stream, 1024) {
            Ok(data) => data,
            Err(NetworkError::WouldBlock) => return None,
            Err(error) => panic!("handshake read failed: {error:?}"),
        };
        assert!(!read.eof);
        input.extend(read.data);
        input.ends_with(b"\r\n\r\n").then_some(())
    });
    let head = std::str::from_utf8(&input).unwrap().to_ascii_lowercase();
    assert!(head.contains("x-example: fixture"));
    let response = |p: &str| Server {
        request: input.clone(),
        protocol: Some(p.into()),
        headers: vec![],
    };
    assert!(matches!(
        s.upgrade(stream, response("not-offered"), limits()),
        Err(Error::Protocol)
    ));
    let server = s.upgrade(stream, response("chat.v2"), limits()).unwrap();
    assert!(s.read(stream, 10).is_err());
    for id in [client, server] {
        let Event::Opened(head) = next(s, id).unwrap() else {
            panic!("expected upgrade")
        };
        assert_eq!(head.status, 101);
        assert!(
            head.headers
                .iter()
                .any(|h| h.name == "sec-websocket-protocol" && h.value == "chat.v2")
        );
    }
    (client, server)
}
const RIGHTS: &[Permission] = &[
    Permission::LoopbackListen,
    Permission::LoopbackConnect,
    Permission::WebsocketConnect,
];

#[test]
fn bidirectional_upgrade_control_frames_and_close() {
    let mut s = state(RIGHTS);
    let (client, server) = pair(&mut s);
    s.send(client, Message::Text("тест".into())).unwrap();
    assert!(matches!(next(&mut s,server),Ok(Event::Received(Message::Text(v))) if v=="тест"));
    s.send(server, Message::Binary(vec![0, 255, 4])).unwrap();
    assert!(matches!(next(&mut s,client),Ok(Event::Received(Message::Binary(v))) if v==[0,255,4]));
    s.send(server, Message::Ping(vec![42])).unwrap();
    assert!(matches!(next(&mut s,client),Ok(Event::Received(Message::Ping(v))) if v==[42]));
    assert!(matches!(next(&mut s,server),Ok(Event::Received(Message::Pong(v))) if v==[42]));
    assert!(matches!(
        s.send(client, Message::Ping(vec![1; 126])),
        Err(Error::MessageTooLarge)
    ));
    assert!(matches!(
        s.send(client, Message::Binary(vec![1; 1025])),
        Err(Error::MessageTooLarge)
    ));
    assert!(matches!(
        s.send(
            client,
            Message::Close(Some(WitClose {
                code: 1006,
                reason: String::new()
            }))
        ),
        Err(Error::InvalidMessage)
    ));
    s.send(
        client,
        Message::Close(Some(WitClose {
            code: 4000,
            reason: "done".into(),
        })),
    )
    .unwrap();
    for id in [client, server] {
        assert!(
            matches!(next(&mut s,id),Ok(Event::Received(Message::Close(Some(v)))) if v.code==4000&&v.reason=="done")
        );
        assert!(matches!(next(&mut s, id), Ok(Event::Ended)));
        Host::close(&mut s, id).unwrap();
        assert!(matches!(s.poll(id), Err(Error::UnknownHandle)));
    }
}
#[test]
fn separate_public_cleartext_and_loopback_permissions() {
    for (url, extra) in [
        ("wss://example.org", None),
        ("ws://example.org", Some(Permission::WebsocketInsecure)),
        ("ws://127.0.0.1:4545", Some(Permission::LoopbackConnect)),
        ("wss://[::1]", Some(Permission::LoopbackConnect)),
    ] {
        assert_eq!(transport::client(request(url)).unwrap().1, extra);
        let mut s = state(if extra.is_some() {
            &[Permission::WebsocketConnect]
        } else {
            &[Permission::HttpRequest]
        });
        assert!(matches!(
            s.connect(request(url), limits()),
            Err(Error::PermissionDenied)
        ));
    }
    let mut s = state(RIGHTS);
    for url in [
        "https://example.org",
        "ws://user:pwd@localhost",
        "ws://localhost/#secret",
    ] {
        assert!(matches!(
            s.connect(request(url), limits()),
            Err(Error::InvalidUrl)
        ));
    }
    for header in [
        "Connection",
        "HOST",
        "Sec-WebSocket-Key",
        "Proxy-Authorization",
    ] {
        let mut req = request("wss://example.org");
        req.headers[0].name = header.into();
        assert!(matches!(
            s.connect(req, limits()),
            Err(Error::InvalidHeader)
        ));
    }
    let id = s.connect(request("wss://192.168.0.1"), limits()).unwrap();
    assert!(matches!(next(&mut s, id), Err(Error::ForbiddenDestination)));
}
#[test]
fn isolation_revoke_and_cleanup_without_guest_polling() {
    for &permission in RIGHTS {
        let mut s = state(RIGHTS);
        let (client, server) = pair(&mut s);
        let (id, peer) = if permission == Permission::LoopbackListen {
            (server, client)
        } else {
            (client, server)
        };
        test_execute_as(&mut s, principal("other"));
        assert!(matches!(s.poll(id), Err(Error::PermissionDenied)));
        assert!(Host::close(&mut s, id).is_err());
        test_execute_as(&mut s, principal("test"));
        s.websockets.get_mut(&id).unwrap().activation += 1;
        assert!(matches!(s.poll(id), Err(Error::PermissionDenied)));
        s.websockets.get_mut(&id).unwrap().activation -= 1;
        s.runtime_permissions
            .cancel_resources(&principal("test"), Some(permission), None);
        assert!(next(&mut s, peer).is_err());
        assert!(s.send(id, Message::Ping(vec![])).is_err());
        s.revoke_runtime_resources_for_owner(&principal("test"));
        assert!(s.websockets.is_empty());
    }
}
#[test]
fn stalled_handshake_times_out_and_drop_interrupts_peer() {
    let mut s = state(RIGHTS);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut options = limits();
    options.handshake_timeout_ms = 250;
    let id = s
        .connect(
            request(&format!("ws://{}", listener.local_addr().unwrap())),
            options,
        )
        .unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut peer = wait(|| listener.accept().ok()).0;
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut bytes = Vec::new();
    peer.read_to_end(&mut bytes).unwrap();
    assert!(bytes.starts_with(b"GET "));
    assert!(matches!(next(&mut s, id), Err(Error::Timeout)));
}

#[test]
fn input_pressure_and_handle_cleanup_are_bounded() {
    let mut s = state(RIGHTS);
    let (client, server) = pair(&mut s);
    let mut full = false;
    for _ in 0..10000 {
        match s.send(client, Message::Binary(vec![8; 1024])) {
            Ok(()) => {}
            Err(Error::WouldBlock) => {
                full = true;
                break;
            }
            other => panic!("unexpected queue state {other:?}"),
        }
    }
    assert!(full);
    assert!(matches!(next(&mut s,server),Ok(Event::Received(Message::Binary(v))) if v.len()==1024));
    Host::close(&mut s, server).unwrap();
    Host::close(&mut s, client).unwrap();
    assert!(s.websockets.is_empty());
}
#[test]
fn tls_does_not_fall_back_to_plaintext_and_redirects_are_not_followed() {
    use std::io::Write;
    for tls in [true, false] {
        let mut s = state(RIGHTS);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let scheme = if tls { "wss" } else { "ws" };
        let id = s
            .connect(
                request(&format!("{scheme}://{}", listener.local_addr().unwrap())),
                limits(),
            )
            .unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut peer = wait(|| listener.accept().ok()).0;
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut buf = [0; 4096];
        let n = peer.read(&mut buf).unwrap();
        assert!(n > 0);
        if tls {
            assert_eq!(buf[0], 22)
        } else {
            assert!(buf[..n].starts_with(b"GET "))
        }
        peer.write_all(
            b"HTTP/1.1 302 Found\r\nLocation: ws://127.0.0.1:1/\r\nContent-Length: 0\r\n\r\n",
        )
        .unwrap();
        if tls {
            assert!(next(&mut s, id).is_err())
        } else {
            assert!(matches!(next(&mut s,id),Ok(Event::Rejected(head)) if head.status==302));
        }
    }
}
#[test]
fn private_slot_and_wall_clock_require_a_live_owner() {
    use super::super::{HostOperations, SecretError, SecretsHost};
    let mut s = state(&[]);
    assert!(s.unix_millis().unwrap() > 1_000_000_000_000);
    assert!(matches!(
        s.get_or_create("key".into()),
        Err(SecretError::AccessNotActive)
    ));
    s.secret_access_active = true;
    assert!(matches!(
        s.get_or_create("key".into()),
        Err(SecretError::AccessDenied)
    ));
    s.runtime_permissions
        .grant(principal("test"), Permission::ComponentSecret)
        .unwrap();
    assert!(matches!(
        s.get_or_create("../key".into()),
        Err(SecretError::InvalidPath)
    ));
    assert!(matches!(
        s.get_or_create("key".into()),
        Err(SecretError::Unavailable)
    ));
    s.discard_guest_execution();
    assert!(s.unix_millis().is_err());
    assert!(s.get_or_create("key".into()).is_err());
}

#[test]
fn fragmented_masked_text_with_interleaved_ping() {
    use std::io::Write;
    let mut s = state(RIGHTS);
    let listener = s.listen_loopback(0).unwrap();
    let mut client = TcpStream::connect(("127.0.0.1", listener.port)).unwrap();
    let id = wait(|| s.accept(listener.handle).unwrap());
    let request = b"GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: ";
    let response = |key: &[u8]| Server {
        request: [request.as_slice(), key, b"\r\n\r\n"].concat(),
        protocol: None,
        headers: vec![],
    };
    assert!(matches!(
        s.upgrade(id, response(b"invalid"), limits()),
        Err(Error::Protocol)
    ));
    let handle = s
        .upgrade(id, response(b"dGhlIHNhbXBsZSBub25jZQ=="), limits())
        .unwrap();
    assert!(matches!(next(&mut s, handle), Ok(Event::Opened(_))));
    for (code, value) in [(1, b'a'), (0x89, b'!'), (0x80, b'b')] {
        client
            .write_all(&[code, 0x81, 7, 6, 5, 4, value ^ 7])
            .unwrap();
    }
    assert!(matches!(next(&mut s,handle),Ok(Event::Received(Message::Ping(data))) if data == b"!"));
    assert!(matches!(next(&mut s,handle),Ok(Event::Received(Message::Text(data))) if data == "ab"));
}
