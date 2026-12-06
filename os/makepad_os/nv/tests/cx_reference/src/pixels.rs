use super::*;
use makepad_draw::{DrawList, DrawPass, LiveId};
use makepad_os_nv::{
    eng3d::{Blend, Compare, Cull, Push3d, RasterState, Stage, StageCode, VertexStream},
    gfx_bin::block,
    pushbuf::PushBuf,
    surface::{Surface3d, SurfaceFormat},
    transport::SimNvTransport,
    NvConfig, NvDevice,
};

#[test]
fn draw_color_quad_pixels_are_premultiplied_colour() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    let mut compiled = None;
    stock_shaders(&mut cx, &[("DrawColor", "mod.draw.DrawColor{}")], |_, bytes| {
        compiled = Some(NvDrawBinary::decode(bytes).map_err(|e| e.to_string())?);
        Ok(())
    }).unwrap();
    let bin = compiled.unwrap();
    let pass = DrawPass::new(&mut cx);
    let list = DrawList::new(&mut cx);
    let bytes = |words: &[f32]| words.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>();
    let pass_data = bytes(cx.passes[pass.draw_pass_id()].pass_uniforms.as_slice());
    let list_data = bytes(cx.draw_lists[list.id()].draw_list_uniforms.as_slice());
    let call_bytes = bin.uniforms.iter().filter(|u| u.block == block::DRAW_CALL)
        .map(|u| u.src_offset as usize + u.words as usize * 4).max().unwrap_or(0);
    let call_data = vec![0; call_bytes];
    let mut blocks: [&[u8]; block::COUNT] = [&[]; block::COUNT];
    blocks[block::PASS as usize] = &pass_data;
    blocks[block::DRAW_LIST as usize] = &list_data;
    blocks[block::DRAW_CALL as usize] = &call_data;
    let bank = bin.pack_bank(&bin.bank_copies(), &blocks, &[], &[]).unwrap();

    let mut vertices = Vec::new();
    for xy in [[0.,0.], [1.,0.], [1.,1.], [0.,0.], [1.,1.], [0.,1.]] {
        vertices.extend(bin.pack_vertex(&[(bin.geometry[0].name, &xy)]).unwrap());
    }
    let instance = bin.pack_instance(&[
        (LiveId::from_str("rect_pos"), &[-0.5,-0.5]),
        (LiveId::from_str("rect_size"), &[1.,1.]),
        (LiveId::from_str("draw_clip"), &[-1.,-1.,1.,1.]),
        (LiveId::from_str("color"), &[1.,0.5,0.25,0.5]),
    ]).unwrap();
    let tx = SimNvTransport::default();
    let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
    dev.ensure_3d().unwrap();
    let dims = (8, 8);
    let target = dev.alloc_vram(Surface3d::color_bytes(dims.0, dims.1, SurfaceFormat::Rgba8), 4096).unwrap();
    let surface = Surface3d::color(target, dims.0, dims.1, SurfaceFormat::Rgba8).unwrap();
    let mut upload = |data: &[u8]| {
        let p = dev.alloc_vram(data.len() as u64, 4096).unwrap();
        dev.dma_h2d(p, data).unwrap();
        p
    };
    let streams = [
        VertexStream { ptr: upload(&vertices), stride: bin.geometry_stride(), len: vertices.len() as u64, per_instance: false },
        VertexStream { ptr: upload(&instance), stride: bin.instance_stride(), len: instance.len() as u64, per_instance: true },
    ];
    let bank_at = upload(&bank);
    let vs = StageCode { addr: upload(&bin.vertex.image()), reg_count: bin.vertex.reg_count.into() };
    let fs = StageCode { addr: upload(&bin.fragment.image()), reg_count: bin.fragment.reg_count.into() };
    let mut methods = PushBuf::new();
    let mut draw = Push3d::new(&mut methods);
    draw.init_state();
    draw.set_targets(&[&surface], None);
    draw.set_raster(&RasterState {
        viewport: [0., 0., 8., 8.], scissor: None, cull: Cull::None, depth_test: false,
        depth_write: false, depth_func: Compare::Always, blend: Some(Blend::PREMUL_OVER), color_mask: 15,
    });
    draw.clear(Some((0, [0.; 4])), None);
    draw.set_streams(&streams, &bin.vertex_attrs());
    draw.set_cbuf0(Stage::Vertex, bank_at, bank.len() as u32);
    draw.set_cbuf0(Stage::Fragment, bank_at, bank.len() as u32);
    draw.set_programs(&vs, &fs);
    draw.draw(0, 6, 0, 1);
    let done = dev.submit_3d(&methods).unwrap();
    dev.wait_fence(done, 5000).unwrap();
    let mut pixels = vec![0; surface.byte_len() as usize];
    dev.dma_d2h(&mut pixels, target).unwrap();
    for y in 0..8 {
        for x in 0..8 {
            let at = (surface.pitch as usize * y) + 4 * x;
            let inside = (2..6).contains(&x) && (2..6).contains(&y);
            let expected = if inside { [128,64,32,128] } else { [0;4] };
            assert_eq!(pixels[at..at + 4], expected, "pixel ({x}, {y})");
        }
    }
}
