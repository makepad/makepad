//! DrawSceneImpostor: a far tree as one camera-facing quad that shows the
//! three baked views (impostor.rs) nearest to the camera's direction.

use super::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    use mod.geom

    // The foliage lane's sibling for a model's stand-in layer: the same
    // binding, instance stream and uniforms (the lane switches only the
    // shader id for that layer, renderer/draw_models.rs), its own vertex
    // stage and pixel.
    //
    // The quad (impostor.rs) is centre + corner x radius in the model's XY
    // plane with uv = corner x radius, so the vertex stage recovers both.
    // It turns the quad toward the camera, finds the camera's direction in
    // the copy's own frame (yawed, leaned and scaled copies included),
    // encodes it hemi-octahedrally onto the impostor.rs GRID x GRID view grid and picks the
    // grid triangle around it: three views and their barycentric weights.
    // The pixel follows its own ray in the copy's frame: per view it reads
    // the baked depth where the ray crosses the plane through the centre,
    // slides along the ray to that depth and reads the view's colour and
    // normal THERE. The three views then agree on where a bough is, so a
    // crown keeps its gaps and its leaves crisp between two baked
    // directions instead of showing three ghosts of itself. It costs no more
    // reads than an unshifted blend: three depths, three colours, three
    // normals. The pixel blends them and lights the copy with the foliage lane's
    // own terms (shaders/foliage.rs), so a tree keeps its brightness when it
    // switches: wrapped sun, light through the leaves toward the sun (a
    // crown's tinted, `crown` set from the stand-in material), the
    // hemisphere fill, the baked occlusion on the fill, the light through the
    // leaves and half the sun, the copy's own colour adjust, the sun's
    // cascades, fog. A far forest then turns with the camera and follows the
    // time of day.
    //
    // Depth: the bake's depth atlas rides in the cookie slot (`cookie_atlas`,
    // impostor.rs `ImpostorBake::depth`; no cookies here), the surface's
    // occlusion in its blue.
    // The quad rasterises at the front of the bounding sphere and the pixel
    // pushes its depth back to the baked surface (a conservative `@greater`
    // write: the early depth test still rejects a stand-in behind a hill),
    // so a far crown meets terrain, walls and other crowns where its leaves
    // are, and takes the cascades' shadow there. Its own stand-in's shadow
    // it never takes (csm_own, draw_models.rs), as the mesh's layers never do.
    mod.draw.DrawSceneImpostor = mod.std.set_type_default() do #(DrawSceneImpostor::script_shader(vm)){
        ..mod.draw.DrawSceneFoliageLit
        sun_cookie: mod.draw.ClusteredLighting.sun_cookie
        cluster_cookie: mod.draw.ClusteredLighting.cluster_cookie
        caustic_lift: mod.draw.ClusteredLighting.caustic_lift

        // In the copy's frame and radii: the quad's point from the centre
        // (w: view 0's weight) and the way to the eye from it (w: view 1's
        // weight); then the three views' cells (i + GRID j) and the world radius.
        v_imp_off: varying(vec4f)
        v_imp_eye: varying(vec4f)
        v_imp_c: varying(vec4f)
        depth_out: mod.shader.fragment_depth(@greater)

        // The direction toward the viewer of grid point g (impostor.rs
        // `frame_dir`).
        imp_frame_dir: fn(g: vec2) -> vec3 {
            let uv = g * (2.0 / #(crate::impostor::GRID_LAST_F)) - vec2(1.0, 1.0)
            let x = (uv.x + uv.y) * 0.5
            let z = (uv.x - uv.y) * 0.5
            return normalize(vec3(x, max(1.0 - abs(x) - abs(z), 0.0), z))
        }

        // View f's image axes (impostor.rs `frame_basis`).
        imp_right: fn(f: vec3) -> vec3 {
            if f.y < 0.999 { return normalize(cross(vec3(0.0, 1.0, 0.0), f)) }
            return vec3(1.0, 0.0, 0.0)
        }

        // The in-cell uv of an offset from the centre (radii) in the image
        // of the view with these axes (cells top-down).
        imp_cell_uv: fn(right: vec3, up: vec3, off: vec3) -> vec2 {
            return vec2(0.5 + dot(off, right) * (0.5 * #(crate::impostor::FILL_F)), 0.5 - dot(off, up) * (0.5 * #(crate::impostor::FILL_F)))
        }

        // The ray's surface in the view facing f, which shows the quad's point
        // at uv: its distance from that point toward the eye (radii), the surface's occlusion and its
        // normal's part toward that view.
        imp_hit: fn(f: vec3, uv: vec2, cell: vec2, off: vec3, ray: vec3) -> vec3 {
            let d = self.imp_depth_ao(uv, cell)
            return vec3(clamp((d.x - dot(off, f)) / max(dot(ray, f), 0.35), -1.0, 1.0), d.y, d.z)
        }

        vertex: fn() {
            let corner_r = unpack2f16(self.geom.uv)
            let r = max(abs(corner_r.x), 0.001)
            let corner = vec2(corner_r.x / r, corner_r.y / r)
            let center = vec3(self.geom.px - corner_r.x, self.geom.py - corner_r.y, self.geom.pz)
            let m = self.draw_list.view_transform * self.transform
            let ax = (m * vec4(1.0, 0.0, 0.0, 0.0)).xyz
            let ay = (m * vec4(0.0, 1.0, 0.0, 0.0)).xyz
            let az = (m * vec4(0.0, 0.0, 1.0, 0.0)).xyz
            let s2 = max(dot(ax, ax), 0.000001)
            let cw = (m * vec4(center.x, center.y, center.z, 1.0)).xyz
            let eye = (self.draw_pass.camera_inv * vec4(0.0, 0.0, 0.0, 1.0)).xyz
            // unit axes: a scaled view (an XR box's stage rides in it) must not size the quad
            let cam_r = normalize((self.draw_pass.camera_inv * vec4(1.0, 0.0, 0.0, 0.0)).xyz)
            let cam_u = normalize((self.draw_pass.camera_inv * vec4(0.0, 1.0, 0.0, 0.0)).xyz)
            // World directions into the copy's frame (uniform scale).
            let to_eye = eye - cw
            let vd = normalize(vec3(dot(ax, to_eye), dot(ay, to_eye), dot(az, to_eye)))
            let rl = normalize(vec3(dot(ax, cam_r), dot(ay, cam_r), dot(az, cam_r)))
            let ul = normalize(vec3(dot(ax, cam_u), dot(ay, cam_u), dot(az, cam_u)))
            let off = (rl * corner.x + ul * corner.y) * r
            // Views from below the horizon reuse the rim (the bake covers the
            // upper hemisphere only).
            let hv = normalize(vec3(vd.x, max(vd.y, 0.0), vd.z))
            let hs = abs(hv.x) + abs(hv.y) + abs(hv.z)
            let ox = hv.x / hs
            let oz = hv.z / hs
            let g = clamp((vec2(ox + oz, ox - oz) * 0.5 + vec2(0.5, 0.5)) * #(crate::impostor::GRID_LAST_F), vec2(0.0, 0.0), vec2(#(crate::impostor::GRID_LAST_F), #(crate::impostor::GRID_LAST_F)))
            let gi = min(floor(g), vec2(#(crate::impostor::GRID_LAST_F) - 1.0, #(crate::impostor::GRID_LAST_F) - 1.0))
            let fr = g - gi
            var g0 = gi
            var g1 = gi + vec2(1.0, 0.0)
            var g2 = gi + vec2(0.0, 1.0)
            var w0 = 1.0 - fr.x - fr.y
            var w1 = fr.x
            if fr.x + fr.y > 1.0 {
                g0 = gi + vec2(1.0, 1.0)
                g1 = gi + vec2(0.0, 1.0)
                g2 = gi + vec2(1.0, 0.0)
                w0 = fr.x + fr.y - 1.0
                w1 = 1.0 - fr.x
            }
            let ro = off / r
            let er = vec3(dot(ax, to_eye), dot(ay, to_eye), dot(az, to_eye)) / (s2 * r) - ro
            self.v_imp_off = vec4(ro.x, ro.y, ro.z, w0)
            self.v_imp_eye = vec4(er.x, er.y, er.z, w1)
            let s = sqrt(s2)
            self.v_imp_c = vec4(g0.x + g0.y * #(crate::impostor::GRID_F), g1.x + g1.y * #(crate::impostor::GRID_F), g2.x + g2.y * #(crate::impostor::GRID_F), r * s)
            // The quad faces the camera through the crown's centre; world
            // position of this corner from the camera's own axes.
            let wp = cw + (cam_r * corner.x + cam_u * corner.y) * (r * s)
            self.world = vec4(wp.x, wp.y, wp.z, 1.0)
            let view_pos = self.draw_pass.camera_view * self.world
            let l = normalize(self.light_dir)
            self.v_csm = vec4(wp.x, wp.y, wp.z, 0.0)
            self.v_csm_n = normalize(to_eye)
            self.v_csm_own = dot(self.csm_rz0.xyz, cw - wp) / max(self.csm_zw.x, 0.000001)
            self.v_tint = unpack4u8(self.geom.color)
            self.v_fog = 1.0 - exp(0.0 - length(view_pos.xyz) * self.fog_density)
            let clip_out = self.draw_pass.camera_projection * view_pos
            self.v_spos = clip_out
            // Raster depth at the front of the bounding sphere along this
            // corner's own ray (x, y, w unchanged): pushed by r (1 + r / d),
            // the plane through the four corners lies in front of the sphere,
            // so every baked depth the pixel writes is at or behind it.
            let dist = max(length(view_pos.xyz), 0.0001)
            let rs = r * s
            let push = min(rs * (1.0 + rs / dist), dist * 0.9)
            let front = self.draw_pass.camera_projection * vec4(view_pos.xyz * (1.0 - push / dist), 1.0)
            self.vertex_pos = vec4(clip_out.x, clip_out.y, front.z / front.w * clip_out.w, clip_out.w)
        }

        // A view's cell index as its grid point.
        imp_cell: fn(cell: float) -> vec2 {
            let cy = floor((cell + 0.5) / #(crate::impostor::GRID_F))
            return vec2(floor(cell + 0.5 - cy * #(crate::impostor::GRID_F)), cy)
        }
        // An in-cell uv in the atlas, kept off the neighbouring cells.
        imp_atlas: fn(uv: vec2, cell: vec2) -> vec2 {
            return (cell + clamp(uv, vec2(0.004, 0.004), vec2(0.996, 0.996))) / #(crate::impostor::GRID_F)
        }

        // One view's texels: albedo (alpha = coverage) and the decoded
        // model-space normal; outside the view's cell nothing is covered.
        // The mip level is the unshifted uv's: the depth jumps between
        // neighbouring pixels, and a level chosen from the jump would blur
        // every bough's edge.
        imp_albedo: fn(uv: vec2, cell: vec2, level: float) -> vec4 {
            let inside = step(0.0, uv.x) * step(uv.x, 1.0) * step(0.0, uv.y) * step(uv.y, 1.0)
            let a = self.tex.sample_lod(self.imp_atlas(uv, cell), level)
            return vec4(a.x, a.y, a.z, a.w * inside)
        }
        // One view's baked depth toward its viewer, -1..1 of the radius
        // (16 bits over red and green), the surface's occlusion (blue) and
        // its normal's z (alpha; impostor.rs `ImpostorBake::depth`).
        imp_depth_ao: fn(uv: vec2, cell: vec2) -> vec3 {
            let q = self.cookie_atlas.sample(self.imp_atlas(uv, cell))
            return vec3((q.x * (65280.0 / 65535.0) + q.y * (255.0 / 65535.0)) * 2.0 - 1.0, q.z, q.w * 2.0 - 1.0)
        }
        // The view's own frame (impostor.rs view_encode): x right, y up, z
        // toward that view's viewer (imp_hit).
        imp_normal: fn(uv: vec2, cell: vec2, level: float, right: vec3, up: vec3, f: vec3, z: float) -> vec3 {
            let e = self.normal_map.sample_lod(self.imp_atlas(uv, cell), level).xy * 2.0 - vec2(1.0, 1.0)
            return right * e.x + up * e.y + f * z
        }

        pixel: fn() {
            // The mesh <-> stand-in crossfade (draw_models.rs).
            self.door_window()
            let w0 = self.v_imp_off.w
            let w1 = self.v_imp_eye.w
            let w2 = max(1.0 - w0 - w1, 0.0)
            let off = self.v_imp_off.xyz
            let ray = normalize(self.v_imp_eye.xyz)
            let c0 = self.imp_cell(self.v_imp_c.x)
            let c1 = self.imp_cell(self.v_imp_c.y)
            let c2 = self.imp_cell(self.v_imp_c.z)
            let f0 = self.imp_frame_dir(c0)
            let f1 = self.imp_frame_dir(c1)
            let f2 = self.imp_frame_dir(c2)
            let r0 = self.imp_right(f0)
            let r1 = self.imp_right(f1)
            let r2 = self.imp_right(f2)
            let u0 = cross(f0, r0)
            let u1 = cross(f1, r1)
            let u2 = cross(f2, r2)
            let p0 = self.imp_cell_uv(r0, u0, off)
            let p1 = self.imp_cell_uv(r1, u1, off)
            let p2 = self.imp_cell_uv(r2, u2, off)
            let h0 = self.imp_hit(f0, p0, c0, off, ray)
            let h1 = self.imp_hit(f1, p1, c1, off, ray)
            let h2 = self.imp_hit(f2, p2, c2, off, ray)
            let uv0 = self.imp_cell_uv(r0, u0, off + ray * h0.x)
            let uv1 = self.imp_cell_uv(r1, u1, off + ray * h1.x)
            let uv2 = self.imp_cell_uv(r2, u2, off + ray * h2.x)
            // The three views face the camera within a grid step of each
            // other: the first one's texel step serves all.
            let texels = self.tex.size() / #(crate::impostor::GRID_F)
            let dx = dFdx(p0) * texels
            let dy = dFdy(p0) * texels
            let level = 0.5 * log2(max(max(dot(dx, dx), dot(dy, dy)), 1.0))
            let a0 = self.imp_albedo(uv0, c0, level)
            let a1 = self.imp_albedo(uv1, c1, level)
            let a2 = self.imp_albedo(uv2, c2, level)
            let cover = a0.w * w0 + a1.w * w1 + a2.w * w2
            // A leaf the nearest view alone carries stays (its weight is a
            // third at least).
            let cut = self.cut_coverage(cover, self.leaf_cutoff(0.44, 0.26, dx, dy))
            // A gap is not lit: no screen derivative is taken below.
            if cut <= 0.0 {
                self.clip()
                return vec4(0.0, 0.0, 0.0, 0.0)
            }
            // Colour and normal from the views that cover this pixel.
            let k0 = w0 * a0.w
            let k1 = w1 * a1.w
            let k2 = w2 * a2.w
            let ks = max(k0 + k1 + k2, 0.0001)
            let alb = (a0.xyz * k0 + a1.xyz * k1 + a2.xyz * k2) / ks
            // The normal atlas is half the colour's size.
            let half_level = max(level - 1.0, 0.0)
            let nl = self.imp_normal(uv0, c0, half_level, r0, u0, f0, h0.z) * k0
                + self.imp_normal(uv1, c1, half_level, r1, u1, f1, h1.z) * k1
                + self.imp_normal(uv2, c2, half_level, r2, u2, f2, h2.z) * k2
            // Model space to world through the copy's axes.
            let m = self.draw_list.view_transform * self.transform
            var n = normalize((m * vec4(nl.x, nl.y, nl.z, 0.0)).xyz)
            let wq = self.v_csm.xyz
            let v = normalize(self.eye.xyz - wq)
            // The baked surface on this pixel's ray (the views' hits with
            // the colour's weights), its depth written at or behind the
            // quad's front raster depth, and its occlusion.
            let da = (h0 * k0 + h1 * k1 + h2 * k2) / ks
            let ao = clamp(da.y, 0.0, 1.0)
            // Leaf texels (alpha impostor.rs LEAF_ALPHA) let the sun through;
            // the trunk and the solid core (255) do not, as in the mesh's lane.
            let leaf = (k0 * step(a0.w, 0.9) + k1 * step(a1.w, 0.9) + k2 * step(a2.w, 0.9)) / ks
            let wp = wq + v * (da.x * self.v_imp_c.w)
            let clip = self.draw_pass.camera_projection * (self.draw_pass.camera_view * vec4(wp.x, wp.y, wp.z, 1.0))
            self.depth_out = max(self.depth_out, clip.z / clip.w)
            let l = normalize(self.light_dir)
            let ndl = dot(n, l)
            // The copy's own tint and adjust, as its mesh draws them.
            let albedo = self.color_adjust(self.to_scene(alb) * self.to_lin(self.v_tint.xyz), self.tint, self.color_adjust_ctl)
            let sp = self.v_spos.xy / max(self.v_spos.w, 0.000001)
            let ao_pack = self.screen_ao_pack(vec2(sp.x * 0.5 + 0.5, 0.5 - sp.y * 0.5))
            // The foliage lane's terms (shaders/foliage.rs SceneFoliageShade).
            let back = max(dot(v * (0.0 - 1.0), l), 0.0)
            var through = vec3(1.0, 1.0, 1.0) * (back * back * back * 0.5 * leaf)
            if self.crown > 0.5 {
                through = vec3(1.1, 1.2, 0.45) * (back * back * back * 0.8 * ao * leaf)
            }
            let vis = self.csm_vis_fast(wp, n, max(ndl, 0.0)) * self.screen_ao_contact(ao_pack)
            let lit = self.foliage_lit(albedo, n, n, v, l, wp, ao, ao_pack, vis, through)
            return vec4(self.scene_fogged(self.to_display(lit), self.v_fog, wp, self.fog_density), self.cut_alpha(cut))
        }

        fragment: fn() {
            self.fb0 = depth_clip(self.world, self.pixel(), self.depth_clip)
        }
    }
}
