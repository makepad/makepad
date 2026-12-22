//! Light-map/CSM depth passes: sun depth (static and skinned) and lamp depth.

use super::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    use mod.geom

    // Sun-view depth: all static geometry (mesh instances + the occluder
    // boxes packed into one world-space geometry) rasterized from a
    // region's fitted ortho sun camera. Double-sided on purpose — the kits
    // are double-sided and the CPU rays hit both faces.
    // Alpha coverage of a masked caster, the test its visible surface makes:
    // mask_ctl = (cutoff, factor, texture alpha, vertex alpha).
    mod.draw.ShadowAlpha = {
        mask_ctl: uniform(vec4(0.5, 1.0, 1.0, 0.0))
        tex: texture_2d(float)
        cut_alpha: fn(uv: vec2, alpha: float) {
            let texel = mix(1.0, self.tex.sample_repeat(uv).w, self.mask_ctl.z)
            if texel * self.mask_ctl.y * mix(1.0, alpha, self.mask_ctl.w) < self.mask_ctl.x {
                discard()
            }
        }
        cut_face: fn(v: vec3) {
            let vz = max(v.z, 0.0001)
            if abs(v.x / vz) > 0.999 || abs(v.y / vz) > 0.999 { discard() }
        }
    }

    mod.draw.ShadowCoverage = {
        ..mod.draw.ShadowAlpha
        v_mask: varying(vec3f)
        mask_cut: fn() { self.cut_alpha(self.v_mask.xy, self.v_mask.z) }
    }

    // Both the fixed and immediate paths use exactly the same projection
    // and depth window, including the colour depth on non-comparison maps.
    mod.draw.ShadowProjection = {
        light_view: fn(p: vec3, rx: vec4, ry: vec4, rz: vec4) -> vec3 {
            return vec3(dot(rx.xyz, p) + rx.w, dot(ry.xyz, p) + ry.w, dot(rz.xyz, p) + rz.w)
        }
        sun_tile: fn(v: vec3, tile: vec4, flip: vec4) -> vec4 {
            // A flipped test (1 - z01) keeps the surface nearest the ground
            // for the shadow-top plane. flip.yz selects the depth window.
            let zq = v.z + flip.x * (1.0 - 2.0 * v.z)
            return vec4(v.x * tile.x + tile.z, v.y * tile.y + tile.w, zq * (1.0 - flip.y) + flip.z, 1.0)
        }
        lamp_tile: fn(v: vec3, tile: vec4, span: vec4) -> vec4 {
            // span.zw selects this face's depth window, identity at zero.
            let z = (v.z - span.x) * span.y / max(span.y - span.x, 0.0001)
            return vec4(v.x * tile.x + v.z * tile.z, v.y * tile.y + v.z * tile.w,
                z * (1.0 - span.z) + span.w * v.z, v.z)
        }
        lamp_depth: fn(z: float, span: vec4) -> float {
            return (z - span.x) / max(span.y - span.x, 0.0001)
        }
    }

    // Only opaque casters safely confined to their tile use this program.
    // One projection per tile, one immutable transform per world placement.
    mod.draw.DrawLmRigidDepth = mod.std.set_type_default() do #(DrawLmRigidDepth::script_shader(vm)){
        ..mod.draw.ShadowProjection
        alpha_blend: false
        cull_mode: @None
        color_format: @Rf32
        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)
        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)
        geom: vertex_buffer(geom.GameMeshVertexAo, geom.GameMeshAoGeom)
        view_rx: uniform(vec4(1.0, 0.0, 0.0, 0.0))
        view_ry: uniform(vec4(0.0, 1.0, 0.0, 0.0))
        view_rz: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        view_tile: uniform(vec4(1.0, 1.0, 0.0, 0.0))
        depth_window: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        lamp_face: uniform(0.0)
        v_d: varying(float)
        rigid_view: fn() -> vec3 {
            let wp = self.transform * vec4(self.geom.px, self.geom.py, self.geom.pz, 1.0)
            return self.light_view(wp.xyz, self.view_rx, self.view_ry, self.view_rz)
        }
        rigid_tile: fn(v: vec3) -> vec4 {
            self.v_d = v.z
            if self.lamp_face > 0.5 { return self.lamp_tile(v, self.view_tile, self.depth_window) }
            return self.sun_tile(v, self.view_tile, self.depth_window)
        }
        rigid_depth: fn() -> vec4 {
            var d = self.v_d
            if self.lamp_face > 0.5 { d = self.lamp_depth(d, self.depth_window) }
            return vec4(d, 0.0, 0.0, 1.0)
        }
        vertex: fn() { self.vertex_pos = self.rigid_tile(self.rigid_view()) }
        fragment: fn() { self.fb0 = self.rigid_depth() }
    }

    mod.draw.DrawLmSunDepth = mod.std.set_type_default() do #(DrawLmSunDepth::script_shader(vm)){
        ..mod.draw.ShadowProjection
        alpha_blend: false
        cull_mode: @None
        color_format: @Rf32
        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)
        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)
        geom: vertex_buffer(geom.GameMeshVertexAo, geom.GameMeshAoGeom)
        v_d: varying(float)
        v_clip: varying(vec2f)

        // One choice per sun ray, stable through tile snaps. Wrapping
        // matches CSM_CELL_PERIOD in the CPU's world grid.
        shadow_lod: fn() {
            let fade = self.shadow_fade
            if fade.x != 0.0 {
                let p = floor(self.v_clip * fade.y + fade.zw)
                let cell = p - floor(p / 1024.0) * 1024.0
                let h = fract(52.9829189 * fract(dot(cell, vec2(0.06711056, 0.00583715))))
                if (fade.x > 0.0 && h < fade.x) || (fade.x < 0.0 && h >= -fade.x) {
                    discard()
                }
            }
        }

        vertex: fn() {
            self.vertex_pos = self.sun_clip()
        }

        sun_clip: fn() -> vec4f {
            var pos=vec3(self.geom.px,self.geom.py,self.geom.pz)
            if self.morph_ctl.w > 0.5 { pos=pos+self.morph_delta(self.geom.ao_uv,0.0) }
            // The host's per-element lookup, the table the picture's lanes read
            // (shaders/skinned.rs has its layout): a hidden element casts nothing, nor one the
            // host draws as a ghost over its picture (stride 4, texel 2 `a`), and a moved one
            // casts where it shows, on the frame it shows there.
            if self.elem_ctl.w > 0.5 {
                let ao = unpack4u8(self.geom.ao_uv)
                let lo = (ao.x + ao.y * 256.0) * 255.0
                let hi = (ao.z + ao.w * 256.0) * 255.0
                let stride = max(self.elem_ctl.z, 1.0)
                let base = floor(lo + modf(floor(hi + 0.5), 16.0) * 65536.0 + 0.5) * stride
                let f = self.elem_texel(base)
                if f.x < 0.5 || (stride > 3.5 && self.elem_texel(base + 2.0).w > 0.5) {
                    pos = vec3(0.0, 0.0, 0.0)
                } else {
                    if stride > 3.5 {
                        pos = vec3(dot(self.elem_texel(base + 1.0).xyz, pos), dot(self.elem_texel(base + 2.0).xyz, pos), dot(self.elem_texel(base + 3.0).xyz, pos))
                    }
                    pos = pos + f.yzw
                }
            }
            let wp = self.transform * vec4(pos, 1.0)
            let v = self.light_view(wp.xyz, self.sun_rx, self.sun_ry, self.sun_rz)
            self.v_d = v.z
            self.v_clip = v.xy
            return self.sun_tile(v, self.tile_a, self.flip_a)
        }

        pixel: fn() {
            self.shadow_lod()
            // Fragments past their own tile's edge belong to a NEIGHBOUR
            // cascade's tile — the hardware only clips at the strip's
            // border. No-op for full-target passes (nothing rasterizes
            // past ndc 1).
            if abs(self.v_clip.x) > 1.001 {
                discard()
            }
            if abs(self.v_clip.y) > 1.001 {
                discard()
            }
            return vec4(self.v_d, 0.0, 0.0, 1.0)
        }

        fragment: fn() {
            self.fb0 = self.pixel()
        }
        morph_map: texture_2d(float)
        // Per caster draw, as on the scene lanes (DrawSceneSkinned): the
        // morph source's (width, height, vertices, targets) and its target
        // weights, four per lane. On the instance stream the weights took
        // the record past WebGL2's 16 attributes and 255-byte stride.
        morph_ctl: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights0: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights1: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights2: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights3: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights4: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights5: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights6: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights7: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        elem_map: texture_2d(float)
        elem_texel: fn(i: float) -> vec4f {
            let ew = max(self.elem_ctl.x, 1.0)
            let eh = max(self.elem_ctl.y, 1.0)
            return self.elem_map.sample_nearest(vec2((modf(i, ew) + 0.5) / ew, (floor(i / ew) + 0.5) / eh), 0.0)
        }
        // The weight of morph target k (0..31): morph_weights0..7, four each.
        morph_weight: fn(k: float) -> float {
            let i = floor(k / 4.0)
            var w = self.morph_weights0
            if i > 0.5 { w = self.morph_weights1 }
            if i > 1.5 { w = self.morph_weights2 }
            if i > 2.5 { w = self.morph_weights3 }
            if i > 3.5 { w = self.morph_weights4 }
            if i > 4.5 { w = self.morph_weights5 }
            if i > 5.5 { w = self.morph_weights6 }
            if i > 6.5 { w = self.morph_weights7 }
            let c = k - i * 4.0
            if c < 0.5 { return w.x }
            if c < 1.5 { return w.y }
            if c < 2.5 { return w.z }
            return w.w
        }
        // The first morph_ctl.w targets' deltas, weighted, in target order
        // (one loop: the body is compiled once, not per target).
        morph_delta: fn(vertex:float,lane:float)->vec3f {
            var delta=vec3(0.0,0.0,0.0)
            var k=0.0
            while k < 31.5 && self.morph_ctl.w > k + 0.5 {
                let index=(k*self.morph_ctl.z+vertex)*2.0+lane
                let uv=vec2((modf(index,self.morph_ctl.x)+0.5)/self.morph_ctl.x,(floor(index/self.morph_ctl.x)+0.5)/self.morph_ctl.y)
                delta=delta+self.morph_map.sample_nearest(uv, 0.0).xyz*self.morph_weight(k)
                k=k+1.0
            }
            return delta
        }
    }

    // Sun-view depth, SKINNED variant: the same projection over a rig's
    // REST mesh (geom.GameMeshVertexSkin), position-blended in the vertex
    // stage against the frame's joint-palette texture — exactly
    // DrawSceneSkinnedGpu's skinning minus the normal work a depth map never
    // reads. The Realtime cascades rasterize characters with this, so
    // their shadows land in the maps like every other caster's.
    // skin_a.x = the instance's first palette texel (joint_base).
    // DrawLmSunDepth without the tile clip, for casters the CPU proved lie
    // wholly inside their tile: no discard, so hidden-surface removal stays.
    mod.draw.DrawLmSunDepthInside = mod.std.set_type_default() do #(DrawLmSunDepthInside::script_shader(vm)){
        ..mod.draw.DrawLmSunDepth
        pixel: fn() {
            return vec4(self.v_d, 0.0, 0.0, 1.0)
        }
    }

    mod.draw.DrawLmSunDepthSkinned = mod.std.set_type_default() do #(DrawLmSunDepthSkinned::script_shader(vm)){
        alpha_blend: false
        cull_mode: @None
        color_format: @Rf32
        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)
        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)
        geom: vertex_buffer(geom.GameMeshVertexSkin, geom.GameMeshSkinGeom)
        joint_tex: texture_2d(float)
        v_d: varying(float)
        v_clip: varying(vec2f)

        // Palette row fetch, verbatim from DrawSceneSkinnedGpu: nearest at
        // texel centres with explicit lod (vertex stage, RGBA32F).
        jrow: fn(t: float) -> vec4f {
            let dim = self.joint_tex.size()
            let y = floor(t / dim.x)
            let x = t - y * dim.x
            return self.joint_tex.sample_nearest(
                vec2((x + 0.5) / dim.x, (y + 0.5) / dim.y),
                0.0
            )
        }

        // Position-only 4-influence blend (DrawSceneSkinnedGpu's, normals
        // dropped). MUST stay in lockstep with the visible draw or the
        // baked shadow detaches from the body that casts it.
        skinned_pos: fn() -> vec3f {
            var rest = vec4(self.geom.px, self.geom.py, self.geom.pz, 1.0)
            if self.morph_ctl.w > 0.5 && self.geom.source_vertex >= 0.0 { rest=vec4(rest.xyz+self.morph_delta(self.geom.source_vertex,0.0),1.0) }
            let jj = unpack4u8(self.geom.joints)
            let jw = unpack4u8(self.geom.weights)
            var pos = vec3(0.0, 0.0, 0.0)
            if jw.x > 0.0 {
                let b = self.skin_a.x + floor(jj.x * 255.0 + 0.5) * 3.0
                pos = pos + vec3(
                    dot(self.jrow(b), rest),
                    dot(self.jrow(b + 1.0), rest),
                    dot(self.jrow(b + 2.0), rest)
                ) * jw.x
            }
            if jw.y > 0.0 {
                let b = self.skin_a.x + floor(jj.y * 255.0 + 0.5) * 3.0
                pos = pos + vec3(
                    dot(self.jrow(b), rest),
                    dot(self.jrow(b + 1.0), rest),
                    dot(self.jrow(b + 2.0), rest)
                ) * jw.y
            }
            if jw.z > 0.0 {
                let b = self.skin_a.x + floor(jj.z * 255.0 + 0.5) * 3.0
                pos = pos + vec3(
                    dot(self.jrow(b), rest),
                    dot(self.jrow(b + 1.0), rest),
                    dot(self.jrow(b + 2.0), rest)
                ) * jw.z
            }
            if jw.w > 0.0 {
                let b = self.skin_a.x + floor(jj.w * 255.0 + 0.5) * 3.0
                pos = pos + vec3(
                    dot(self.jrow(b), rest),
                    dot(self.jrow(b + 1.0), rest),
                    dot(self.jrow(b + 2.0), rest)
                ) * jw.w
            }
            return pos
        }

        vertex: fn() {
            self.vertex_pos = self.sun_clip()
        }

        sun_clip: fn() -> vec4f {
            let pos = self.skinned_pos()
            let wp = self.transform * vec4(pos.x, pos.y, pos.z, 1.0)
            let nx = dot(self.sun_rx.xyz, wp.xyz) + self.sun_rx.w
            let ny = dot(self.sun_ry.xyz, wp.xyz) + self.sun_ry.w
            let nz = dot(self.sun_rz.xyz, wp.xyz) + self.sun_rz.w
            self.v_d = nz
            self.v_clip = vec2(nx, ny)
            // Same flip, tile and depth-generation contracts as DrawLmSunDepth.
            let zq = nz + self.flip_a.x * (1.0 - 2.0 * nz)
            return vec4(
                nx * self.tile_a.x + self.tile_a.z,
                ny * self.tile_a.y + self.tile_a.w,
                zq * (1.0 - self.flip_a.y) + self.flip_a.z,
                1.0
            )
        }

        pixel: fn() {
            if abs(self.v_clip.x) > 1.001 {
                discard()
            }
            if abs(self.v_clip.y) > 1.001 {
                discard()
            }
            return vec4(self.v_d, 0.0, 0.0, 1.0)
        }

        fragment: fn() {
            self.fb0 = self.pixel()
        }
        morph_map: texture_2d(float)
        // Per caster draw, as on the scene lanes (DrawSceneSkinned): the
        // morph source's (width, height, vertices, targets) and its target
        // weights, four per lane. On the instance stream the weights took
        // the record past WebGL2's 16 attributes and 255-byte stride.
        morph_ctl: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights0: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights1: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights2: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights3: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights4: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights5: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights6: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights7: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // The weight of morph target k (0..31): morph_weights0..7, four each.
        morph_weight: fn(k: float) -> float {
            let i = floor(k / 4.0)
            var w = self.morph_weights0
            if i > 0.5 { w = self.morph_weights1 }
            if i > 1.5 { w = self.morph_weights2 }
            if i > 2.5 { w = self.morph_weights3 }
            if i > 3.5 { w = self.morph_weights4 }
            if i > 4.5 { w = self.morph_weights5 }
            if i > 5.5 { w = self.morph_weights6 }
            if i > 6.5 { w = self.morph_weights7 }
            let c = k - i * 4.0
            if c < 0.5 { return w.x }
            if c < 1.5 { return w.y }
            if c < 2.5 { return w.z }
            return w.w
        }
        // The first morph_ctl.w targets' deltas, weighted, in target order
        // (one loop: the body is compiled once, not per target).
        morph_delta: fn(vertex:float,lane:float)->vec3f {
            var delta=vec3(0.0,0.0,0.0)
            var k=0.0
            while k < 31.5 && self.morph_ctl.w > k + 0.5 {
                let index=(k*self.morph_ctl.z+vertex)*2.0+lane
                let uv=vec2((modf(index,self.morph_ctl.x)+0.5)/self.morph_ctl.x,(floor(index/self.morph_ctl.x)+0.5)/self.morph_ctl.y)
                delta=delta+self.morph_map.sample_nearest(uv, 0.0).xyz*self.morph_weight(k)
                k=k+1.0
            }
            return delta
        }
    }

    // Lamp-view depth: the same geometry seen from a lamp, six 90-degree
    // faces tiled 3x2 into one scratch. The face view is three row vec4s
    // like the sun camera; the tile mapping rides in clip space (linear in
    // clip components, so the hardware interpolates it correctly) and
    // fragments that rasterize past their tile's frustum are discarded.
    // Near plane = LIGHT_CLEARANCE: geometry hugging the bulb (the lamp
    // fixture itself) clips out of the map instead of eclipsing the light.
    // DrawLmSunDepth plus the layer's alpha: a leaf card casts leaves.
    mod.draw.DrawLmSunDepthCutout = mod.std.set_type_default() do #(DrawLmSunDepthCutout::script_shader(vm)){
        ..mod.draw.DrawLmSunDepth,
        ..mod.draw.SceneMsdfText,
        ..mod.draw.ShadowAlpha
        msdf_number: uniform(0.0)
        v_uv: varying(vec2f)
        v_alpha: varying(float)

        vertex: fn() {
            self.v_uv = unpack2f16(self.geom.uv)
            self.v_alpha = unpack4u8(self.geom.color).w
            self.vertex_pos = self.sun_clip()
        }

        pixel: fn() {
            self.shadow_lod()
            if abs(self.v_clip.x) > 1.001 || abs(self.v_clip.y) > 1.001 {
                discard()
            }
            if self.msdf_ctl.y > 0.0 {
                if self.msdf_texel(self.v_uv, vec3(0.0, 0.0, 0.0), self.msdf_number, step(0.000001, self.msdf_plate_cells.y)).w < 0.5 { discard() }
            } else {
                self.cut_alpha(self.v_uv, self.v_alpha)
            }
            return vec4(self.v_d, 0.0, 0.0, 1.0)
        }
    }

    // A far stand-in (impostor.rs) casting: its quad turned to face the
    // sun, cut by the coverage of the baked view nearest to the sun's
    // direction, so the shadow of a far tree is that tree's silhouette as
    // the sun sees it (the stand-in's quad itself lies in the model's XY
    // plane and would cast a square). The quad carries centre and radius
    // (positions = centre + corner x radius, uv = corner x radius). Depth
    // is the crown centre's: at the outer cascades' texel size the crown's
    // own depth range does not matter.
    mod.draw.ShadowCard = {
        card_view: fn(sun_rx: vec4, sun_ry: vec4, sun_rz: vec4) -> vec3 {
            let corner_r = unpack2f16(self.geom.uv)
            let r = max(abs(corner_r.x), 0.001)
            let corner = vec2(corner_r.x / r, corner_r.y / r)
            let center = vec3(self.geom.px - corner_r.x, self.geom.py - corner_r.y, self.geom.pz)
            let ax = (self.transform * vec4(1.0, 0.0, 0.0, 0.0)).xyz
            let ay = (self.transform * vec4(0.0, 1.0, 0.0, 0.0)).xyz
            let az = (self.transform * vec4(0.0, 0.0, 1.0, 0.0)).xyz
            let s = length(ax)
            let cw = (self.transform * vec4(center.x, center.y, center.z, 1.0)).xyz
            let rx = normalize(sun_rx.xyz)
            let ry = normalize(sun_ry.xyz)
            // Depth grows away from the sun: the view toward the sun is -rz.
            let ts = 0.0 - normalize(sun_rz.xyz)
            let vd = normalize(vec3(dot(ax, ts), dot(ay, ts), dot(az, ts)))
            let rl = normalize(vec3(dot(ax, rx), dot(ay, rx), dot(az, rx)))
            let ul = normalize(vec3(dot(ax, ry), dot(ay, ry), dot(az, ry)))
            let off = (rl * corner.x + ul * corner.y) * r
            // The nearest baked view (impostor.rs frame_dir / frame_basis).
            let hv = normalize(vec3(vd.x, max(vd.y, 0.0), vd.z))
            let hs = abs(hv.x) + abs(hv.y) + abs(hv.z)
            let g = floor(clamp((vec2(hv.x / hs + hv.z / hs, hv.x / hs - hv.z / hs) * 0.5 + vec2(0.5, 0.5)) * #(crate::impostor::GRID_LAST_F), vec2(0.0, 0.0), vec2(#(crate::impostor::GRID_LAST_F), #(crate::impostor::GRID_LAST_F))) + vec2(0.5, 0.5))
            let fuv = g * (2.0 / #(crate::impostor::GRID_LAST_F)) - vec2(1.0, 1.0)
            let fx = (fuv.x + fuv.y) * 0.5
            let fz = (fuv.x - fuv.y) * 0.5
            let f = normalize(vec3(fx, max(1.0 - abs(fx) - abs(fz), 0.0), fz))
            var right = vec3(1.0, 0.0, 0.0)
            if f.y < 0.999 { right = normalize(cross(vec3(0.0, 1.0, 0.0), f)) }
            let up = cross(f, right)
            let cuv = clamp(vec2(dot(off, right) / r * (0.5 * #(crate::impostor::FILL_F)) + 0.5, 0.5 - dot(off, up) / r * (0.5 * #(crate::impostor::FILL_F))), vec2(0.0, 0.0), vec2(1.0, 1.0))
            self.v_uv = (g + cuv) / #(crate::impostor::GRID_F)
            let wp = cw + (rx * corner.x + ry * corner.y) * (r * s)
            let nx = dot(sun_rx.xyz, wp) + sun_rx.w
            let ny = dot(sun_ry.xyz, wp) + sun_ry.w
            let nz = dot(sun_rz.xyz, cw) + sun_rz.w
            return vec3(nx, ny, nz)
        }
        card_pixel: fn() -> vec4 {
            if abs(self.v_clip.x) > 1.001 || abs(self.v_clip.y) > 1.001 {
                discard()
            }
            // Leaf texels (impostor.rs LEAF_ALPHA) cast like the core: the
            // filtered coverage keeps the crown's own gaps, while one atlas
            // texel spans decimetres of crown, so a per-texel dither would
            // print as hard blocks in the fine cascades at a low sun.
            if self.tex.sample(self.v_uv).w < 0.5 {
                discard()
            }
            return vec4(self.v_d, 0.0, 0.0, 1.0)
        }
    }

    mod.draw.DrawLmSunDepthImpostor = mod.std.set_type_default() do #(DrawLmSunDepthImpostor::script_shader(vm)){
        ..mod.draw.DrawLmSunDepthCutout,
        ..mod.draw.ShadowCard
        vertex: fn() {
            let v = self.card_view(self.sun_rx, self.sun_ry, self.sun_rz)
            self.v_d = v.z
            self.v_clip = v.xy
            self.vertex_pos = self.sun_tile(v, self.tile_a, self.flip_a)
        }
        pixel: fn() {
            self.shadow_lod()
            return self.card_pixel()
        }
    }

    // One static mask program for ordinary leaves, fences and directional
    // cards. The opaque depth draw above remains entirely free of discard.
    mod.draw.DrawLmRigidDepthCutout = mod.std.set_type_default() do #(DrawLmRigidDepthCutout::script_shader(vm)){
        ..mod.draw.DrawLmRigidDepth,
        ..mod.draw.ShadowAlpha,
        ..mod.draw.ShadowCard
        shadow_card: uniform(0.0)
        v_uv: varying(vec2f)
        v_clip: varying(vec2f)
        v_alpha: varying(float)
        vertex: fn() {
            var v = vec3(0.0, 0.0, 0.0)
            if self.shadow_card > 0.5 {
                v = self.card_view(self.view_rx, self.view_ry, self.view_rz)
                self.v_alpha = 1.0
            } else {
                v = self.rigid_view()
                self.v_uv = unpack2f16(self.geom.uv)
                self.v_alpha = unpack4u8(self.geom.color).w
            }
            self.v_clip = v.xy
            self.vertex_pos = self.rigid_tile(v)
        }
        fragment: fn() {
            if self.shadow_card > 0.5 {
                self.fb0 = self.card_pixel()
            } else {
                if self.lamp_face < 0.5 && (abs(self.v_clip.x) > 1.001 || abs(self.v_clip.y) > 1.001) { discard() }
                self.cut_alpha(self.v_uv, self.v_alpha)
                if self.lamp_face > 0.5 { self.cut_face(vec3(self.v_clip, self.v_d)) }
                self.fb0 = self.rigid_depth()
            }
        }
    }

    mod.draw.DrawLmLampDepth = mod.std.set_type_default() do #(DrawLmLampDepth::script_shader(vm)){
        ..mod.draw.ShadowProjection
        alpha_blend: false
        cull_mode: @None
        color_format: @Rf32
        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)
        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)
        geom: vertex_buffer(geom.GameMeshVertexAo, geom.GameMeshAoGeom)
        v_view: varying(vec3f)

        vertex: fn() {
            self.vertex_pos = self.lamp_clip()
        }

        lamp_clip: fn() -> vec4f {
            var pos=vec3(self.geom.px,self.geom.py,self.geom.pz)
            if self.morph_ctl.w > 0.5 { pos=pos+self.morph_delta(self.geom.ao_uv,0.0) }
            let wp = self.transform * vec4(pos, 1.0)
            let v = self.light_view(wp.xyz, self.face_rx, self.face_ry, self.face_rz)
            self.v_view = v
            return self.lamp_tile(v, self.tile_a, self.lamp_range)
        }

        pixel: fn() {
            let vz = max(self.v_view.z, 0.0001)
            let nx = self.v_view.x / vz
            let ny = self.v_view.y / vz
            if abs(nx) > 0.999 {
                discard()
            }
            if abs(ny) > 0.999 {
                discard()
            }
            let d01 = self.lamp_depth(self.v_view.z, self.lamp_range)
            return vec4(d01, 0.0, 0.0, 1.0)
        }

        fragment: fn() {
            self.fb0 = self.pixel()
        }
        morph_map: texture_2d(float)
        // Per caster draw, as on the scene lanes (DrawSceneSkinned): the
        // morph source's (width, height, vertices, targets) and its target
        // weights, four per lane. On the instance stream the weights took
        // the record past WebGL2's 16 attributes and 255-byte stride.
        morph_ctl: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights0: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights1: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights2: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights3: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights4: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights5: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights6: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights7: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // The weight of morph target k (0..31): morph_weights0..7, four each.
        morph_weight: fn(k: float) -> float {
            let i = floor(k / 4.0)
            var w = self.morph_weights0
            if i > 0.5 { w = self.morph_weights1 }
            if i > 1.5 { w = self.morph_weights2 }
            if i > 2.5 { w = self.morph_weights3 }
            if i > 3.5 { w = self.morph_weights4 }
            if i > 4.5 { w = self.morph_weights5 }
            if i > 5.5 { w = self.morph_weights6 }
            if i > 6.5 { w = self.morph_weights7 }
            let c = k - i * 4.0
            if c < 0.5 { return w.x }
            if c < 1.5 { return w.y }
            if c < 2.5 { return w.z }
            return w.w
        }
        // The first morph_ctl.w targets' deltas, weighted, in target order
        // (one loop: the body is compiled once, not per target).
        morph_delta: fn(vertex:float,lane:float)->vec3f {
            var delta=vec3(0.0,0.0,0.0)
            var k=0.0
            while k < 31.5 && self.morph_ctl.w > k + 0.5 {
                let index=(k*self.morph_ctl.z+vertex)*2.0+lane
                let uv=vec2((modf(index,self.morph_ctl.x)+0.5)/self.morph_ctl.x,(floor(index/self.morph_ctl.x)+0.5)/self.morph_ctl.y)
                delta=delta+self.morph_map.sample_nearest(uv, 0.0).xyz*self.morph_weight(k)
                k=k+1.0
            }
            return delta
        }
    }

    // A rig's masked part casting its cut-out.
    mod.draw.DrawLmSunDepthSkinnedCutout = mod.std.set_type_default() do #(DrawLmSunDepthSkinnedCutout::script_shader(vm)){
        ..mod.draw.DrawLmSunDepthSkinned,
        ..mod.draw.ShadowCoverage,
        vertex: fn() {
            self.v_mask = vec3(unpack2f16(self.geom.uv), unpack4u8(self.geom.color).w)
            self.vertex_pos = self.sun_clip()
        }
        pixel: fn() {
            self.mask_cut()
            if abs(self.v_clip.x) > 1.001 {
                discard()
            }
            if abs(self.v_clip.y) > 1.001 {
                discard()
            }
            return vec4(self.v_d, 0.0, 0.0, 1.0)
        }
    }

    // DrawLmLampDepth without the face clip, for backends that scissor each
    // draw to its face's tile (local_shadows.rs): nothing rasterizes past
    // the tile, so the pipeline needs no `discard` and keeps the GPU's
    // hidden-surface removal. A wall beside a lamp spans far past its face.
    mod.draw.DrawLmLampDepthInside = mod.std.set_type_default() do #(DrawLmLampDepthInside::script_shader(vm)){
        ..mod.draw.DrawLmLampDepth
        pixel: fn() {
            let d01 = self.lamp_depth(self.v_view.z, self.lamp_range)
            return vec4(d01, 0.0, 0.0, 1.0)
        }
    }

    // A masked caster: coverage and face clip, scissored or not.
    mod.draw.DrawLmLampDepthCutout = mod.std.set_type_default() do #(DrawLmLampDepthCutout::script_shader(vm)){
        ..mod.draw.DrawLmLampDepth,
        ..mod.draw.ShadowCoverage,
        vertex: fn() {
            self.v_mask = vec3(unpack2f16(self.geom.uv), unpack4u8(self.geom.color).w)
            self.vertex_pos = self.lamp_clip()
        }
        pixel: fn() {
            self.mask_cut()
            self.cut_face(self.v_view)
            let d01 = self.lamp_depth(self.v_view.z, self.lamp_range)
            return vec4(d01, 0.0, 0.0, 1.0)
        }
    }
}
