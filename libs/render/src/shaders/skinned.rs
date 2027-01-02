//! DrawSceneSkinned: the textured model lane (skinned characters and static props).

use super::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    use mod.geom
    use mod.shared.*

    // The vertex hook and its derived shadow caster share this deformation.
    // Root at Y=0, params = (height, sway, inflation, emissive pulse). None
    // of these helpers is reachable from a stock mesh or the wind lane.
    mod.draw.SceneOrganic = {
        organic_vertex: fn(p: vec3, n: vec3) -> vec3 {
            return self.organic_vertex_at(p, n, self.mat_vtime())
        }
        organic_vertex_at: fn(p: vec3, n: vec3, seconds: float) -> vec3 {
            let height = max(self.params.x, 0.0001)
            let y = clamp(p.y / height, 0.0, 1.0)
            // Both the position and the slope stay fixed at the root.
            let h = y * y * (3.0 - 2.0 * y)
            let dh = 6.0 * y * (1.0 - y) / height
            let sway = clamp(self.params.y, 0.0, 1.0)
            let pulse = clamp(self.params.z, 0.0, 1.0)
            let origin = (self.transform * vec4(0.0, 0.0, 0.0, 1.0)).xz
            let phase = dot(origin, vec2(0.83, 1.37))
            let a = seconds * 1.67 + phase - h * 2.2
            let b = seconds * 2.87 - phase - h * 4.1
            let c = seconds * 2.23 + phase - h * 3.2
            let slow = vec2(cos(a), sin(a))
            let fast = vec2(cos(b), sin(b))
            let arc = slow + fast * 0.32
            let bend = height * 0.085 * sway
            let angle = 0.38 * sway * h * fast.y
            let breath = 0.145 * pulse
            let radius = 1.0 + breath * h * sin(c)
            let axis = vec2(cos(angle), sin(angle))
            let cross_axis = vec2(0.0 - axis.y, axis.x)
            let radial = axis * p.x + cross_axis * p.z
            let moved = radial * radius + arc * (bend * h)

            // Inverse transpose of the varying 2D rotation, scale and
            // translation. The normal map then uses this smooth normal and
            // the deformed surface derivatives for its tangent frame.
            let dr = breath * (sin(c) - 3.2 * h * cos(c))
            let da = 0.38 * sway * (fast.y - 4.1 * h * fast.x)
            let darc = vec2(slow.y, 0.0 - slow.x) * 2.2 + vec2(fast.y, 0.0 - fast.x) * (4.1 * 0.32)
            let slope = (radial * dr + vec2(0.0 - radial.y, radial.x) * (radius * da)
                + (arc + darc * h) * bend) * dh
            let side = axis * n.x + cross_axis * n.z
            self.v_csm_n = normalize(vec3(side.x, radius * n.y - dot(side, slope), side.y))
            return vec3(moved.x, p.y, moved.y)
        }
    }

    // Shared by static/CPU-skinned models and the GPU skin lane. All text
    // state is per material; no fields are added to the instance stream.
    mod.draw.SceneMsdfText = {
        msdf_fill: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        msdf_border: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // Border thickness, encoded distance range (texels), texture size.
        msdf_ctl: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        msdf_plate_cells: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        msdf_ink_alpha: uniform(1.0)
        // y = one pixel of the view's output in scene pixels (clustered.rs).
        lod_ctl: uniform(vec2(0.0, 1.0))
        msdf_texel: fn(uv: vec2, ink_color: vec3, number: float, plate: float) -> vec4 {
            var top_uv = uv
            if plate > 0.5 { top_uv = vec2(uv.x, uv.y * 0.5) }
            // Derivatives before digit remapping: adjacent digits must
            // not select a coarse mip at the atlas discontinuity. Per output
            // pixel, so edges stay one wide where the resolve upscales.
            let dx = dFdx(top_uv) * self.lod_ctl.y
            let dy = dFdy(top_uv) * self.lod_ctl.y
            var ink_uv = top_uv
            var ink_dx = dx
            var ink_dy = dy
            if plate > 0.5 {
                let cells = self.msdf_plate_cells
                let cell = (top_uv.x - cells.x) / cells.y
                let n = max(0.0 - number - 1.0, 0.0)
                if cell >= 0.0 && cell < 3.0 && number < -0.5 {
                    let k = floor(cell)
                    let digit = floor(n / pow(10.0, 2.0 - k)) - floor(n / pow(10.0, 3.0 - k)) * 10.0
                    ink_uv = vec2(cells.z + cells.w * (digit + fract(cell)), 0.5 + top_uv.y)
                    ink_dx = vec2(dx.x * cells.w / cells.y, dx.y)
                    ink_dy = vec2(dy.x * cells.w / cells.y, dy.y)
                }
            }
            // Share the base texture's repeat sampler. Keep the glyph's
            // bilinear footprint inside the atlas at its outer edges.
            var tsz = self.msdf_ctl.zw
            if tsz.x < 1.0 { tsz = self.tex.size() }
            let lo = vec2(0.5, 0.5) / tsz
            let hi = vec2(1.0, 1.0) - lo
            let sample = self.tex.sample_grad_repeat(clamp(ink_uv, lo, hi), ink_dx, ink_dy)
            // Badge geometry always comes from the top, including under
            // remapped digits. It is independent of the RGB lettering.
            var badge = sample.w
            if plate > 0.5 { badge = self.tex.sample_grad_repeat(clamp(top_uv, lo, hi), dx, dy).w }
            let d = max(min(sample.x, sample.y), min(max(sample.x, sample.y), sample.z))
            let range = self.msdf_ctl.y
            let footprint = max(abs(ink_dx) + abs(ink_dy), vec2(0.000001, 0.000001))
            let screen_range = max(0.5 * dot(vec2(range, range) / tsz, vec2(1.0, 1.0) / footprint), 1.0)
            let sd = (d - 0.5) * range
            let w = max((abs(dFdx(sd)) + abs(dFdy(sd))) * self.lod_ctl.y, range / screen_range)
            let ink = clamp(sd / max(w, 0.00001) + 0.5, 0.0, 1.0) * self.msdf_ink_alpha
            let shape_sd = (badge - 0.5) * range
            let shape_w = max((abs(dFdx(shape_sd)) + abs(dFdy(shape_sd))) * self.lod_ctl.y, range / screen_range)
            let shape = clamp(shape_sd / max(shape_w, 0.00001) + 0.5, 0.0, 1.0)
            let inner = clamp((shape_sd - self.msdf_ctl.x) / max(shape_w, 0.00001) + 0.5, 0.0, 1.0)
            let ring = max(shape - inner, 0.0)
            let bg = mix(self.msdf_fill, self.msdf_border, ring * self.msdf_border.w)
            let rgb = mix(bg.xyz, ink_color, ink)
            // base_texel's callers consume encoded colour, and apply
            // their existing scene transfer and MASK coverage once.
            return vec4(linear_to_srgb(rgb), max(max(shape * self.msdf_fill.w, ring * self.msdf_border.w), ink))
        }
    }

    // Skinned character mesh: PbrVertex stream (CPU-skinned per frame, uv in
    // ny_nz_uv.zw), textured, lit and fogged like the terrain.
    mod.draw.DrawSceneSkinned = mod.std.set_type_default() do #(DrawSceneSkinned::script_shader(vm)){
        ..mod.draw.SceneFurSurface,
        ..mod.draw.SceneMsdfText,
        ..mod.draw.SceneColorAdjust,
        ..mod.draw.SceneWind,
        ..mod.draw.SceneWeathering,
        placement: fn() -> vec4 { return vec4(self.v_fur_normal.x, self.v_fur_normal.y, self.v_fur_normal.z, self.v_ao_uv.x) }
        alpha_blend: false
        // Imported model layers may be deliberate sheets (roof soffits,
        // glazing, CAD faces). The shadow depth path is already two-sided;
        // the receiver path must show and light the same geometry.
        cull_mode: @None
        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)
        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)
        geom: vertex_buffer(geom.GameMeshVertexAo, geom.GameMeshAoGeom)
        tex: texture_2d(float)
        // Baked occlusion for this pack, sampled per FRAGMENT. Per vertex it
        // would carry exactly as much information as a vertex bake, which is
        // the thing the atlas exists to escape.
        ao_map: texture_2d(float)
        // The scene's baked-light atlas (lightmap.rs): A = sun-visibility
        // SDF, RGB = lamp light / lightmap::LM_LAMP_CEIL. Every static draw
        // binds it (a 1x1 "fully lit" stand-in before the first bake
        // delivers).
        light_map: texture_2d(float)
        // The ground field's shadow-top plane (R8, same uv as the ground
        // region): the ABSOLUTE height each shadowed texel's sun ray was
        // blocked at, decoded via lm_top_decode. Dynamics compare their
        // vertex height against it so a crate lifted above a fence rail's
        // shadow comes out of it (see DrawSceneCube).
        top_map: texture_2d(float)
        v_ao_uv: varying(vec2f)
        v_lm_uv: varying(vec2f)
        v_ambient: varying(vec3f)
        v_direct: varying(vec3f)
        v_uv: varying(vec2f)
        v_tint: varying(vec4f)
        world: varying(vec4f)
        v_fog: varying(float)
        // Per-frame dynamic lights, up to 8, summed in the VERTEX stage
        // (props carry enough vertices for that to read smoothly). Slot
        // layout from renderer.rs write_light_uniforms: TRANSIENT lights
        // (firework flashes, host lights) occupy slots [0, dl_split);
        // baked street lamps fill the rest. Statics (dl_apply = 0) sum only
        // the transient prefix — their lamp light is already in the baked
        // atlas and adding it again would double-light every facade —
        // while dynamic instances (dl_apply = 1) sum everything.
        dl_split: uniform(0.0)
        // ---- per-frame and per-draw-item values, off the vertex stream ----
        // These were `#[live]` instance fields until the D3D11 vertex stage
        // ran out of room: `vs_5_0` takes 32 inputs, two of them the system
        // values, so the whole shader failed to compile and no model drew on
        // Windows. Each value below is CONSTANT for one draw item -- the sun,
        // the fog and the debug switches for a whole frame, the fur recipe,
        // the morph source and the detail overlay for one layer whose
        // geometry and textures are bound in the same breath -- so a uniform
        // says exactly what they are. A uniform difference opens a new draw
        // item, which is why anything that varies per instance stayed on the
        // stream. The defaults are the old instance defaults.
        depth_clip: uniform(1.0)
        // 1.0 flips back-facing vertex normals toward the camera (the two-sided
        // diffuse convention for open sheets/soffits). Single-sided PBR meshes
        // set 0.0 alongside `CullMode::Back` so smooth silhouettes never invert.
        double_sided: uniform(1.0)
        // 1.0 = show the baked light alone (`HostSettings::lm_debug`).
        lm_debug: uniform(0.0)
        // 1.0 = show baked AO alone, contrast-stretched (the host's AO
        // debug setting).
        ao_debug: uniform(0.0)
        // 1.0 when this pack has a baked AO atlas bound. Follows the pack and
        // the LOD, which are what pick the geometry, so it cannot differ
        // between two instances of one draw item.
        ao_enabled: uniform(0.0)
        // Declared with the scalars, not after `fog_color`: a scalar straight
        // after a vec3 takes its fourth lane in std140, a layout Metal has
        // no form for, and ANGLE on Metal converts such a block at every draw.
        fog_density: uniform(0.0)
        // Detail overlay UV scale. Zero disables the overlay.
        detail_st: uniform(vec2(0.0, 0.0))
        light_dir: uniform(vec3(0.35, 0.8, 0.45))
        fog_color: uniform(vec3(0.75, 0.87, 0.96))
        // Sun terms, written every frame from one [`crate::sun::SunLight`].
        sun_color: uniform(vec3(0.72, 0.72, 0.72))
        sun_sky: uniform(vec3(0.28, 0.28, 0.28))
        sun_ground: uniform(vec3(0.28, 0.28, 0.28))
        // Fur recipe for this LAYER (length, density, cell scale, seed). The
        // shell FRACTION is per instance and stays on the stream as
        // `fur_layer`, since one submit walks a layer's shells.
        fur: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // Morph source dimensions for this model LOD (width, height, vertex
        // count, target count): it selects the same `morph_map` texture the
        // draw item binds. The weights of targets 0..31, four per lane: a
        // copy whose weights differ opens its own draw item (DrawSceneSkinned
        // explains why they left the stream). Wind and the grass field ride
        // the same lanes.
        morph_ctl: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights0: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights1: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights2: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights3: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights4: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights5: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights6: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        morph_weights7: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        dl_pos0: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        dl_col0: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        dl_pos1: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        dl_col1: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        dl_pos2: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        dl_col2: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        dl_pos3: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        dl_col3: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        dl_pos4: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        dl_col4: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        dl_pos5: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        dl_col5: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        dl_pos6: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        dl_col6: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        dl_pos7: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        dl_col7: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        v_dl: varying(vec3f)
        // The GROUND region of the light atlas, for DYNAMIC instances only
        // (dl_apply gates it): a driven car crossing a house's shadow
        // darkens. A channel only — statics gate their sun through their
        // own chart region, and nobody reads the ground RGB here (lamps for
        // dynamics arrive analytically through dl_*).
        lm_ground_rect: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        lm_ground_world: uniform(vec4(0.0, 0.0, 1.0, 1.0))
        // Decode for top_map: x = base world height, y = range; absolute
        // blocked height = x + byte * y.
        lm_top_decode: uniform(vec4(0.0, 8.0, 0.0, 0.0))
        // The atlas's encoding: x = 1 when it holds the settled sky + bounce
        // halves (lightmap::LM_SETTLED_CEIL) instead of lamps + sun SDF;
        // y = the sqrt-encode ceiling; z, w = gains on the sky + lamps half
        // and on the bounce half (the sky's brightness against the bake's).
        lm_settled: uniform(vec4(0.0, 4.0, 1.0, 1.0))
        // xy = ground-region uv, z = in-field gate, w = TRUE world height
        // of the vertex (for the shadow-top comparison).
        v_lmg: varying(vec4f)
        // Realtime cascades (see DrawSceneCube's block — same contract, same
        // uniforms, one receive path for every family). v_csm = (true world
        // position, N.L) for the pixel-stage compare.
        csm_map: texture_depth(float)
        // Q3 / Unreal detail overlay. Last texture so CSM stays slot 4.
        detail_map: texture_2d(float)
        // `detail_st` (the overlay's uv scale) and `prelit` (1 = COLOR_0 is a
        // baked lightmap, so the analytic sun must not multiply it again) are
        // the Rust struct's own #[live] instance fields — `script_shader`
        // already declares them. Re-declaring them here as `instance(...)`
        // applies a shader-descriptor OBJECT to a typed field, which fails
        // the apply: it is what logged the two `type mismatch for property`
        // errors every app on this shader printed at boot.
        // ---- per-element lookup (CAD hosts) — slot 6, OFF by default ----
        // A viewer that hides, isolates or explodes PARTS of one merged
        // static model, every frame, without ever re-uploading its
        // geometry. `elem_ctl.w == 0` (the default, and what every game
        // path leaves it at) skips the whole block, so a model that does
        // not opt in renders byte-identically to before this lane.
        //
        // When it is ON, the `ao_uv` lane is NOT an atlas coordinate but a
        // 32-bit element index (unorm16x2, lo in xy / hi in zw), and
        // `elem_map` holds `elem_ctl.z` RGBA texels per element (1 when 0):
        //   texel 0: r = visible (< 0.5 collapses the vertex to the model
        //       origin, so the whole triangle is zero-area and rasterises
        //       nothing); gba = a model-space offset added to the vertex
        //   texels 1..3 (stride 4 only): the rows of a model-space rotation
        //       applied before the offset (rigid moves: a live mechanism),
        //       and to the normal; texel 2 `a` over 0.5: casts no shadow
        // `elem_ctl` = (map width, map height, texels per element, enable).
        // The host writes both with `DrawVars::set_texture(6, ..)` /
        // `set_uniform(id!(elem_ctl), ..)` on its own draw struct.
        elem_map: texture_2d(float)
        elem_ctl: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // ---- host clip plane (CAD hosts) — OFF by default ----
        // A world half-space the host keeps (`Renderer::set_clip_plane`):
        // a fragment where dot(xyz, p) + w < 0 is cut away. The zero plane
        // (the default) keeps everything.
        host_clip: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // A box the model lanes keep (`Renderer::set_host_box`): a fragment past 1 on any of its
        // three rows, abs(dot(row, (p, 1))), is cut. All zero: nothing reads past 1. An element
        // whose lookup says so (stride 4, texel 3 `a` below zero) stays whole: what stands around
        // the box, not in it.
        host_box0: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        host_box1: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        host_box2: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // ---- screen-space AO (ssao.rs) — slot 7, OFF by default ----
        // A host that runs `SsaoPass` hands its blurred output to
        // `Renderer::set_ssao`, which binds it here for BOTH model lanes,
        // read through SceneScreenAo (brdf.rs). The ambient visibility
        // multiplies the AMBIENT fill only, so a sunlit facade keeps its
        // brightness while its creases darken; the sun takes only the pack's
        // contact shadow (`ssao_ctl.y`). `ssao_ctl.x` is the strength; 0
        // (the default) skips the sample, so a scene that does not opt in
        // shades exactly as before.
        ssao_map: texture_2d(float)
        ssao_ctl: uniform(vec4(0.0, 0.0, 0.0, 0.0)),
        ..mod.draw.SceneScreenAo,
        ..mod.draw.SceneBrdf,
        // ---- follow-camera occluder fade (occluder_fade.rs), OFF by default ----
        // occ_eye = the TRUE world eye; occ_focus = the filmed body's chest,
        // w = the clear length before it (0 = off, every other host).
        // occ_eye.w > 0: swaying foliage within that many metres of the
        // followed body (occ_focus.xyz, about 1 m over its feet) bends away
        // (occluder_fade.rs set_foliage_push); the uniform block is full,
        // so the push rides these two.
        // Pixels near the eye→focus line, or right at the lens, draw
        // screen-door dithered so nothing hides the player.
        occ_eye: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        occ_focus: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // The fragment's own clip position, for the screen-space AO lookup.
        v_spos: varying(vec4f)
        // Which SPACE this lane shades in. 0 (the default) is the game's:
        // sRGB texels times a display-referred sun rig, written raw. 1 is the
        // scene-referred lane — see `to_scene` / `to_display`.
        display: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        v_csm: varying(vec4f)
        v_csm_n: varying(vec3f),
        // The model's far stand-in (impostor.rs): xyz its centre in model
        // space, w the share of rays cast by its stand-in (draw_models.rs).
        // v_csm_own is
        // how far that centre lies past this point along the sun's depth
        // axis, in world units (every cascade shares the axis; one float, so
        // the varyings keep their room).
        csm_own: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        v_csm_own: varying(float),

        ..mod.draw.SunCascades,

        // The stand-in casts at its centre's depth (lm_depth.rs
        // DrawLmSunDepthImpostor), in every cascade: this
        // layer compares no deeper than two texels before it there.
        csm_own_limit: fn(ci: float) -> vec2 {
            if self.csm_own.w <= 0.0 { return vec2(2.0, 0.0) }
            let limit = self.csm_proj(ci, self.v_csm.xyz).z + (self.v_csm_own - 2.0 * self.csm_pick(self.csm_texel, ci)) * self.csm_pick(self.csm_zw, ci)
            return vec2(limit, self.csm_own.w)
        }

        // One dynamic light at world point `wp`, world normal `n`.
        // Attenuation (1 - d/r)^2; the spot factor mirrors lightmap.rs's
        // lamp pass (SPILL = 0.35, squared, mixed by lc.w) with the
        // emission axis fixed straight DOWN — the street-lamp convention.
        ..mod.draw.ClusteredLighting,
        // A spread adds only the keys the object lacks, so the screen cache's
        // reader (gi_ambient_at, gi_screen_hit) goes before the sampling
        // stubs it replaces.
        ..mod.draw.FastGiScreen,
        ..mod.draw.FastGiSampling,
        ..mod.draw.SceneOutputDither,
        // ---- material paint, OFF by default ----
        // A CAD host's paint atlas sits in the element lookup's texture, after its table: an
        // element's texel 1 `.w` is its volume's header texel as the atlas stores texel numbers
        // (`PaintLookup::paint_number`; 0: unpainted). The vertex
        // stage keeps the position before the element move and the element index, so paint stays
        // on a part while it is dragged. Off with the lookup (every game path).
        v_paint: varying(vec4f),
        ..mod.draw.PaintLookup,

        // Texel i, its row and column whole numbers to the end (an f32 index stops holding every
        // texel past 2^24).
        paint_texel: fn(i: u32) -> vec4 {
            let ew = u32(max(self.elem_ctl.x, 1.0))
            let eh = max(self.elem_ctl.y, 1.0)
            return self.elem_map.sample_nearest(vec2((f32(i % ew) + 0.5) / f32(ew), (f32(i / ew) + 0.5) / eh))
        }

        // Texel k of the element's entry in the table. `element` comes through a varying
        // (`v_paint.w`): interpolation can bring a whole number in a hair below itself, and u32()
        // truncates, so it is rounded to the element it stands for.
        paint_elem_at: fn(element: float, k: u32) -> vec4 {
            return self.paint_texel(u32(element + 0.5) * u32(self.elem_ctl.z) + k)
        }
        paint_elem: fn(k: u32) -> vec4 {
            return self.paint_elem_at(self.v_paint.w, k)
        }

        // The element's paint header, as the atlas stores texel numbers; -1 for none.
        paint_header: fn() -> f32 {
            if self.elem_ctl.w < 0.5 || self.elem_ctl.z < 3.5 || self.v_paint.w < 0.0 { return 0.0 - 1.0 }
            let h = self.paint_elem(1u).w
            if h <= 0.0 { return 0.0 - 1.0 }
            return h
        }

        // `albedo` with the element's paint at this fragment, edges a pixel wide; in w its light
        // floor (`PaintLookup::paint_shade`: see `paint_floor`).
        paint_mix: fn(albedo: vec3) -> vec4 {
            let dx = dFdx(self.v_paint.xyz)
            let dy = dFdy(self.v_paint.xyz)
            let dw = (length(dx) + length(dy)) * self.lod_ctl.y
            let hdr = self.paint_header()
            if hdr < 0.0 { return vec4(albedo, 0.0) }
            let h = self.paint_number(hdr)
            let s = length(self.paint_texel(h + 3u).xyz)
            return self.paint_shade(hdr, self.paint_frame(h, self.v_paint.xyz), self.paint_turn(h + 3u, cross(dx, dy)), dw * s, albedo)
        }

        // The least light a floored paint shows at, scene-referred: `share` of its colour as the
        // exposure shows it, whatever the exposure (as a prelit map keeps its brightness).
        paint_floor: fn(albedo: vec3, share: f32) -> vec3 {
            return albedo * (share * self.lin_ctl.z)
        }

        dl_term: fn(wp: vec3, n: vec3, lp: vec4, lc: vec4) -> vec3 {
            if lp.w <= 0.0 {
                return vec3(0.0, 0.0, 0.0)
            }
            let l = lp.xyz - wp
            let d = max(length(l), 0.0001)
            if d >= lp.w {
                return vec3(0.0, 0.0, 0.0)
            }
            let att = 1.0 - d / lp.w
            let ndl = max(dot(n, l * (1.0 / d)), 0.0)
            let cone = clamp((l.y * (1.0 / d) + 0.35) / 1.35, 0.0, 1.0)
            let s = ndl * att * att * (cone * cone * lc.w + (1.0 - lc.w))
            return lc.xyz * s
        }

        // The 8-slot sum with the per-instance static gate: slot i counts
        // when the instance is dynamic (dl_apply = 1) OR i < dl_split.
        dl_sum_gated: fn(wp: vec3, n: vec3) -> vec3 {
            if self.cluster_on > 0.5 { return vec3(0.0, 0.0, 0.0) }
            var dl = vec3(0.0, 0.0, 0.0)
            let g = self.dl_apply
            // The eight slots in one loop: one dl_term call site (a D3D
            // compile inlines every site).
            var k = 0.0
            while k < 7.5 {
                var lp = self.dl_pos0
                var lc = self.dl_col0
                if k > 0.5 {
                    lp = self.dl_pos1
                    lc = self.dl_col1
                }
                if k > 1.5 {
                    lp = self.dl_pos2
                    lc = self.dl_col2
                }
                if k > 2.5 {
                    lp = self.dl_pos3
                    lc = self.dl_col3
                }
                if k > 3.5 {
                    lp = self.dl_pos4
                    lc = self.dl_col4
                }
                if k > 4.5 {
                    lp = self.dl_pos5
                    lc = self.dl_col5
                }
                if k > 5.5 {
                    lp = self.dl_pos6
                    lc = self.dl_col6
                }
                if k > 6.5 {
                    lp = self.dl_pos7
                    lc = self.dl_col7
                }
                dl = dl + self.dl_term(wp, n, lp, lc)
                    * clamp(g + step(k + 0.5, self.dl_split), 0.0, 1.0)
                k = k + 1.0
            }
            return dl
        }

        model_cascade_at: fn(light_p_ndl: vec4, geo_n: vec3) -> float {
            return self.csm_vis(light_p_ndl.xyz, geo_n, light_p_ndl.w)
        }

        // RGB is baked lamp light, A is sun visibility. A chart lives on
        // the instance, so copies in the same draw can use different sun sources.
        model_lightmap_at: fn(light_p_ndl: vec4, geo_n: vec3, lm_uv: vec2, ground: vec4) -> vec4 {
            let has_lm = step(0.000001, self.lm_rect.z)
            let csm_on = self.csm_p.x >= 0.5
            let settled = self.csm_p.x >= 1.5
            // A settled atlas holds no sun: the cascades (or full sun) serve it.
            let lm_set = self.lm_settled.x > 0.5
            var lm = vec4(0.0, 0.0, 0.0, 0.0)
            if has_lm > 0.5 && !lm_set && (!csm_on || self.cluster_on < 0.5 || settled) {
                lm = self.light_map.sample(lm_uv)
            }
            var sun = mix(1.0, smoothstep(0.2, 0.8, lm.w), has_lm)
            if lm_set && !csm_on {
                sun = 1.0
            }
            if csm_on && (!settled || has_lm < 0.5 || lm_set) {
                sun = self.model_cascade_at(light_p_ndl, geo_n)
            } else if !csm_on && ground.z > 0.0 && !lm_set {
                // With cascades off, a dynamic copy reads the ground shadow
                // only below its blocker. Charted statics have v_lmg.z = 0.
                let lmg = self.light_map.sample(ground.xy)
                let top_g = self.lm_top_decode.x
                    + self.top_map.sample(ground.xy).x * self.lm_top_decode.y
                let occ_g = 1.0 - smoothstep(top_g - 0.15, top_g + 0.15, ground.w)
                sun = sun * mix(1.0, smoothstep(0.2, 0.8, lmg.w), ground.z * occ_g)
            }
            // 0.9 = lightmap::LM_LAMP_CEIL, the atlas RGB decode.
            return vec4(lm.xyz * (0.9 * has_lm) * (1.0 - self.cluster_on), sun)
        }

        model_lightmap: fn() -> vec4 {
            return self.model_lightmap_at(self.v_csm, self.v_csm_n, self.v_lm_uv, self.v_lmg)
        }

        // The settled atlas's indirect light at this fragment (rgb, in the
        // ambient's units) and w = 1 where it replaces the receiver's own
        // ambient (a charted receiver of a settled atlas), else zero. The
        // chart's top half holds sqrt(sky + lamps) with a U gradient in A, the
        // bottom half sqrt(bounce) with a V gradient. The tilt reads the
        // shading normal's deviation from `geo_n` in the chart's tangent
        // basis, rebuilt from the screen derivatives of the lightmap uv.
        model_lightmap_settled: fn(wp: vec3, geo_n: vec3, n: vec3, lm_uv: vec2) -> vec4 {
            let has_lm = step(0.000001, self.lm_rect.z)
            if self.lm_settled.x < 0.5 || has_lm < 0.5 {
                return vec4(0.0, 0.0, 0.0, 0.0)
            }
            let texel = 0.5 / self.light_map.size().y
            let v0 = self.lm_rect.y
            let hv = self.lm_rect.w * 0.5
            let cv = (lm_uv.y - v0) / max(self.lm_rect.w, 0.000001)
            let top_v = clamp(v0 + hv * cv, v0 + texel, v0 + hv - texel)
            let bot_v = clamp(v0 + hv + hv * cv, v0 + hv + texel, v0 + hv * 2.0 - texel)
            let top = self.light_map.sample(vec2(lm_uv.x, top_v))
            let bot = self.light_map.sample(vec2(lm_uv.x, bot_v))
            let e_sky = top.xyz * top.xyz * (self.lm_settled.y * self.lm_settled.z)
            let e_bounce = bot.xyz * bot.xyz * (self.lm_settled.y * self.lm_settled.w)
            let dp1 = dFdx(wp)
            let dp2 = dFdy(wp)
            let duv1 = dFdx(lm_uv)
            let duv2 = dFdy(lm_uv)
            let gn = normalize(geo_n)
            let dp2perp = cross(dp2, gn)
            let dp1perp = cross(gn, dp1)
            let tan_u = dp2perp * duv1.x + dp1perp * duv2.x
            let tan_v = dp2perp * duv1.y + dp1perp * duv2.y
            let dn = normalize(n) - gn
            let dn_u = dot(dn, tan_u) / max(length(tan_u), 0.000001)
            let dn_v = dot(dn, tan_v) / max(length(tan_v), 0.000001)
            let g_u = top.w * 2.0 - 1.0
            let g_v = bot.w * 2.0 - 1.0
            let dir_gain = clamp(1.0 + 0.65 * (g_u * dn_u + g_v * dn_v), 0.35, 1.65)
            return vec4((e_sky + e_bounce) * dir_gain, 1.0)
        }

        // Sun visibility with a lamp pool's fill of its own shadow folded in.
        // See lightmap::lamp_shadow_fill for the law and why it cannot blow
        // anything out; 0.180 is lightmap::LM_LAMP_SHADOW_FILL_AT, the pool
        // strength at which the fill is complete. Inherited by DrawScenePbr.
        sun_filled: fn(sun_vis: float, local: vec3) -> float {
            if self.cluster_on > 0.5 { return sun_vis }
            let fill = clamp(max(max(local.x, local.y), local.z) / 0.180, 0.0, 1.0)
            return sun_vis + (1.0 - sun_vis) * fill
        }

        // ---- the two ends of the scene-referred lane (display.x = 1) -----
        //
        // A GAME shades in display space and it is right to: its texels are
        // sRGB bytes used as-is, its sun rig sums to one for a fully lit white
        // surface, and the product goes straight into an 8-bit target. Off
        // (display.x = 0) both of these are the identity and that lane is
        // untouched, bit for bit.
        //
        // A host that shades PHYSICALLY needs the other convention, and needs
        // BOTH ends of it or neither. `to_scene` decodes a texel to linear
        // reflectance so it can be multiplied by a cosine; `to_display` puts
        // the result back through the same ACES fit and 1/2.2 gamma the
        // analytic sky, the fog colour and the path tracer already finish
        // with. Multiplying light by an sRGB-encoded albedo and writing the
        // product raw is what crushes the midtones — the reason a fully
        // sunlit charcoal building still read as a silhouette against a sky
        // that WAS tone mapped.
        to_scene: fn(encoded: vec3) -> vec3 {
            if self.lin_ctl.x > 0.5 { return self.to_lin(encoded) }
            return mix(encoded, pow(encoded, vec3(2.2, 2.2, 2.2)), self.display.x)
        }

        to_display: fn(linear: vec3) -> vec3 {
            // The HDR lane writes scene-referred light: the composite maps it.
            if self.lin_ctl.x > 0.5 { return linear }
            let mapped = clamp(
                (linear * (linear * 2.51 + vec3(0.03, 0.03, 0.03)))
                    / (linear * (linear * 2.43 + vec3(0.59, 0.59, 0.59))
                        + vec3(0.14, 0.14, 0.14)),
                vec3(0.0, 0.0, 0.0),
                vec3(1.0, 1.0, 1.0)
            )
            return mix(
                linear,
                pow(mapped, vec3(0.4545454, 0.4545454, 0.4545454)),
                self.display.x
            )
        }

        // Octahedral decode: the inverse of skin.rs's oct_encode. Two f16
        // lanes carry a unit normal that would otherwise cost three floats.
        // sign is inlined rather than shared: the builtin sign() returns 0 at
        // 0, which would collapse the fold on an axis-aligned normal.
        elem_texel: fn(i: float) -> vec4f {
            let ew = max(self.elem_ctl.x, 1.0)
            let eh = max(self.elem_ctl.y, 1.0)
            return self.elem_map.sample_nearest(vec2((modf(i, ew) + 0.5) / ew, (floor(i / ew) + 0.5) / eh), 0.0)
        }

        oct_decode: fn(e: vec2f) -> vec3f {
            let nz = 1.0 - abs(e.x) - abs(e.y)
            let t = max(0.0 - nz, 0.0)
            // step(0,v)*2-1 is +1 for v>=0 and -1 for v<0, branchless and
            // without the sign() builtin's zero case.
            let sx = step(0.0, e.x) * 2.0 - 1.0
            let sy = step(0.0, e.y) * 2.0 - 1.0
            return normalize(vec3(e.x - t * sx, e.y - t * sy, nz))
        }

        // Foliage wind (a layer with makepadShading.wind). A swaying layer
        // never morphs, so it rides the morph lanes: morph_ctl.w = -1 turns
        // it on (morph_delta only reads w > 0.5); morph_weights0 = (sway
        // metres at the top in a 6 m/s wind, 1 / model height, 0, leaf
        // flutter metres), morph_weights1 and 2 = the world wind's state and
        // scroll (SceneWind). All of it is the same for every copy of the
        // layer, so the copies still share one draw item.
        //
        // The trunk leans with the wind where the copy stands, so a gust
        // reaches each tree as it crosses the forest, and sways about that
        // lean (more along the wind than across it); branches bob on a phase
        // of their own, more toward their tips; leaves flutter along their
        // card normal. All of it grows toward the top (flex = height^2) and
        // with the local wind. The bend is taken into model space through
        // the copy's own axes, so a yawed or scaled tree leans the same way
        // as its neighbours.
        wind_bend: fn(pos: vec3) -> vec3 {
            let ax = (self.transform * vec4(1.0, 0.0, 0.0, 0.0)).xyz
            let ay = (self.transform * vec4(0.0, 1.0, 0.0, 0.0)).xyz
            let az = (self.transform * vec4(0.0, 0.0, 1.0, 0.0)).xyz
            let origin = (self.transform * vec4(0.0, 0.0, 0.0, 1.0)).xyz
            let w = self.morph_weights0
            let clock = self.morph_weights1.w
            let f = self.wind_push(self.scene_wind(origin.xz, self.morph_weights1, self.morph_weights2).xy)
            let fl = length(f)
            let fd = f / max(fl, 0.0001)
            // Neighbours never sway in lockstep: a phase from where the copy
            // stands (smooth, so a carried copy never jumps).
            let phase = fract(origin.x * 0.071 + origin.z * 0.113)
            let h = clamp(pos.y * w.y, 0.0, 1.4)
            let along = self.wind_wave(clock, 103.0, phase)
            let across = self.wind_wave(clock, 79.0, phase + 0.37)
            let lean = (f * (1.0 + 0.35 * along) + vec2(0.0 - fd.y, fd.x) * (0.15 * fl * across)) * (w.x * h * h)
            let reach = clamp(length(pos.xz) * w.y * 2.0, 0.0, 1.0)
            let bob = self.wind_wave(clock, 241.0, phase + dot(pos, vec3(0.19, 0.13, 0.17))) * (0.2 * fl * reach * h * w.x)
            let wd = vec3(lean.x + fd.x * bob * 0.4, bob, lean.y + fd.y * bob * 0.4)
            let flutter = self.wind_wave(clock, 523.0, phase + dot(pos, vec3(0.61, 0.37, 0.67))) * (w.w * fl * h)
            let card = self.oct_decode(unpack2f16(self.geom.nrm))
            // Stepped-through grass and flowers lean away from the feet.
            var pd = vec3(0.0, 0.0, 0.0)
            if self.occ_eye.w > 0.0 {
                let wp = (self.transform * vec4(pos.x, pos.y, pos.z, 1.0)).xyz - self.occ_focus.xyz
                let pl = length(vec2(wp.x, wp.z))
                let pk = clamp(1.0 - pl / self.occ_eye.w, 0.0, 1.0) * (1.0 - smoothstep(1.5, 2.5, abs(wp.y + 1.0)))
                pd = vec3(wp.x, 0.0, wp.z) * (pk * pk * h * self.occ_eye.w * 0.7 / max(pl, 0.05)) - vec3(0.0, pk * pk * h * 0.25, 0.0)
            }
            let s2 = max(dot(ax, ax), 0.000001)
            let bend = vec3(dot(ax, wd + pd), dot(ay, wd + pd), dot(az, wd + pd)) / s2
            return pos + bend + card * flutter - vec3(0.0, length(lean) * 0.12, 0.0)
        }

        vertex: fn() {
            var pos = vec3(self.geom.px, self.geom.py, self.geom.pz)
            if self.morph_ctl.w>0.5{pos=pos+self.morph_delta(self.geom.ao_uv,0.0)}
            if self.morph_ctl.w < -0.5 { pos = self.wind_bend(pos) }
            // ao_uv is unorm16x2 (model.rs pack_ao_uv), NOT an f16 pair — f16
            // spacing near 1.0 is a full texel of a 1024 atlas. Each axis is
            // (lo + 256*hi)/257 of the two unpacked bytes: 255*257 = 65535.
            let ao_uv_b = unpack4u8(self.geom.ao_uv)
            var chart_uv = vec2(
                (ao_uv_b.x + ao_uv_b.y * 256.0) / 257.0,
                (ao_uv_b.z + ao_uv_b.w * 256.0) / 257.0
            )
            // The CAD lookup reads the same lane as an element index. See
            // the `elem_map` declaration above; off unless the host enabled it.
            var er0 = vec3(1.0, 0.0, 0.0)
            var er1 = vec3(0.0, 1.0, 0.0)
            var er2 = vec3(0.0, 0.0, 1.0)
            self.v_paint = vec4(pos, 0.0 - 1.0)
            if self.elem_ctl.w > 0.5 {
                let lo = (ao_uv_b.x + ao_uv_b.y * 256.0) * 255.0
                let hi = (ao_uv_b.z + ao_uv_b.w * 256.0) * 255.0
                // The lane's low 20 bits are the element; the top 12 a host's render priority
                // (Fab's coplanar part rank), which must not move the index.
                let ei = floor(lo + modf(floor(hi + 0.5), 16.0) * 65536.0 + 0.5)
                self.v_paint = vec4(pos, ei)
                let stride = max(self.elem_ctl.z, 1.0)
                let base = ei * stride
                let f = self.elem_texel(base)
                if f.x < 0.5 {
                    pos = vec3(0.0, 0.0, 0.0)
                } else {
                    if stride > 3.5 {
                        er0 = self.elem_texel(base + 1.0).xyz
                        er1 = self.elem_texel(base + 2.0).xyz
                        er2 = self.elem_texel(base + 3.0).xyz
                        pos = vec3(dot(er0, pos), dot(er1, pos), dot(er2, pos))
                    }
                    pos = pos + f.yzw
                }
                chart_uv = vec2(0.0, 0.0)
            }
            if self.morph_ctl.w>0.5{chart_uv=vec2(0.0,0.0)}
            self.v_ao_uv = chart_uv
            // The lightmap REUSES the chart parameterisation: this instance's
            // atlas window is one offset/scale over the same uv.
            self.v_lm_uv = self.lm_rect.xy + self.v_ao_uv * self.lm_rect.zw
            var normal_in = self.oct_decode(unpack2f16(self.geom.nrm))
            if self.morph_ctl.w>0.5{normal_in=normalize(normal_in+self.morph_delta(self.geom.ao_uv,1.0))}
            normal_in = vec3(dot(er0, normal_in), dot(er1, normal_in), dot(er2, normal_in))
            // Glass phase (ssao_ctl.x negative, shaders/pbr.rs): no atlas is
            // read, and the chart lane carries the copy's scale along the
            // normal for the path through a volume.
            if self.ssao_ctl.x < 0.0 {
                let len = length(normal_in)
                var along = 1.0
                if len > 0.0001 { along = length((self.transform * vec4(normal_in.x / len, normal_in.y / len, normal_in.z / len, 0.0)).xyz) }
                self.v_ao_uv = vec2(along, 0.0)
            }
            // A deforming vertex hook can also supply the new model-space
            // normal. Reuse its destination before the world transform.
            self.v_csm_n = normal_in
            pos = self.mat_vertex(pos, normal_in, unpack2f16(self.geom.uv))
            normal_in = self.v_csm_n
            self.v_fur_root = vec3(self.geom.px, self.geom.py, self.geom.pz)
            self.v_fur_normal = self.oct_decode(unpack2f16(self.geom.nrm))
            // An aged part grows no fur and has no chart: its lane is its
            // placement (shaders/weathering.rs), and takes their varyings.
            if self.ageing.x + self.ageing.y + self.ageing.z > 0.0 && self.ssao_ctl.x >= 0.0 {
                self.v_fur_normal = ao_uv_b.xyz
                self.v_ao_uv = vec2(ao_uv_b.w, 0.0)
            }
            pos = pos + normal_in * (self.fur.x * self.fur_layer.x)
            let model_view = self.draw_list.view_transform * self.transform
            let raw_world_normal = normalize((model_view * vec4(normal_in.x, normal_in.y, normal_in.z, 0.0)).xyz)
            self.world = model_view * vec4(pos.x, pos.y, pos.z, 1.0)
            let view_pos = self.draw_pass.camera_view * self.world
            // Face-forward only the side the camera actually sees on two-sided
            // layers (`double_sided > 0.5`). Perspective rays start at the eye;
            // orthographic rays run parallel to -Z in view space. Single-sided
            // meshes are back-face culled (`CullMode::Back`) and keep their
            // authored outward normals intact so smooth silhouettes never flip.
            let raw_view_normal = (self.draw_pass.camera_view
                * vec4(raw_world_normal.x, raw_world_normal.y, raw_world_normal.z, 0.0)).xyz
            let persp = clamp((self.draw_pass.camera_projection * vec4(0.0, 0.0, -1.0, 0.0)).w, 0.0, 1.0)
            let view_ray = view_pos.xyz * persp + vec3(0.0, 0.0, persp - 1.0)
            var face_sign = 1.0
            // The glass phase keeps the authored normal: it tells an entry
            // from an exit, and the pixel stage faces it to the viewer.
            if self.double_sided > 0.5 && self.ssao_ctl.x >= 0.0 && dot(raw_view_normal, view_ray) > 0.0 {
                face_sign = 0.0 - 1.0
            }
            let world_normal = raw_world_normal * face_sign
            let dp = max(dot(world_normal, normalize(self.light_dir)), 0.0)
            let hemi = clamp(world_normal.y * 0.5 + 0.5, 0.0, 1.0)
            self.v_ambient = mix(self.sun_ground, self.sun_sky, hemi)
            self.v_direct = self.sun_color * dp
            // Dynamic lights in TRUE world space (pre stage/view transform —
            // light positions are world coordinates, and the stage must not
            // move them).
            let dl_wp = (self.transform * vec4(pos.x, pos.y, pos.z, 1.0)).xyz
            let dl_n = normalize((self.transform * vec4(normal_in.x, normal_in.y, normal_in.z, 0.0)).xyz)
                * face_sign
            self.v_dl = self.dl_sum_gated(dl_wp, dl_n)
            // Ground-field sun shadow for DYNAMIC instances (dl_apply = 1).
            // The field stores GROUND-level visibility, so the sample is
            // projected ALONG THE SUN RAY from this vertex down to the
            // instance's ground plane — a vertex at height h is shadowed
            // iff the sun ray through it lands on shadowed ground. This is
            // what slants the boundary across a body correctly and stops a
            // wall's shadow at its feet from climbing the whole object.
            let dl_h = max(dl_wp.y - self.ground_y, 0.0)
            let dl_sun = normalize(self.light_dir)
            let dl_gxz = dl_wp.xz - dl_sun.xz * (dl_h / max(dl_sun.y, 0.2))
            let lgw = max(self.lm_ground_world.zw, vec2(0.000001, 0.000001))
            let lgraw = (dl_gxz - self.lm_ground_world.xy) / lgw
            let lgf = clamp(lgraw, vec2(0.0, 0.0), vec2(1.0, 1.0))
            let lg_in = self.dl_apply * step(0.000001, self.lm_ground_rect.z)
                * step(0.0, lgraw.x) * step(lgraw.x, 1.0)
                * step(0.0, lgraw.y) * step(lgraw.y, 1.0)
            let lg_uv = self.lm_ground_rect.xy + lgf * self.lm_ground_rect.zw
            self.v_lmg = vec4(lg_uv.x, lg_uv.y, lg_in, dl_wp.y)
            self.v_csm = vec4(dl_wp.x, dl_wp.y, dl_wp.z, dp)
            self.v_csm_n = dl_n
            let own_wp = (self.transform * vec4(self.csm_own.x, self.csm_own.y, self.csm_own.z, 1.0)).xyz
            self.v_csm_own = dot(self.csm_rz0.xyz, own_wp - dl_wp) / max(self.csm_zw.x, 0.000001)
            self.v_uv = unpack2f16(self.geom.uv)
            // RGB is the material tint. Instance tint/hue is applied once the
            // complete texture × vertex albedo exists in the pixel stage.
            // Alpha carries baked self-AO from model.rs.
            let vc = unpack4u8(self.geom.color)
            self.v_tint = vc
            self.v_fog = 1.0 - exp(0.0 - length(view_pos.xyz) * self.fog_density)
            // Depth-tie breaker: uniform view-space scale toward the camera.
            // The perspective divide cancels it in x/y (the image does not
            // move); only the stored depth shifts, so coplanar stacked
            // pieces resolve by placement order instead of z-fighting.
            let zk = 1.0 - self.depth_bias
            let clip_out = self.draw_pass.camera_projection
                * vec4(view_pos.x * zk, view_pos.y * zk, view_pos.z * zk, view_pos.w)
            self.v_spos = clip_out
            self.vertex_pos = clip_out
        }

        // Every discard of the model lanes goes through here. A discard
        // anywhere in a pipeline costs a tile GPU its hidden-surface removal
        // for everything that pipeline draws (Apple GPUs shade every covered
        // layer), so a draw that can never cut a pixel (opaque texture, no
        // dither, no occluder fade) goes through the same shader with this
        // emptied (`Renderer::opaque_shader`).
        clip: fn() { discard() }
        // The material `vertex` hook's stock body: the model-space position
        // unchanged. Custom materials replace it (custom_material.rs), and
        // their shadow casters run the same function.
        mat_vertex: fn(p: vec3, n: vec3, uv: vec2) -> vec3 { return p }

        // The base-colour texel. With `tex_mag.x` set (the material's glTF
        // sampler says magFilter NEAREST) a MAGNIFIED texel — larger than a
        // pixel on screen — is read at its centre, so it draws as a hard
        // square the way the classic games' software renderers drew it; a
        // minified one keeps the filtered, mipmapped read (no shimmer in the
        // distance). The uv is chosen first and sampled once, outside the
        // branch, so the sampler's own derivatives stay well defined.
        base_texel: fn() -> vec4 {
            var suv = self.v_uv
            if self.tex_mag.x > 2.5 {
                return self.msdf_texel(self.v_uv, srgb_to_linear(self.v_tint.xyz), self.color_adjust_ctl.w, self.tex_mag.x - 3.0)
            }
            if self.tex_mag.x > 0.5 {
                let tsz = self.tex.size()
                let tuv = self.v_uv * tsz
                let foot = max(length(dFdx(tuv)), length(dFdy(tuv)))
                if foot < 1.0 {
                    suv = (floor(tuv) + vec2(0.5, 0.5)) / tsz
                }
            }
            return self.tex.sample_bias_repeat(suv, self.lod_ctl.x)
        }

        host_cut_at: fn(wp: vec3, element: float) {
            if dot(self.host_clip.xyz, wp) + self.host_clip.w < 0.0 { self.clip() }
            let p = vec4(wp, 1.0)
            if max(max(abs(dot(self.host_box0, p)), abs(dot(self.host_box1, p))), abs(dot(self.host_box2, p))) > 1.0 {
                if element < 0.0 || self.paint_elem_at(element, 3u).w > 0.0 - 0.5 { self.clip() }
            }
        }
        host_cut: fn() {
            self.host_cut_at(self.v_csm.xyz, self.v_paint.w)
        }

        model_screen_uv: fn(spos: vec4) -> vec2 {
            let sp = spos.xy / max(spos.w, 0.000001)
            return vec2(sp.x * 0.5 + 0.5, 0.5 - sp.y * 0.5)
        }

        // Crossfade windows (stream.rs `Dither`, the model chains' and the
        // stand-ins' dissolves): a screen-space noise window. 0 = no
        // dither; else 1 + lo8 * 256 + hi8 and a pixel shows only while
        // lo <= noise < hi, so the two levels of a transition cover
        // complementary pixels.
        door_window_at: fn(spos: vec4) {
            if self.color_adjust_ctl.w > 0.5 {
                // A cell grid commensurate with no real target: two draws
                // that must cover complementary pixels read the same cell
                // (at 1920 cells a 2720-px target put every 17th column's
                // centre exactly on a cell edge, where the two meshes'
                // interpolated positions round apart: a hole in both).
                let dpx = floor(self.model_screen_uv(spos) * vec2(1913.37, 1071.93))
                let dn = fract(52.9829189 * fract(dot(dpx, vec2(0.06711056, 0.00583715))))
                let dv = self.color_adjust_ctl.w - 1.0
                let dlo = floor(dv / 256.0)
                let dhi = dv - dlo * 256.0
                if dn < dlo / 255.0 || dn >= dhi / 255.0 { self.clip() }
            }
        }
        door_window: fn() {
            self.door_window_at(self.v_spos)
        }

        occluder_fade_at: fn(wp: vec3, spos: vec4) {
            if self.occ_focus.w > 0.0 {
                let oe = self.occ_eye.xyz
                let of = self.occ_focus.xyz - oe
                let ol = max(length(of), 0.001)
                let op = wp - oe
                let ot = clamp(dot(op, of) / ol, 0.0, ol - self.occ_focus.w)
                let orad = length(op - of * (ot / ol))
                let ocone = 0.55 + 0.22 * (ol - ot)
                let ofade = max((1.0 - smoothstep(ocone, ocone + 0.5, orad)) * step(0.0, ol - self.occ_focus.w - dot(op, of) / ol), 1.0 - clamp(length(op) / 1.2, 0.0, 1.0))
                let opx = floor(self.model_screen_uv(spos) * vec2(1920.0, 1080.0))
                if fract(52.9829189 * fract(dot(opx, vec2(0.06711056, 0.00583715)))) < ofade * 0.8 { self.clip() }
            }
        }

        pixel: fn() {
            self.host_cut()
            self.door_window()
            self.occluder_fade_at(self.v_csm.xyz, self.v_spos)
            // Atlas x vertex tint. Kenney ships both conventions — most packs
            // UV-map into one colormap (tint = white), nature-kit and friends
            // carry no texture and colour per material (atlas = white 1x1).
            // Multiplying serves both without a branch or a second shader.
            // REPEAT + raw UVs (not fract): fract() wraps in software but
            // explodes screen-space derivatives at every tile seam, so the
            // GPU picks the tiniest mip and distant walls turn to noise.
            let tex = self.base_texel()
            // BUILD punch-through: palette 255 / magenta is the overlay key.
            let magenta = (tex.x > 0.75) && (tex.z > 0.75) && (tex.y < 0.22)
            if tex.w < 0.5 || (magenta && self.tex_mag.x < 2.5) {
                self.clip()
            }
            let base = self.to_scene(vec3(tex.x, tex.y, tex.z))
            var material_tint = self.to_scene(self.v_tint.xyz)
            if self.tex_mag.x > 2.5 { material_tint = vec3(1.0, 1.0, 1.0) }
            var albedo = self.color_adjust(
                // the vertex tint is encoded like a texel: both scene-referred lanes decode it
                base * material_tint,
                self.tint,
                self.color_adjust_ctl
            )
            let painted = self.paint_mix(albedo)
            albedo = painted.xyz
            // Detail: blendFunc GL_DST_COLOR GL_SRC_COLOR = 2 * dest * src.
            // Mean-127 overlay is identity; far mips go gray and drop out.
            if self.detail_st.x > 0.001 {
                let det = self.detail_map.sample_bias_repeat(self.v_uv * self.detail_st, self.lod_ctl.x)
                albedo = vec3(albedo.x * det.x * 2.0, albedo.y * det.y * 2.0, albedo.z * det.z * 2.0)
            }
            // The weather's share of the albedo (shaders/weathering.rs).
            albedo = self.weather_albedo_at(albedo, self.v_csm.xyz, normalize(self.v_csm_n))
            // AO scales AMBIENT only. Ambient is light arriving from
            // everywhere, which is exactly what a crevice blocks; direct
            // sunlight is already zero where the surface faces away. Folding
            // it into both would darken a lit wall twice for the same reason.
            // Occlusion from the ATLAS when the pack has one, else from the
            // vertex lane. Both live in [AO_FLOOR, 1].
            // A copy with no pack atlas (ao_enabled 0) never reads it.
            var baked = 0.0
            if self.ao_enabled > 0.5 { baked = self.ao_map.sample(self.v_ao_uv).x }
            // Dithered: the atlas is 8-bit and magnified well past a texel per
            // pixel, so a shallow wall gradient otherwise lands as visible
            // bands of piecewise-linear bilinear. Hash noise anchored in WORLD
            // space (screen-anchored grain swims when the camera moves) at
            // ±1.5% breaks the bands without reading as dirt on flat colour.
            let hash = fract(
                sin(dot(self.world.xy + self.world.zz, vec2(12.9898, 78.233))) * 43758.5453
            )
            let ao = clamp(
                mix(self.v_tint.w, baked, self.ao_enabled) + (hash - 0.5) * 0.03,
                0.0, 1.0
            )
            // AO scales ambient FULLY and direct partially. Ambient-only is
            // the physically tidy answer and it is why the bake was invisible:
            // ambient is about a quarter of the light here, so even a properly
            // dark corner moved the pixel by a few percent. Letting occlusion
            // take some of the direct term too is what every stylised renderer
            // does, and it is what makes a crease read as a crease.
            // AO takes some of the DIRECT term too (a crease reads in sunlight);
            // the HDR lane keeps less of that stylisation — its real shadows
            // and fill already carry the contrast.
            let ao_direct = mix(1.0, ao, mix(0.75, 0.35, self.lin_ctl.x))
            // Screen-space AO (ssao.rs), composed with the baked term on the
            // AMBIENT fill only — same law as `ao` above, stricter split:
            // a crevice blocks sky light, not the sun, so the direct and
            // shadow-mapped terms never see this factor at all.
            let sp = self.v_spos.xy / max(self.v_spos.w, 0.000001)
            let ao_pack = self.screen_ao_pack(vec2(sp.x * 0.5 + 0.5, 0.5 - sp.y * 0.5))
            let lm = self.model_lightmap()
            // Local light — baked pools plus the per-frame slots — reaches
            // this fragment WITHOUT the sun's shadow term, because a shadow
            // is the absence of SUN and of nothing else. Over its bright core
            // a pool additionally fills that shadow back in, so a lamp drowns
            // out the streak its own pole throws across its own pool:
            // lightmap::lamp_shadow_fill.
            var local = lm.xyz + self.v_dl
            if self.cluster_on > 0.5 { local = self.cluster_sum(self.v_csm.xyz, self.v_csm_n) }
            let sun_lit = self.sun_filled(lm.w, local)
            // Occlusion keeps the bounce's colour (multi-bounce AO) on the
            // ambient; the sun's share loses only what the contact march
            // finds between the surface and the sun.
            // A settled atlas carries the ambient (sky + bounce) of its charts.
            let lm_ind = self.model_lightmap_settled(self.v_csm.xyz, self.v_csm_n, self.v_csm_n, self.v_lm_uv)
            var ambient = lm_ind.xyz
            if lm_ind.w < 0.5 {
                ambient = self.gi_ambient(self.v_csm.xyz,self.v_csm_n,self.v_ambient)
            }
            let analytic = ambient * self.screen_ao_diffuse(ao_pack, ao, albedo)
                + self.v_direct * (ao_direct * sun_lit * self.screen_ao_contact(ao_pack))
                + local * ao_direct
            // prelit: albedo already carries COLOR_0 = LM×4. Multiplying
            // the sun again zeros any face that looks inward or down.
            // HDR: a prelit map keeps its authored brightness through the
            // exposure (1/exposure here, exposure in the composite).
            var lit = albedo * mix(analytic, vec3(self.lin_ctl.z, self.lin_ctl.z, self.lin_ctl.z), self.prelit)
            // Streamed-world window glow (stream_draw.rs): tint.w = 1 + n,
            // n the night factor. The albedo's alpha below 1 is a lit-window
            // mask (1 - a) * 2 in 0..1; a window glows once its mask clears a
            // threshold that falls from 0.82 by day (a few warm interiors) to
            // 0.42 at night (about a third of the windows lit, warm and a few
            // cold-white offices). Other lanes keep tint.w
            // = 1 and never glow.
            if self.tint.w > 1.0001 {
                let n = clamp(self.tint.w - 1.0, 0.0, 1.0)
                let m = clamp((1.0 - tex.w) * 2.0, 0.0, 1.0)
                let on = smoothstep(mix(0.82, 0.42, n), mix(0.86, 0.5, n), m)
                let hue = fract(m * 7.13)
                let warm = mix(mix(vec3(1.0, 0.62, 0.3), vec3(1.0, 0.8, 0.55), hue), vec3(0.7, 0.8, 1.0), step(0.8, hue))
                // Capped relative to the scene: the glow never exceeds about
                // three times the albedo-lit street (~1.5 EV over), so a lit
                // shop reads as a warm room, not a white slab.
                let glow = warm * (on * mix(0.3, 0.8, n) * mix(0.45, 1.0, m))
                let cap = max(max(lit.x, max(lit.y, lit.z)) * 3.0, 0.12)
                lit = lit + glow * min(1.0, cap / max(glow.x, 0.0001))
            }
            // A floored paint (a support tint) reads where the light falls short: under an overhang.
            lit = max(lit, self.paint_floor(albedo, painted.w))
            // AO DEBUG: show baked occlusion alone, contrast-stretched. AO
            // lives in [AO_FLOOR, 1] (0.52..1), so raw it is a wash of pale
            // greys and judging whether a 90-degree corner actually darkens is
            // guesswork. Remapped to full black-to-white, a corner that works
            // is unmistakable and one that does not is equally so.
            if self.ao_debug > 0.5 {
                // HARD PINK, heavily accentuated. Greyscale AO on grey-white
                // Kenney walls is unreadable — the whole reason the last three
                // bakes looked "a bit smudgy" is that a real defect and a
                // correct result differ by a few percent of luminance. Hue
                // separates occlusion from albedo completely, and the cube
                // curve pushes even slight darkening to saturation, so where
                // AO does anything at all it is obvious.
                // LINEAR over AO's actual range. An earlier version cubed this
                // to make faint occlusion obvious and that made the view lie:
                // a barely-shaded wall at ao=0.9 came out 37% pink, so the
                // whole house read as heavily occluded while the atlas was in
                // fact 74% unoccluded. A debug view that exaggerates is worse
                // than none — it hides the very problem it is there to show.
                let occ = clamp((1.0 - ao) / 0.70, 0.0, 1.0)
                return vec4(mix(vec3(1.0, 1.0, 1.0), vec3(1.0, 0.0, 0.55), occ), 1.0)
            }
            // LM DEBUG: the ACTIVE sun tier alone — red in shadow, green in
            // sun, lamps added as their own colour on top. Albedo suppressed
            // so a faint lamp or a misplaced shadow reads instantly.
            if self.lm_debug > 0.5 {
                return vec4(
                    mix(vec3(0.6, 0.1, 0.1), vec3(0.1, 0.6, 0.1), sun_lit) + lm.xyz,
                    1.0
                )
            }
            return self.csm_debug_view(self.gi_display(vec4(self.scene_fogged(self.to_display(lit), self.v_fog, self.v_csm.xyz, self.fog_density), 1.0),self.v_csm.xyz,self.v_csm_n),self.v_csm.xyz,self.v_csm_n)
        }

        fragment: fn() {
            self.fb0 = depth_clip(self.world, self.pixel(), self.depth_clip)
        }
        morph_map: texture_2d(float)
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
}
