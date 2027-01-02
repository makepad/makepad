//! Exercise WebCodecs through page script, including worker replies on the page event loop.
#![forbid(unsafe_code)]
use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

fn eval(page: &mut PageSession, source: &str) -> String {
    page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer)
        .into_iter()
        .find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
            RuntimeEvent::Page(PageEvent::EvalResult { ok: false, value, .. }) => panic!("JS threw {value}"),
            _ => None,
        })
        .expect("EvalResult")
}

fn run(body: &str) {
    run_page(body, false);
}

fn run_page(body: &str, stress_gc: bool) {
    let (wake, ready) = mpsc::channel();
    let config = RuntimeConfig {
        wake: Some(Arc::new(move || {
            let _ = wake.send(());
        })),
        ..RuntimeConfig::default()
    };
    let mut page = PageSession::with_transport(Size::new(320., 200.), config, MockTransport::default());
    page.handle_command(
        PageCommand::LoadHtml { base_url: "https://example.test/".into(), html: "<!doctype html><body></body>".into() },
        &mut FixedTextMeasurer,
    );
    page.set_stress_gc(stress_gc);
    let common = r#"
        const check = (v, msg) => { if (!v) throw Error(msg); };
        const named = async (f, name) => {
            let caught; try { await f(); } catch(e) { caught = e; }
            check(caught && caught.name === name, 'expected ' + name + ', got ' + caught);
        };
        const bytes = a => new Uint8Array(a);
        const pcmConfig = {codec:'opus',sampleRate:48000,numberOfChannels:1};
    "#;
    eval(
        &mut page,
        &format!(
            "globalThis.result='pending'; (async()=>{{ {common}\n{body} }})().then(\
        ()=>globalThis.result='ok', e=>globalThis.result=String(e));"
        ),
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        page.poll(&mut FixedTextMeasurer);
        let value = eval(&mut page, "globalThis.result");
        if value != "pending" {
            assert_eq!(value, "ok");
            break;
        }
        ready.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("codec worker completion");
    }
}

#[test]
fn webcodecs_video_frame_and_audio_data_lifecycle_copy_clone_close() {
    run(r#"
        const init={format:'RGBA',codedWidth:2,codedHeight:1,timestamp:-99,duration:31};
        const source=bytes([0,8,7,6,5,4,3,2,1,0]);
        const f=new VideoFrame(new DataView(source.buffer,1,8),init);
        source.fill(0);
        const clone=f.clone(); const crop=new VideoFrame(f,{visibleRect:{x:1,y:0,width:1,height:1}});
        check(f.codedWidth===2 && f.allocationSize()===8 && crop.allocationSize()===4 && crop.displayWidth===1,'frame geometry');
        check(f.timestamp===-99 && f.duration===31 && f.colorSpace.matrix==='rgb','frame metadata');
        f.close(); await named(()=>f.clone(),'InvalidStateError');
        await named(()=>f.copyTo(bytes(8)),'InvalidStateError');
        const out=bytes(12); out.fill(99);
        const layout=await clone.copyTo(new DataView(out.buffer,2,8));
        check(layout[0].stride===8 && out.join()==='99,99,8,7,6,5,4,3,2,1,99,99','RGBA view copy');
        await crop.copyTo(out,{format:'BGRA'});
        check(out.slice(0,4).join()==='2,3,4,1','cropped format conversion');
        const yuv={format:'I420',codedWidth:3,codedHeight:3,timestamp:0};
        await named(()=>new VideoFrame(bytes(16),yuv),'TypeError');
        const y = bytes(17); for(let i=0;i<17;i++) y[i]=i+1;
        const planar=new VideoFrame(y,yuv);
        const custom=[{offset:2,stride:5},{offset:19,stride:3},{offset:27,stride:2}];
        check(planar.allocationSize({layout:custom})===31,'odd chroma and padded planes');
        const yp=bytes(31); yp.fill(99);
        await planar.copyTo(yp,{layout:custom});
        check(yp[2]===1 && yp[9]===6 && yp[10]===99 && yp[19]===10 && yp[30]===17,'plane content and padding');
        const nv=new VideoFrame(y,{...yuv,format:'NV12'});
        check(nv.allocationSize()===17,'NV12 rounded chroma');
        await named(()=>planar.copyTo(yp,{layout:[custom[0],custom[0],custom[2]]}),'TypeError');
        const canvas=document.createElement('canvas');canvas.width=1;canvas.height=1;
        const ctx=canvas.getContext('2d');ctx.fillStyle='#ff0000';ctx.fillRect(0,0,1,1);
        const cf=new VideoFrame(canvas,{timestamp:7});const cp=bytes(4);await cf.copyTo(cp);
        check(cp.join()==='255,0,0,255','canvas source');cf.close();nv.close();planar.close();crop.close();clone.close();

        const off=new OffscreenCanvas(2,1);const painter=off.getContext('2d');
        painter.fillStyle='#336699';painter.fillRect(0,0,2,1);
        const bitmap=off.transferToImageBitmap();
        check(bitmap instanceof ImageBitmap && bitmap.width===2,'offscreen bitmap');
        const image=new VideoFrame(bitmap,{timestamp:2});bitmap.close();const pixel=bytes(8);
        await image.copyTo(pixel);check(pixel.join()==='51,102,153,255,51,102,153,255','bitmap pixels survive close');
        await named(()=>new VideoFrame(bitmap,{timestamp:0}),'InvalidStateError');
        const transparent=new VideoFrame(off,{timestamp:0});await transparent.copyTo(pixel);
        check(pixel.every(v=>v===0),'transferred canvas is clear');image.close();transparent.close();
        const fromCanvas=await createImageBitmap(canvas);
        const again=new VideoFrame(fromCanvas,{timestamp:8});await again.copyTo(pixel);
        check(pixel[0]===255 && pixel[3]===255,'createImageBitmap snapshot');again.close();fromCanvas.close();
        const fromData=await createImageBitmap(new ImageData(new Uint8ClampedArray([7,11,13,255]),1,1));
        const df=new VideoFrame(fromData,{timestamp:1});await df.copyTo(cp);
        check(cp.join()==='7,11,13,255','ImageData bitmap');df.close();fromData.close();

        let heard=0;off.addEventListener('ping',()=>heard++);off.dispatchEvent(new Event('ping'));
        check(off instanceof EventTarget && heard===1,'OffscreenCanvas is an event target');
        const placeholder=document.createElement('canvas');placeholder.width=3;
        const moved=placeholder.transferControlToOffscreen();
        check(moved instanceof OffscreenCanvas && moved.width===3,'control moves to an OffscreenCanvas');
        await named(()=>placeholder.getContext('2d'),'InvalidStateError');
        await named(()=>placeholder.transferControlToOffscreen(),'InvalidStateError');
        await named(()=>{placeholder.width=4;},'InvalidStateError');
        check(moved.getContext('2d')!==null,'the transferred canvas draws');
        ctx.globalCompositeOperation='copy';ctx.fillStyle='rgba(0,0,255,0.5)';ctx.fillRect(0,0,1,1);
        const copied=ctx.getImageData(0,0,1,1).data;
        check(copied[0]===0 && copied[2]===255 && Math.abs(copied[3]-128)<2,'copy replaces the backdrop');
        ctx.globalCompositeOperation='glow';check(ctx.globalCompositeOperation==='copy','unknown operations are ignored');

        const info={format:'f32',sampleRate:48000,numberOfFrames:3,numberOfChannels:2,timestamp:55};
        const a=new AudioData({...info,data:new Float32Array([1,-1,.5,-.5,.25,-.25])});
        check(a.duration===62 && a.allocationSize({planeIndex:0})===24,'audio metadata');
        const sample=new Int16Array(2);
        a.copyTo(sample,{format:'s16-planar',planeIndex:1,frameOffset:1,frameCount:2});
        check(sample.join()==='-16384,-8192','channel conversion and offset');
        const b=a.clone();a.close();await named(()=>a.clone(),'InvalidStateError');
        await named(()=>a.copyTo(sample,{planeIndex:0}),'InvalidStateError');
        const sp=new AudioData({...info,numberOfFrames:1,format:'s16-planar',data:sample});
        const fp=new Float32Array(2);sp.copyTo(fp,{planeIndex:0,format:'f32'});
        check(fp[0]===-.5 && fp[1]===-.25,'planar to interleaved');
        await named(()=>new AudioData({...info,data:bytes(25)}),'TypeError');
        await named(()=>b.allocationSize({planeIndex:2,format:'f32-planar'}),'RangeError');
        sp.close();b.close();
        for(const C of [EncodedVideoChunk,EncodedAudioChunk]){
            const c=new C({type:'delta',timestamp:-32,duration:8,data:new DataView(out.buffer,1,3)});
            check(c.type==='delta' && c.timestamp===-32 && c.duration===8 && c.byteLength===3,'chunk metadata');
            const d=bytes(3);c.copyTo(d);check(d.join()===out.slice(1,4).join(),'chunk bytes');
        }
    "#);
}

#[test]
fn webcodecs_opus_encode_decode_roundtrip() {
    run(r#"
        check((await AudioEncoder.isConfigSupported(pcmConfig)).supported,'Opus encoder');
        check((await AudioDecoder.isConfigSupported(pcmConfig)).supported,'Opus decoder');
        const chunks=[],audio=[],errors=[];
        let decoderConfig;
        const enc=new AudioEncoder({output:(c,m)=>{chunks.push(c); if(m.decoderConfig) decoderConfig=m.decoderConfig;},error:e=>errors.push(e.name)});
        const dec=new AudioDecoder({output:a=>audio.push(a),error:e=>errors.push(e.name)});
        enc.configure(pcmConfig);
        let dequeued=0;enc.ondequeue=()=>{dequeued++;};
        const ts=100000;
        for(let i=0;i<3;i++){
            const data=new Float32Array(960);
            for(let f=0;f<data.length;f++) data[f]=.45*Math.sin(2*Math.PI*500*(i*960+f)/48000);
            const a=new AudioData({format:'f32',sampleRate:48000,numberOfChannels:1,numberOfFrames:960,timestamp:ts+i*20000,data});
            enc.encode(a); a.close();
        }
        check(enc.encodeQueueSize===3,'queued encodes');
        await enc.flush(); check(enc.encodeQueueSize===0 && dequeued>0 && chunks.length===3,'encoder drain '+errors);
        check(decoderConfig.codec==='opus' && decoderConfig.sampleRate===48000 && decoderConfig.numberOfChannels===1,'decoder metadata');
        dec.configure(decoderConfig);
        for(let i=0;i<chunks.length;i++){
            const c=chunks[i];check(c.timestamp===ts+i*20000 && c.duration===20000 && c.byteLength<960,'Opus packet metadata');
            dec.decode(c);
        }
        await dec.flush();check(dec.decodeQueueSize===0 && audio.length===3,'decoder drain '+errors);
        for(let i=0;i<3;i++){
            const a=audio[i];check(a.timestamp===ts+i*20000 && a.numberOfFrames===960 && a.sampleRate===48000,'decoded timestamp and frames');
            const samples=new Float32Array(960);a.copyTo(samples,{format:'f32-planar',planeIndex:0});
            let energy=0,cos=0,sin=0;
            for(let j=0;j<960;j++){const v=samples[j];energy+=v*v;cos+=v*Math.cos(j*Math.PI/48);sin+=v*Math.sin(j*Math.PI/48);}
            check(energy>10 && 2*(sin*sin+cos*cos)/(960*energy)>.6,'500 Hz reconstruction '+i+' energy '+energy);
            a.close();
        }
        enc.close();dec.close();check(enc.state==='closed' && dec.state==='closed' && !errors.length,'close codecs');
        for(const codec of ['ulaw','alaw','pcm-s16','pcm-f32','pcm']){
            const cfg={...pcmConfig,codec}; let packet,decoded;
            const e=new AudioEncoder({output:c=>packet=c,error:e=>errors.push(e)});
            const d=new AudioDecoder({output:a=>decoded=a,error:e=>errors.push(e)});
            e.configure(cfg);d.configure(cfg);
            const a=new AudioData({format:'s16',sampleRate:48000,numberOfChannels:1,numberOfFrames:3,timestamp:17,data:new Int16Array([-12000,0,12000])});
            e.encode(a); a.close();await e.flush();d.decode(packet);await d.flush();
            const p=new Int16Array(3);decoded.copyTo(p,{format:'s16',planeIndex:0});
            check(Math.abs(p[0]+12000)<500 && Math.abs(p[1])<=8 && Math.abs(p[2]-12000)<500,'PCM '+codec);
            decoded.close();e.close();d.close();
        }
        for(const codec of ['mp3','flac','vorbis']){
            check((await AudioDecoder.isConfigSupported({...pcmConfig,codec})).supported,'decoder '+codec);
            check(!(await AudioEncoder.isConfigSupported({...pcmConfig,codec})).supported,'encoder '+codec);
        }
    "#);
}

#[test]
fn webcodecs_video_decoder_state_machine_and_keyframe_guard() {
    run_page(
        r#"
        const config={codec:'png'}, frames=[], errors=[];
        const d=new VideoDecoder({output:v=>frames.push(v),error:e=>errors.push(e)});
        const s=await VideoDecoder.isConfigSupported(config);
        check(s.supported && s.config!==config && s.config.codec==='png','support dictionary');
        for(const codec of ['avc1.42001e','vp09.00.10.08','av01.0.04M.08','other']){
            check(!(await VideoDecoder.isConfigSupported({codec})).supported,'support '+codec);
        }
        const delta=new EncodedVideoChunk({type:'delta',timestamp:0,data:bytes(1)});
        check(d.state==='unconfigured','initial'); await named(()=>d.flush(),'InvalidStateError');
        d.configure(config);check(d.state==='configured','configured');await named(()=>d.decode(delta),'DataError');
        const chunks=[];
        const encoder=new VideoEncoder({output:c=>chunks.push(c),error:e=>errors.push(e)});
        for(const codec of ['png','mjpeg']){
            encoder.configure({codec,width:1,height:1});
            const f=new VideoFrame(bytes([222,30,40,255]),{format:'RGBA',codedWidth:1,codedHeight:1,timestamp:77});
            encoder.encode(f,{keyFrame:true}); f.close();await encoder.flush();
            d.configure({codec}); d.decode(chunks.pop()); await d.flush();
            const picture=frames.pop();const pixel=bytes(4);await picture.copyTo(pixel);
            check(picture.timestamp===77 && Math.abs(pixel[0]-222)<=4 && Math.abs(pixel[1]-30)<=4,'actual '+codec+' pixels '+pixel);
            picture.close();await named(()=>d.decode(delta),'DataError');
        }
        encoder.close();
        d.reset();check(d.state==='unconfigured','reset');
        d.configure(config);
        const key=new EncodedVideoChunk({type:'key',timestamp:0,data:bytes(1)});
        d.decode(key);const pending=d.flush();d.reset();
        await named(()=>pending,'AbortError');
        d.configure(config);await named(()=>d.decode(delta),'DataError');
        d.configure({codec:'bogus'}); const unsupported=d.flush();
        await named(()=>unsupported,'NotSupportedError');
        check(d.state==='closed' && errors.length===1 && errors[0] instanceof DOMException && errors[0].name==='NotSupportedError','unsupported error callback');
        await named(()=>d.reset(),'InvalidStateError');await named(()=>d.configure(config),'InvalidStateError');
        const other=new VideoDecoder({output(){},error(){}});other.close();check(other.state==='closed','explicit close');
    "#,
        true,
    );
}

#[test]
fn webcodecs_image_decoder_png_and_animated_gif() {
    run(r#"
        for(const mime of ['image/png','image/jpeg','image/webp','image/gif','image/bmp','image/x-icon']) check(await ImageDecoder.isTypeSupported(mime),mime);
        check(!(await ImageDecoder.isTypeSupported('text/html')),'unsupported type');
        const png=bytes([137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 224, 81, 178, 248, 15, 0, 2, 10, 1, 102, 120, 104, 41, 51, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130]);
        const p=new ImageDecoder({type:'image/png',data:png,desiredWidth:2,desiredHeight:1});
        check(p.complete,'complete buffer');await p.completed;await p.tracks.ready;
        check(p.tracks.length===1 && p.tracks[0]===p.tracks.selectedTrack && !p.tracks[0].animated,'still track');
        const first=await p.decode(); const target=bytes(8);
        await first.image.copyTo(target);check(first.complete && target.join()==='12,34,56,255,12,34,56,255','PNG pixels');
        const pending=p.decode();p.reset();await named(()=>pending,'AbortError');
        p.close();await named(()=>p.decode(),'InvalidStateError');first.image.close();
        let cancelled=false;
        const open=new ReadableStream({cancel(){cancelled=true;}});
        const waiting=new ImageDecoder({type:'image/gif',data:open});
        const blocked=[waiting.completed,waiting.tracks.ready,waiting.decode()].map(v=>named(()=>v,'AbortError'));
        check(open.locked,'image reader owns input');
        waiting.close();await Promise.all(blocked);
        check(cancelled && !open.locked && !waiting.complete,'pending read was cancelled and unlocked');
        const gif=bytes([71,73,70,56,57,97,1,0,1,0,128,0,0,255,0,0,0,0,255,
            33,255,11,78,69,84,83,67,65,80,69,50,46,48,3,1,0,0,0,
            33,249,4,4,5,0,0,0,44,0,0,0,0,1,0,1,0,0,2,2,68,1,0,
            33,249,4,4,9,0,0,0,44,0,0,0,0,1,0,1,0,0,2,2,76,1,0,59]);
        const source=new ReadableStream({start(c){c.enqueue(gif.slice(0,20));c.enqueue(gif.slice(20));c.close();}});
        const g=new ImageDecoder({type:'image/gif',data:source,preferAnimation:true});
        await g.completed;await g.tracks.ready;
        const track=g.tracks.selectedTrack;
        check(track.animated && track.frameCount===2 && track.repetitionCount===Infinity && track.selected,'GIF track');
        for(let i=0;i<2;i++){
            const r=await g.decode({frameIndex:i});const b=bytes(4);await r.image.copyTo(b);
            check(b.join()===(i?'0,0,255,255':'255,0,0,255') && r.image.timestamp===(i?50000:0),'GIF pixels/timestamp '+i);
            r.image.close();
        }
        await named(()=>g.decode({frameIndex:2}),'RangeError');
        track.selected=false;check(g.tracks.selectedIndex===-1,'deselect');
        await named(()=>g.decode(),'InvalidStateError');track.selected=true;
        g.close();check(g.tracks.length===0,'close tracks');
        // VP8X/ANIM, then two lossless ANMF chunks for one red and one blue pixel.
        const webp=bytes([82, 73, 70, 70, 120, 0, 0, 0, 87, 69, 66, 80, 86, 80, 56, 88, 10, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 65, 78, 73, 77, 6, 0, 0, 0, 0, 0, 0, 0, 3, 0, 65, 78, 77, 70, 34, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 100, 0, 0, 2, 86, 80, 56, 76, 10, 0, 0, 0, 47, 0, 0, 0, 0, 136, 254, 71, 255, 3, 65, 78, 77, 70, 34, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 40, 0, 0, 2, 86, 80, 56, 76, 10, 0, 0, 0, 47, 0, 0, 0, 0, 136, 232, 127, 255, 3]);
        const wp=new ImageDecoder({type:'image/webp',data:webp});
        await wp.tracks.ready;check(wp.tracks[0].frameCount===2 && wp.tracks[0].repetitionCount===2,'WebP tracks');
        const blue=(await wp.decode({frameIndex:1})).image;
        const rgba=bytes(4);await blue.copyTo(rgba);
        check(rgba.join()==='0,0,255,255' && blue.timestamp===100000,'WebP composited frame');blue.close();wp.close();

    "#);
}

#[test]
fn webcodecs_compressed_audio_packets() {
    // Use real Xiph headers and demuxed Vorbis packets from the workspace decoder's fixture.
    let mut reader =
        makepad_audio_decode::ogg::PacketReader::new(include_bytes!("../../../audio_decode/testdata/button-press.ogg"));
    let mut packets = Vec::new();
    while let Some(packet) = reader.next_packet().unwrap() {
        packets.push(packet.data.to_vec());
    }
    let mut description = vec![2];
    for packet in &packets[..2] {
        description.extend(std::iter::repeat_n(255, packet.len() / 255));
        description.push((packet.len() % 255) as u8);
    }
    for packet in &packets[..3] {
        description.extend(packet);
    }
    let b64 = |b: &[u8]| String::from_utf8(makepad_base64::base64_encode(b, &makepad_base64::BASE64_STANDARD)).unwrap();
    let packets = packets[3..].iter().map(|b| format!("'{}'", b64(b))).collect::<Vec<_>>().join(",");
    // An elementary FLAC frame at a nonzero frame number, with a non-silent CONSTANT subframe.
    let mut flac = vec![0xff, 0xf8, 0x60, 0, 3, 7];
    flac.push(makepad_audio_decode::flac::frame::crc8(&flac));
    flac.extend_from_slice(&[0, 0x12, 0x34]);
    flac.extend_from_slice(&makepad_audio_decode::flac::frame::crc16(&flac).to_be_bytes());
    run(&r#"
        const unpack=s=>Uint8Array.from(atob(s),x=>x.charCodeAt(0));
        const cfg={numberOfChannels:1,sampleRate:8000};
        const audio=[], errors=[];
        const d=new AudioDecoder({output:a=>audio.push(a),error:e=>errors.push(e.name)});
        const chunk=(data,ts)=>new EncodedAudioChunk({type:'key',timestamp:ts,data});
        const info=bytes(34);info.set([0,8,0,8]);info.set([1,244,0,240,0,0,0,80],10);
        d.configure({...cfg,codec:'flac',description:info}); d.decode(chunk(bytes(FLAC_FRAME),4000)); await d.flush();
        const lossless=audio.pop();const sample=new Int16Array(8);
        lossless.copyTo(sample,{planeIndex:0,format:'s16'});
        check(lossless.timestamp===4000 && sample.every(n=>n===4660),'elementary FLAC PCM');lossless.close();
        d.configure({...cfg,codec:'mp3',sampleRate:44100,numberOfChannels:2});
        const mp3=bytes(417);mp3.set([255,251,144,100]);
        for(let i=0;i<3;i++) d.decode(chunk(mp3,i*26122));
        await d.flush();check(audio.length===3,'MP3 packets');
        for(const a of audio){check(a.numberOfFrames===1152 && a.numberOfChannels===2 && a.sampleRate===44100,'raw MP3 frame');a.close();}
        audio.length=0;
        d.configure({...cfg,codec:'vorbis',description:unpack('VORBIS_HEADERS')});
        const packets=[VORBIS_PACKETS];for(let i=0;i<packets.length;i++) d.decode(chunk(unpack(packets[i]),i*1000));
        await d.flush();let energy=0,peak=0;
        check(audio.length===packets.length-1,'Vorbis overlap-add');
        for(let i=0;i<audio.length;i++){const a=audio[i];const pcm=new Float32Array(a.numberOfFrames);
            a.copyTo(pcm,{planeIndex:0,format:'f32-planar'});for(const n of pcm){energy+=n*n;peak=Math.max(peak,Math.abs(n));}
            check(a.timestamp===(i+1)*1000,'packet timestamp');a.close();}
        // The fixture's independently measured reference peak and energy (see vorbis_oracle).
        check(Math.abs(peak-.118989)<.0001 && Math.abs(energy-13347*.007074*.007074)<.003 && !errors.length,
            'Vorbis PCM peak '+peak+' energy '+energy+' / '+errors);d.close();
    "#.replace("VORBIS_HEADERS",&b64(&description)).replace("VORBIS_PACKETS",&packets).replace("FLAC_FRAME",&format!("{flac:?}")));
}

#[cfg(feature = "rtc")]
#[test]
fn dedicated_worker_roundtrips_opus_and_takes_h264_from_the_platform_alone() {
    run(r#"
        const script = `
          (async () => {
            const errors = [], audio = [];
            const error = e => errors.push(e.name + ': ' + e.message);
            // No platform decoder backs this page, and no software one stands in for it.
            const video = {codec:'avc1.42E01E', codedWidth:32, codedHeight:32, hardwareAcceleration:'prefer-software'};
            if ((await VideoDecoder.isConfigSupported(video)).supported) throw Error('H264 without a platform decoder');
            const config = {codec:'opus',sampleRate:48000,numberOfChannels:1};
            const ad = new AudioDecoder({error, output:a=>audio.push(a)});
            ad.configure(config);
            const ae = new AudioEncoder({error, output:c=>ad.decode(c)});
            ae.configure(config);
            const tone = Float32Array.from({length:1920}, (_,i)=>0.5*Math.sin(i/15));
            const signal = new AudioData({format:'f32',sampleRate:48000,numberOfChannels:1,numberOfFrames:1920,timestamp:0,data:tone});
            ae.encode(signal); signal.close();
            await ae.flush(); await ad.flush(); ae.close(); ad.close();
            let power=0, count=0;
            for (const a of audio) {
              const f = new Float32Array(a.numberOfFrames);
              a.copyTo(f,{planeIndex:0,format:'f32'});
              for (const x of f) { power+=x*x; count++; }
              a.close();
            }
            if (!count || Math.sqrt(power/count)<0.01 || errors.length) throw Error('Opus output '+errors);
            postMessage('ok');
          })().catch(e=>postMessage(String(e)));
        `;
        const url = URL.createObjectURL(new Blob([script],{type:'text/javascript'}));
        const w = new Worker(url);
        const result = await new Promise((resolve,reject) => {
          w.onmessage = e => resolve(e.data);
          w.onerror = e => reject(Error(e.message));
        });
        w.terminate(); URL.revokeObjectURL(url);
        check(result==='ok', result);
    "#);
}

#[cfg(feature = "rtc")]
#[test]
fn webcodecs_aac_reports_platform_support_and_roundtrips_stereo() {
    use makepad_web_rtc::video::{AacStreamEncoder, AudioStreamDecoder};
    let encode = AacStreamEncoder::new(48000, 2, 128000).is_ok();
    let decode = AudioStreamDecoder::decodes_aac();
    let most = AudioStreamDecoder::MAX_AAC_CHANNELS;
    let supported = format!("const encode = {encode}, decode = {decode}, most = {most};");
    run(&(supported + r#"
        const cfg = {codec:'mp4a.40.2',sampleRate:48000,numberOfChannels:2,bitrate:128000};
        check((await AudioEncoder.isConfigSupported(cfg)).supported === encode, 'AAC encoder probe');
        check((await AudioDecoder.isConfigSupported(cfg)).supported === decode, 'AAC decoder probe');
        for (const numberOfChannels of [1, 2, 3, 6, 8, 9])
            check((await AudioDecoder.isConfigSupported({...cfg, numberOfChannels})).supported === (decode && numberOfChannels <= most), 'AAC channels '+numberOfChannels);
        // The description tells what the stream is, whatever numberOfChannels says: 5.1, stereo, mono.
        for (const [description, channels] of [[[0x11, 0xb0], 6], [[0x11, 0x90], 2], [[0x11, 0x88], 1]])
            for (const numberOfChannels of [2, 6, 9])
                check((await AudioDecoder.isConfigSupported({...cfg, numberOfChannels, description: new Uint8Array(description)})).supported === (decode && channels <= most), 'AAC description of '+channels+', declared '+numberOfChannels);
        if (!encode || !decode) return;
        const errors = [], encoded = [], decoded = [];
        const error = e => errors.push(e.message);
        let description;
        const encoder = new AudioEncoder({error,output(c,m) {
            if (m.decoderConfig) description = m.decoderConfig;
            encoded.push(c);
        }});
        encoder.configure(cfg);
        const pcm = Float32Array.from({length:16384}, (_,i) => 0.4 * Math.sin((i>>1) * (i%2 ? 0.04 : 0.07)));
        const input = new AudioData({format:'f32',sampleRate:48000,numberOfChannels:2,numberOfFrames:8192,timestamp:45000,data:pcm});
        encoder.encode(input);
        input.close();
        await encoder.flush();
        encoder.close();
        check(encoded.length >= 8 && encoded[0].timestamp === 45000, 'AAC frames '+encoded.length);
        check(new Uint8Array(description.description).join() === '17,144', 'AAC AudioSpecificConfig');
        const decoder = new AudioDecoder({error,output:a=>decoded.push(a)});
        decoder.configure({...description, numberOfChannels: 6});
        for (const chunk of encoded) decoder.decode(chunk);
        await decoder.flush();
        decoder.close();
        check(decoded.length >= 8 && decoded[0].timestamp === 45000, 'AAC output '+decoded.length);
        let power = 0, count = 0;
        for (const frame of decoded) {
            check(frame.numberOfChannels === 2 && frame.sampleRate === 48000, 'AAC layout');
            const out = new Float32Array(frame.numberOfFrames*2);
            frame.copyTo(out,{format:'f32',planeIndex:0});
            for (const x of out) {power += x*x; count++;}
            frame.close();
        }
        check(Math.sqrt(power/count)>0.01 && !errors.length, 'AAC silence or errors '+errors);
    "#));
}
