// SPDX-License-Identifier: MIT OR Apache-2.0
use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use crate::fw::*;
use crate::payload::*;
use crate::regs::mock::{MockAgxMmio, MockUatMemory};
use crate::regs::{self, SgxRegs, UatMemory};
use crate::ring::*;
use crate::uat::{TtbatSnapshot, UatMapFlags as Flags, UatTableManager};
use crate::wire::{quad,word};
use crate::{LinearSurfaceTarget,PixelFormat};

struct Firmware<'a> {
    on_message: Box<dyn FnMut(u8,u64) + 'a>,
    inbox_slots: Option<usize>,
    power: Vec<(bool,u16)>,
    started: Vec<u8>,
    waits: Vec<u32>,
}

impl GfxRtkitTransport for Firmware<'_> {
    fn send_ep(&mut self, ep: u8, value: u64) -> Result<(),FwError> {
        if let Some(slots) = &mut self.inbox_slots {
            *slots = slots.checked_sub(1).ok_or(FwError::Memory(regs::AgxMemError::Busy))?;
        }
        (self.on_message)(ep,value);
        Ok(())
    }
    fn start_endpoint(&mut self, ep: u8) -> Result<(),FwError> { self.started.push(ep); Ok(()) }
    fn stop_endpoint(&mut self, _: u8) -> Result<(),FwError> { Ok(()) }
    fn set_iop_power(&mut self, state: u16) -> Result<(),FwError> { self.power.push((false,state)); Ok(()) }
    fn set_ap_power(&mut self, state: u16) -> Result<(),FwError> { self.power.push((true,state)); Ok(()) }
    fn recv_ep(&mut self, _: u8) -> Result<Option<u64>,FwError> { Ok(None) }
    fn delay_ms(&mut self, ms: u32) { self.waits.push(ms); }
}

struct Buffers(Vec<(u64,u64)>);
impl SystemBuffers for Buffers {
    fn map_firmware_wb(&mut self, pa: u64, bytes: u64) -> Result<(),FwError> {
        self.0.push((pa,bytes));
        Ok(())
    }
    fn buffer_iova(&mut self, _: u8, offered: u64, _: u64) -> Result<u64,FwError> {
        Ok(if offered == 0 { 0x80000 } else { offered })
    }
}

#[test]
fn gfx_handshake_waits_for_exact_crashlog_echo_and_services_endpoint_seven() {
    let messages = core::cell::RefCell::new(Vec::new());
    let mut transport = Firmware { on_message: Box::new(|ep,v| messages.borrow_mut().push((ep,v))),
        inbox_slots: None, power: Vec::new(), started: Vec::new(), waits: Vec::new() };
    let mut buffers = Buffers(Vec::new());
    let window = FirmwareWindow { iova: 0xc00_0005_c000, phys: 0x101_0000_0000, bytes: 0xf8000 };
    let mut state = GfxHandshake::default();
    let mut deliver = |ep, msg, t: &mut Firmware<'_>| state.receive(t,&mut buffers,&window,ep,msg);
    deliver(0,(1 << 52) | 0x000c_000a,&mut transport).unwrap();
    deliver(0,(8 << 52) | 0x19f,&mut transport).unwrap();
    assert_eq!(transport.started,[1]);
    deliver(0,(8 << 52) | (1 << 51) | (1 << 32) | 3,&mut transport).unwrap();
    deliver(0,(7 << 52) | 0x20,&mut transport).unwrap();
    assert_eq!(transport.started,[1,2,3,4,7,8]);
    assert!(!messages.borrow().contains(&(0,(0xb << 52) | 0x20)));
    let request = (0xa1u64 << 60) | (1 << 52) | (4 << 44) | (window.iova+0x8000);
    assert!(deliver(1,(1 << 52) | (255 << 44) | (window.iova+0xf4000),&mut transport).is_err());
    deliver(1,request,&mut transport).unwrap();
    assert!(messages.borrow().ends_with(&[(1,request),(0,(0xb << 52) | 0x20)]));
    for kind in [1,8,12] { deliver(7,(kind << 52) | (1 << 44) | 0x90000,&mut transport).unwrap(); }
    assert!(messages.borrow().ends_with(&[(7,(5 << 52) | (1 << 44) | 0x90000),
        (7,(8 << 52) | (1 << 44) | 0x90000),(7,(12 << 52) | (1 << 44) | 0x90000)]));
    deliver(0,(0xb << 52) | 0x20,&mut transport).unwrap();
    assert!(state.ready());
    assert_eq!(buffers.0,[(window.phys+0x8000,0x4000)]);
}

#[test]
fn power_prerequisites_and_fault_fields() {
    let mut mem = MockUatMemory::new(0x10000);
    let pa = mem.alloc_page_16k().unwrap();
    mem.write_bytes(pa,&[0xff; 10]).unwrap();
    regs::zero_sapt(&mut mem,pa+1,29).unwrap();
    let mut bytes = [0; 10];
    mem.read_bytes(pa,&mut bytes).unwrap();
    assert_eq!(bytes,[255,0,0,0,0,0,0,0,0,255]);
    assert_eq!(mem.dsb_count.get(),1);
    let fpag = MockAgxMmio::new();
    for off in [0x140,0x180] { fpag.set(off,0xdead_beef); }
    fpag.set(0x1c0,0xfe);
    for slice in 1..=3 { regs::clear_fpag(&fpag,slice).unwrap(); }
    assert_eq!(fpag.writes(),[(0x1c0,0xee)]);
    let pmgr = MockAgxMmio::new();
    let pmp = MockAgxMmio::new();
    pmgr.set(0,0x1100_0304);
    pmp.set64(0x1880,0x8_0000_0001);
    pmp.set64(0x10,1);
    let mut elapsed = 0;
    regs::power_on(&pmgr,&pmp,|us| {
        elapsed += us;
        if elapsed == 200 { pmgr.set(0,0x0100_00ff); }
        if elapsed == 500 { pmp.set64(0x1900,0x10); }
    }).unwrap();
    assert_eq!(elapsed,500);
    assert_eq!(pmgr.writes(),[(0,0x0100_000f)]);
    assert_eq!(pmp.writes64(),[(0x10c40,0x8_0000_0011)]);
    pmgr.set(0,0);
    elapsed = 0;
    assert_eq!(regs::power_on(&pmgr,&pmp,|us| elapsed += us),Err(regs::AgxMemError::Timeout));
    assert_eq!(elapsed,10000);
    let mmio = MockAgxMmio::new();
    mmio.set(0xd04000,0x1000);
    mmio.set(0x1000104,0xa0);
    mmio.set(0x1000108,0xb0);
    SgxRegs::new(&mmio).prepare_boot().unwrap();
    assert_eq!(mmio.writes(),[(0x1000104,0xa1),(0x1000108,0xb1),(0xd06030,6)]);
    mmio.set(0xd8c0,1 | (6<<1) | 16 | (2<<7) | (0xdd<<9) | (61<<17) | (85<<23));
    mmio.set64(0xd8c8,0x1a_1234_5678);
    mmio.set(0x17030,99);
    assert_eq!(SgxRegs::new(&mmio).fault(),regs::SgxFault { valid:true,reason:6,read:true,level:2,
        unit:0xdd,vm_slot:61,sideband:85,va:0x1a_1234_5678<<6,status:99 });
}

fn image() -> BootImage {
    let p = PerfLevel {freq_a_mhz:338,freq_b_mhz:618,core_mv:640,sram_mv:700,
        relative_a:35,relative_b:60,index_a:1,index_b:2};
    BootImage::build(&BootConfig { revision:0x11,period_ms:4,max_power_mw:10000,base_pstate:1,
        levels:&[PerfLevel::default(),p],meta_sw_interrupt:0x3_8101_4248,active_mcc:3,entropy:7,
        policy: ThermalPolicy {avg_tc:313,avg_ki_dt:0.25,avg_kp:1.0,min_duty:40,fast_limit:11000,
            fast_release:8000,fast_kp:2.0,fast_ki_dt:0.5,turbo_target:95,turbo_tc:16,turbo_kp:3.0,
            turbo_ki:1.0,ppm_kp:1.0,controller_kp:1.0,controller_ki:1.0} }).unwrap()
}

#[test]
fn gate_zero_and_compute_use_device_written_status_and_stamps() {
    let mut mem = MockUatMemory::new(0x100_0000_0000);
    let ttbat = 0x103_0000_0000;
    mem.reserve_fixed_region(ttbat,0x8000);
    let snapshot = TtbatSnapshot::capture(&mem,ttbat).unwrap();
    let mut uat = UatTableManager::from_boot_regions(ttbat,ttbat+0x4000).unwrap();
    let mmio = MockAgxMmio::new();
    let image = image();
    image.install(&mut mem,&mut uat,&mmio).unwrap();
    assert_eq!(quad(&image.bundle,0x1da40+0x469),BUNDLE_ADDRESS+0x5380);
    assert_eq!(word(&image.bundle,0x1df00),0x16);
    for r in &image.mmio {
        let start = r.va & !0x3fff;
        for (i,&pa) in r.pages.iter().enumerate() {
            assert_eq!(uat.resolve(&mem,None,start+i as u64*0x4000).unwrap(),pa);
        }
        assert!(uat.resolve(&mem,None,start+r.pages.len() as u64*0x4000).is_err());
    }
    assert_eq!(uat.resolve(&mem,Some(0),0x70_0027_8000),uat.resolve(&mem,None,FW_BASE+0x128000));
    let root_pa = uat.resolve(&mem,None,ROOT_ADDRESS).unwrap();
    let status_pa = uat.resolve(&mem,None,STATUS_A).unwrap();
    let mut ram = mem.firmware_view();
    let dev = mmio.clone();
    let mut transport = Firmware { inbox_slots:None,power:Vec::new(),started:Vec::new(),waits:Vec::new(),
        on_message:Box::new(move |ep,msg| {
            assert_eq!((ep,msg),(0x20,0x0081_0c20_0010_0000));
            assert_eq!(ram.read_u64(root_pa).unwrap(),0x0c89_c357_8392_04b8);
            assert_eq!(ram.read_u64(root_pa+0x18).unwrap(),0xffff_fc20_c04f_5a40);
            assert_eq!(ram.read_u32(status_pa+4).unwrap(),1);
            ram.write_u32(status_pa+0x14,1).unwrap();
            assert_eq!(dev.get(0xd60060),1);
            dev.set(0xd640c0,1);
            dev.set(0xd640c8,1);
        }) };
    let mut session = AgxSession::new(4);
    session.boot(&mut transport,&mut mem,&uat,root_pa,ROOT_ADDRESS,&InitDataHeader::default()).unwrap();
    let opening = prepare_control(&mut mem,&mut uat).unwrap();
    assert!(uat.resolve(&mem,Some(1),0x70_0062_0000).is_err());
    let dc = uat.resolve(&mem,None,BUNDLE_ADDRESS+0x1df40).unwrap();
    let control = uat.resolve(&mem,None,CONTROL_DATA).unwrap();
    let mut ram = mem.firmware_view();
    let dev = mmio.clone();
    transport.on_message = Box::new(move |ep,msg| {
        assert_eq!((ep,msg),(0x21,0x0084_0000_0000_0011));
        assert_eq!(dev.get(0xd60060),3);
        assert_eq!(ram.read_u32(dc).unwrap(),0x16);
        assert_eq!(ram.read_u32(dc+64).unwrap(),0x20);
        let mut addr = [0; 8];
        ram.read_bytes(dc+64+0x14,&mut addr).unwrap();
        assert_eq!(u64::from_le_bytes(addr),CONTROL_DATA);
        dev.set(0xd640c0,3);
        dev.set(0xd640c8,3);
        ram.write_u32(control+0x48,160).unwrap();
        ram.write_u32(status_pa+0x1c,1).unwrap();
    });
    open_control(&mut mem,&uat,&mmio,&mut transport,2).unwrap();
    assert_eq!(transport.waits,[100]);
    let tx = uat.resolve(&mem,None,BUNDLE_ADDRESS+0x16240).unwrap();
    let pointers = uat.resolve(&mem,None,BOOT_POINTERS).unwrap();
    let ring = uat.resolve(&mem,None,BOOT_RING).unwrap();
    let mut ram = mem.firmware_view();
    let dev = mmio.clone();
    transport.on_message = Box::new(move |ep,msg| {
        assert_eq!((ep,msg),(0x21,0x0083_0000_0000_0001));
        assert_eq!(dev.get(0xd60020),1);
        assert_eq!(ram.read_u64(tx+8).unwrap(),BOOT_QUEUE);
        assert_eq!(ram.read_u32(tx+0x14).unwrap(),0x0101_0002);
        assert_eq!(ram.read_u64(ring+8).unwrap(),BOOT_BARRIER);
        dev.set(0xd64040,1);
        dev.set(0xd64048,1);
        ram.write_u32(pointers+0x30,2).unwrap();
    });
    submit_barrier(&mut mem,&uat,&mmio,&mut transport,2).unwrap();

    let space = uat.new_address_space(&mut mem,1).unwrap();
    uat.bind_space(&mut mem,space).unwrap();
    let pool = OperandPool::install(&mut uat,&mut mem,1,OperandLayout::Compute,0,1).unwrap();
    assert_eq!(pool.id,3);
    assert!(uat.resolve(&mem,Some(1),0x70_0330_8000).is_err());
    let fw = |va| uat.resolve(&mem,None,va).unwrap();
    let support_pa = fw(pool.shared_state);
    let dir = uat.resolve(&mem,Some(1),COMPUTE_DIRECTORY).unwrap();
    assert_eq!(mem.read_u64(dir+511*8).unwrap(),0x70_0330_7000);
    let queue_base = 0xffff_fc23_0000_0000;
    allocate_queue(&mut mem,&mut uat,queue_base,2,[31,32,33],false).unwrap();
    allocate_work_slot(&mut uat,&mut mem,1,WORK_BASE,false).unwrap();
    let fb_va = 0x3000_0000;
    uat.allocate_buffer(&mut mem,Some(1),fb_va,0x4000,Flags::GPU_SHARED_RW).unwrap();
    let target = LinearSurfaceTarget::new(fb_va,32,32,128,PixelFormat::B8G8R8A8Unorm).unwrap();
    let code = 0x2000_0000;
    let cdm = build_compute_fill_cdm(&target,ComputeFillPattern::Solid(0x11223344),code,code,false).unwrap();
    uat.allocate_buffer(&mut mem,Some(1),code,0x4000,Flags::GPU_SHARED_RW).unwrap();
    let code_pa = uat.resolve(&mem,Some(1),code).unwrap();
    uat.map_range(&mut mem,1,1<<40,code_pa,0x4000,Flags::GPU_SHARED_RO).unwrap();
    uat.write_virtual(&mut mem,Some(1),code,&cdm.bytes).unwrap();
    uat.allocate_buffer(&mut mem,Some(1),0x30000,0x24000,Flags::GPU_SHARED_RW).unwrap();
    let lane = WorkLane { queue:queue_base+0x18000,counter:1,stamp:0x100,event:queue_event(0,2).unwrap(),uuid:33 };
    let work = ComputeWork {va:WORK_BASE,context:1,lane,support:pool.support,scratch:0x30000,
        event_gen:1,ordinal:1,sampler_heap:0,sampler_count:0};
    work.upload(&uat,&mut mem,&pool,&cdm).unwrap();
    assert_eq!(mem.read_u32(support_pa).unwrap(),1);
    let w = uat.resolve(&mem,None,WORK_BASE).unwrap();
    assert_eq!(uat.resolve(&mem,Some(0),0x71_0000_0000),Ok(w));
    assert_eq!(uat.resolve(&mem,Some(1),0x71_0000_0000),Ok(w));
    let mut work_image = vec![0; 0x4000];
    mem.read_bytes(w,&mut work_image).unwrap();
    verify_compute_bytes(&work_image, &cdm, &work);
    assert_eq!(quad(&work_image,0x86a),pool.support);
    let ids = [0x1a510,0x1a420,0x1a4d0,0x1a4d8,0x1a4e0,0x1a4e8,0x1a440,0x1a458,0x101d9,
        0x1a089,0x1a091,0x1a059,0x1a061,0x1a0b9,0x1a0c1,0x101d1,0xd479,0x1a0e9,0x107a1,
        0xa599,0xd411,0x1a540,0x14a9,0xa351];
    for (i,id) in ids.into_iter().enumerate() { assert_eq!(word(&work_image,0x20+i*12),id); }
    assert_eq!(quad(&work_image,0x30),0x71_0000_1a00);
    assert_eq!(word(&work_image,0x1a00),0x600f_ffff);
    assert_eq!(word(&work_image,0x1a04),0x2000_0000 | (cdm.cdm_stream_va>>32) as u32);
    assert_eq!(word(&work_image,0x1a08),cdm.cdm_stream_va as u32);
    assert_eq!(word(&work_image,0x12d4),0x4000_0002);
    uat.write_virtual(&mut mem,None,WORK_BASE+0x1494,&1u32.to_le_bytes()).unwrap();
    let ptr = uat.resolve(&mem,None,lane.queue+0x4000).unwrap();
    let jobs = uat.resolve(&mem,None,lane.queue+0x8000).unwrap();
    let ch = TxChannel::work(2,2).unwrap();
    let tx = uat.resolve(&mem,None,ch.ring).unwrap();
    let mut ram = mem.firmware_view();
    let dev = mmio.clone();
    transport.on_message = Box::new(move |ep,msg| {
        assert_eq!((ep,msg),(0x21,0x0083_0000_0000_000a));
        assert_eq!(dev.get(ch.tail),1);
        assert_eq!(ram.read_u32(ptr+0x40).unwrap(),1);
        assert_eq!(ram.read_u64(jobs).unwrap(),WORK_BASE);
        assert_eq!(ram.read_u64(tx+8).unwrap(),lane.queue);
        ram.write_u32(ptr+0x1040,0x100).unwrap();
    });
    mem.take_counters();
    let mut posted = publish_work(&mut mem,&mmio,&uat,2,[None,None,Some(LaneSubmission {
        queue:lane.queue,tag:1,event:lane.event,first_use:true,items:&[WORK_BASE] })]).unwrap();
    // Work writes are plain coherent stores through cached leaves: no line maintenance and no
    // table walk. Context 1 gained pages since its last doorbell, so it gets one deferred TLBI.
    assert_eq!(mem.take_counters(),(0,0,vec![("aside1os",1<<48)]));
    posted.kick(&mut transport).unwrap();
    let receipt = posted.lanes[2].unwrap();
    let retired = |m: &MockUatMemory| receipt.retired(m,&mmio,&uat,WORK_BASE+0x4000,0x100,WORK_BASE+0x1400,WORK_BASE+0x1400,1,false).unwrap();
    assert!(!retired(&mem));
    let driver = uat.resolve(&mem,None,WORK_BASE+0x4000).unwrap();
    for (pa,v) in [(driver,0x100),(w+0x1494,0),(w+0x140c,1),(ptr,1),(ptr+0x30,1)] {
        mem.write_u32(pa,v).unwrap();
        assert!(!retired(&mem));
    }
    mmio.set(ch.read,1);
    assert!(!retired(&mem));
    mmio.set(ch.done,1);
    assert!(retired(&mem));
    // Stamp, notifier and queue polls cost no cache maintenance, walk or TLBI either.
    assert_eq!(mem.take_counters(),(0,0,vec![]));
    for (pa,ready,stale) in [(ptr+0x1040,0x100,0),(driver,0x100,0),(w+0x1494,0,1),
        (w+0x140c,1,0),(ptr,1,0),(ptr+0x30,1,0)] {
        mem.write_u32(pa,stale).unwrap();
        assert!(!retired(&mem));
        mem.write_u32(pa,ready).unwrap();
    }
    for off in [ch.read,ch.done] {
        mmio.set(off,0);
        assert!(!retired(&mem));
        mmio.set(off,1);
    }
    mmio.set(0xd640c8,2);
    assert!(!receipt.retired(&mem,&mmio,&uat,WORK_BASE+0x4000,0x100,WORK_BASE+0x1400,
        WORK_BASE+0x1400,1,true).unwrap());
    mmio.set(0xd640c8,3);
    uat.bind_space(&mut mem,opening).unwrap();
    transport.on_message = Box::new(|_,_| {});
    session.quiesce(&mut transport,&mmio,&mut mem,&mut uat,&QuiesceDrainTarget::default(),Some(&snapshot),&[]).unwrap();
    assert_eq!(transport.power,[(true,0x10),(false,1)]);
    assert_eq!(mem.live_allocated_pages(),0);
}

fn render_pools(uat: &mut UatTableManager, mem: &mut MockUatMemory) -> (OperandPool,TvbPool) {
    uat.allocate_buffer(mem,None,FW_BASE+0x128000,0x4000,Flags::FW_SHARED_RW).unwrap();
    let pool = OperandPool::install(uat,mem,1,OperandLayout::Render {
        start:CONTEXT_BASE,end:CONTEXT_BASE+0x20000000 },1,8).unwrap();
    let tvb = TvbPool::install(uat,mem,1,0xffff_fc23_0100_0000,1).unwrap();
    (pool,tvb)
}

#[test]
fn render_pools_aliases_geometry_and_ordered_work_images() {
    use crate::{SamplerDesc,Texture2dDesc,TextureLayoutKind};
    let mut mem = MockUatMemory::new(0x100_0000_0000);
    let ttbat = 0x103_0000_0000;
    mem.reserve_fixed_region(ttbat,0x8000);
    let mut uat = UatTableManager::from_boot_regions(ttbat,ttbat+0x4000).unwrap();
    let snap = TtbatSnapshot::capture(&mem,ttbat).unwrap();
    let (pool,tvb) = render_pools(&mut uat,&mut mem);
    let pb = uat.resolve(&mem,None,FW_BASE+0x128080).unwrap();
    assert_eq!(mem.read_u32(pb).unwrap(),0x00025800);
    assert_eq!(mem.read_u32(pb+4).unwrap(),44);
    assert_eq!(uat.resolve(&mem,Some(1),TVB_PAGE_LIST),uat.resolve(&mem,None,tvb.base+0x24000));
    for i in 0..11 {
        let block = CONTEXT_BASE+0x88000+u64::from(i)*0x28000;
        assert!(uat.resolve(&mem,Some(1),block+0x1ffff).is_ok());
        assert!(uat.resolve(&mem,Some(1),block+0x20000).is_err());
        let pa = uat.resolve(&mem,Some(1),TVB_PAGE_LIST+u64::from(i)*16).unwrap();
        assert_eq!(mem.read_u32(pa+12).unwrap(),0x11+i*5+3);
    }
    let fb = LinearSurfaceTarget::new(0x3000_0000,1920,1080,7680,PixelFormat::B8G8R8A8Unorm).unwrap();
    let code = CONTEXT_BASE+0x10000000;
    let clear = build_clear_3d_pass(&fb,[1.0,0.5,0.1,1.0],code,code).unwrap();
    assert_eq!(word(&clear.bytes,(clear.vdm_stream_va-code) as usize)>>29,6);
    let tex = Texture2dDesc::new(0x34000000,32,32,PixelFormat::R8G8B8A8Unorm,
        TextureLayoutKind::Linear {stride_bytes:128},4096).unwrap();
    let quad_pass = build_textured_quad_pass(&fb,&tex,&SamplerDesc::default(),[0.0;4],code,code).unwrap();
    assert_eq!(word(&quad_pass.bytes,(quad_pass.vdm_stream_va-code) as usize)>>29,0);
    allocate_work_slot(&mut uat,&mut mem,1,WORK_BASE,true).unwrap();
    assert_eq!(uat.resolve(&mem,Some(1),0x72_0000_4000),uat.resolve(&mem,None,WORK_BASE+0x8000));
    let lane = WorkLane {queue:0xffff_fc23_0200_0000,counter:1,stamp:0xc00,event:32,uuid:41};
    let (depth,depth_bytes) = zls_plane(0x3800_0000,1920,1080,4).unwrap();
    assert_eq!((depth.stride,depth_bytes),((509<<14) | 1,510*0x4000));
    let (stencil,stencil_bytes) = zls_plane(0x3c00_0000,1920,1080,1).unwrap();
    assert_eq!((stencil.stride,stencil_bytes),((134<<14) | 1,135*0x4000));
    for (va,bytes) in [(0x3800_0000,3),(0x3800_1000,4),(0,4)] { assert!(zls_plane(va,64,64,bytes).is_err()); }
    let work = RenderWork { va:WORK_BASE,context:1,scene:7,tiling:lane,fragment:WorkLane {
        queue:lane.queue+0xc000,counter:1,stamp:0x100,event:33,uuid:42 }, msaa_ctrl:0x88,
        support:pool.support,dbias:0,oclqry:0,aux_flags:0xc000,depth_clear:0,stencil_clear:0,
        depth:Some(depth),stencil:Some(stencil),sampler_heap:quad_pass.sampler_desc_va,
        sampler_count:1,timestamps:[0;2],ta_deps:[None;2],frag_deps:[None;2] };
    let ta_ids = [
        0x01748,0x10141,0x1c039,0x1c9c8,0x1c0a1,0x1c031,0x1c9c0,0x1c051,0x1c061,0x10149,
        0x10139,0x10111,0x1c9b0,0x10119,0x1c9b8,0x1c958,0x1c950,0x1c930,0x1c880,0x1c079,
        0x1c9d8,0x10151,0x1c199,0x1c1a1,0x1c1a9,0x1c1b1,0x1c1b9,0x1c8f8,0x1c0b1,0x1c850,
        0x10131,0x10121,0x10129,0x101b9,0x1c069,0x1c071,0x1c081,0x1c0a9,0x10171,0x10169,
        0x0a309,0x1c8e0,0x1c8e8,0x1c898,0x101e1,0x1c9e8,0x1a099,0x1a0a1,0x1a069,0x1a071,
        0x1a0c9,0x1a0d1,0x101c9,0x0d471,0x1a0f1,0x10799,0x1c830,0x1ca30,0x16c39,0x1c910,
        0x0a5a1,0x0d419,0x1ca10,0x014a1,0x0a349,0x10209,0x1c9f0,0x14320,0x14308,0x14318,
        0x01740,
    ];
    let frag_ids = [
        0x01739,0x10009,0x15379,0x15381,0x15369,0x15371,0x15131,0x15139,0x100a1,0x15069,
        0x15071,0x16058,0x10019,0x100b1,0x16030,0x100d9,0x0a301,0x10791,0x16098,0x15109,
        0x15101,0x15021,0x15211,0x15049,0x10051,0x15321,0x15301,0x15309,0x15311,0x15319,
        0x15349,0x15351,0x15329,0x15331,0x15339,0x15341,0x15231,0x15221,0x15239,0x15229,
        0x15401,0x15421,0x15409,0x15429,0x153c1,0x153c9,0x15411,0x15431,0x153d1,0x153d9,
        0x15419,0x15439,0x16429,0x16060,0x16431,0x10039,0x16020,0x16451,0x15359,0x100b8,
        0x16461,0x16090,0x101e9,0x160a8,0x16068,0x1a0a9,0x1a0b1,0x1a079,0x1a081,0x1a0d9,
        0x1a0e1,0x101c1,0x0d469,0x1a0f9,0x0a5a9,0x0d429,0x160e0,0x01499,0x0a341,0x1c838,
        0x1ca28,0x10211,0x10420,0x14048,0x14080,0x01731,0x01731,
    ];
    for (i,p) in [RenderPass::from(&clear),RenderPass::from(&quad_pass)].into_iter().enumerate() {
        let start = CONTEXT_BASE+0x12000000+i as u64*0x1000000;
        let s = RenderScratch::plan(&p,start,(32,32),8,1,1).unwrap();
        s.install(&mut uat,&mut mem,1).unwrap();
        let init = i == 0;
        pool.advance(&uat,&mut mem).unwrap();
        tvb.advance(&uat,&mut mem).unwrap();
        let pa = uat.resolve(&mem,Some(1),s.meta+0x10600).unwrap();
        assert_eq!(mem.read_u64(pa).unwrap(),0x0000_035b_6000_0000);
        let mut bytes = vec![0; RENDER_SLOT_BYTES];
        work.encode_commands(bytes.as_mut_slice().try_into().unwrap(),&tvb,&s,&p,init).unwrap();
        let ta = &bytes[0x2940..0x2940+TA_WORK_BYTES];
        let frag = &bytes[0x9b40..0x9b40+FRAGMENT_WORK_BYTES];
        for (i,id) in ta_ids.into_iter().enumerate() { assert_eq!(word(ta,0x40+i*12),id); }
        for (i,id) in frag_ids.into_iter().enumerate() { assert_eq!(word(frag,0x80+i*12),id); }
        assert_eq!(quad(frag,0x84+19*12),p.scissor);
        assert_ne!(p.scissor,0);
        // ZLS load/store buffer and stride pairs; the aux planes stay unbound.
        for (i,v) in [(32,depth.va),(33,depth.va),(34,stencil.va),(35,stencil.va),(40,depth.stride),
            (41,depth.stride),(42,stencil.stride),(43,stencil.stride)] { assert_eq!(quad(frag,0x84+i*12),v); }
        for i in 44..52 { assert_eq!(quad(frag,0x84+i*12),0); }
        assert_eq!(quad(frag,0x84+3*12),(1 << 40)+p.eot.tagged_usc_word());
        assert_eq!(quad(frag,0x84+5*12),(1 << 40)+p.bg.unwrap().tagged_usc_word());
        assert_eq!(word(ta,0x748),65 | (780<<16));
        assert_eq!(word(frag,0x788),81 | (972<<16));
        assert_eq!(word(frag,0xba4),u32::from(init));
        assert_eq!(quad(frag,0x9d8),if init { 0x10280 } else { 0x280 });
        assert_eq!(word(&bytes,0x4000),if init { 6 } else { 0 });
        assert_eq!(word(&bytes,0xc000),4);
        assert_eq!(quad(&bytes,0xc004),lane.firmware_stamp());
        assert_eq!(word(&bytes,0x6340+0x2fc),0x4000_0002);
        let seq = &bytes[0xd680..0xd680+FRAGMENT_SEQUENCE_BYTES];
        let frag_va = WORK_BASE+0x9b40;
        assert_eq!(word(seq,0),7);
        for (off,v) in [(0x288,8),(0x28c,42),(0x29c,0x100),(0x2b4,1),(0x2e8,1),
            (0x328,0xffff_fd78),(0x344,0x4000_0002)] {
            assert_eq!(word(seq,off),v,"Finalize3D word at {off:#x}");
        }
        for (off,v) in [(0x294,work.fragment.queue+0x5040),(0x2a4,tvb.base+0x4000+7*0x80),
            (0x2ac,tvb.base),(0x2b8,0xffff_fc20_c04d_b2c8),(0x2c0,frag_va+0xbb0),
            (0x2c8,frag_va+0xbb4),(0x2d0,frag_va+0xb70),(0x2d8,work.fragment.queue),
            (0x2e0,frag_va),(0x2ec,frag_va+0xa58),(0x320,WORK_BASE+0xd680+0x1b0),
            (0x32d,frag_va+0xc60),(0x335,0x1101_0000_0001)] {
            assert_eq!(quad(seq,off),v,"Finalize3D pointer or value at {off:#x}");
        }
        let wrap = RenderScratch::plan(&p,start,(32,32),128,1,1).unwrap();
        assert_eq!(wrap.tib,0);
        let banks = RenderScratch::plan(&p,start,(32,32),64,4,2).unwrap();
        assert_eq!(banks.tib,16<<16);
    }
    let pa = uat.resolve(&mem,None,pool.shared_state).unwrap();
    assert_eq!(mem.read_u32(pa).unwrap(),4);
    let pa = uat.resolve(&mem,None,tvb.base+0x10000).unwrap();
    assert_eq!(mem.read_u32(pa).unwrap(),3);
    uat.restore_and_release(&mut mem,&snap).unwrap();
    assert_eq!(mem.live_allocated_pages(),0);
}

#[test]
fn tvb_pool_grows_dynamically_and_publishes_block_ids() {
    let mut mem = MockUatMemory::new(0x100_0000_0000);
    let ttbat = 0x103_0000_0000;
    mem.reserve_fixed_region(ttbat, 0x8000);
    let mut uat = UatTableManager::from_boot_regions(ttbat, ttbat + 0x4000).unwrap();
    let snap = TtbatSnapshot::capture(&mem, ttbat).unwrap();
    let (_, mut tvb) = render_pools(&mut uat, &mut mem);
    assert_eq!(tvb.block_count(), 11);
    assert!(tvb.grow(&mut uat, &mut mem).unwrap());
    assert_eq!(tvb.block_count(), 33);
    let counts_pa = uat.resolve(&mem, None, tvb.base + 0x8000).unwrap();
    assert_eq!(mem.read_u64(counts_pa).unwrap(), 33u64 | (33u64 << 32));
    // First grown block (#11) sits at CONTEXT_BASE + 0x8000_0000 => block_id = 0x10000.
    let blk11_pa = uat.resolve(&mem, None, tvb.base + 0x14000 + 11 * 8).unwrap();
    assert_eq!(mem.read_u64(blk11_pa).unwrap(), 0x8000_0000 / 0x8000);
    assert!(uat.resolve(&mem, Some(1), CONTEXT_BASE + 0x8000_0000 + 0x1ffff).is_ok());
    assert!(uat.resolve(&mem, Some(1), CONTEXT_BASE + 0x8000_0000 + 0x20000).is_err());
    assert!(tvb.grow(&mut uat, &mut mem).unwrap());
    assert_eq!(tvb.block_count(), 99);
    uat.restore_and_release(&mut mem, &snap).unwrap();
    assert_eq!(mem.live_allocated_pages(), 0);
}

#[test]
fn g1b_clear_then_g2_textured_quad_submit_and_retire() {
    use crate::{SamplerDesc,Texture2dDesc,TextureLayoutKind};
    let mut mem = MockUatMemory::new(0x100_0000_0000);
    let ttbat = 0x103_0000_0000;
    mem.reserve_fixed_region(ttbat,0x8000);
    let mut uat = UatTableManager::from_boot_regions(ttbat,ttbat+0x4000).unwrap();
    let space = uat.new_address_space(&mut mem,1).unwrap();
    uat.bind_space(&mut mem,space).unwrap();
    let mmio = MockAgxMmio::new();
    let (pool,tvb) = render_pools(&mut uat,&mut mem);
    let queue = 0xffff_fc23_0200_0000;
    let shared_notifier = queue+0x24000;
    allocate_queue(&mut mem,&mut uat,queue,2,[41,42,43],false).unwrap();
    uat.allocate_buffer(&mut mem,None,shared_notifier,0x4000,Flags::FW_SHARED_RW).unwrap();
    uat.allocate_buffer(&mut mem,None,BUNDLE_ADDRESS,BUNDLE_BYTES as u64,Flags::FW_PRIV_RW).unwrap();

    let fb_va = 0x3000_0000;
    let tex_va = 0x3400_0000;
    let code = CONTEXT_BASE+0x10000000;
    for va in [fb_va,tex_va,code] {
        uat.allocate_buffer(&mut mem,Some(1),va,0x4000,Flags::GPU_SHARED_RW).unwrap();
    }
    let code_pa = uat.resolve(&mem,Some(1),code).unwrap();
    uat.map_range(&mut mem,1,1<<40,code_pa,0x4000,Flags::GPU_SHARED_RO).unwrap();
    let fb = LinearSurfaceTarget::new(fb_va,32,32,128,PixelFormat::B8G8R8A8Unorm).unwrap();
    let tex = Texture2dDesc::new(tex_va,32,32,PixelFormat::R8G8B8A8Unorm,
        TextureLayoutKind::Linear {stride_bytes:128},4096).unwrap();
    let clear = build_clear_3d_pass(&fb,[1.0;4],code,code).unwrap();
    let textured = build_textured_quad_pass(&fb,&tex,&SamplerDesc::default(),[0.0;4],code,code).unwrap();
    let passes = [(RenderPass::from(&clear),&clear.bytes,0),
        (RenderPass::from(&textured),&textured.bytes,textured.sampler_desc_va)];
    for (i,(pass,payload,sampler_heap)) in passes.into_iter().enumerate() {
        let first = i == 0;
        let counter = i as u32+1;
        let total = 2*counter;
        let slot = WORK_BASE+i as u64*RENDER_SLOT_BYTES as u64;
        let ta = WorkLane {queue,counter,stamp:0xb00+counter*0x100,event:32,uuid:41};
        let frag = WorkLane {queue:queue+0xc000,counter,stamp:counter*0x100,event:33,uuid:42};
        // The second pass's tiling waits for the first pass's fragment stamp.
        let dep = (!first).then(|| FwDependency { stamp_va:frag.firmware_stamp(),value:frag.stamp-0x100,
            event:u32::from(frag.event) });
        let work = RenderWork { va:slot,context:1,scene:i as u8,tiling:ta,fragment:frag,msaa_ctrl:0x88,
            support:pool.support,dbias:0,oclqry:0,aux_flags:0,depth_clear:0,stencil_clear:0,depth:None,stencil:None,
            sampler_heap,sampler_count:u32::from(!first),timestamps:[0;2],ta_deps:[dep,None],frag_deps:[None;2] };
        let scratch = RenderScratch::plan(&pass,CONTEXT_BASE+0x12000000+i as u64*0x100000,(32,32),8,1,1).unwrap();
        scratch.install(&mut uat,&mut mem,1).unwrap();
        allocate_work_slot(&mut uat,&mut mem,1,slot,true).unwrap();
        uat.write_virtual(&mut mem,Some(1),code,payload).unwrap();
        let mut bytes = vec![0; RENDER_SLOT_BYTES];
        work.encode_commands(bytes.as_mut_slice().try_into().unwrap(),&tvb,&scratch,&pass,first).unwrap();
        uat.write_virtual(&mut mem,None,slot,&bytes).unwrap();
        pool.advance(&uat,&mut mem).unwrap();
        tvb.advance(&uat,&mut mem).unwrap();

        let (ta_items,frag_items) = (work.tiling_items(first),work.fragment_items());
        assert_eq!(ta_items.as_slice(),[if first { slot+0x4000 } else { slot+0x4040 },slot+0x2940]);
        assert_eq!(frag_items.as_slice(),[slot+0xc000,slot+0x9b40]);
        let mut posted = publish_work(&mut mem,&mmio,&uat,2,[
            Some(LaneSubmission { queue:ta.queue,tag:u64::from(counter),event:ta.event,first_use:first,
                items:ta_items.as_slice() }),
            Some(LaneSubmission { queue:frag.queue,tag:u64::from(counter),event:frag.event,first_use:first,
                items:frag_items.as_slice() }),None]).unwrap();
        let mut kicks = Vec::new();
        let mut transport = Firmware { on_message:Box::new(|ep,msg| {
            assert_eq!(&mmio.writes()[2*i..],&[(0xd60030,counter),(0xd60010,counter)]);
            kicks.push((ep,msg));
        }),inbox_slots:None,power:Vec::new(),started:Vec::new(),waits:Vec::new() };
        posted.kick(&mut transport).unwrap();
        drop(transport);
        assert_eq!(kicks,[(0x21,0x0083_0000_0000_0008)]);

        let mut ram = mem.firmware_view();
        let notifier = slot+0x200;
        let lanes = [ta,frag];
        let retired = |stage: usize| posted.lanes[stage].unwrap().retired(&mem,&mmio,&uat,
            slot+0x18000+stage as u64*0x40,lanes[stage].stamp,notifier,shared_notifier,total,true).unwrap();
        let fw = |va| uat.resolve(&mem,None,va).unwrap();
        ram.write_u32(fw(notifier+0x94),1).unwrap();
        for stage in 0..2 {
            assert!(!retired(stage));
            complete_render_lane(&mut ram,&mmio,&uat,&work,&pass,stage);
            assert!(!retired(stage));
        }
        ram.write_u32(fw(notifier+0x94),0).unwrap();
        ram.write_u32(fw(shared_notifier+0xc),total).unwrap();
        for (stage,lane) in lanes.into_iter().enumerate() {
            assert!(retired(stage));
            let receipt = posted.lanes[stage].unwrap();
            for (va,stale) in [(lane.firmware_stamp(),lane.stamp-0x100),
                (slot+0x18000+stage as u64*0x40,lane.stamp-0x100),(notifier+0x94,1),
                (shared_notifier+0xc,total-1),(lane.queue+0x4000,receipt.head-1),
                (lane.queue+0x4030,receipt.head-1)] {
                let ready = ram.read_u32(fw(va)).unwrap();
                ram.write_u32(fw(va),stale).unwrap();
                assert!(!retired(stage),"stage {stage} retired with stale RAM at {va:#x}");
                ram.write_u32(fw(va),ready).unwrap();
            }
            let dc = TxChannel::DEVICE_CONTROL;
            for reg in [receipt.channel.read,receipt.channel.done,dc.read,dc.done,dc.tail] {
                let ready = mmio.get(reg);
                mmio.set(reg,ready.wrapping_sub(1)&255);
                assert!(!retired(stage),"stage {stage} retired with stale MMIO at {reg:#x}");
                mmio.set(reg,ready);
            }
            assert!(retired(stage));
        }
        assert!(!SgxRegs::new(&mmio).fault().valid);
    }
}

// Consume the published outer entry and follow its inner queue through the prelude, waits and work.
fn complete_render_lane(ram: &mut MockUatMemory, mmio: &MockAgxMmio, uat: &UatTableManager,
    work: &RenderWork, pass: &RenderPass, stage: usize)
{
    let lane = [work.tiling,work.fragment][stage];
    let channel = TxChannel::work(2,stage as u8).unwrap();
    let first = lane.counter == 1;
    let prev = mmio.get(channel.read);
    let fw = |va| uat.resolve(ram,None,va).unwrap();
    let mut entry = [0;24];
    ram.read_bytes(fw(channel.ring+24*u64::from(prev)),&mut entry).unwrap();
    assert_eq!(quad(&entry,0),u64::from(lane.counter));
    let queue = quad(&entry,8);
    assert_eq!(queue,lane.queue);
    assert_eq!(word(&entry,0x10),stage as u32);
    let pointers = ram.read_u64(fw(queue)).unwrap();
    let ring = ram.read_u64(fw(queue+8)).unwrap();
    let head = ram.read_u32(fw(pointers+0x40)).unwrap();
    assert_eq!(word(&entry,0x14),head | (u32::from(lane.event)<<16) | (u32::from(first)<<24));
    let mut cursor = ram.read_u32(fw(pointers+0x30)).unwrap();
    let item = |cursor| ram.read_u64(fw(ring+8*u64::from(cursor))).unwrap();
    if first || stage == 1 {
        let mut prelude = [0;64];
        ram.read_bytes(fw(item(cursor)),&mut prelude).unwrap();
        if stage == 0 {
            assert_eq!(word(&prelude,0),6);
            assert_eq!(word(&prelude,0x1c),lane.stamp);
        } else {
            assert_eq!(word(&prelude,0),4);
            assert_eq!(quad(&prelude,4),work.tiling.firmware_stamp());
            assert_eq!(quad(&prelude,12),quad(&prelude,4));
            assert_eq!(ram.read_u32(fw(quad(&prelude,4))).unwrap(),word(&prelude,0x14));
            assert_eq!(word(&prelude,0x20),u32::from(work.tiling.event));
            assert_eq!(word(&prelude,0x24),lane.stamp);
            assert_eq!(word(&prelude,0x28),lane.uuid);
            assert_eq!(word(&prelude,0x30),0);
        }
        cursor += 1;
    }
    let page = [0x4000,0xc000][stage];
    for (i,dep) in [work.ta_deps,work.frag_deps][stage].iter().enumerate() {
        let Some(d) = dep else { continue };
        assert_eq!(item(cursor),work.va+page+0x40*(i as u64+1));
        let mut wait = [0;64];
        ram.read_bytes(fw(item(cursor)),&mut wait).unwrap();
        for (off,v) in [(0,4),(0x14,d.value),(0x20,d.event),(0x24,lane.stamp),(0x28,lane.uuid),(0x30,1)] {
            assert_eq!(word(&wait,off),v,"dependency word at {off:#x}");
        }
        assert_eq!((quad(&wait,4),quad(&wait,12)),(d.stamp_va,d.stamp_va));
        assert_eq!(ram.read_u32(fw(d.stamp_va)).unwrap(),d.value);
        cursor += 1;
    }
    assert_eq!(head,cursor+1);
    let mut cmd = [0;FRAGMENT_WORK_BYTES];
    let (len,seq_off,driver_off,finalize,stamp_addr,stamp_value) = if stage == 0 {
        (TA_WORK_BYTES,0x770,0x878,0x268,0x2b0,0x2b8)
    } else {
        (FRAGMENT_WORK_BYTES,0x14,0xbc0,0x288,0x294,0x29c)
    };
    ram.read_bytes(fw(item(cursor)),&mut cmd[..len]).unwrap();
    assert_eq!(word(&cmd,0),stage as u32);
    assert_eq!(quad(&cmd,if stage == 0 { 0x10 } else { 0x20 }),work.va+0x200);
    if stage == 0 {
        let vdm = CONTEXT_BASE+quad(&cmd,0x44+18*12);
        assert_eq!(vdm,pass.vdm);
        let packets: &[(u64,u32)] = if first { &[(0,6)] } else { &[(0,0),(8,2),(32,3),(48,6)] };
        for &(off,kind) in packets {
            let pa = uat.resolve(ram,Some(work.context),vdm+off).unwrap();
            assert_eq!(ram.read_u32(pa).unwrap()>>29,kind);
        }
    } else {
        assert_eq!(word(&cmd,0xba4),u32::from(first));
        assert_eq!(quad(&cmd,0xb94),work.sampler_heap);
        assert_eq!(word(&cmd,0xb9c),u32::from(!first));
    }
    let mut seq = [0;FRAGMENT_SEQUENCE_BYTES];
    let size = word(&cmd,seq_off+8) as usize;
    ram.read_bytes(fw(quad(&cmd,seq_off)),&mut seq[..size]).unwrap();
    assert_eq!(word(&seq,finalize),if stage == 0 { 6 } else { 8 });
    let stamp = word(&seq,stamp_value);
    assert_eq!(stamp,lane.stamp);
    let writes = [(fw(quad(&seq,stamp_addr)),stamp),(fw(quad(&cmd,driver_off)),stamp),
        (fw(pointers),head),(fw(pointers+0x30),head)];
    for (pa,v) in writes { ram.write_u32(pa,v).unwrap(); }
    mmio.set(channel.read,prev+1);
    mmio.set(channel.done,prev+1);
}

#[test]
fn events_cross_page_and_auxiliary_firmware_cursors_drain() {
    let mut mem = MockUatMemory::new(0x100_0000_0000);
    let ttbat = 0x103_0000_0000;
    mem.reserve_fixed_region(ttbat,0x8000);
    let mut uat = UatTableManager::from_boot_regions(ttbat,ttbat+0x4000).unwrap();
    uat.allocate_buffer(&mut mem,None,FW_BASE+0x3c000,0xc000,Flags::FW_SHARED_RW).unwrap();
    let first = 41u32;
    for (i,kind) in [0,1,4,6,7,13].into_iter().enumerate() {
        let mut bytes = [0; 0x48];
        crate::wire::put32(&mut bytes,0,kind);
        if kind == 7 { crate::wire::put32(&mut bytes,8,1); }
        uat.write_virtual(&mut mem,None,EVENT_RING+(u64::from(first)+i as u64)*0x48,&bytes).unwrap();
    }
    uat.write_virtual(&mut mem,None,EVENT_STATE,&first.to_le_bytes()).unwrap();
    uat.write_virtual(&mut mem,None,EVENT_STATE+0x20,&(first+6).to_le_bytes()).unwrap();
    let states = [0x3f3c0,0x3f400,0x3f200,0x3f230,0x3f260,0x3f290,0x3f2c0,0x3f2f0];
    for (i,off) in states.iter().enumerate() {
        uat.write_virtual(&mut mem,None,FW_BASE+off+0x20,&(2+i as u32).to_le_bytes()).unwrap();
    }
    let mut events = Vec::new();
    // A refused event is consumed: the next drain starts after it.
    assert_eq!(drain_rx(&mut mem,&uat,|e| {events.push(e); Err(FwError::GpuTimeout)}),Err(FwError::GpuTimeout));
    drain_rx(&mut mem,&uat,|e| {events.push(e); Ok(())}).unwrap();
    assert_eq!(events,[G16Event::Fault,G16Event::Completion,G16Event::Timeout,
        G16Event::Grow {context:0,slot:0,counter:0,subpipe:0,halt_count:0},
        G16Event::MemoryLimit {event:0,stamp:0},G16Event::OpeningAck]);
    for (i,off) in states.iter().enumerate() {
        assert_eq!(mem.read_u32(uat.resolve(&mem,None,FW_BASE+off).unwrap()).unwrap(),2+i as u32);
    }
}

fn verify_compute_bytes(page: &[u8], cdm: &ComputeFillPayload, work: &ComputeWork) {
    use crate::wire::{put32,put64};
    let w = WORK_BASE;
    let queue = work.lane.queue;
    let support = work.support;
    let stamp = queue + 0x5040;
    let mut expected = [0; COMPUTE_WORK_BYTES];
    let register_values = [0x71_0000_2000,0x71_0000_1a00,0x71_0000_3480,0x71_0000_3488,
        0x71_0000_3490,0x71_0000_3498,0x1_5402_4201,0x10c0_8ae0,0x1c,0,0,0,0,0,0,0,0,8,
        0xff0000,0x200_0040_0020,0x2_0000_0001,0x1_0000_0001,0x1_0000_0001,0x1_0000_0001];
    // Register identities are checked independently by the submit test.
    for (i,v) in register_values.into_iter().enumerate() {
        let off = 0x20+i*12;
        expected[off..off+4].copy_from_slice(&page[off..off+4]);
        put64(&mut expected,off+4,v);
    }
    for (off,v) in [(0,3),(0xc,1),(0x728,0x0120_0018),(0x768,0x300),(0x7c8,0x5402_4201),
        (0x7cc,1),(0x7e0,1),(0x810,0x100),(0x814,34),(0x81c,1),(0x820,1),(0x828,1),
        (0x874,0x21b00),(0x87c,0x11700)] { put32(&mut expected,off,v); }
    for (off,v) in [(4,1),(0x10,w+0x1400),(0x720,0x71_0000_0020),(0x760,w+0x1000),
        (0x798,0x71_0000_2000),(0x7a0,cdm.cdm_stream_va+u64::from(cdm.cdm_stream_size)-4),
        (0x7e8,0xffff_ffff),(0x800,w+0x4000),(0x808,stamp),(0x834,w+0x1700),(0x83c,w+0x1708),
        (0x86a,support)] { put64(&mut expected,off,v); }
    expected[0x872] = 1;
    expected[0x88b] = 1;
    assert_eq!(&page[..0x8c0],expected);

    let mut sequence = [0; COMPUTE_SEQUENCE_BYTES];
    for (off,v) in [(0,11),(0x2c,1),(0x30,1),(0x34,1),(0x50,1),(0x1b0,1),(0x1b8,34),
        (0x1bc,0x80000003),(0x200,1),(0x208,1),(0x20c,3),(0x250,1),(0x258,12),(0x26c,1),
        (0x27c,1),(0x28c,0x100),(0x2bc,0xfffffda8),(0x2d4,0x40000002)] { put32(&mut sequence,off,v); }
    for (off,v) in [(0x14,w+0x20),(0x1c,0xffff_fc20_c500_8000),(0x24,queue),(0x44,w+0x76c),
        (0x160,support),(0x178,0x50000),(0x188,0x30000),(0x190,0x3f400),(0x198,0x4e800),
        (0x1a0,0x4f000),(0x1a8,w+0x8ac),(0x1c0,w+0x82c),(0x1c8,w+0x834),(0x1d0,w+0x834),
        (0x1d8,queue),(0x1e0,w+0x4040),(0x1e8,w+0x89c),(0x1f0,w+0x7dc),
        (0x210,w+0x82c),(0x218,w+0x834),(0x220,w+0x83c),(0x228,queue),(0x230,w+0x4040),
        (0x238,w+0x89c),(0x240,w+0x7dc),(0x25c,0xffff_fc20_c500_8000),(0x264,queue),
        (0x270,w+0x76c),(0x284,stamp),(0x2b4,w+0x1160),(0x2c1,w+0x8ac),(0x2c9,w+0x88c)] {
        put64(&mut sequence,off,v);
    }
    assert_eq!(&page[0x1000..0x1300],sequence);
}

#[test]
fn init_graph_offsets_and_performance_ladders() {
    use crate::wire::{put16,put32,put64};
    let mut root = [0xff; 0xc8];
    InitDataHeader::default().encode(&mut root).unwrap();
    let mut expected = [0; 0xc8];
    for (off,v) in [(0,0x0c89_c357_8392_04b8),(8,FW_BASE+0x108000),(0x18,FW_BASE+0xc04f5a40),
        (0x20,FW_BASE+0xf8000),(0xa8,FW_BASE+0x3f180),(0xb0,FW_BASE+0x30000),
        (0xb8,FW_BASE+0x3eb00),(0xc0,FW_BASE+0xf3440)] { put64(&mut expected,off,v); }
    put32(&mut expected,0x2c,1);
    put32(&mut expected,0x30,0x030e_4000);
    for (off,shift,count,mask) in [(0x34,36,64,0x3f0_0000_0000),(0x54,25,2048,0xf_fe00_0000),
        (0x74,14,2048,0x1ff_c000)] {
        expected[off..off+4].copy_from_slice(&[8,14,14,shift]);
        put16(&mut expected,off+4,count);
        put16(&mut expected,off+6,0x4000);
        put64(&mut expected,off+8,1);
        put64(&mut expected,off+16,0x03ff_ffff_c000);
        put64(&mut expected,off+24,mask);
    }
    assert_eq!(root,expected);
    let im = image();
    let b = &im.bundle;
    assert_eq!(b.len(),0x24000);
    assert_eq!(im.region_c.len(),0x4000);
    assert_eq!(im.extra_0.len(),0x680);
    assert_eq!(quad(b,40),0xffff_fc21_8140_0000);
    assert_eq!(quad(b,0x648),0xffff_fc21_8020_0000);
    let mut cursor = 0xffff_fc21_8020_0000;
    for r in &im.mmio {
        let off = 0x640+r.slot*40;
        assert_eq!(quad(b,off+8),cursor+(quad(b,off)&0x3fff));
        assert_eq!(quad(b,off+24),r.relative);
        assert_eq!(word(b,off+0x20),2*u32::from(r.writable));
        cursor += (r.pages.len() as u64+1)*0x4000;
    }
    // SGX-relative MMIO slots store SGX byte offsets at +0x18, never boolean 1 (§3.3).
    assert_eq!(quad(b, 0x640 + 17*40 + 24), 0);
    assert_eq!(quad(b, 0x640 + 26*40 + 24), 0xd04000);
    assert_eq!(quad(b, 0x640 + 32*40 + 24), 0xd60000);
    assert_eq!(quad(b, 0x640 + 36*40 + 24), 0xe00000);
    assert_eq!(quad(b, 0x640 + 39*40 + 24), 0);
    assert_eq!(quad(b, 0x640 + 40*40 + 24), 0xe1c000);
    // HwData +0x2590 tail sets only 3 words per 16 B group (w in 1..4), leaving +0x25a0/+0x25b0 zero.
    assert_eq!(word(b, 0x2594), 1);
    assert_eq!(word(b, 0x259c), 1);
    assert_eq!(word(b, 0x25a0), 0);
    assert_eq!(word(b, 0x25a4), 1);
    assert_eq!(word(b, 0x25ac), 1);
    assert_eq!(word(b, 0x25b0), 0);
    // All 8 Bundle power/perf/thermal controller blocks populated & mirrored by Extra0 (§3.3).
    assert_eq!(word(b, 0x5d70), 40);
    assert_eq!(word(b, 0x5d74), 100);
    assert_eq!(word(b, 0x5d84), 10000);
    assert_eq!(word(b, 0x5df0), 16);
    assert_eq!(word(b, 0x5e1c), word(&im.extra_0, 0x130));
    assert_eq!(word(b, 0x5ea8), 85);
    assert_eq!(word(b, 0x5efc), 100);
    assert_eq!(word(b, 0x757c), 618);
    assert_eq!(word(b, 0x75f0), word(&im.extra_0, 0xcc));
    assert_eq!(word(b, 0x7644), word(&im.extra_0, 0xc8));
    assert_eq!(word(b, 0x7aea), word(&im.extra_0, 0xf0));
    assert_eq!(word(b, 0x7b3a), word(&im.extra_0, 0xf4));
    assert_eq!(word(b, 0x7d3c) / 4, word(&im.extra_0, 0x10));
    assert_eq!(word(b, 0x7d58), word(&im.extra_0, 0x14));
    assert_eq!(word(b, 0x7d68), word(&im.extra_0, 0x18));
    assert_eq!(word(b, 0x7ecc), 50);
    assert_eq!(word(b, 0x81d8), word(&im.extra_0, 0x604));
    assert_eq!(word(b, 0x81c8), word(&im.extra_0, 0x608));
    assert_eq!(word(b, 0x81e8), word(&im.extra_0, 0x610));
    assert_eq!(word(b, 0x81e4), word(&im.extra_0, 0x620));
    // Verify ThermalPolicy::g16_default produces exact centidegree turbo_target & avg_tc for 8 ms.
    let g16 = ThermalPolicy::g16_default(8, None);
    assert_eq!(g16.avg_tc, 31);
    assert_eq!(g16.turbo_target, 10_150);
    assert_eq!(g16.turbo_tc, 200);
    assert_eq!(ThermalPolicy::g16_default(8, Some(1)).turbo_target, 0);
    assert_eq!(ThermalPolicy::g16_default(8, Some(0)).turbo_target, 9_600);
    for (off,v) in [(0xe90,0x8132),(0xe94,1),(0xe98,1),(0xea0,1),(0xeb8,1),(0xec8,1),
        (0xed0,24000),(0xed8,4),(0xee0,1),(0xee4,1),(0xee8,1),(0xfc4,1),(0x1cd8,1),
        (0x2604,1),(0xfcc,338),(0x1ce0,618),(0x180c,618),(0x184c,0x3f828f5c),
        (0x18cc,35),(0x190c,60),(0x19cc,1),(0x1a0c,2),(0x1d5c,640),(0x215c,700),
        (0x5384,96000),(0x5388,96000),(0x5390,4),(0x53e0,4),(0x5394,0x3f800000),
        (0x53e4,0x3f800000),(0x53ac,1),(0x53b0,1),(0x53ec,1),(0x53f0,1),(0x53d0,100),
        (0x5410,100),(0x5444,0x3f828f5c),(0x5d38,625),(0x75e8,0x6958),(0x8ed8,0x6b79),
        (0xb6a0,0x67305452),(0xb708,0x67307430),(0xb70c,0x67307431),(0xb710,0x67304542),
        (0xb714,0x6730454c),(0xb754,7)] { assert_eq!(word(b,off),v,"bundle + {off:#x}"); }
    for n in 0..16 {
        assert_eq!(word(b,0x1048+4*n),640);
        assert_eq!(word(b,0x1448+4*n),700);
    }
    for pair in b[0x6f6f..0x736f].chunks_exact(2) { assert_eq!(pair,[0xff,0x7f]); }
    assert_eq!(quad(b,0x8ed0),FW_BASE+0xf34c0);
    assert_eq!(quad(b,0xb698),FW_BASE+0xc0500000);
    let m = &b[0x1da40..];
    let rings = [0x10240,0x16240,0x1c240,0xea40,0x14a40,0x1aa40,0xd240,0x13240,0x19240,0xba40,0x11a40,0x17a40,0x1df00];
    let banks = [0,4,8,1,5,9,2,6,10,3,7,11,12];
    for i in 0..13 {
        let off = 0x20+i*32;
        assert_eq!(quad(m,off),FW_BASE+0x28000+16*banks[i]);
        assert_eq!(quad(m,off+8),FW_BASE+0x28008+16*banks[i]);
        assert_eq!(quad(m,off+16),FW_BASE+0x20000+8*banks[i]);
        assert_eq!(quad(m,off+24),BUNDLE_ADDRESS+rings[i]);
    }
    assert_eq!(quad(m,0x469),BUNDLE_ADDRESS+0x5380);
    assert_eq!(word(m,0x4c0),0x16);
    for (off,v) in [(0x24,4096),(0x30,1),(0x78,1),(0x84,10000),(0x88,1000),(0x8c,1000),
        (0x98,1000),(0x7ec,1),(0x7f0,1),(0x998,32),(0x99c,8),(0x9a0,256),(0x9a4,1),
        (0x9bc,40),(0x9c8,64),(0x9cc,64),(0x9d0,2),(0xe28,3),(0xe2c,1)] {
        assert_eq!(word(&im.region_c,off),v);
    }
    for (off,v) in [(0x10,313),(0x14,0x3e800000),(0x18,0x3f800000),(0x1c,40),(0x20,1),
        (0xc8,11000),(0xcc,8000),(0xd8,0x40000000),(0xdc,0x3f000000),(0xf0,95),(0xf4,16),
        (0x108,0x40400000),(0x10c,0x3f800000),(0x110,625),(0x128,1),(0x12c,10000),
        (0x130,0x3f800000),(0x134,0x3f99999a),(0x604,0x3f800000),(0x608,0x3f800000),
        (0x60c,32),(0x610,100),(0x620,0)] { assert_eq!(word(&im.extra_0,off),v); }
}

#[test]
fn work_tails_precede_grouped_doorbells_and_a_full_lane_defers_the_batch() {
    let mut mem = MockUatMemory::new(0x100_0000_0000);
    let ttbat = 0x103_0000_0000;
    mem.reserve_fixed_region(ttbat,0x8000);
    let mut uat = UatTableManager::from_boot_regions(ttbat,ttbat+0x4000).unwrap();
    let base = 0xffff_fc23_0000_0000;
    allocate_queue(&mut mem,&mut uat,base,2,[1,2,3],true).unwrap();
    uat.allocate_buffer(&mut mem,None,BUNDLE_ADDRESS,BUNDLE_BYTES as u64,Flags::FW_PRIV_RW).unwrap();
    let mmio = MockAgxMmio::new();
    let compute = TxChannel::work(2,2).unwrap();
    mmio.set(compute.tail,64);
    let submissions = || core::array::from_fn(|stage| Some(LaneSubmission {
        queue:base+stage as u64*0xc000,tag:1,event:32+stage as u8,first_use:true,items:&[WORK_BASE],
    }));
    assert!(matches!(publish_work(&mut mem,&mmio,&uat,2,submissions()),Err(FwError::WorkStillPending)));
    assert!(mmio.writes().is_empty());
    for stage in 0..3 {
        let pa = uat.resolve(&mem,None,base+stage*0xc000+0x4040).unwrap();
        assert_eq!(mem.read_u32(pa).unwrap(),0);
    }
    mmio.set(compute.tail,0);
    let mut published = publish_work(&mut mem,&mmio,&uat,2,submissions()).unwrap();
    assert_eq!(mmio.writes(),[(0xd60030,1),(0xd60010,1),(0xd60050,1)]);
    let messages = core::cell::RefCell::new(Vec::new());
    let mut transport = Firmware {on_message:Box::new(|ep,msg| messages.borrow_mut().push((ep,msg))),
        inbox_slots:Some(0),power:Vec::new(),started:Vec::new(),waits:Vec::new()};
    let busy = Err(FwError::Memory(regs::AgxMemError::Busy));
    assert_eq!(published.kick(&mut transport),busy);
    assert!(messages.borrow().is_empty());
    // Let just the first bell through. Retrying while full must keep the
    // second pending without ringing the first again or republishing tails.
    transport.inbox_slots = Some(1);
    assert_eq!(published.kick(&mut transport),busy);
    assert_eq!(published.kick(&mut transport),busy);
    assert_eq!(&*messages.borrow(),&[(0x21,0x0083_0000_0000_0008)]);
    transport.inbox_slots = Some(1);
    published.kick(&mut transport).unwrap();
    published.kick(&mut transport).unwrap();
    assert_eq!(mmio.writes(),[(0xd60030,1),(0xd60010,1),(0xd60050,1)]);
    assert_eq!(&*messages.borrow(),&[(0x21,0x0083_0000_0000_0008),(0x21,0x0083_0000_0000_000a)]);
}
