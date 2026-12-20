#![forbid(unsafe_code)]
use super::*;
use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent, WebAuthnHost};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn registration() -> Request {
    Request {
        origin: Url::parse("https://accounts.example.org:8443/").unwrap().origin(),
        top_origin: None,
        rp_id: "example.org".into(),
        challenge: vec![0x42; 32],
        require_uv: true,
        operation: Operation::Create {
            rp_name: "Test".into(), user_id: vec![1], name: "test".into(), display_name: "Test".into(),
            resident: true, platform: None, exclude: vec![],
        },
    }
}

#[test]
fn rp_domain_boundary_and_suffixes() {
    let origin = registration().origin;
    for rp in ["org", ".example.org", "ample.org", "other.example.org", "example.org:8443", "https://example.org"] {
        assert_eq!(Request::rp_id_for(&origin, Some(rp)), Err(Error::Security));
    }
    for host in ["http://accounts.example.org", "https://127.0.0.1", "https://[::1]"] {
        assert_eq!(Request::rp_id_for(&Url::parse(host).unwrap().origin(), None), Err(Error::Security));
    }
    assert_eq!(Request::rp_id_for(&origin, None).unwrap(), "accounts.example.org");
    assert_eq!(Request::rp_id_for(&origin, Some("EXAMPLE.ORG")).unwrap(), "example.org");
    let other = Url::parse("https://site.co.uk").unwrap().origin();
    assert_eq!(Request::rp_id_for(&other, Some("co.uk")), Err(Error::Security));
}

#[test]
fn ctap2_attestation_resident_signature_and_replay() {
    let client = Client(VirtualAuthenticator::new([2; 32]));
    let create = registration();
    let credential = client.perform(create.clone()).unwrap();
    let mut rp = RegisteredCredential::register(&create, &credential).unwrap();
    let mut bad = create.clone();
    bad.challenge[0] ^= 1;
    assert!(RegisteredCredential::register(&bad, &credential).is_err());
    let mut duplicate = create.clone();
    if let Operation::Create { exclude, .. } = &mut duplicate.operation { exclude.push(credential.id.clone()); }
    assert_eq!(client.perform(duplicate).unwrap_err(), Error::InvalidState);

    let get = Request { challenge: vec![7; 32], operation: Operation::Get { allow: vec![] }, ..create };
    let mut signed = client.perform(get.clone()).unwrap();
    assert_eq!(signed.id, credential.id);
    let mut other = get.clone();
    other.origin = Url::parse("https://pay.example.org:8443").unwrap().origin();
    assert_eq!(rp.verify(&other, &signed), Err(Error::Security));
    other = get.clone();
    other.top_origin = Some(other.origin.clone());
    assert_eq!(rp.verify(&other, &signed), Err(Error::Security));
    if let Response::Assertion { signature, .. } = &mut signed.response { *signature.last_mut().unwrap() ^= 1; }
    assert!(rp.verify(&get, &signed).is_err());
    assert_eq!(rp.sign_count(), 0);
    if let Response::Assertion { signature, .. } = &mut signed.response { *signature.last_mut().unwrap() ^= 1; }
    rp.verify(&get, &signed).unwrap();
    assert_eq!(rp.sign_count(), 1);
    let next = client.perform(get.clone()).unwrap();
    rp.verify(&get, &next).unwrap();
    assert_eq!(rp.sign_count(), 2);
    assert_eq!(rp.verify(&get, &signed), Err(Error::InvalidState));
    assert_eq!(rp.verify(&get, &next), Err(Error::InvalidState));
}

#[test]
fn ctap2_presence_verification_and_allow_list() {
    let client = Client(VirtualAuthenticator::new([1; 32]));
    let mut create = registration();
    client.0.set_user(false, true);
    assert_eq!(client.perform(create.clone()).unwrap_err(), Error::NotAllowed);
    client.0.set_user(true, false);
    assert_eq!(client.perform(create.clone()).unwrap_err(), Error::NotAllowed);
    client.0.set_user(true, true);
    if let Operation::Create { resident, .. } = &mut create.operation { *resident = false; }
    let credential = client.perform(create.clone()).unwrap();
    let mut rp = RegisteredCredential::register(&create, &credential).unwrap();
    let mut get = Request { operation: Operation::Get { allow: vec![] }, ..create };
    assert_eq!(client.perform(get.clone()).unwrap_err(), Error::NotAllowed);
    get.operation = Operation::Get { allow: vec![credential.id] };
    let signed = client.perform(get.clone()).unwrap();
    rp.verify(&get, &signed).unwrap();
    let Response::Assertion { mut auth_data, signature, user_handle } = signed.response else { panic!() };
    for flag in [1, 4] {
        auth_data[32] ^= flag;
        let tampered = Credential {
            client_data: signed.client_data.clone(), id: signed.id.clone(),
            response: Response::Assertion { auth_data: auth_data.clone(), signature: signature.clone(), user_handle: user_handle.clone() },
        };
        assert_eq!(rp.verify(&get, &tampered), Err(Error::Security));
        auth_data[32] ^= flag;
    }
}

#[test]
fn navigator_create_get_origin_and_secure_context() {
    let (wake, wakes) = mpsc::channel();
    let config = RuntimeConfig { wake: Some(Arc::new(move || { let _ = wake.send(()); })), ..RuntimeConfig::default() };
    let _registration = attach_webauthn(&config.profile_id, Arc::new(Client(VirtualAuthenticator::new([3; 32]))));
    let mut tab = PageSession::with_transport(Size::new(480., 320.), config, MockTransport::default());
    let mut font = FixedTextMeasurer;
    tab.handle_command(PageCommand::LoadHtml { base_url: "http://example.org/".into(), html: "<body>".into() }, &mut font);
    let insecure = tab.handle_command(PageCommand::EvalJs { id: 1, source: "typeof navigator.credentials".into() }, &mut font);
    assert!(insecure.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) if value == "undefined")));
    tab.handle_command(PageCommand::LoadHtml { base_url: "https://accounts.example.org/".into(), html: "<body>".into() }, &mut font);
    let source = r#"
        (async () => {
            const challenge = new Uint8Array(32);
            const c = navigator.credentials;
            try {
                await c.get({ publicKey: { challenge, rpId: "other.example.org" } });
                throw Error("RP accepted");
            } catch (e) { if (e.name !== "SecurityError") throw e; }
            const cred = await c.create({publicKey: {
                rp: { id: "example.org", name: "Tests" },
                user: { id: new Uint8Array([9]), name: "demo", displayName: "Demo" },
                challenge, pubKeyCredParams: [{ type: "public-key", alg: -7 }],
                authenticatorSelection: { residentKey: "required", userVerification: "required" }
            }});
            if (!(cred instanceof PublicKeyCredential) || !(cred.response instanceof AuthenticatorAttestationResponse)
                || cred.response.getPublicKeyAlgorithm() !== -7 || !cred.response.getPublicKey().byteLength) throw Error("create");
            challenge[0] = 1;
            const key = await c.get({ publicKey: { challenge, rpId: "example.org", userVerification: "required" } });
            const auth = new Uint8Array(key.response.authenticatorData);
            const data = JSON.parse(new TextDecoder().decode(key.response.clientDataJSON));
            if (cred.id !== key.id || !(key.response instanceof AuthenticatorAssertionResponse) || auth[36] !== 1
                || (auth[32] & 5) !== 5 || data.origin !== "https://accounts.example.org" || data.type !== "webauthn.get"
                || !data.challenge.startsWith("AQ") || data.crossOrigin || !key.response.signature.byteLength) throw Error("get");
        })().then(() => console.log("ceremony-ok"), e => console.error(e.name + " " + e.message));
    "#;
    let mut events = tab.handle_command(PageCommand::EvalJs { id: 2, source: source.into() }, &mut font);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        for event in events {
            match event {
                RuntimeEvent::Page(PageEvent::Console { message, .. }) if message == "ceremony-ok" => return,
                RuntimeEvent::Page(PageEvent::Console { level, message }) if level >= 3 => panic!("{message}"),
                RuntimeEvent::Page(PageEvent::EvalResult { ok: false, value, .. }) => panic!("{value}"),
                _ => (),
            }
        }
        wakes.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("authenticator wake");
        tab.collect_garbage();
        events = tab.poll(&mut font);
    }
}

#[test]
fn cross_origin_frame_requires_delegation() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Probe(AtomicUsize);
    impl WebAuthnHost for Probe {
        fn perform(&self, _: Request) -> Result<Credential> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(Error::NotSupported)
        }
    }
    let config = RuntimeConfig::default();
    let probe = Arc::new(Probe(AtomicUsize::new(0)));
    let _registration = attach_webauthn(&config.profile_id, probe.clone());
    let mut transport = MockTransport::default();
    let url = "https://other.example.net/";
    let mut frame = RawHttpResponse::new(200, br#"<script>
        navigator.credentials.get({publicKey:{challenge:new Uint8Array(32)}})
            .catch(e => console.log("policy:" + e.name));
    </script>"#);
    frame.headers.push(("Content-Type".into(), "text/html".into()));
    transport.insert("GET", &Url::parse(url).unwrap(), frame);
    let mut tab = PageSession::with_transport(Size::new(480., 320.), config, transport);
    let mut font = FixedTextMeasurer;
    let mut events = tab.handle_command(PageCommand::LoadHtml {
        base_url: "https://example.org/".into(), html: format!("<iframe src='{url}'></iframe>"),
    }, &mut font);
    events.extend(tab.poll_until_idle(&mut font, Duration::from_secs(2)));
    let messages: Vec<_> = events.iter().filter_map(|e| match e {
        RuntimeEvent::Page(PageEvent::Console { message, .. }) => Some(message.as_str()),
        _ => None,
    }).collect();
    assert!(messages.contains(&"policy:NotAllowedError"), "{messages:?}");
    assert_eq!(probe.0.load(Ordering::SeqCst), 0);
}

#[test]
fn no_hardware_io_without_gesture_and_registration() {
    struct Gated;
    impl AuthenticatorBackend for Gated {
        fn requires_activation(&self) -> bool { true }
        fn transact(&self, _: &[u8]) -> Result<Vec<u8>> { panic!("hardware touched without user activation") }
    }
    let config = RuntimeConfig::default();
    let registration = attach_webauthn(&config.profile_id, Arc::new(Client(Gated)));
    let mut tab = PageSession::with_transport(Size::new(480., 320.), config, MockTransport::default());
    let mut font = FixedTextMeasurer;
    tab.handle_command(PageCommand::LoadHtml { base_url: "https://example.org/".into(), html: "<body>".into() }, &mut font);
    let mut check = || {
        let events = tab.handle_command(PageCommand::EvalJs { id: 1, source:
            "navigator.credentials.get({publicKey:{challenge:new Uint8Array(32)}}).catch(e=>console.log(e.name))".into() }, &mut font);
        assert!(events.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::Console { message, .. }) if message == "NotAllowedError")));
    };
    check();
    drop(registration);
    check();
}

#[test]
fn delegated_frame_sends_its_own_origin_and_top_origin() {
    struct Capture(mpsc::SyncSender<Request>);
    impl WebAuthnHost for Capture {
        fn perform(&self, req: Request) -> Result<Credential> {
            self.0.try_send(req).unwrap();
            Err(Error::NotSupported)
        }
    }
    let config = RuntimeConfig::default();
    let (tx, rx) = mpsc::sync_channel(1);
    let _registration = attach_webauthn(&config.profile_id, Arc::new(Capture(tx)));
    let mut transport = MockTransport::default();
    let child = Url::parse("https://id.example.net/").unwrap();
    let mut frame = RawHttpResponse::new(200, br#"<script>
        navigator.credentials.get({publicKey:{challenge:new Uint8Array([3,5,7])}}).catch(() => {});
    </script>"#);
    frame.headers.push(("Content-Type".into(), "text/html".into()));
    transport.insert("GET", &child, frame);
    let mut tab = PageSession::with_transport(Size::new(480., 320.), config, transport);
    let mut font = FixedTextMeasurer;
    let top = Url::parse("https://example.org/").unwrap();
    tab.handle_command(PageCommand::LoadHtml { base_url: top.as_str(),
        html: format!("<iframe allow='publickey-credentials-get' src='{}'></iframe>", child.as_str()) }, &mut font);
    tab.poll_until_idle(&mut font, Duration::from_secs(2));
    let req = rx.recv_timeout(Duration::from_secs(2)).expect("delegated credential request");
    assert_eq!(req.origin, child.origin());
    assert_eq!(req.top_origin, Some(top.origin()));
    assert_eq!(req.rp_id, "id.example.net");
    assert_eq!(req.challenge, [3, 5, 7]);
}

#[test]
fn deterministic_ctap_and_platform_json_bindings() {
    let a = Client(VirtualAuthenticator::new([2; 32]));
    let b = Client(VirtualAuthenticator::new([2; 32]));
    assert_eq!(a.0.transact(&[4]).unwrap()[0], 0);
    let create = registration();
    let mut first = a.perform(create.clone()).unwrap();
    let second = b.perform(create.clone()).unwrap();
    assert_eq!(first.id, second.id);
    assert_eq!(first.client_data, second.client_data);
    first.client_data.insert(1, b' ');
    assert!(RegisteredCredential::register(&create, &first).is_ok());
    first.client_data.splice(1..1, b"\"origin\":\"https://other.example.org\",".iter().copied());
    assert!(RegisteredCredential::register(&create, &first).is_err());
}
