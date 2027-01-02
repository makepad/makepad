#![forbid(unsafe_code)]
use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

struct Tab {
    session: PageSession,
    wakes: mpsc::Receiver<()>,
}
impl Tab {
    fn new() -> Self {
        let (wake, wakes) = mpsc::channel();
        let config = RuntimeConfig {
            wake: Some(Arc::new(move || {
                let _ = wake.send(());
            })),
            ..RuntimeConfig::default()
        };
        Self { session: PageSession::with_transport(Size::new(480., 320.), config, MockTransport::default()), wakes }
    }
    fn load(&mut self, base: &str) {
        self.session.handle_command(
            PageCommand::LoadHtml { base_url: base.into(), html: "<title>crypto</title>".into() },
            &mut FixedTextMeasurer,
        );
    }
    fn eval(&mut self, source: &str) -> Vec<RuntimeEvent> {
        self.session.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer)
    }
    fn run(&mut self, script: &str) {
        let source=format!("(async function(){{ {script} }})().then(()=>console.log('crypto-pass'),e=>console.error('crypto-fail '+e.name+' '+e.message));");
        let mut events = self.eval(&source);
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            for event in events {
                match event {
                    RuntimeEvent::Page(PageEvent::Console { message, .. }) if message == "crypto-pass" => return,
                    RuntimeEvent::Page(PageEvent::Console { level, message }) if level >= 3 => {
                        panic!("page script: {message}")
                    }
                    RuntimeEvent::Page(PageEvent::EvalResult { ok: false, value, .. }) => panic!("eval: {value}"),
                    _ => (),
                }
            }
            self.wakes.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("crypto worker wake");
            self.session.collect_garbage();
            events = self.session.poll(&mut FixedTextMeasurer);
        }
    }
}

#[test]
fn subtle_secure_context_gate() {
    let mut tab = Tab::new();
    for (url, secure) in [
        ("http://example.com", false),
        ("https://accounts.google.com", true),
        ("http://localhost:8080", true),
        ("http://localhost.example.com", false),
    ] {
        tab.load(url);
        let events=tab.eval("[crypto instanceof Crypto, typeof crypto.getRandomValues, typeof crypto.randomUUID, typeof crypto.subtle, typeof SubtleCrypto, typeof CryptoKey].join('|')");
        let result = events.iter().find_map(|e| {
            if let RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) = e {
                Some(value.as_str())
            } else {
                None
            }
        });
        assert_eq!(
            result,
            Some(if secure {
                "true|function|function|object|function|function"
            } else {
                "true|function|undefined|undefined|undefined|undefined"
            }),
            "{url}"
        );
    }
}
#[test]
fn subtle_non_extractable_and_usage_enforcement() {
    let mut tab = Tab::new();
    tab.load("https://example.com/");
    tab.run(r#"
        const s=crypto.subtle;
        function check(ok,why){if(!ok) throw Error(why)}
        async function rejects(f, name){
            let p;
            try {p=f()} catch(e){throw Error("synchronous "+e.name)}
            check(p instanceof Promise,"expected Promise");
            let err;
            try {await p} catch(e){err=e}
            check(err && err.name===name,"expected "+name+", got "+(err && err.name));
            if(name!=="TypeError") check(err instanceof DOMException,"expected DOMException");
        }
        const gcm={name:"AES-GCM",iv:new Uint8Array(12)};
        const k=await s.generateKey({name:"AES-GCM",length:128},false,["encrypt"]);
        const kw=await s.generateKey({name:"AES-KW",length:128},true,["wrapKey"]);
        check(k instanceof CryptoKey && k.type==="secret" && !k.extractable,"key metadata");
        check(k.algorithm.name==="AES-GCM" && k.algorithm.length===128,"key algorithm");
        await rejects(()=>s.exportKey("raw",k),"InvalidAccessError");
        await rejects(()=>s.wrapKey("raw",k,kw,"AES-KW"),"InvalidAccessError");
        await rejects(()=>s.decrypt(gcm,k,new Uint8Array(16)),"InvalidAccessError");
        await rejects(()=>s.sign("HMAC",k,new Uint8Array()),"InvalidAccessError");
        await rejects(()=>s.exportKey("raw",Object.create(CryptoKey.prototype)),"TypeError");
        await rejects(()=>s.importKey("jwk",{kty:"oct",k:"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",ext:false},"AES-GCM",true,["encrypt"]),"DataError");
        await rejects(()=>s.digest("MD5",new Uint8Array()),"NotSupportedError");
        await rejects(()=>s.digest("SHA-256",{}),"TypeError");
        const pass=await s.importKey("raw",new TextEncoder().encode("password"),"PBKDF2",false,["deriveBits"]);
        const spec={name:"PBKDF2",hash:"SHA-256",salt:new TextEncoder().encode("salt"),iterations:20001};
        const jobs=[s.deriveBits(spec,pass,128),s.deriveBits(spec,pass,128),s.deriveBits(spec,pass,128)];
        const values=await Promise.all(jobs);
        check(values.every(v=>v.byteLength===16),"all queued jobs completed");
        const rsa=await s.generateKey({name:"RSA-PSS",modulusLength:1024,publicExponent:new Uint8Array([1,0,1]),hash:"SHA-256"},false,["sign","verify"]);
        const pss={name:"RSA-PSS",saltLength:32}, message=new Uint8Array([1,2,3]);
        const signed=await s.sign(pss,rsa.privateKey,message);
        check(await s.verify(pss,rsa.publicKey,signed,message),"worker-generated RSA keypair");
    "#);
}
#[test]
fn subtle_google_pkce_and_meet_e2ee_flow() {
    let mut tab = Tab::new();
    tab.load("https://accounts.google.com/");
    tab.run(r#"
        const s=crypto.subtle, enc=new TextEncoder();
        function check(ok,why){if(!ok) throw Error(why)}
        function hex(data){return Array.from(new Uint8Array(data),x=>x.toString(16).padStart(2,"0")).join("")}
        const verifier=enc.encode("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
        const challenge=await s.digest("SHA-256",verifier);
        check(hex(challenge)==="13d31e961a1ad8ec2f16b10c4c982e0876a878ad6df144566ee1894acb70f9c3","RFC 7636 PKCE challenge");
        const curve={name:"ECDH",namedCurve:"P-256"};
        const alice=await s.generateKey(curve,false,["deriveBits"]);
        const bob=await s.generateKey(curve,false,["deriveBits"]);
        async function sessionKey(privateKey, pub){
            const derived=await s.deriveBits({name:"ECDH",public:pub},privateKey,256);
            const base=await s.importKey("raw",derived,"HKDF",false,["deriveKey"]);
            return s.deriveKey({name:"HKDF",hash:"SHA-256",salt:new Uint8Array(32),info:enc.encode("meeting")},
                base,{name:"AES-GCM",length:256},false,["encrypt","decrypt","wrapKey","unwrapKey"]);
        }
        const sender=await sessionKey(alice.privateKey,bob.publicKey);
        const receiver=await sessionKey(bob.privateKey,alice.publicKey);
        const frame=enc.encode("frame"), gcm={name:"AES-GCM",iv:new Uint8Array(12),additionalData:enc.encode("header")};
        const cipher=await s.encrypt(gcm,sender,frame);
        check(hex(await s.decrypt(gcm,receiver,cipher))===hex(frame),"peer decrypt");
        const media=await s.generateKey({name:"AES-GCM",length:256},true,["encrypt"]);
        gcm.iv[0]=1;
        const wrapped=await s.wrapKey("raw",media,sender,gcm);
        const unwrapped=await s.unwrapKey("raw",wrapped,receiver,gcm,"AES-GCM",true,["encrypt"]);
        check(hex(await s.exportKey("raw",unwrapped))===hex(await s.exportKey("raw",media)),"peer unwrap");
        gcm.iv[0]=2;
        const wrappedJwk=await s.wrapKey("jwk",media,sender,gcm);
        const privateMedia=await s.unwrapKey("jwk",wrappedJwk,receiver,gcm,"AES-GCM",false,["encrypt"]);
        gcm.iv[0]=3;
        check(hex(await s.encrypt(gcm,privateMedia,frame))===hex(await s.encrypt(gcm,media,frame)),"JWK wrap");
        const ecdsa={name:"ECDSA",namedCurve:"P-256"};
        const signing=await s.generateKey(ecdsa,true,["sign","verify"]);
        const jwk=await s.exportKey("jwk",signing.publicKey);
        check(jwk.kty==="EC" && jwk.crv==="P-256" && jwk.key_ops[0]==="verify","public JWK metadata");
        const verifyKey=await s.importKey("jwk",jwk,ecdsa,true,["verify"]);
        const sigAlg={name:"ECDSA",hash:"SHA-256"};
        const signature=await s.sign(sigAlg,signing.privateKey,frame);
        check(await s.verify(sigAlg,verifyKey,signature,frame),"JWK verification");
    "#);
}
#[test]
fn subtle_buffers_curves_and_error_order() {
    let mut tab = Tab::new();
    tab.load("https://example.com/");
    tab.run(r#"
        const s=crypto.subtle;
        function check(ok,why){if(!ok) throw Error(why)}
        async function rejects(p, name){
            let err;
            try {await p} catch(e){err=e}
            check(err && err.name===name,"expected "+name+", got "+(err && err.name));
        }
        // A buffer detached while the algorithm is normalized holds no bytes.
        const data=new Uint8Array([1,2,3]);
        const digest=await s.digest({get name(){data.buffer.transfer(); return "SHA-256"}},data);
        check(new Uint8Array(digest)[0]===0xe3,"digest of the empty input");
        // Key bytes are copied after normalization.
        const raw=new Uint8Array(16);
        const key=await s.importKey("raw-secret",raw,{get name(){raw[0]=9; return "AES-GCM"}},true,["encrypt"]);
        check(new Uint8Array(await s.exportKey("raw",key))[0]===9,"bytes after the getter");
        const shared=new WebAssembly.Memory({shared:true,initial:1,maximum:1}).buffer;
        const resizable=new ArrayBuffer(16,{maxByteLength:32});
        for(const buffer of [shared,resizable]){
            for(const source of [buffer,new Uint8Array(buffer,1,12),new DataView(buffer,2,12)]){
                await rejects(s.digest("SHA-256",source),"TypeError");
                await rejects(s.encrypt({name:"AES-GCM",iv:source},key,raw),"TypeError");
                await rejects(s.encrypt({name:"AES-GCM",iv:raw,additionalData:source},key,raw),"TypeError");
                await rejects(s.encrypt({name:"AES-GCM",iv:raw},key,source),"TypeError");
            }
        }
        await rejects(s.generateKey({name:"AES-GCM",length:128},true,["encapsulateKey"]),"SyntaxError");
        await rejects(s.importKey("jwk",{kty:"oct",k:"AAAAAAAAAAAAAAAAAAAAAA",key_ops:["encrypt","encrypt"]},"AES-GCM",true,["encrypt"]),"DataError");
        await s.importKey("jwk",{kty:"oct",k:"AAAAAAAAAAAAAAAAAAAAAA",key_ops:["encrypt","other"]},"AES-GCM",true,["encrypt"]);
        for (const name of ["ECDH","X25519"]) {
            const alg={name,namedCurve:"P-521"};
            const a=await s.generateKey(alg,false,["deriveBits"]), b=await s.generateKey(alg,false,["deriveBits"]);
            check(a.publicKey.algorithm.name===name,"algorithm name");
            const left=await s.deriveBits({name,public:b.publicKey},a.privateKey,256);
            const right=await s.deriveBits({name,public:a.publicKey},b.privateKey,256);
            check(String(new Uint8Array(left))===String(new Uint8Array(right)),name+" agreement");
        }
        check(Object.keys(Crypto.prototype).includes("getRandomValues"),"enumerable operation");
    "#);
}
#[test]
fn subtle_modern_algorithms_and_supports() {
    let mut tab = Tab::new();
    tab.load("https://example.com/");
    tab.run(r#"
        const s=crypto.subtle, data=new Uint8Array([1,2,3]);
        function check(ok,why){if(!ok) throw Error(why)}
        async function rejects(p, name){
            let err;
            try {await p} catch(e){err=e}
            check(err && err.name===name,"expected "+name+", got "+(err && err.name));
        }
        const same=(a,b)=>String(new Uint8Array(a))===String(new Uint8Array(b));
        check(SubtleCrypto.supports("digest","sha3-256"),"digest");
        check(["ECDSA","ECDH","RSA-PSS"].every(n=>SubtleCrypto.supports("getPublicKey",n)),"getPublicKey by name");
        check(!SubtleCrypto.supports("generateKey","HKDF"),"KDF generation");
        check(!SubtleCrypto.supports("deriveBits",{name:"PBKDF2",hash:"SHA-256",salt:data,iterations:1},11),"length");
        const out=await s.digest({name:"cSHAKE128",outputLength:128},data);
        check(out.byteLength===16,"XOF length");
        const ed=await s.generateKey("Ed25519",false,["sign","verify"]);
        const signature=await s.sign("Ed25519",ed.privateKey,data);
        const pub=await s.getPublicKey(ed.privateKey,["verify"]);
        check(await s.verify("Ed25519",pub,signature,data),"Ed25519");
        await rejects(s.sign("Ed448",ed.privateKey,data),"InvalidAccessError");
        const x=await s.generateKey("X448",false,["deriveBits"]);
        await rejects(s.deriveBits({name:"X25519",public:x.publicKey},x.privateKey,128),"InvalidAccessError");
        const kem=await s.generateKey("ML-KEM-768",false,["encapsulateKey","decapsulateBits"]);
        const sent=await s.encapsulateKey("ML-KEM-768",kem.publicKey,"ChaCha20-Poly1305",true,["encrypt"]);
        const shared=await s.decapsulateBits("ML-KEM-768",kem.privateKey,sent.ciphertext);
        check(same(shared,await s.exportKey("raw-secret",sent.sharedKey)),"shared secret");
        await rejects(s.exportKey("raw",sent.sharedKey),"NotSupportedError");
        let branded=false;
        try { crypto.randomUUID.call(null) } catch(e) { branded=e instanceof TypeError }
        check(branded && crypto.randomUUID().length===36,"randomUUID receiver");
    "#);
}
