#![forbid(unsafe_code)]

use makepad_web_ai_host::{HostWebNnBackend, StubWindowAiBackend};
use makepad_web_net::{MockTransport, Url};
use makepad_web_runtime::{AuthenticatedPeer, BrowserContextId, CapabilityBroker, CapabilityLifetime,
    CapabilityScope, DocIncarnation, FrameId, PageSession, ProcessIncarnation, RuntimeConfig, RuntimeEvent, TabHandle};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use makepad_web_types::ai::*;
use std::sync::{Arc, mpsc, atomic::{AtomicUsize, Ordering}};
use std::time::{Duration, Instant};

struct Page {
    session: PageSession,
    wake: mpsc::Receiver<()>,
    prompts: Arc<AtomicUsize>,
}

impl Page {
    fn new(url: &str, private: bool, nn: Option<Arc<HostWebNnBackend>>, model: Option<Arc<StubWindowAiBackend>>) -> Self {
        let (send, wake) = mpsc::channel();
        let mut config = RuntimeConfig { web_nn: nn.map(|m| m as Arc<dyn WebNnBackend>),
            window_ai: model.map(|m| m as Arc<dyn WindowAiBackend>),
            wake: Some(Arc::new(move || { let _ = send.send(()); })), ..RuntimeConfig::default() };
        let broker = Arc::new(CapabilityBroker::new());
        let peer = AuthenticatedPeer { context_id: BrowserContextId(7), process_incarnation: ProcessIncarnation(11) };
        let (tab_id, frame_id, doc_incarnation) = (TabHandle(3), FrameId(4), DocIncarnation(5));
        let origin = Url::parse(url).unwrap().origin();
        broker.bind_frame(peer.context_id, tab_id, frame_id).unwrap();
        let lifetime = CapabilityLifetime::Document { frame_id, doc_incarnation };
        let scope = CapabilityScope::WebNn { tab_id, frame_id, doc_incarnation, origin: origin.clone(), vram_quota_bytes: 4096 };
        let tensor = broker.mint(peer, scope, lifetime).unwrap();
        let grant = std::sync::OnceLock::new();
        let prompts = Arc::new(AtomicUsize::new(0));
        let decisions = prompts.clone();
        config.bind_ai_document(broker.clone(), peer, tab_id, frame_id, doc_incarnation, origin, private, 4096,
            move |scope, prompt| match scope {
                CapabilityScope::WebNn { .. } => Some(tensor.id),
                CapabilityScope::WindowAi { kind: WindowAiTaskKind::Prompt, .. } if prompt => Some(*grant.get_or_init(|| {
                    decisions.fetch_add(1, Ordering::Relaxed);
                    broker.mint(peer, scope.clone(), lifetime).unwrap().id
                })),
                _ => grant.get().copied(),
            });
        let mut session = PageSession::with_transport(Size::new(300., 200.), config, MockTransport::default());
        session.handle_command(PageCommand::LoadHtml { base_url: url.into(), html: "<body>".into() }, &mut FixedTextMeasurer);
        Self { session, wake, prompts }
    }

    fn eval(&mut self, script: &str) -> String {
        self.session.handle_command(PageCommand::EvalJs { id: 1, source: script.into() }, &mut FixedTextMeasurer)
            .into_iter().find_map(|e| match e {
                RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                    assert!(ok, "eval failed: {value}");
                    Some(value)
                }
                _ => None,
            }).unwrap()
    }

    fn run(&mut self, script: &str) -> String {
        self.eval(&format!(r#"window.answer = null; (async () => {{ {script} }})().then(
            v => window.answer = String(v), e => window.answer = 'error ' + e.name + ' ' + e.message); true"#));
        let end = Instant::now() + Duration::from_secs(1);
        loop {
            self.session.poll(&mut FixedTextMeasurer);
            let result = self.eval("window.answer");
            if result != "null" { return result; }
            let left = end.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "AI request did not settle");
            self.wake.recv_timeout(left).expect("host completion");
        }
    }

    fn navigate(&mut self) {
        self.session.handle_command(PageCommand::LoadHtml { base_url: "https://next.test/".into(),
            html: "<body>".into() }, &mut FixedTextMeasurer);
    }
}

#[test]
fn w4b_webnn_accel_graph_numeric_parity_and_budget() {
    let mut oracle = Vec::new();
    for host in [HostWebNnBackend::reference_only(), HostWebNnBackend::default()] {
        let backend = Arc::new(host);
        let mut page = Page::new("https://nn.test/", false, Some(backend.clone()), None);
        let value = page.run(r#"
            const c = await navigator.ml.createContext();
            const b = new MLGraphBuilder(c), limits = c.opSupportLimits();
            const ops = ['conv2d','averagePool2d','reshape','matmul','biasAdd','clamp','layerNormalization','gelu','softmax'];
            if (ops.some(op => !limits[op] || typeof b[op] !== 'function') || limits.maxTensorByteLength !== 4096)
                return 'bad limits';
            if (limits.conv2d.input.dataTypes.join() !== 'float32' || limits.gather.indices.dataTypes.join() !== 'int32,uint32')
                return 'bad operand types';
            const d = shape => ({dataType:'float32', shape, writable:true, readable:true});
            const k = (shape, v) => b.constant(d(shape), new Float32Array(v));
            let x = b.input('x', d([1,1,2,2]));
            let z = b.conv2d(x,k([1,1,1,1],[2]));
            z = b.averagePool2d(z,{windowDimensions:[2,1]});
            z = b.reshape(z,[1,2]);
            z = b.matmul(z,k([2,3],[1,-1,0,0,1,1]));
            z = b.biasAdd(z,k([3],[0,-1,1]));
            z = b.clamp(z,{minValue:0,maxValue:5});
            z = b.layerNormalization(z,{axes:[1]});
            z = b.softmax(b.gelu(z),1);
            const g = await b.build({y:z}), input = await c.createTensor(d([1,1,2,2]));
            const output = await c.createTensor(d([1,3]));
            c.writeTensor(input, new Float32Array([1,2,3,4]));
            c.dispatch(g,{x:input},{y:output});
            const result = new Float32Array(await c.readTensor(output));
            try { await c.createTensor(d([1024])); return 'quota breach' }
            catch(e) { if (e.name !== 'QuotaExceededError') return e.name }
            const b1 = new MLGraphBuilder(c), b2 = new MLGraphBuilder(c);
            b1.constant(d([1024]), new Float32Array(1024));
            try { b2.constant(d([1]), new Float32Array(1)); return 'staged constant quota breach' }
            catch(e) { if (e.name !== 'QuotaExceededError') return e.name }
            c.destroy();
            await c.lost;
            return result.join(',');
        "#);
        let out: Vec<f32> = value.split(',').map(|s| s.parse().unwrap_or_else(|_| panic!("{value}"))).collect();
        assert_eq!(out.len(), 3);
        // Independently normalize [4, 1, 5], apply erf GELU and softmax.
        for (&got, expected) in out.iter().zip([0.2900744, 0.19986154, 0.51006407]) {
            assert!(makepad_ai_accel::close(got, expected, 1e-4, 1e-4), "{out:?}");
        }
        assert!(out[2] > out[0] && out[0] > out[1] && (out.iter().sum::<f32>() - 1.).abs() < 1e-5, "{out:?}");
        if oracle.is_empty() { oracle = out.clone(); }
        for (&got, &expected) in out.iter().zip(&oracle) {
            assert!(makepad_ai_accel::close(got, expected, 1e-4, 1e-4), "{out:?} vs {oracle:?}");
        }
        assert_eq!(backend.live_bytes(), 0);
        assert_eq!(page.run("const c = await navigator.ml.createContext(); await c.createTensor({shape:[4],dataType:'float32'}); return 'live'"), "live");
        assert_eq!(backend.live_bytes(), 16);
        page.navigate();
        assert_eq!(backend.live_bytes(), 0);
    }
}

#[test]
fn w4b_window_ai_origin_isolation_streaming_and_abort() {
    let model = Arc::new(StubWindowAiBackend::default());
    let mut a = Page::new("https://a.test/", false, None, Some(model.clone()));
    let mut b = Page::new("https://b.test/", false, None, Some(model.clone()));
    assert_eq!(a.run("return await window.ai.languageModel.availability()"), "available");
    assert_eq!(a.prompts.load(Ordering::Acquire), 0);
    assert_eq!(a.run(r#"
        const m = await ai.languageModel.create({systemPrompt:'A secret'});
        const ctrl = new AbortController();
        const reader = m.promptStreaming('A secret',{signal:ctrl.signal}).getReader();
        let chunks = [];
        for(let i=0;i<7;i++) chunks.push((await reader.read()).value);
        ctrl.abort();
        try { await reader.read(); return 'leaked' } catch (e) { return chunks.join('') + '/' + e.name }
    "#), "Local ✓/AbortError");
    assert_eq!(a.prompts.load(Ordering::Acquire), 1);
    assert_eq!(model.live_sessions(), 0);
    assert_eq!(b.run("window.sessionB = await LanguageModel.create(); return await sessionB.prompt('B')"), "Local ✓ B");
    assert_eq!(b.prompts.load(Ordering::Acquire), 1);
    assert_eq!(b.eval("sessionB.inputUsage"), "1");
    assert_eq!(b.run(r#"
        const c = new AbortController();
        const copy = await sessionB.clone({signal:c.signal});
        Object.setPrototypeOf(copy, null);
        c.abort();
        return sessionB.inputQuota;
    "#), "4096");
    assert_eq!(model.live_sessions(), 1);
    let mut private = Page::new("https://b.test/", true, None, Some(model.clone()));
    assert_eq!(private.run("return await LanguageModel.availability()"), "unavailable");
    assert!(private.run("return await LanguageModel.create()").starts_with("error "));
    assert_eq!(private.prompts.load(Ordering::Acquire), 0);
    b.navigate();
    assert_eq!(model.live_sessions(), 0);
}

#[test]
fn w4b_host_budget_is_shared_only_within_the_browser_principal() {
    let spec = |context_id, origin: &str| WindowAiSessionSpec { context_id, origin: origin.into(),
        kind: WindowAiTaskKind::Prompt, max_input_tokens: 4, max_output_tokens: 16, timeout_ms: 1000,
        source_language: None, target_language: None, system_prompt: None };
    let host = StubWindowAiBackend::default().with_token_budget(20);
    for (context, site) in [(1, "https://a.test"), (1, "https://b.test"), (2, "https://a.test")] {
        let id = host.create_session(spec(context, site)).unwrap();
        let mut chunks = 0;
        let result = host.prompt_stream(id, "go", &mut |_| {
            chunks += 1;
            host.cancel_session(id);
            true
        });
        assert_eq!(result, Err(WindowAiError::Aborted));
        assert_eq!(chunks, 1);
        host.destroy_session(id);
        let next = host.create_session(spec(context, site)).unwrap();
        assert_eq!(host.prompt_stream(next, "go", &mut |_| true), Err(WindowAiError::QuotaExceeded));
        host.destroy_session(next);
    }
    assert_eq!(host.live_sessions(), 0);
    let host = StubWindowAiBackend::default().with_time_budget(Duration::ZERO);
    let id = host.create_session(spec(1, "https://a.test")).unwrap();
    assert_eq!(host.prompt_stream(id, "go", &mut |_| panic!("over budget")), Err(WindowAiError::QuotaExceeded));
    host.destroy_session(id);
}
