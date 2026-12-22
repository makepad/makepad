//! The sun's cascaded shadow receive path, ONE copy for every lit family.
//!
//! Hosts declare `csm_map: texture_depth(float)` themselves, at the texture
//! slot their binding ABI already fixed, and spread this for the uniforms and
//! the filter. Cascaded shadow maps (shadow_csm.rs): 4 sun-depth
//! tiles of one sampled D32 target, read with hardware compare only (WebGL2's
//! sampler2DShadow has no raw depth read). `csm_p.x` selects off (0),
//! realtime (1) or settled (2). Its other components hold the inverse
//! resolution of a grid tile (half the target's edge), filter seed and world
//! texel grid period (`shadow_csm::CSM_CELL_PERIOD`). csm_r*N are
//! cascade N's world->map rows; csm_da/db map a z01 reference to stored
//! depth per cascade; csm_zw = z01 per world unit; csm_texel = texel size in
//! world units; csm_gx/csm_gy = each tile's place on its world texel grid
//! (`CsmCascade::grid`); csm_rectN = tile N's (u, v, width, height) in the
//! target (`shadow_csm::csm_tile_rect`). csm_pcss = the soft filter (mode,
//! sun tangent, contact and widest penumbra in metres; mode 0 the fixed
//! disk). csm_mover_ctl.x = 1 in the play-area layout (tile 1 holds movers
//! alone), .y = 1 while tile 1 holds any.

use super::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    use mod.geom

    mod.draw.SunCascades = {
        // Shadow debug view (Renderer::set_shadow_debug, the host's shadow debug setting):
        // each lane's final colour becomes its cascade's tint (red, green,
        // blue; grey past the last) scaled by the filtered sun visibility.
        csm_debug: uniform(0.0)
        csm_p: uniform(vec4(0.0, 0.001, 0.0, 0.0))
        // Stored depth of a z01 reference in cascade i: z01 * csm_da[i] +
        // csm_db[i] (the tile's depth generation and the backend's clip-z
        // to depth mapping, both folded in on the CPU).
        csm_da: uniform(vec4(1.0, 1.0, 1.0, 1.0))
        csm_db: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        csm_zw: uniform(vec4(0.01, 0.01, 0.01, 0.01))
        csm_texel: uniform(vec4(0.01, 0.01, 0.01, 0.01))
        csm_gx: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        csm_gy: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        csm_rect0: uniform(vec4(0.0, 0.0, 0.5, 0.5))
        csm_rect1: uniform(vec4(0.5, 0.0, 0.5, 0.5))
        csm_rect2: uniform(vec4(0.0, 0.5, 0.5, 0.5))
        csm_rect3: uniform(vec4(0.5, 0.5, 0.5, 0.5))
        csm_pcss: uniform(vec4(0.0, 0.014, 0.008, 0.22))
        csm_mover_ctl: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        csm_rx0: uniform(vec4(1.0, 0.0, 0.0, 0.0))
        csm_ry0: uniform(vec4(0.0, 1.0, 0.0, 0.0))
        csm_rz0: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        csm_rx1: uniform(vec4(1.0, 0.0, 0.0, 0.0))
        csm_ry1: uniform(vec4(0.0, 1.0, 0.0, 0.0))
        csm_rz1: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        csm_rx2: uniform(vec4(1.0, 0.0, 0.0, 0.0))
        csm_ry2: uniform(vec4(0.0, 1.0, 0.0, 0.0))
        csm_rz2: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        csm_rx3: uniform(vec4(1.0, 0.0, 0.0, 0.0))
        csm_ry3: uniform(vec4(0.0, 1.0, 0.0, 0.0))
        csm_rz3: uniform(vec4(0.0, 0.0, 1.0, 0.0))

        // Cascade ci's rows and per-cascade scalars.
        csm_rx: fn(ci: float) -> vec4 {
            if ci < 0.5 { return self.csm_rx0 }
            if ci < 1.5 { return self.csm_rx1 }
            if ci < 2.5 { return self.csm_rx2 }
            return self.csm_rx3
        }
        csm_ry: fn(ci: float) -> vec4 {
            if ci < 0.5 { return self.csm_ry0 }
            if ci < 1.5 { return self.csm_ry1 }
            if ci < 2.5 { return self.csm_ry2 }
            return self.csm_ry3
        }
        csm_rz: fn(ci: float) -> vec4 {
            if ci < 0.5 { return self.csm_rz0 }
            if ci < 1.5 { return self.csm_rz1 }
            if ci < 2.5 { return self.csm_rz2 }
            return self.csm_rz3
        }
        csm_rect: fn(ci: float) -> vec4 {
            if ci < 0.5 { return self.csm_rect0 }
            if ci < 1.5 { return self.csm_rect1 }
            if ci < 2.5 { return self.csm_rect2 }
            return self.csm_rect3
        }
        // One texel of tile `rect` in its own uv, per axis.
        csm_texel_uv: fn(rect: vec4) -> vec2 {
            return vec2(self.csm_p.y * 0.5 / rect.z, self.csm_p.y * 0.5 / rect.w)
        }
        csm_pick: fn(v: vec4, ci: float) -> float {
            if ci < 0.5 { return v.x }
            if ci < 1.5 { return v.y }
            if ci < 2.5 { return v.z }
            return v.w
        }
        // (ndc x, ndc y, z01) of `p` in cascade ci.
        csm_proj: fn(ci: float, p: vec3) -> vec3 {
            let rx = self.csm_rx(ci)
            let ry = self.csm_ry(ci)
            let rz = self.csm_rz(ci)
            return vec3(dot(rx.xyz, p) + rx.w, dot(ry.xyz, p) + ry.w, dot(rz.xyz, p) + rz.w)
        }
        // The deepest reference (z01) and the share of rays it applies to. A
        // model's own layers override it (DrawSceneSkinned): in the cascades
        // where the model casts through its far stand-in (gpu_lightmap
        // CasterBand), they compare no deeper than just before that
        // stand-in's plane, so the stand-in never shadows the model it stands
        // in for. Everything nearer the sun than that plane still does.
        csm_own_limit: fn(ci: float) -> vec2 {
            return vec2(2.0, 0.0)
        }
        // 1 when q lies inside a cascade's full XYZ window (xy within `m`).
        csm_inside: fn(q: vec3, m: float) -> float {
            if max(abs(q.x), abs(q.y)) > m || q.z < 0.0 || q.z > 1.0 { return 0.0 }
            return 1.0
        }

        // One hardware-compared bilinear tap (2x2 texels) at tile-local uv
        // (u, v) of the tile at `rect` (texel `e` in its uv). Clamped one
        // texel inside the tile so the bilinear footprint never reads a
        // neighbour cascade.
        csm_tap_rect: fn(u: float, v: float, rect: vec4, e: vec2, depth: float) -> float {
            let uv = vec2(rect.x + clamp(u, e.x, 1.0 - e.x) * rect.z, rect.y + clamp(v, e.y, 1.0 - e.y) * rect.w)
            return self.csm_map.sample_compare(uv, depth)
        }
        csm_tap: fn(u: float, v: float, ci: float, depth: float) -> float {
            let rect = self.csm_rect(ci)
            return self.csm_tap_rect(u, v, rect, self.csm_texel_uv(rect), depth)
        }

        // Blend visibility, not reference depth: crossing the flat
        // stand-in's depth would switch an entire crown at once. Only
        // receivers behind their own plane in the overlap need both taps.
        csm_depths: fn(ci: float, z: float) -> vec3 {
            let own = self.csm_own_limit(ci)
            let da = self.csm_pick(self.csm_da, ci)
            let db = self.csm_pick(self.csm_db, ci)
            return vec3(min(z, own.x) * da + db, z * da + db, own.y)
        }
        csm_visibility_rect: fn(u: float, v: float, rect: vec4, e: vec2, depths: vec3) -> float {
            let limited = self.csm_tap_rect(u, v, rect, e, depths.x)
            if depths.z > 0.0 && depths.z < 1.0 && depths.x != depths.y {
                return mix(self.csm_tap_rect(u, v, rect, e, depths.y), limited, depths.z)
            }
            return limited
        }

        // The kernel's taps on the unit disk (the centre, the four rim taps,
        // then the eight inner ones), in the rotated disk's (cs, sn) frame.
        csm_disk: fn(k: float) -> vec2 {
            if k < 0.5 { return vec2(0.0, 0.0) }
            if k < 1.5 { return vec2(-0.840, -0.074) }
            if k < 2.5 { return vec2(0.962, -0.195) }
            if k < 3.5 { return vec2(0.519, 0.767) }
            if k < 4.5 { return vec2(-0.322, -0.933) }
            if k < 5.5 { return vec2(-0.326, -0.406) }
            if k < 6.5 { return vec2(-0.696, 0.457) }
            if k < 7.5 { return vec2(0.185, -0.893) }
            if k < 8.5 { return vec2(0.896, 0.412) }
            if k < 9.5 { return vec2(-0.203, 0.621) }
            if k < 10.5 { return vec2(0.507, 0.064) }
            if k < 11.5 { return vec2(0.473, -0.480) }
            return vec2(-0.792, -0.598)
        }

        // Disk tap k (csm_disk) turned into the (cs, sn) frame at radius r
        // texels around tile uv (u, v), compared at z01 reference z against
        // the cascade's depth window (da, db) and the layer's own limit.
        csm_disk_vis: fn(k: float, r: float, z: float, u: float, v: float, rect: vec4, e: vec2, cs: vec2, sn: vec2, own: vec2, da: float, db: float) -> float {
            let d = self.csm_disk(k)
            let o = (cs * d.x + sn * d.y) * r
            return self.csm_visibility_rect(u + o.x * e.x, v + o.y * e.y, rect, e, vec3(min(z, own.x) * da + db, z * da + db, own.y))
        }

        // Filtered visibility of wp in cascade ci: 12 Poisson taps plus the
        // centre, each a hardware 2x2 compare, on a disk rotated per quarter
        // texel of the cascade's WORLD texel grid (stable on the surface while
        // the camera moves and the tile snaps under it, no temporal crawl) so
        // the kernel's taps never line up into bands. The disk radius holds a
        // roughly constant world penumbra (2.5 cm) within 1.5..3 texels, so
        // the penumbra does not jump in width at every cascade seam.
        //
        // One bias strategy: a normal offset in texel units (the receiver
        // slides off the knife edge along n, most at grazing sun) plus a
        // slope-scaled depth bias sized to the kernel (a sloped receiver's
        // depth changes by r * texel * tan(theta) across the disk). No
        // receiver-plane term: from the interpolated shading normal it
        // leaked light at creases.
        //
        // Contact hardening (csm_pcss.x >= 0.5) sizes the disk to the
        // shadow's distance from its caster, from compares alone (a depth
        // texture of every backend; no raw depth read, no extra slot). The
        // centre and four rim taps at the widest penumbra's reach find lit
        // and umbra pixels as before. A penumbra pixel then takes up to six taps
        // inside that reach, each compared at a reference moved toward the
        // sun by a stratified distance t = d_max * s^2 (s jittered in each
        // stratum): a blocker d metres above the receiver occludes the taps
        // with t < d, so the occluded share over the occluded area is
        // sqrt(d / d_max), exactly. The penumbra, d times the sun's tangent,
        // is then max_penumbra * share^2 (d_max is max_penumbra over the
        // tangent), and the 13-tap disk filters at that radius with its
        // bias sized to it. Squared strata spend the taps near contact,
        // where the width changes fastest. csm_p.z turns both the disk and
        // the strata (the temporal resolve's frame, or a still's sample).
        csm_sample: fn(ci: float, wp: vec3, n: vec3, ndl: float) -> float {
            let tw = self.csm_pick(self.csm_texel, ci)
            let zw = self.csm_pick(self.csm_zw, ci)
            let nl = clamp(ndl, 0.0, 1.0)
            let wp2 = wp + normalize(n) * (tw * (0.6 + 1.4 * (1.0 - nl)))
            let q = self.csm_proj(ci, wp2)
            let fixed = clamp(0.025 / tw, 1.5, 3.0)
            let tan_t = min(sqrt(max(1.0 - nl * nl, 0.0)) / max(nl, 0.05), 4.0)
            let rect = self.csm_rect(ci)
            let e = self.csm_texel_uv(rect)
            let u = q.x * 0.5 + 0.5
            let v = 0.5 - q.y * 0.5
            // The world texel: the tile's texel plus the tile's place on the
            // grid, wrapped at the grid's period (csm_p.w).
            let period = self.csm_p.w
            let gx = u / e.x + self.csm_pick(self.csm_gx, ci)
            let gy = self.csm_pick(self.csm_gy, ci) - v / e.y
            let cell = floor(vec2(gx - floor(gx / period) * period, gy - floor(gy / period) * period) * 4.0)
            // The disk's rotation per cell, turned by the golden angle per
            // seed (csm_p.z): a still view's averaged recordings smooth the
            // penumbra's noise out.
            let a = 6.2831853 * fract(52.9829189 * fract(dot(cell, vec2(0.06711056, 0.00583715))) + self.csm_p.z * 0.618034)
            let cs = vec2(cos(a), sin(a))
            let sn = vec2(-cs.y, cs.x)
            let pcss = self.csm_pcss.x >= 0.5
            let temporal = self.csm_pcss.x >= 1.5
            let widest = max(self.csm_pcss.w, self.csm_pcss.z)
            // If both extremes clamp to the same radius, the blocker
            // search cannot change this cascade's kernel or its bias.
            let min_r = clamp(self.csm_pcss.z / tw, 1.25, 8.0)
            let search = pcss && min_r < clamp(widest / tw, 1.25, 8.0)
            var r = fixed
            var bias_r = fixed
            if search {
                r = clamp(widest / tw, fixed, 16.0)
            } else if pcss {
                r = min_r
                bias_r = min_r
            }
            var zref = q.z - tw * (0.5 + 0.5 * bias_r * tan_t) * zw
            // The cascade's depth window and this layer's own limit hold for
            // every tap (csm_depths, taken apart once per sample).
            let own = self.csm_own_limit(ci)
            let da = self.csm_pick(self.csm_da, ci)
            let db = self.csm_pick(self.csm_db, ci)
            // Three groups of taps: the centre and the four rim taps, the
            // blocker search, the disk at the penumbra. The taps of a group
            // are independent, so a GPU issues their reads together and
            // waits once per group. Where all five of the first agree fully
            // (open ground in sun, the inside of a shadow; most pixels) the
            // rest would agree too and are skipped.
            var s = 0.0
            for k in 0..5 {
                s = s + self.csm_disk_vis(float(k), r, zref, u, v, rect, e, cs, sn, own, da, db)
            }
            if s > 4.999 { return 1.0 }
            if s < 0.001 { return 0.0 }
            if search {
                let reach = widest / max(self.csm_pcss.y, 0.0005) * zw
                let strata = fract(52.9829189 * fract(dot(cell, vec2(0.00583715, 0.06711056))) + self.csm_p.z * 0.754877)
                var samples = 6.0
                if temporal { samples = 4.0 }
                var blocked = 0.0
                for k in 0..6 {
                    if float(k) >= samples { break }
                    let t = (float(k) + strata) / samples
                    blocked = blocked + 1.0 - self.csm_disk_vis(float(k) + 5.0, r, zref - t * t * reach, u, v, rect, e, cs, sn, own, da, db)
                }
                let share = min(blocked / (samples * clamp(1.0 - s * 0.2, 0.2, 1.0)), 1.0)
                let penumbra = clamp(widest * share * share, self.csm_pcss.z, widest)
                r = clamp(penumbra / tw, 1.25, 8.0)
                zref = q.z - tw * (0.5 + 0.5 * r * tan_t) * zw
                s = 0.0
                for k in 0..5 {
                    s = s + self.csm_disk_vis(float(k), r, zref, u, v, rect, e, cs, sn, own, da, db)
                }
            }
            // With temporal accumulation the two inner quartets alternate.
            // Each carries half of the inner weight over a pair of frames.
            // Without history every frame resolves the full disk.
            var first = 5.0
            var weight = 1.0
            if temporal {
                weight = 2.0
                first = 5.0 + 4.0 * step(0.5, fract(self.csm_p.z * 0.5))
            }
            for k in 0..8 {
                if temporal && k >= 4 { break }
                s = s + weight * self.csm_disk_vis(float(k) + first, r, zref, u, v, rect, e, cs, sn, own, da, db)
            }
            return s * 0.07692308
        }

        // The ground field carries static shadows beyond the rings and under
        // cut-outs. Where both see the same caster, take its shadow only once.
        csm_ground_vis: fn(field: float, cascade: float) -> float {
            if self.csm_p.x >= 1.5 { return min(field, cascade) }
            if self.csm_p.x >= 0.5 { return cascade }
            return field
        }

        // Sun visibility: the tightest cascade that contains the point in
        // full XYZ (the slice spheres can overlap in light-space XY without
        // sharing a depth interval, so XY alone is not coverage). The outer
        // band of each cascade cross-fades into the next; the last one fades
        // out to lit instead of cutting on a hard line.
        //
        // In the play-area layout (csm_mover_ctl.x) tile 1 holds movers
        // alone: the world reads tile 0 (the static play area) and hands
        // over to the inner ring, tile 2. The movers' tile, while it holds
        // any, is read beside it and the darker visibility kept (both see a
        // mover the ring also draws). Sun visibility gates the direct terms
        // only, so a mover's shadow never darkens baked indirect light.
        csm_vis: fn(wp: vec3, n: vec3, ndl: float) -> float {
            if self.csm_p.x < 0.5 {
                return 1.0
            }
            // The tightest cascade holding the point (one projection call
            // site in a loop).
            var ci = 4.0
            var q = vec3(0.0, 0.0, 0.0)
            for c in 0..4 {
                let cf = float(c)
                if ci > 3.5 && (self.csm_mover_ctl.x < 0.5 || cf < 0.5 || cf > 1.5) {
                    let qc = self.csm_proj(cf, wp)
                    if self.csm_inside(qc, 0.99) > 0.5 {
                        ci = cf
                        q = qc
                    }
                }
            }
            var mover = 0.0
            if self.csm_mover_ctl.y > 0.5 && self.csm_inside(self.csm_proj(1.0, wp), 0.99) > 0.5 {
                mover = 1.0
            }
            if ci > 3.5 && mover < 0.5 {
                return 1.0
            }
            // This cascade, in its outer band the next one too, and the
            // movers' tile (one sample call site in a loop of at most three).
            var next = ci + 1.0
            if self.csm_mover_ctl.x > 0.5 && ci < 0.5 { next = 2.0 }
            let edge = max(abs(q.x), abs(q.y))
            var blend = 0.0
            if ci < 2.5 && edge > 0.93 && self.csm_inside(self.csm_proj(next, wp), 0.99) > 0.5 {
                blend = smoothstep(0.93, 0.99, edge)
            }
            var s = 1.0
            if ci < 3.5 { s = 0.0 }
            var m = 1.0
            for j in 0..3 {
                let jf = float(j)
                var cj = ci
                var w = 1.0 - blend
                var take = 0.0
                if jf < 0.5 && ci < 3.5 { take = 1.0 }
                if jf > 0.5 && jf < 1.5 && blend > 0.0 {
                    take = 1.0
                    cj = next
                    w = blend
                }
                // The last cascade fades out to lit before the movers' tile is
                // read, and a point the static view already holds in full
                // shadow stays there whatever the movers do (min below).
                if jf > 1.5 {
                    if ci > 2.5 && ci < 3.5 {
                        s = mix(s, 1.0, smoothstep(0.85, 0.98, edge))
                    }
                    if mover > 0.5 && s > 0.0 {
                        take = 1.0
                        cj = 1.0
                    }
                }
                if take > 0.5 {
                    let vis = self.csm_sample(cj, wp, n, ndl)
                    if jf > 1.5 { m = vis } else { s = s + vis * w }
                }
            }
            return min(s, m)
        }

        // One hardware 2x2 compare instead of the 13-tap disk: for foliage
        // and grass (swaying leaf cards overdraw several layers deep, and a
        // leaf's shadow edge never needs the soft kernel). The seam band
        // still cross-fades into the next cascade (a second tap there only),
        // or a tree's shadow on the grass would pop where its caster changes
        // from leaves to stand-in. The play area reads as in csm_vis.
        csm_vis_fast: fn(wp: vec3, n: vec3, ndl: float) -> float {
            if self.csm_p.x < 0.5 {
                return 1.0
            }
            // The tightest cascade holding the point (one projection call
            // site in a loop).
            var ci = 4.0
            var q = vec3(0.0, 0.0, 0.0)
            for c in 0..4 {
                let cf = float(c)
                if ci > 3.5 && (self.csm_mover_ctl.x < 0.5 || cf < 0.5 || cf > 1.5) {
                    let qc = self.csm_proj(cf, wp)
                    if self.csm_inside(qc, 0.99) > 0.5 {
                        ci = cf
                        q = qc
                    }
                }
            }
            var mover = 0.0
            if self.csm_mover_ctl.y > 0.5 && self.csm_inside(self.csm_proj(1.0, wp), 0.99) > 0.5 {
                mover = 1.0
            }
            if ci > 3.5 && mover < 0.5 {
                return 1.0
            }
            var next = ci + 1.0
            if self.csm_mover_ctl.x > 0.5 && ci < 0.5 { next = 2.0 }
            let edge = max(abs(q.x), abs(q.y))
            var blend = 0.0
            if ci < 2.5 && edge > 0.9 && self.csm_inside(self.csm_proj(next, wp), 0.99) > 0.5 {
                blend = smoothstep(0.9, 0.99, edge)
            }
            var s = 1.0
            if ci < 3.5 { s = 0.0 }
            var m = 1.0
            for j in 0..3 {
                let jf = float(j)
                var cj = ci
                var w = 1.0 - blend
                var take = 0.0
                if jf < 0.5 && ci < 3.5 { take = 1.0 }
                if jf > 0.5 && jf < 1.5 && blend > 0.0 {
                    take = 1.0
                    cj = next
                    w = blend
                }
                if jf > 1.5 && mover > 0.5 {
                    take = 1.0
                    cj = 1.0
                }
                if take > 0.5 {
                    let vis = self.csm_tap1(cj, wp, n, ndl)
                    if jf > 1.5 { m = vis } else { s = s + vis * w }
                }
            }
            if ci > 2.5 && ci < 3.5 {
                s = mix(s, 1.0, smoothstep(0.85, 0.98, edge))
            }
            return min(s, m)
        }

        csm_tap1: fn(ci: float, wp: vec3, n: vec3, ndl: float) -> float {
            let tw = self.csm_pick(self.csm_texel, ci)
            let nl = clamp(ndl, 0.0, 1.0)
            let q2 = self.csm_proj(ci, wp + normalize(n) * (tw * (1.0 + 1.5 * (1.0 - nl))))
            let depth = self.csm_depths(ci, q2.z - tw * 2.0 * self.csm_pick(self.csm_zw, ci))
            let rect = self.csm_rect(ci)
            return self.csm_visibility_rect(q2.x * 0.5 + 0.5, 0.5 - q2.y * 0.5, rect, self.csm_texel_uv(rect), depth)
        }

        csm_debug_view: fn(color: vec4, wp: vec3, n: vec3) -> vec4 {
            if self.csm_debug < 0.5 || self.csm_p.x < 0.5 { return color }
            // The tightest cascade's tint (red, green, blue, yellow).
            var tint = vec3(0.55, 0.55, 0.55)
            for c in 0..4 {
                let cf = 3.0 - float(c)
                if (self.csm_mover_ctl.x < 0.5 || cf < 0.5 || cf > 1.5) && self.csm_inside(self.csm_proj(cf, wp), 0.99) > 0.5 {
                    tint = vec3(1.0, 0.4, 0.35)
                    if cf > 0.5 { tint = vec3(0.35, 1.0, 0.4) }
                    if cf > 1.5 { tint = vec3(0.35, 0.45, 1.0) }
                    if cf > 2.5 { tint = vec3(1.0, 0.85, 0.3) }
                }
            }
            let nn = normalize(n)
            let vis = self.csm_vis(wp, nn, max(dot(nn, normalize(self.light_dir)), 0.0))
            return vec4(tint * (0.2 + 0.8 * vis), 1.0)
        }
    }
}
