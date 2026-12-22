//! Interactive graphics through a tab's public command, frame and resource interfaces.
use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{
    CanvasHandle, DisplayItem, FixedTextMeasurer, FormControlKind, PageCommand, PageEvent, Rect, Size, WebInputEvent,
};
use std::sync::{mpsc, Arc};
use std::time::Duration;

fn tab() -> PageSession {
    PageSession::with_transport(Size::new(800.0, 600.0), RuntimeConfig::default(), MockTransport::default())
}

fn send(page: &mut PageSession, cmd: PageCommand) -> Vec<RuntimeEvent> {
    page.handle_command(cmd, &mut FixedTextMeasurer)
}

fn load(page: &mut PageSession, html: &str) -> Vec<RuntimeEvent> {
    let events = send(page, PageCommand::LoadHtml { base_url: "https://page.test/".into(), html: html.into() });
    assert_eq!(page.stats().js_errors, 0, "page scripts failed: {:?}", events.iter().find(|e|
        matches!(e, RuntimeEvent::Page(PageEvent::Console { level: 3, .. }))));
    events
}

fn evaluate(page: &mut PageSession, source: &str) -> (String, Vec<RuntimeEvent>) {
    let events = send(page, PageCommand::EvalJs { id: 1, source: source.into() });
    let result = events.iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "evaluating {source}: {value}");
            Some(value.clone())
        }
        _ => None,
    }).expect("missing EvalJs result");
    (result, events)
}

fn eval(page: &mut PageSession, source: &str) -> String { evaluate(page, source).0 }
fn input(page: &mut PageSession, e: WebInputEvent) -> Vec<RuntimeEvent> { send(page, PageCommand::Input(e)) }

fn rect(page: &mut PageSession, id: &str) -> Rect {
    let js = format!("(()=>{{let r=document.getElementById('{id}').getBoundingClientRect();return [r.x,r.y,r.width,r.height].join()}})()");
    let coords = eval(page, &js).split(',').map(|n| n.parse::<f32>().unwrap()).collect::<Vec<_>>();
    Rect::new(coords[0], coords[1], coords[2], coords[3])
}

fn down(page: &mut PageSession, x: f32, y: f32) -> Vec<RuntimeEvent> {
    input(page, WebInputEvent::MouseDown { x, y, button: 0, clicks: 1 })
}
fn up(page: &mut PageSession, x: f32, y: f32) -> Vec<RuntimeEvent> {
    input(page, WebInputEvent::MouseUp { x, y, button: 0 })
}
fn key(page: &mut PageSession, key: &str) {
    input(page, WebInputEvent::KeyDown { key: key.into(), code: key.into(), shift: false, ctrl: false, alt: false, meta: false });
}

fn bitmap(events: &[RuntimeEvent]) -> (CanvasHandle, u32, u32, &[u8]) {
    events.iter().rev().find_map(|e| match e {
        RuntimeEvent::Resource(ResourceOp::PutCanvasRgba { handle, width, height, rgba }) => {
            assert_eq!(rgba.len(), (*width as usize) * (*height as usize) * 4);
            Some((*handle, *width, *height, rgba.as_slice()))
        }
        _ => None,
    }).expect("missing canvas pixels")
}

fn range(page: &PageSession) -> (f32, bool, bool) {
    page.display_list().unwrap().items.iter().find_map(|i| match i {
        DisplayItem::FormControl(c) => match &c.kind {
            FormControlKind::Range { value, focused, active } => Some((*value,*focused,*active)),
            _ => None,
        },
        _ => None,
    }).expect("missing range control")
}

#[test]
fn canvas_2d_interactive_curve_slider_dataset_and_rotated_button() {
    let mut p = tab();
    let first = load(&mut p, r##"<style>body{margin:0}#sim{display:grid;grid-template-columns:260px 1fr}
        #freq{display:block;width:180px;height:20px}#preset{display:block;width:80px;height:20px;margin:50px;transform:rotate(90deg)}
        canvas{display:block}</style><body><div id=sim><aside>
        <input id=freq type=range min=1 max=10 step=0.5 value=2 data-param="omega-rad">
        <button id=preset data-preset-freq="8">8 Hz</button></aside><canvas width=320 height=200 id=plot></canvas></div>
        <script>
        var freq=document.getElementById('freq'), plot=document.getElementById('plot'), preset=document.getElementById('preset');
        var ctx=plot.getContext('2d'), changes=0, inputs=0;
        function redraw() {
            ctx.clearRect(0,0,320,200);
            ctx.save();ctx.strokeStyle='#303030';ctx.setLineDash([4,4]);
            for(let y=40;y<200;y+=40){ctx.beginPath();ctx.moveTo(0,y);ctx.lineTo(320,y);ctx.stroke()}
            ctx.restore();ctx.strokeStyle='#00dd66';ctx.lineWidth=2;ctx.beginPath();
            for(let x=0;x<=300;x+=3){let y=100+40*Math.sin(x*freq.valueAsNumber/50);
                if(x===0){ctx.moveTo(x,y)}else{ctx.lineTo(x,y)}}
            ctx.stroke();ctx.save();ctx.shadowBlur=6;ctx.shadowColor='#4488ff';ctx.fillStyle='#4488ff';
            ctx.beginPath();ctx.arc(280,30,4,0,2*Math.PI);ctx.fill();ctx.restore();
            ctx.fillStyle='#ff0000';ctx.font='14px monospace';ctx.fillText('V=12.5µV',5,20);
        }
        freq.addEventListener('input',()=>{inputs++;redraw()});
        freq.addEventListener('change',()=>changes++);
        preset.onclick=()=>{freq.valueAsNumber=Number(preset.dataset.presetFreq);redraw()};
        redraw()</script>"##);
    let (handle, width, height, initial) = bitmap(&first);
    assert_eq!((width, height), (320, 200));
    assert!(p.display_list().unwrap().items.iter().any(|i| matches!(i,
        DisplayItem::DrawCanvas { canvas, .. } if *canvas == handle)));
    assert!(initial.chunks_exact(4).any(|p| p[1] > 170 && p[0] < 30 && p[3] > 0), "sine curve ink");
    assert!(initial[..20 * 320 * 4].chunks_exact(4).any(|p| p[0] > 200 && p[1] < 20 && p[3] > 0), "label ink");
    assert_eq!(eval(&mut p, "[freq.dataset.param,preset.dataset.presetFreq].join()"), "omega-rad,8");

    let slider = rect(&mut p,"freq");
    let y = slider.y + slider.height / 2.0;
    down(&mut p, slider.x + 10.0, y);
    let dragged = input(&mut p, WebInputEvent::MouseMove { x: slider.right() - 2.0, y });
    assert_eq!(range(&p), (1.0, true, true));
    let (new_handle, _, _, latest) = bitmap(&dragged);
    assert_eq!(new_handle, handle);
    assert!(initial.chunks_exact(4).zip(latest.chunks_exact(4)).filter(|(a,b)| a != b).count() > 100, "curve follows slider");
    up(&mut p, slider.right() - 2.0, y);
    assert_eq!(range(&p), (1.0, true, false));
    assert_eq!(eval(&mut p, "[inputs>0,changes,freq.valueAsNumber].join()"), "true,1,10");

    let preset = rect(&mut p,"preset");
    assert!(preset.height > preset.width, "button bounding box turns with its CSS transform");
    let (x,y) = (preset.x + preset.width / 2.0, preset.y + 3.0);
    down(&mut p,x,y);
    let clicked = up(&mut p,x,y);
    assert_eq!(eval(&mut p,"freq.valueAsNumber"), "8");
    assert!(bitmap(&clicked).3 != latest, "rotated preset repaints the curve");
}

#[test]
fn canvas_2d_transforms_save_restore_gradients_clip_and_imagedata() {
    let mut p = tab();
    load(&mut p, "<canvas id=c width=24 height=16></canvas>");
    let (check, events) = evaluate(&mut p, r#"
        var c=document.querySelector('#c'),g=c.getContext('2d');
        g.save();g.translate(4,2);g.scale(2,2);
        g.beginPath();g.rect(0,0,4,4);g.clip();
        var grad=g.createLinearGradient(0,0,4,0);grad.addColorStop(0,'red');grad.addColorStop(1,'blue');
        g.fillStyle=grad;g.fillRect(-2,-2,12,12);g.restore();
        g.fillStyle='lime';g.setTransform(1,0,0,1,18,8);g.rotate(Math.PI/2);g.fillRect(0,0,2,3);
        var tile=g.getImageData(4,2,8,1);g.putImageData(tile,0,14);
        var dup=g.getImageData(0,14,8,1).data;
        [tile.width,tile.height,tile.data instanceof Uint8ClampedArray,dup.join()===tile.data.join(),
        tile.data[0]>tile.data[2],tile.data[28]<tile.data[30],g.getImageData(3,2,1,1).data[3],
        g.getImageData(15,8,1,1).data.join()].join('|')"#);
    assert_eq!(check, "8|1|true|true|true|true|0|0,255,0,255");
    assert_eq!(bitmap(&events).1, 24);
}

#[test]
fn canvas_2d_path2d_and_matrix_transforms() {
    let mut p = tab();
    load(&mut p, "<canvas id=c width=20 height=20></canvas>");
    let check = eval(&mut p, r#"
        var g=document.querySelector('#c').getContext('2d'),px=(x,y)=>g.getImageData(x,y,1,1).data[3];
        g.setTransform(1,2,3,4,5,6);var m=g.getTransform();
        var invalid='';try{g.setTransform({a:1,m11:2});}catch(e){invalid=e.name;}
        g.setTransform({d:Infinity});var kept=g.getTransform().d;
        g.setTransform({e:2,m42:3});var dict=[g.getTransform().e,g.getTransform().f].join();
        g.resetTransform();g.beginPath();g.rect(0,0,2,2);
        var square=new Path2D('M10 0h4v4H10z'),moved=new Path2D();
        moved.addPath(square,{e:-10,f:10});moved.addPath(square,{f:NaN});
        g.fill(moved);var left=[px(1,11),px(11,1),px(5,11)].join();
        g.fill();var own=px(1,1);
        [m.a,m.b,m.c,m.d,m.e,m.f,m.is2D,invalid,kept,dict,left,own,String(moved)].join('|')"#);
    assert_eq!(check, "1|2|3|4|5|6|true|TypeError|4|2,3|255,0,0|255|[object Path2D]");
}

#[test]
fn geometry_objects_survive_structured_clone_with_their_interface() {
    let mut p = tab();
    load(&mut p, "<p>x</p>");
    let check = eval(&mut p, r#"
        var m=new DOMMatrixReadOnly([1,-0,Infinity,NaN,5,6]),q=new DOMQuad({x:1},{y:2},{z:3},{w:4});
        var [cm,cq,cr,cp]=structuredClone([m,q,new DOMRect(1,2,3,4),new DOMPoint(5,6,7,8)]);
        [cm.constructor.name,cm.is2D,cm.b,cm.c,cm.m13,cq.p3.z,cq.p1 instanceof DOMPoint,cr.constructor.name,cr.height,
         cp.constructor.name,cp.w,Object.keys(cp).length].join('|')"#);
    assert_eq!(check, "DOMMatrixReadOnly|true|0|Infinity|0|3|true|DOMRect|4|DOMPoint|8|0");
}

#[test]
fn scroll_methods_resolve_when_their_smooth_scroll_ends_or_is_cut_short() {
    let mut p = tab();
    load(&mut p, "<div id=s style='overflow:scroll;width:100px;height:100px'><div style='height:5000px'></div></div>");
    assert_eq!(eval(&mut p, r#"
        var s=document.getElementById('s'),log=[];
        var first=s.scrollTo({top:500,behavior:'smooth'});
        first.then(r=>log.push('first:'+r.interrupted));
        var second=s.scrollBy({top:100,behavior:'smooth'});
        second.then(r=>log.push('second:'+r.interrupted+':'+s.scrollTop));
        s.scrollTo(0,0).then(r=>log.push('instant:'+r.interrupted));
        [first instanceof Promise,s.scrollTop].join()"#), "true,0");
    p.advance_time(Duration::from_secs(1), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "log.join()"), "first:true,second:true:0,instant:false");
    eval(&mut p, "log=[];s.scrollTo({top:300,behavior:'smooth'}).then(r=>log.push(r.interrupted+':'+s.scrollTop))");
    p.advance_time(Duration::from_secs(1), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "log.join()"), "false:300");
}

#[test]
fn style_sheet_legacy_add_and_remove_rule() {
    let mut p = tab();
    load(&mut p, "<style>a { color: red }</style>");
    assert_eq!(eval(&mut p, r#"
        var s=document.styleSheets[0],r=[s.addRule('#foo','color: blue'),s.addRule('@media all','b { color: red }',0),s.addRule()];
        var texts=Array.from(s.cssRules,x=>x.cssText.replace(/\s+/g,' ')).join('|');
        s.removeRule();var errs=[];
        for (const f of [()=>s.insertRule(),()=>s.deleteRule(),()=>s.removeRule(9)]) try{f();}catch(e){errs.push(e.name);}
        [r.join(),texts,s.cssRules.length,errs.join()].join('/')"#),
        "-1,-1,-1/@media all { b { color: red; } }|a { color: red; }|#foo { color: blue; }|undefined { }/3/TypeError,TypeError,IndexSizeError");
}

#[test]
fn canvas_resize_resets_state_and_aspect_ratio_layout() {
    let mut p=tab();
    load(&mut p,"<style>canvas{display:block;width:200px;height:auto}</style><canvas id=c width=80 height=80></canvas>");
    let (_,events)=evaluate(&mut p,"var c=document.querySelector('#c'),g=c.getContext('2d');g.translate(20,30);g.fillStyle='red';g.fillRect(0,0,10,10);c.width=400;c.height=200");
    // A clear transparent bitmap has no backing allocation. The resource is
    // removed until a write presents pixels again. Round-trip the entire
    // untouched bitmap to check every channel as well as the resource handle.
    let removed = events.iter().find_map(|e| match e {
        RuntimeEvent::Resource(ResourceOp::RemoveCanvas { handle }) => Some(*handle),
        _ => None,
    }).expect("resizing retires the painted bitmap");
    let (_,events)=evaluate(&mut p,"g.putImageData(g.getImageData(0,0,c.width,c.height),0,0)");
    let (handle,w,h,pixels)=bitmap(&events);
    assert_eq!(handle, removed);
    assert_eq!((w,h),(400,200));
    assert!(pixels.iter().all(|&b| b==0),"resizing clears the entire canvas");
    assert_eq!(rect(&mut p,"c").height,100.0,"CSS auto height follows the bitmap aspect ratio");
    assert_eq!(eval(&mut p,"g.fillRect(0,0,1,1);[c.getContext('2d')===g,g.getImageData(0,0,1,1).data.join()].join('|')"),"true|0,0,0,255");
}

#[test]
fn range_input_keyboard_stepping_and_disabled_guard() {
    let mut p=tab();
    load(&mut p,"<input id=r type=range min=0 max=10 step=2 value=4>");
    eval(&mut p,"var r=document.querySelector('#r'),events=[];r.addEventListener('input',()=>events.push(r.value));r.focus()");
    for (code,want) in [("ArrowRight","6"),("Home","0"),("End","10"),("PageDown","8")] {
        key(&mut p,code);
        assert_eq!(eval(&mut p,"r.value"),want,"{code}");
    }
    assert_eq!(eval(&mut p,"events.join()"),"6,0,10,8");
    let control=rect(&mut p,"r");
    eval(&mut p,"r.disabled=true");
    down(&mut p,control.x+1.0,control.y+control.height/2.0);
    up(&mut p,control.x+1.0,control.y+control.height/2.0);
    key(&mut p,"Home");
    assert_eq!(eval(&mut p,"[r.valueAsNumber,events.length].join()"),"8,4");
    eval(&mut p,"r.disabled=false;r.max='0.3';r.step='1e-1';r.valueAsNumber=0.2;r.focus()");
    key(&mut p,"ArrowRight");
    assert_eq!(eval(&mut p,"[r.value,r.valueAsNumber===0.3].join()"),"0.3,true");
}

#[test]
fn dataset_live_bidirectional_sync_and_mutation_observer() {
    let mut p=tab();
    load(&mut p,r#"<style>#el[data-foo-bar="x"]{color:red}</style><div id=el data-foo-bar=initial></div>"#);
    assert_eq!(eval(&mut p,r#"var e=document.querySelector('#el'),d=e.dataset,records=[];
        new MutationObserver(rs=>rs.forEach(r=>records.push(r.attributeName))).observe(e,{attributes:true});
        [d===e.dataset,d.fooBar].join()"#),"true,initial");
    eval(&mut p,"e.setAttribute('data-foo-bar','from-attr')");
    assert_eq!(eval(&mut p,"d.fooBar"),"from-attr");
    assert_eq!(eval(&mut p,"d.fooBar='x';[e.getAttribute('data-foo-bar'),getComputedStyle(e).color].join('|')"),"x|rgb(255, 0, 0)");
    assert_eq!(eval(&mut p,"d.newVal='9';e.getAttribute('data-new-val')"),"9");
    assert_eq!(eval(&mut p,"var err='';try{d['bad-key']='x'}catch(ex){err=ex.name};[err,e.getAttribute('data-bad-key')===null,Object.keys(e.dataset).sort().join()].join('|')"),"SyntaxError|true|fooBar,newVal");
    assert_eq!(eval(&mut p,"records.join()"),"data-foo-bar,data-foo-bar,data-new-val");
    assert_eq!(eval(&mut p,"delete d.newVal;e.hasAttribute('data-new-val')"),"false");
    assert_eq!(eval(&mut p,"e.removeAttribute('data-foo-bar');[d.fooBar,Object.keys(d).length].join()"),",0");
}

#[test]
fn viewport_and_nested_scrollports_follow_script_geometry() {
    let mut p = tab();
    load(&mut p, r#"<!doctype html><style>
        body{margin:0;width:1500px;height:3000px}#port{margin:800px 0 0 150px;width:200px;height:100px;overflow:auto}
        #target{margin:300px 0 0 250px;width:40px;height:20px}#tail{width:600px;height:400px}
        </style><div id=port><div id=target><span id=words>one<br>two</span></div><div id=tail></div></div>
        <a id=link href=#skip data-name=chosen onclick="document.title=this.dataset.name;return false">Go</a>"#);
    assert_eq!(eval(&mut p, "var port=document.getElementById('port'), target=document.getElementById('target');
        [window===top,window===parent,window===frames,self===window,document.compatMode,
         document.readyState,document.currentScript===null,matchMedia('(min-width: 700px)').matches].join()"),
        "true,true,true,true,CSS1Compat,complete,true,true");
    p.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "scroll(10,20);scrollBy({left:80,top:200,behavior:'smooth'});scrollY"), "20");
    assert!(p.has_pending_raf());
    p.advance_time(Duration::from_millis(100), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "scrollX>10 && scrollX<90 && scrollY>20 && scrollY<220"), "true");
    eval(&mut p, "scroll(10,20);scrollBy({left:3});scrollTo({top:95})");
    p.advance_time(Duration::from_secs(1), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "[scrollX,pageXOffset,scrollY,pageYOffset].join()"), "13,13,95,95");
    eval(&mut p, "scrollTo({top:0,behavior:'other'}).catch(e=>document.title=e.name)");
    assert_eq!(eval(&mut p, "document.title"), "TypeError");
    assert_eq!(eval(&mut p, "target.scrollIntoView({block:'end',inline:'end',container:'nearest'});
        var r=target.getBoundingClientRect(), box=port.getBoundingClientRect();
        [r.bottom===box.bottom,r.right===box.right,scrollY,port.scrollTop>0].join()"), "true,true,95,true");
    eval(&mut p, "port.scrollTop=0;port.scrollLeft=0;target.scrollIntoView({behavior:'smooth',inline:'end'})");
    p.advance_time(Duration::from_millis(100), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "port.scrollTop>0 && port.scrollTop<300 && scrollY>95 && target.getBoundingClientRect().top>0"), "true");
    p.advance_time(Duration::from_secs(1), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "var r=target.getBoundingClientRect();[r.top,r.right===port.getBoundingClientRect().right].join()"), "0,true");
    eval(&mut p, "scrollTo({top:0,behavior:'smooth'})");
    input(&mut p, WebInputEvent::Wheel { x: 1., y: 1., dx: 0., dy: 20. });
    eval(&mut p, "var wheelY=scrollY");
    p.advance_time(Duration::from_secs(1), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "scrollY===wheelY && wheelY>0"), "true");
    assert_eq!(eval(&mut p, "target.scrollIntoView(false);target.getBoundingClientRect().bottom"), "600");
    assert_eq!(eval(&mut p, "var words=document.getElementById('words'), list=words.getClientRects(), b=words.getBoundingClientRect();
        [list instanceof DOMRectList,list.length,list.item(0)===list[0],list.item(2)===null,
         Array.from(list).length,list[0].top<list[1].top,b.top===list[0].top,b.bottom===list[1].bottom,
         document.createElement('div').getClientRects().length].join()"), "true,2,true,true,2,true,true,true,0");
    assert_eq!(eval(&mut p, "var link=document.getElementById('link');
        [link.dispatchEvent(new MouseEvent('click',{bubbles:true,cancelable:true})),document.title].join()"),
        "false,chosen");
}

#[test]
fn canceling_down_keeps_click_and_drag_capture_without_moving_focus() {
    let mut p = tab();
    load(&mut p, r#"<input id=field><button id=play>Play</button><button id=bar>Bar</button>
        <script>
        var seq=[], field=document.querySelector('#field'), play=document.querySelector('#play'), bar=document.querySelector('#bar');
        field.focus();
        play.onmousedown=e=>e.preventDefault();
        play.onclick=()=>seq.push('click');
        bar.onpointerdown=e=>{e.preventDefault();bar.setPointerCapture(e.pointerId)};
        for (const kind of ['gotpointercapture','lostpointercapture','pointerleave','pointerup','mousedown','mouseup','click'])
            bar.addEventListener(kind,e=>seq.push(e.type));
        </script>"#);
    let play = rect(&mut p, "play");
    let bar = rect(&mut p, "bar");
    down(&mut p, play.x+4., play.y+4.);
    assert_eq!(eval(&mut p, "play.matches(':active') && document.activeElement===field"), "true");
    up(&mut p, play.x+4., play.y+4.);
    down(&mut p, bar.x+4., bar.y+4.);
    input(&mut p, WebInputEvent::MouseMove { x: 550., y: 120. });
    assert_eq!(eval(&mut p, "seq.join()"), "click,gotpointercapture");
    up(&mut p, 550., 120.);
    assert_eq!(eval(&mut p, "seq.join()"), "click,gotpointercapture,pointerup,lostpointercapture,click,pointerleave");
    assert_eq!(eval(&mut p, "document.activeElement===field"), "true");
}

#[test]
fn pointer_and_mouse_boundaries_report_related_controls() {
    let mut p = tab();
    load(&mut p, r#"<section><button id=a>One</button><button id=b>Two</button></section>
        <script>
        var seq=[];
        for (const kind of ['pointerleave','mouseleave','pointerenter','mouseenter']) {
          document.querySelector('section').addEventListener(kind,e=>seq.push('parent'));
          for (const el of document.querySelectorAll('button'))
            el.addEventListener(kind,e=>seq.push(e.type+':'+(e.relatedTarget&&e.relatedTarget.id)));
        }
        </script>"#);
    let a = rect(&mut p, "a");
    let b = rect(&mut p, "b");
    input(&mut p, WebInputEvent::MouseMove { x: a.x+4., y: a.y+4. });
    eval(&mut p, "seq=[]");
    input(&mut p, WebInputEvent::MouseMove { x: b.x+4., y: b.y+4. });
    assert_eq!(eval(&mut p, "seq.join()"), "pointerleave:b,mouseleave:b,pointerenter:a,mouseenter:a");
}

#[test]
fn pointer_events_capture_and_mouse_geometry() {
    let mut p=tab();
    load(&mut p,r#"<style>body{margin:0;width:900px;height:1200px}canvas{display:block;margin-left:40px;margin-top:100px}</style>
        <canvas id=c width=40 height=30></canvas><script>
        var c=document.querySelector('#c'),seq=[],metrics=[];
        c.onpointerdown=e=>{c.setPointerCapture(e.pointerId);seq.push(e.type);
          metrics.push([e instanceof PointerEvent,e instanceof MouseEvent,e.pointerId,e.offsetX,e.offsetY,e.pageX,e.pageY,e.buttons,c.hasPointerCapture(1)].join())};
        c.onmousedown=e=>seq.push(e.type);
        c.onpointermove=e=>{seq.push(e.type);metrics.push([e.target===c,e.offsetX,e.offsetY,e.movementX,e.movementY,e.buttons].join())};
        c.onmousemove=e=>seq.push(e.type);
        c.onpointerup=e=>{seq.push(e.type);metrics.push(String(e.buttons))};c.onmouseup=e=>seq.push(e.type)
        </script>"#);
    assert_eq!(eval(&mut p,"window.scrollTo(5,30);window.scrollBy(3,10);[scrollX,scrollY].join()"),"8,40");
    let r=rect(&mut p,"c");
    down(&mut p,r.x+10.0,r.y+4.0);
    input(&mut p,WebInputEvent::MouseMove{x:r.right()+12.0,y:r.y+11.0});
    up(&mut p,r.right()+12.0,r.y+11.0);
    assert_eq!(eval(&mut p,"seq.join()"),"pointerdown,mousedown,pointermove,mousemove,pointerup,mouseup");
    assert_eq!(eval(&mut p,"metrics.join('|')"),format!("true,true,1,10,4,{},{},1,true|true,52,11,42,7,1|0",r.x+10.0+8.0,r.y+4.0+40.0));
    assert_eq!(eval(&mut p,"c.hasPointerCapture(1)"),"false");
}

#[test]
fn resize_observer_and_window_resize_metrics() {
    let mut p=tab();
    load(&mut p,r#"<style>body{margin:0}#box{width:50%;height:24px;padding:2px;border:1px solid}</style><div id=box></div>"#);
    assert_eq!(eval(&mut p,r#"var b=document.querySelector('#box'),sizes=[],resizes=[];
        var ro=new ResizeObserver(es=>es.forEach(e=>sizes.push([e.target===b,e.contentRect.width,e.contentRect.height,
            e.contentBoxSize[0].inlineSize,e.contentBoxSize[0].blockSize].join())));
        ro.observe(b);window.onresize=()=>resizes.push([innerWidth,innerHeight,devicePixelRatio].join());
        [innerWidth,innerHeight,devicePixelRatio].join()"#),"800,600,1");
    assert_eq!(eval(&mut p,"sizes.join('|')"),"true,400,24,400,24");
    input(&mut p,WebInputEvent::Resize{width:600.0,height:400.0,dpi:2.0});
    assert_eq!(eval(&mut p,"[resizes.join('|'),sizes[sizes.length-1]].join('|')"),"600,400,2|true,300,24,300,24");
    eval(&mut p,"b.style.height='32px'");
    assert_eq!(eval(&mut p,"sizes[sizes.length-1]"),"true,300,32,300,32");
    eval(&mut p,"ro.unobserve(b);b.style.height='40px';ro.disconnect()");
    assert_eq!(eval(&mut p,"sizes.length"),"3","unobserved element stays quiet");
}

#[test]
fn match_media_prefers_color_scheme_dark_mode_live() {
    let mut p=tab();
    load(&mut p,"<style>#box{color:#000}@media(prefers-color-scheme:dark){#box{color:#fff}}</style><div id=box></div>");
    assert_eq!(eval(&mut p,r#"var b=document.querySelector('#box'),m=window.matchMedia('(prefers-color-scheme: dark)'),
        changes=[],small=matchMedia('(max-width: 650px)'),sizeChanges=[];
        m.addEventListener('change',e=>changes.push(e.matches));small.onchange=e=>sizeChanges.push(e.matches);
        [m.matches,small.matches,getComputedStyle(b).color].join('|')"#),"false|false|rgb(0, 0, 0)");
    p.collect_garbage();
    send(&mut p,PageCommand::SetDarkMode(true));
    send(&mut p,PageCommand::SetDarkMode(true));
    assert_eq!(eval(&mut p,"[m.matches,changes.join(),getComputedStyle(b).color].join('|')"),"true|true|rgb(255, 255, 255)");
    input(&mut p,WebInputEvent::Resize{width:640.0,height:480.0,dpi:1.0});
    assert_eq!(eval(&mut p,"[small.matches,sizeChanges.join()].join('|')"),"true|true");
}

#[test]
fn get_random_values_rejects_every_float_view() {
    let mut p=tab();
    // Web Crypto §10.1.1: anything but an integer-type TypedArray throws a TypeMismatchError.
    let probe=|p:&mut _,ctor:&str| eval(p,&format!(
        "typeof {ctor}!='function'?'absent':(()=>{{var v=new {ctor}(new ArrayBuffer(16));try{{crypto.getRandomValues(v);return 'accepted'}}catch(e){{return [e instanceof DOMException,e.name,new Uint8Array(v.buffer).every(b=>b===0)].join()}}}})()"));
    for ctor in ["Float32Array","Float64Array","DataView"] {
        assert_eq!(probe(&mut p,ctor),"true,TypeMismatchError,true","{ctor} is refused and left untouched");
    }
    assert!(matches!(probe(&mut p,"Float16Array").as_str(),"absent"|"true,TypeMismatchError,true"),"a half-float view is refused too");
    for ctor in ["Int8Array","Uint8Array","Uint8ClampedArray","Int16Array","Uint16Array","Int32Array","Uint32Array","BigInt64Array","BigUint64Array"] {
        assert_eq!(probe(&mut p,ctor),"accepted","{ctor} is an integer view");
    }
}

#[test]
fn crypto_get_random_values_and_random_uuid() {
    let mut p=tab();
    assert_eq!(eval(&mut p,r#"var buf=new Uint8Array(32),got=crypto.getRandomValues(buf);[got===buf,buf.some(b=>b!==0)].join()"#),"true,true");
    assert_eq!(eval(&mut p,"try{crypto.getRandomValues({});'accepted'}catch(e){e.name}"),"TypeError");
    assert_eq!(eval(&mut p,"try{crypto.getRandomValues(new Uint8Array(65537));'accepted'}catch(e){e.name}"),"QuotaExceededError");
    load(&mut p, "<body>");
    let id=eval(&mut p,"crypto.randomUUID()");
    assert_eq!(id.len(),36);
    for (i,b) in id.bytes().enumerate() {
        match i {8|13|18|23=>assert_eq!(b,b'-'),14=>assert_eq!(b,b'4'),19=>assert!(b"89ab".contains(&b)),
            _=>assert!(b.is_ascii_hexdigit() && !b.is_ascii_uppercase())}
    }
}

struct RecordedTransport(Arc<MockTransport>);

impl NetTransport for RecordedTransport {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.0.round_trip(req, limits)
    }
}

#[test]
fn m2b_p1_fix_forwards_fetch_storage_and_computed_style() {
    let url = Url::parse("https://api.test/save").unwrap();
    let mut transport = MockTransport::default();
    transport.insert("POST", &url, RawHttpResponse {
        status: 200, status_text: None, headers: vec![("Access-Control-Allow-Origin".into(), "*".into())], body: b"saved".to_vec(),
    });
    let requests = Arc::new(transport);
    let (wake,ready) = mpsc::channel();
    let config=RuntimeConfig { wake: Some(Arc::new(move || { let _=wake.send(()); })), ..RuntimeConfig::default() };
    let mut p=PageSession::with_transport(Size::new(800.0,600.0),config,RecordedTransport(requests.clone()));
    load(&mut p,r#"<style>#x{background-color:#0f0;transform:rotate(90deg)}</style><div id=x>fresh</div>"#);
    assert_eq!(eval(&mut p,r#"var x=document.querySelector('#x'),style=getComputedStyle(x);localStorage.setItem('first','one');
        [style.getPropertyValue('BACKGROUND-COLOR'),style.transform.startsWith('matrix('),localStorage.key(-1)===null].join('|')"#),
        "rgb(0, 255, 0)|true|true");
    eval(&mut p,r#"var post='pending',blocked='pending';
        fetch('https://api.test/save',{method:'TRACE'}).then(()=>blocked='accepted',e=>blocked=e.name);
        fetch('https://api.test/save',{method:'post',body:'ok'}).then(r=>r.text()).then(s=>post=s,e=>post=e.name);0"#);
    let deadline=std::time::Instant::now()+Duration::from_secs(3);
    while eval(&mut p,"post")=="pending" {
        ready.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).expect("mock fetch worker wake");
        p.poll(&mut FixedTextMeasurer);
    }
    assert_eq!(eval(&mut p,"[post,blocked].join()"),"saved,TypeError");
    let requests=requests.requests();
    assert_eq!(requests.len(),1,"a simple cross-origin POST needs one exchange");
    assert_eq!((&requests[0].method[..],requests[0].body.as_slice()),("POST",&b"ok"[..]));
    assert_eq!(requests[0].url.to_string(),url.to_string());
    eval(&mut p,"x.textContent='changed';location.href=location.href");
    assert_eq!(eval(&mut p,"document.querySelector('#x').textContent"),"fresh","same-URL assignment reloads the document");
}

#[test]
fn m3a_p1_fix_forwards_grid_footer_and_table_width() {
    let mut p=tab();
    load(&mut p,r#"<style>body{margin:0}#g{display:grid;width:280px;grid-template-columns:110px 170px;grid-auto-rows:35px}
        footer{grid-column:1/-1}table{border-collapse:collapse;border-spacing:0}td{padding:0}
        #narrow{width:200px}#narrow td{width:60%}</style><body><div id=g>
        <aside id=a>Side</aside><main id=m>Main</main><footer id=f>Footer</footer></div>
        <table><tr><td id=c width=120>Words that can wrap within the width requested by this cell</td></tr></table>
        <table id=narrow><tr><td id=left>wrap wrap wrap</td><td id=right>wrap wrap wrap</td></tr></table>"#);
    assert_eq!(rect(&mut p,"a"), Rect::new(0.0,0.0,110.0,35.0));
    assert_eq!(rect(&mut p,"m"), Rect::new(110.0,0.0,170.0,35.0));
    assert_eq!(rect(&mut p,"f"), Rect::new(0.0,35.0,280.0,35.0));
    let cell=rect(&mut p,"c");
    assert!((cell.width-120.0).abs()<0.1 && cell.height>24.0,"specified width wraps the cell: {cell:?}");
    let left=rect(&mut p,"left");
    let right=rect(&mut p,"right");
    // Percentages past 100% in column order are dropped (CSS Tables 3), so the second takes 40%.
    assert!((left.width-120.0).abs()<0.1 && (right.width-80.0).abs()<0.1,"percent widths fit the table: {left:?}, {right:?}");
}

#[test]
fn canvas_backing_allows_tall_narrow_bitmaps() {
    let mut p=tab();
    let first=load(&mut p,r#"<canvas id=c width=91 height=8372></canvas><script>
        var ctx=c.getContext('2d');ctx.fillStyle='red';ctx.fillRect(90,8371,1,1);
        </script>"#);
    let (_,w,h,rgba)=bitmap(&first);
    assert_eq!((w,h),(91,8372));
    assert_eq!(&rgba[rgba.len()-4..], &[255,0,0,255]);
}

#[test]
fn canvas_contexts_share_bytes_and_recover_after_collection() {
    let config=RuntimeConfig {max_canvas_bytes:65*4,..Default::default()};
    let mut p=PageSession::with_transport(Size::new(80.,60.),config,MockTransport::default());
    load(&mut p,"<body></body>");
    assert_eq!(eval(&mut p,r#"
        function canvas() {const c=document.createElement('canvas');c.width=c.height=1;return c}
        var held=[], extra=canvas();
        for(let i=0;i<65;i++) held.push(canvas().getContext('2d'));
        held[0].fillRect(0,0,1,1);
        [held.every(g=>g && g.canvas.getContext('2d')===g),extra.getContext('2d')===null].join()
    "#),"true,true");
    eval(&mut p,"held.pop();0");
    assert_eq!(eval(&mut p,r#"
        var g=extra.getContext('2d');
        extra.width=2;var empty=extra.toDataURL()==='data:,';
        extra.width=1;g.fillRect(0,0,1,1);
        [empty,g.getImageData(0,0,1,1).data[3],held[0].getImageData(0,0,1,1).data[3]].join()
    "#),"true,255,255");
}

#[test]
fn hostile_canvas_dos_caps_and_detached_canvas_reap() {
    let mut p=tab();
    let started = std::time::Instant::now();
    // An over-budget bitmap is empty. A narrow resize recovers the same context.
    let first=load(&mut p,r#"<body><canvas id=c width=16384 height=16384></canvas>
        <script>var c=document.querySelector('#c'),g=c.getContext('2d'),maximum=[c.width,c.height,c.toDataURL()].join('|');
        c.height=1;g.fillRect(0,0,1,1)</script>"#);
    let (handle,w,h,_)=bitmap(&first);
    assert_eq!((w,h),(16384,1));
    assert_eq!(eval(&mut p,"maximum"),"16384|16384|data:,");
    let (result,live)=evaluate(&mut p,r#"
        for(let i=0;i<200;i++){g.save()}
        g.beginPath();
        for(let i=0;i<320;i++){g.arc(0,-20000,10000,0,2*Math.PI)}
        g.rect(4000,0,1,1);g.fill();
        var pathBounded=g.getImageData(4000,0,1,1).data[3]===0;
        g.setLineDash(Array(1000).fill(1));g.shadowBlur=9999;
        var bounded=pathBounded && g.getLineDash().length<=128 && g.shadowBlur===9999;
        g.beginPath();g.moveTo(1,0);g.lineTo(3,1);g.stroke();
        g.transform(NaN,0,0,1,0,0);g.scale(Infinity,1);
        for(let i=0;i<200;i++){g.restore()}
        g.fillStyle='red';g.fillRect(4095,0,1,1);[bounded,g.getImageData(4095,0,1,1).data.join()].join('|')"#);
    assert_eq!(result,"true|255,0,0,255","bounded state and non-finite transforms preserve drawing");
    assert_eq!(bitmap(&live).0,handle);
    // A held context keeps its detached owner alive until the last JS reference goes away.
    let (_,mut released)=evaluate(&mut p,"c.remove();c=null;0");
    p.collect_garbage();
    released.extend(p.poll(&mut FixedTextMeasurer));
    assert!(!released.iter().any(|e| matches!(e,RuntimeEvent::Resource(ResourceOp::RemoveCanvas{handle:h}) if *h==handle)),
        "a reachable context still owns the bitmap");
    released.extend(evaluate(&mut p,"g=null;0").1);
    p.collect_garbage();
    released.extend(p.poll(&mut FixedTextMeasurer));
    assert_eq!(released.iter().filter(|e| matches!(e,RuntimeEvent::Resource(ResourceOp::RemoveCanvas{handle:h}) if *h==handle)).count(),
        1,"reaping the detached canvas releases its renderer handle exactly once");
    eprintln!("M3b canvas limits and reap: {:?}", started.elapsed());
}
