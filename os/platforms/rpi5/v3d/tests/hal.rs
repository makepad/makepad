#![cfg(all(makepad_os, feature = "std"))]
//! Compile the unhooked backend against the real HAL and PAL interfaces.
#[path = "../../../../relax_host/src/hal_v3d.rs"]
pub mod hal_v3d;

use hal_v3d::{Display, Program, Stage, Uniform, V3dBackend, V3dShaderCompiler};
use makepad_hal::buffers::{CmdWriter, PipelineBlob};
use makepad_hal::exec::{Gpu, PipeStatus};
use makepad_hal::session::{BufferObj, TextureObj, World};
use makepad_hal::types::*;
use makepad_hal::Backend;
use makepad_os_v3d::{desc::Attribute, golden, mock::{Allocator, Hardware}, Device};
use std::sync::Arc;

struct Compiler;

impl V3dShaderCompiler for Compiler {
    fn dialect(&self) -> u32 { 10 }
    fn compile(&self, _: &PipelineBlob<'_>) -> Result<Program, String> {
        let coords = vec![Uniform::ScaleX, Uniform::ScaleY, Uniform::Constant(0)];
        let mut p = Program {
            cs: Stage { code: golden::CS.to_vec(), uniforms: coords.clone() },
            vs: Stage { code: golden::VS.to_vec(), uniforms: coords },
            fs: Stage { code: golden::FS.to_vec(), uniforms: vec![Uniform::Word { block: 5, word: 0 }] },
            attributes: vec![
                Attribute { stride: 8, components: 2, cs_values: 2, vs_values: 2, ..Default::default() },
                Attribute { stride: 16, components: 4, vs_values: 4, divisor: 1, ..Default::default() },
            ],
            ..Default::default()
        };
        p.state.varyings = 4;
        Ok(p)
    }
}

fn open(compiler: impl V3dShaderCompiler + 'static) -> (World, u32, V3dBackend<Hardware,Allocator>) {
    let mut world = World::new();
    let sid = world.open(1);
    let dev = Device::new(Hardware::default(),Allocator::default(),false).unwrap();
    let display = Display { pa: 0x4_0000_0000, size: [512,256], pitch: 2048, bgra: true };
    let mut backend = V3dBackend::from_device(dev,Allocator { next_pa: 0x8_0000_0000 },
        Arc::new(compiler),10,Some(display),makepad_hal::SessionBells::heard().0,1000).unwrap();
    backend.session_opened(&mut world,sid);
    (world,sid,backend)
}

/// A window's pixels, behind everything the backend queued before.
fn read_window(backend: &mut V3dBackend<Hardware,Allocator>, world: &mut World, sid: u32, window: Id) -> Option<makepad_hal::Pixels> {
    backend.begin_window_read(world,sid,Some(window))?.wait(std::time::Duration::from_secs(5))
}

fn texture(format: u32, w: u32, h: u32) -> TextureObj {
    TextureObj { format,w,h,depth: 1,mips: 1,usage: 0,bytes: 0,imported: false,uploaded: 0,lent: None }
}

#[test]
fn atlas_subrect_readback_precedes_retirement() {
    let (mut world,sid,mut backend) = open(Compiler);
    let id = Id::new(1,1);
    let s = world.session_mut(sid).unwrap();
    let mut t = texture(format::R8,103,34);
    backend.texture_create(s,id,&mut t).unwrap();
    assert_eq!(t.bytes,8192);
    let pixels: Vec<_> = (0..63).collect();
    let rect = [61,14,9,7];
    backend.texture_update(s,id,&t,0,rect,0,&pixels);
    backend.texture_copy(s,id,id,&TextureCopyParams {
        src_origin: [61,14,0], dst_origin: [62,16,0], extent: [9,7,1], ..Default::default()
    });
    backend.texture_readback(s,id,7,[62,16,9,7]);
    backend.texture_destroy(sid,id);
    // Host-only window read is ordered after the readback and destroy.
    assert!(read_window(&mut backend,&mut world,sid,id).is_none());
    backend.step(&mut world,sid);
    let mut seen = 0;
    world.session_mut(sid).unwrap().events.drain_with(|event, payload| {
        if event.tag == makepad_hal::events::event_tag::Readback {
            // SAFETY: this event has just been delivered and owns its sole lease.
            let data = unsafe { makepad_hal::lease::Held::from_payload(payload) }.unwrap();
            assert_eq!(&*data,pixels);
            seen += 1;
        }
    });
    assert_eq!(seen,1);
}

#[test]
fn buffer_transfer_and_ordered_readback_across_pages() {
    let (mut world,sid,mut backend) = open(Compiler);
    let s = world.session_mut(sid).unwrap();
    let (src,dst) = (Id::new(1,1),Id::new(2,1));
    let mut buffer = BufferObj { kind: buffer_kind::STORAGE,size: 4100,bytes: 0,evictable: false,uploaded: 0 };
    backend.buffer_create(s,src,&mut buffer).unwrap();
    backend.buffer_create(s,dst,&mut buffer).unwrap();
    backend.buffer_update_parts(s,src,&mut buffer,BufferParts::list(&[(4092,&[1,2,3,4,5,6,7,8])]));
    backend.buffer_copy(s,src,dst,1,0,4099);
    backend.buffer_clear(s,dst,4095,2);
    backend.buffer_readbacks(s,18,&[BufferReadRange { id: dst,offset: 4091,len: 9 }]);
    backend.buffer_destroy(sid,dst);
    assert!(read_window(&mut backend,&mut world,sid,dst).is_none());
    backend.step(&mut world,sid);
    let mut seen = 0;
    world.session_mut(sid).unwrap().events.drain_with(|event, payload| {
        if event.tag == makepad_hal::events::event_tag::BufferLeases {
            // SAFETY: this event has just been delivered and owns its sole lease.
            let data = unsafe { makepad_hal::lease::Held::from_payload(payload) }.unwrap();
            assert_eq!(&*data,[1,2,3,4,0,0,7,8,0]);
            seen += 1;
        }
    });
    assert_eq!(seen,1);
}

#[test]
fn embedded_surface_tracks_parent_alias_and_dpi() {
    let (mut world,parent,mut backend) = open(Compiler);
    let sid = world.open_session(2,parent,false,1.);
    backend.session_opened(&mut world,sid);
    let win = Id::new(3,1);
    assert_eq!(world.create_embedded(sid,win,window_kind::NORMAL,Id::NONE,[0.,0.,48.,32.],0),Some((48,32)));
    let mut previous = Id::NONE;
    for (frame,w,h) in [(1,48,32),(2,72,48)] {
        if frame == 2 { assert!(world.resize_embedded(sid,win,[48.,32.],1.5,1)); }
        let surface = world.session(sid).unwrap().windows.get(sid,win).unwrap().val.embedded.unwrap();
        let alias = surface.alias;
        assert_ne!(previous,surface.tex,"a new size is a new image under the same alias");
        previous = surface.tex;
        let mut cmd = CmdWriter::new(sid);
        cmd.frame_begin(frame,Default::default());
        cmd.pass(Pass { viewport: [0.,0.,w as f32,h as f32], load: [pass_load::CLEAR;5], ..Default::default() });
        cmd.frame_end(win,target::WINDOW);
        let buf = cmd.buf();
        // SAFETY: cmd owns all backing arrays until submit returns.
        backend.submit(&mut world,sid,&unsafe { buf.view() }.unwrap());
        let image = read_window(&mut backend,&mut world,sid,win).unwrap();
        assert_eq!((image.w,image.h),(w,h));
        backend.step(&mut world,sid);
        assert_eq!(world.session(sid).unwrap().last_frame_done,frame);
        assert_eq!(world.session(sid).unwrap().stats.bad_args,0);
        // the alias stands for the image from the frame's completion on
        backend.texture_readback(world.session_mut(parent).unwrap(),alias,7,[0,0,w,h]);
        read_window(&mut backend,&mut world,sid,win).unwrap();
        backend.step(&mut world,parent);
        let mut seen = 0;
        world.session_mut(parent).unwrap().events.drain_with(|event, payload| {
            if event.tag == makepad_hal::events::event_tag::Readback {
                // SAFETY: this event has just been delivered and owns its sole lease.
                let data = unsafe { makepad_hal::lease::Held::from_payload(payload) }.unwrap();
                assert_eq!(&*data,image.rgba);
                seen += 1;
            }
        });
        assert_eq!(seen,1);
    }
    backend.window_closed(sid,win);
    assert!(read_window(&mut backend,&mut world,sid,win).is_none());
}

#[test]
fn indexed_instanced_draw_resize_and_session_retirement() {
    let (mut world,sid,mut backend) = open(Compiler);
    let [vb,ib,inst,ub,pipe,win,dep] = [1,2,3,4,5,6,7].map(|i| Id::new(i,1));
    let s = world.session_mut(sid).unwrap();
    for (id,kind,size) in [(vb,buffer_kind::VERTEX,24),(ib,buffer_kind::INDEX,6),
        (inst,buffer_kind::INSTANCE,32),(ub,buffer_kind::UNIFORM,4)]
    {
        let mut b = BufferObj { kind,size,bytes: 0,evictable: false,uploaded: 0 };
        backend.buffer_create(s,id,&mut b).unwrap();
        let data = vec![0;size as usize];
        backend.buffer_update_parts(s,id,&mut b,BufferParts::list(&[(0,&data)]));
        assert_eq!(b.bytes,4096);
    }
    let blob = PipelineBlob { raw: &[], code: &[], bindings: vec![], vertex_layout: vec![],
        desc: PipelineDesc::default(), render_state: None };
    assert!(matches!(backend.pipeline_create(s,pipe,10,&blob,Attr::default()),PipeStatus::Ready));
    for (frame,w,h) in [(1,128,64),(2,128,64),(3,423,97),(4,16,19)] {
        let s = world.session_mut(sid).unwrap();
        backend.texture_create(s,dep,&mut texture(format::DEPTH32F,w,h)).unwrap();
        let mut cmd = CmdWriter::new(sid);
        cmd.frame_begin(frame,Default::default());
        cmd.pass(Pass { depth: dep, viewport: [0.,0.,w as f32,h as f32], load: [pass_load::CLEAR;5],
            clear_depth: 1., ..Default::default() });
        cmd.draw(Draw { pipeline: pipe,vb,ib,index: [0,3],inst: Inst::buffer(inst,0,2),
            flags: Draw::DEPTH_WRITE | Draw::BLEND, ubufs: [ub,Id::NONE,Id::NONE,Id::NONE],
            scissor: [1.,2.,32.,32.], ..Default::default() });
        cmd.frame_end(win,target::WINDOW);
        let buf = cmd.buf();
        // SAFETY: cmd and all of its backing arrays are live through frame().
        let view = unsafe { buf.view() }.unwrap();
        assert!(backend.frame(s,sid,win,target::WINDOW,0,&view,0).unwrap().window);
        let image = read_window(&mut backend,&mut world,sid,win).unwrap();
        assert_eq!((image.w,image.h,image.rgba.len()),(w,h,(w*h*4) as usize));
        backend.step(&mut world,sid);
        let s = world.session(sid).unwrap();
        assert_eq!(s.last_frame_done,frame);
        assert_eq!(s.stats.bad_args,0);
    }
    backend.session_closed(&mut world,sid);
    backend.session_opened(&mut world,sid);
    assert!(read_window(&mut backend,&mut world,sid,win).is_none());
    backend.before_exit();
}

fn native() -> hal_v3d::isa::NativeCompiler {
    hal_v3d::isa::NativeCompiler {
        dialect: 10,
        tlbu: |target,fmt| {
            assert_eq!((target,fmt),(0,makepad_os_v3d_isa::ColorFormat::Rgba8));
            Ok(0x0123_4567)
        },
        vpm: |input,output| Ok(makepad_os_v3d::desc::Vpm {
            input_size: input.try_into().map_err(|_| "input")?,
            output_size: output.try_into().map_err(|_| "output")?, ..Default::default()
        }),
    }
}

#[test]
fn isa_dialect_round_trip_into_shader_state() {
    use makepad_os_v3d_isa::{golden_interpolated_triangle, golden_textured_quad};
    let compiler = native();
    for (input,slots) in [(golden_interpolated_triangle(),0),(golden_textured_quad(),1)] {
        let wire = input.encode().unwrap();
        let blob = PipelineBlob { raw: &[], code: &wire, bindings: vec![], vertex_layout: vec![],
            desc: PipelineDesc::default(), render_state: None };
        let p = compiler.compile(&blob).unwrap();
        assert_eq!(p.cs.code,golden::CS);
        assert_eq!(p.fs.code,input.fs.code);
        assert_eq!(p.attributes.len(),2);
        assert_eq!(p.samplers.len(),slots);
        assert_eq!(p.state.varyings,input.varying_count);
        assert_eq!(u16::from(p.state.vs_vpm.output_size),input.vs.vpm_output_words);
        assert!(matches!(p.fs.uniforms.last(), Some(Uniform::Constant(0x0123_4567))));
    }
}

#[test]
fn isa_textured_quad_reaches_window() {
    let (mut world,sid,mut backend) = open(native());
    let s = world.session_mut(sid).unwrap();
    let [vb,pipe,atlas,win] = [1,2,3,4].map(|i| Id::new(i,1));
    let wire = makepad_os_v3d_isa::golden_textured_quad().encode().unwrap();
    let blob = PipelineBlob { raw: &[], code: &wire, bindings: vec![], vertex_layout: vec![],
        desc: PipelineDesc::default(), render_state: None };
    assert!(matches!(backend.pipeline_create(s,pipe,10,&blob,Attr::default()),PipeStatus::Ready));
    let mut image = texture(format::RGBA8,2,2);
    backend.texture_create(s,atlas,&mut image).unwrap();
    backend.texture_update(s,atlas,&image,0,[0,0,2,2],0,&[255;16]);
    let vertices: [f32;24] = [
        -1.,-1.,0.,1.,   1.,-1.,1.,1.,  -1.,1.,0.,0.,
        -1., 1.,0.,0.,   1.,-1.,1.,1.,   1.,1.,1.,0.,
    ];
    let bytes: Vec<_> = vertices.into_iter().flat_map(f32::to_le_bytes).collect();
    let mut b = BufferObj { kind: buffer_kind::VERTEX,size: bytes.len() as u64,
        bytes: 0,evictable: false,uploaded: 0 };
    backend.buffer_create(s,vb,&mut b).unwrap();
    backend.buffer_update_parts(s,vb,&mut b,BufferParts::list(&[(0,&bytes)]));
    let mut cmd = CmdWriter::new(sid);
    cmd.frame_begin(1,Default::default());
    let rect = [0.,0.,64.,64.];
    cmd.pass(Pass { viewport: rect, load: [pass_load::CLEAR;5], ..Default::default() });
    let tex = cmd.put_ids(&[atlas]);
    cmd.draw(Draw { pipeline: pipe,vb,tex,index: [0,6],inst: Inst::none(1),
        flags: Draw::NON_INDEXED, scissor: rect, ..Default::default() });
    cmd.frame_end(win,target::WINDOW);
    let buf = cmd.buf();
    // SAFETY: cmd owns all backing arrays until frame returns.
    let view = unsafe { buf.view() }.unwrap();
    assert!(backend.frame(s,sid,win,target::WINDOW,0,&view,0).unwrap().window);
    let pixels = read_window(&mut backend,&mut world,sid,win).unwrap();
    assert_eq!((pixels.w,pixels.h),(64,64));
    backend.step(&mut world,sid);
    let s = world.session(sid).unwrap();
    assert_eq!(s.last_frame_done,1);
    assert_eq!(s.stats.bad_args,0);
}
