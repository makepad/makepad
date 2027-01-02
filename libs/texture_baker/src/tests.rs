use crate::*;
use makepad_draw::*;
use makepad_texture_recipe::{Blend, Cells, Channel, Node, Noise, Outputs, Program};

mod gpu;

/// Compiles every bake program for every backend; most are otherwise built
/// only where they are drawn.
#[test]
fn every_program_compiles_for_every_backend() {
    use makepad_draw::makepad_platform::makepad_script::{shader_backend::ShaderBackend, shader_compile::{compile_shader, ShaderCompileOptions}};
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.with_vm(|vm| {
        makepad_draw::makepad_platform::script::script_mod(vm);
        makepad_draw::script_mod(vm);
        crate::script_mod(vm);
        macro_rules! check {
            ($($name:ident)*) => {$(
                let program = vm.eval(script! { mod.draw.$name }).as_object().expect(stringify!($name));
                for (target, backend) in [("Metal", ShaderBackend::Metal), ("HLSL", ShaderBackend::Hlsl), ("SPIR-V", ShaderBackend::Glsl), ("WGSL", ShaderBackend::Wgsl), ("WebGL2", ShaderBackend::Glsl)] {
                    let mut opts = ShaderCompileOptions::new(backend, false, matches!(target, "SPIR-V" | "WGSL"), target == "WebGL2", false);
                    opts.xr = target == "SPIR-V";
                    let compiled = compile_shader(vm, program, &opts);
                    let view = compiled.view();
                    assert!(!view.has_errors, "{} {target}: {}", stringify!($name), view.error_report);
                    if target == "SPIR-V" {
                        let spirv = view.spirv.expect("SPIR-V output").view();
                        assert!(spirv.error.is_none(), "{} SPIR-V: {:?}", stringify!($name), spirv.error);
                        assert!(!spirv.stages.is_empty() && spirv.stages.iter().all(|s| !s.vertex.is_empty() && !s.fragment.is_empty()), "{} SPIR-V stages", stringify!($name));
                    } else if target == "WebGL2" {
                        assert!(!view.glsl_vertex.is_empty() && !view.glsl_fragment.is_empty(), "{} WebGL2 stages", stringify!($name));
                    } else {
                        assert!(!view.combined.is_empty(), "{} {target}: no program", stringify!($name));
                    }
                }
            )*};
        }
        check!(BakeRun BakeBlur BakeSurface BakeMips BakeTexels BakeLine BakeLineAstc BakeTwoLines BakeBc7 BakeAstc BakeBc5);
    });
}

fn recipe(nodes: Vec<Node>, height: usize, roughness: usize, alpha: Option<usize>, normal_strength: f32) -> Program {
    let base_color = nodes.len() - 1;
    Program { size: 0, seed: 1, nodes, outputs: Some(Outputs { base_color, height, roughness, alpha, normal_strength }), ageing: [0.0; 4] }
}
fn ramp(a: usize) -> Node { Node::Colorize { a, ramp: vec![(0.05, [0.22, 0.16, 0.12]), (0.4, [0.55, 0.42, 0.3]), (0.7, [0.66, 0.6, 0.5]), (1.0, [0.9, 0.86, 0.8])] } }
fn cells(kind: Cells, seed: u32, channel: Channel) -> Node { Node::Cells { kind, count: [4, 8], gap: 0.06, bevel: 0.4, jitter: 0.3, seed, channel } }
fn fbm(scale: u32, octaves: u32, seed: u32) -> Node { Node::Noise { kind: Noise::Fbm, scale, octaves, seed } }

/// Four materials that use every kind of node between them.
fn recipes(seed: u32) -> [(&'static str, Program); 4] {
    let blend = |a, b, mode, amount, mask| Node::Blend { a, b, mode, amount, mask };
    [
        ("masonry", recipe(vec![
            cells(Cells::Bricks, seed, Channel::Height), cells(Cells::Bricks, seed, Channel::Id), cells(Cells::Bricks, seed, Channel::Edge),
            fbm(6, 5, seed), Node::Noise { kind: Noise::Value, scale: 40, octaves: 1, seed: seed ^ 5 },
            blend(0, 3, Blend::Multiply, 0.4, None), Node::Blur { a: 5, radius: 0.004 }, blend(1, 3, Blend::Mix, 0.5, Some(2)),
            Node::Warp { a: 6, by: 3, amount: 0.02 }, Node::Levels { a: 4, lo: 0.1, hi: 0.9, gamma: 1.4 }, blend(7, 9, Blend::Overlay, 0.3, None), ramp(10),
            Node::Color([0.5, 0.49, 0.46]), Node::MixColor { a: 12, b: 11, mask: 0 },
        ], 8, 9, None, 3.0)),
        ("metal", recipe(vec![
            Node::Noise { kind: Noise::Perlin, scale: 12, octaves: 1, seed }, Node::Scratches { count: 60, length: 0.5, seed },
            Node::Drips { count: 24, length: 0.4, seed: seed ^ 9 }, Node::Threshold { a: 0, at: 0.55, soft: 0.3 }, blend(3, 1, Blend::Max, 0.7, None),
            Node::Invert(4), blend(5, 2, Blend::Min, 0.5, None), Node::Const(0.35), blend(7, 4, Blend::Add, 0.4, None), ramp(6),
        ], 5, 8, None, 1.0)),
        ("ground", recipe(vec![
            cells(Cells::Voronoi, seed, Channel::Height), Node::Cracks { scale: 6, width: 0.08, seed }, Node::Speckle { density: 0.6, size: 0.04, seed },
            fbm(5, 6, seed ^ 3), Node::Noise { kind: Noise::Worley, scale: 9, octaves: 1, seed }, blend(0, 3, Blend::Height, 0.3, None),
            Node::SlopeBlur { a: 5, by: 3, amount: 0.01 }, blend(6, 1, Blend::Mix, 0.3, Some(4)), blend(3, 2, Blend::Mix, 0.4, None), ramp(8),
        ], 7, 3, None, 4.0)),
        ("lattice", recipe(vec![
            cells(Cells::Hex, seed, Channel::Edge), Node::Gradient([0.4, 0.9]), cells(Cells::Planks, seed, Channel::Height),
            cells(Cells::Tiles, seed ^ 7, Channel::Id), blend(2, 1, Blend::Mix, 0.5, None), Node::Threshold { a: 0, at: 0.3, soft: 0.2 }, blend(3, 1, Blend::Mix, 0.4, None), ramp(6),
        ], 4, 1, Some(5), 1.0)),
    ]
}
