//! WASM fixture: nested queries run only after activation completes.
wit_bindgen::generate!({ path: "wit", world: "plugin-transport" });
thread_local! { static FILE_READS: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) }; }
struct Fixture;
impl exports::rintawa::engine::guest::Guest for Fixture {
    fn register() {}
    fn start() {
        let mut result = Vec::new();
        for path in ["notes.txt", "custom.json", "rtw.toml"] {
            match rintawa::engine::artifact_store::read_rtw_file("sha256:b5c03c7d1d3cf728857e445a1d5f796de4e1b40c25c5a13fabf0f0a4040630f1", path, 1024) {
                Ok(bytes) => { result.extend(bytes); result.push(b'\n'); }
                Err(error) => result.extend(format!("error:{error:?}").as_bytes()),
            }
        }
        FILE_READS.with_borrow_mut(|v| *v = result);

        assert!(rintawa::engine::runtime_context::current().is_err());
        assert!(rintawa::engine::transport::query("chat/send-controls/v1", b"ping").is_err());
        rintawa::engine::transport::declare("fixture/consumer").expect("consumer callback");
    }
    fn stop() {}
}
impl exports::rintawa::engine::transport_handler::Guest for Fixture {
    fn on_query(
        _: String,
        payload: Vec<u8>,
        _: rintawa::engine::runtime_context::Principal,
    ) -> Vec<u8> {
        use rintawa::engine::transport;
        if payload == b"file-read-probe" { return FILE_READS.with_borrow(|v| v.clone()); }
        let point = "chat/send-controls/v1";
        let peer = payload.starts_with(b"peer-begin:");
        if let Some(request) = payload
            .strip_prefix(b"directed-begin:")
            .or_else(|| payload.strip_prefix(b"peer-begin:"))
        {
            let request = std::str::from_utf8(request).unwrap();
            let (route, payload) = request.split_once('\n').unwrap();
            let mut route = route.split('|');
            let point = route.next().unwrap();
            let expected = rintawa::engine::runtime_context::Principal {
                instance_id: route.next().unwrap().into(),
                component_id: route.next().unwrap().into(),
                activation: route.next().unwrap().parse().unwrap(),
            };
            let result = if peer {
                transport::begin_query_peer(point, payload.as_bytes(), &expected)
            } else {
                transport::begin_query_to(point, payload.as_bytes(), &expected)
            };
            return result
                .map(|handle| handle.to_string().into_bytes())
                .unwrap_or_else(|error| format!("error:{error:?}").into_bytes());
        }
        if let Some(claim) = payload.strip_prefix(b"sourced-begin:") {
            return transport::begin_query(point, claim)
                .map(|handle| handle.to_string().into_bytes())
                .unwrap_or_else(|error| format!("error:{error:?}").into_bytes());
        }
        if let Some(handle) = payload.strip_prefix(b"sourced-poll:") {
            let handle = std::str::from_utf8(handle).unwrap().parse().unwrap();
            return match transport::poll_query_sourced(handle) {
                Ok(None) => b"pending".to_vec(),
                Ok(Some(replies)) => {
                    let mut rows = replies
                        .into_iter()
                        .map(|reply| {
                            format!(
                                "{}|{}|{}|{}",
                                reply.provider.instance_id,
                                reply.provider.component_id,
                                reply.provider.activation,
                                String::from_utf8(reply.payload).unwrap()
                            )
                        })
                        .collect::<Vec<_>>();
                    rows.sort();
                    rows.join("\n").into_bytes()
                }
                Err(error) => format!("error:{error:?}").into_bytes(),
            };
        }
        let mut replies = transport::query(point, b"ping").expect("same-scope query");
        replies.sort();
        assert_eq!(replies, vec![b"wasm:ping".to_vec(), b"wasm:ping".to_vec()]);
        b"consumer-ok".to_vec()
    }
}
export!(Fixture);
