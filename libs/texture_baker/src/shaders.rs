//! The bake's fragment programs. Every pass covers its whole target and reads
//! float textures texel by texel, so nothing depends on filtering, blending or
//! derivatives.

use makepad_draw::*;

script_mod! {
    use mod.pod.*
    use mod.math.*
    use mod.shader.*
    use mod.draw

    mod.draw.BakePass = mod.std.set_type_default() do #(BakePass::script_shader(vm)){
        ..mod.draw.DrawQuad
        alpha_blend: false
        draw_call_always: true
        color_format: @Rgba32F
        // The target's size in texels.
        target: uniform(vec2(1.0, 1.0))
        vertex: fn() {
            self.pos = self.geom.pos
            self.world = vec4(self.geom.pos.x * self.target.x, self.geom.pos.y * self.target.y, 0.0, 1.0)
            self.vertex_pos = vec4(self.geom.pos.x * 2.0 - 1.0, 1.0 - self.geom.pos.y * 2.0, 0.0, 1.0)
        }
        // v on the period p, for whole v and p.
        around: fn(v: f32, p: f32) -> f32 {
            var r = v - p * floor(v / p)
            if r >= p { r = r - p }
            if r < 0.0 { r = r + p }
            return r
        }
    }

    // ---- the fused recipe pass ----------------------------------------
    // Arithmetic follows the CPU evaluator operation by operation, and
    // precise_math keeps the two within a rounding of each other.
    mod.draw.BakeRun = mod.std.set_type_default() do #(BakeRun::script_shader(vm)){
        ..mod.draw.BakePass
        precise_math: true
        data: texture_2d(float)
        s0: texture_2d(float)
        s1: texture_2d(float)
        s2: texture_2d(float)
        s3: texture_2d(float)
        s4: texture_2d(float)
        s5: texture_2d(float)
        // 1 / the data texture's size.
        data_inv: uniform(vec2(1.0, 1.0))
        // x: the first instruction's texel, y: how many.
        code: uniform(vec2(0.0, 0.0))

        datum: fn(i: f32) -> vec4 {
            let y = floor(i * 0.0009765625)
            return self.data.sample_nearest(vec2(i - y * 1024.0 + 0.5, y + 0.5) * self.data_inv, 0.0)
        }
        tile: fn(slot: f32, x: f32, y: f32) -> vec4 {
            let n = self.target.x
            let uv = vec2(self.around(x, n) + 0.5, self.around(y, n) + 0.5) / n
            if slot < 0.5 { return self.s0.sample_nearest(uv, 0.0) }
            if slot < 1.5 { return self.s1.sample_nearest(uv, 0.0) }
            if slot < 2.5 { return self.s2.sample_nearest(uv, 0.0) }
            if slot < 3.5 { return self.s3.sample_nearest(uv, 0.0) }
            if slot < 4.5 { return self.s4.sample_nearest(uv, 0.0) }
            return self.s5.sample_nearest(uv, 0.0)
        }
        between: fn(a: f32, b: f32, t: f32) -> f32 { return a + (b - a) * t }
        smooth: fn(lo: f32, hi: f32, x: f32) -> f32 {
            if hi <= lo {
                if x >= hi { return 1.0 }
                return 0.0
            }
            let t = clamp((x - lo) / (hi - lo), 0.0, 1.0)
            return t * t * (3.0 - 2.0 * t)
        }
        fade: fn(t: f32) -> f32 { return t * t * t * (t * (t * 6.0 - 15.0) + 10.0) }
        // A tile's value between texels.
        lerped: fn(slot: f32, x: f32, y: f32) -> f32 {
            let fx = floor(x)
            let fy = floor(y)
            let a = self.between(self.tile(slot, fx, fy).x, self.tile(slot, fx + 1.0, fy).x, x - fx)
            let b = self.between(self.tile(slot, fx, fy + 1.0).x, self.tile(slot, fx + 1.0, fy + 1.0).x, x - fx)
            return self.between(a, b, y - fy)
        }

        seed: fn(hi: f32, lo: f32) -> u32 { return (u32(hi) << 16u) | u32(lo) }
        hash: fn(x: f32, y: f32, s: u32) -> u32 {
            var h = ((u32(x) * 2376512323u) ^ (u32(y) * 3625334849u)) ^ ((s * 3407524639u) ^ 2654435769u)
            h = h ^ (h >> 15u)
            h = h * 739982445u
            h = h ^ (h >> 12u)
            h = h * 695872825u
            return h ^ (h >> 15u)
        }
        rnd: fn(x: f32, y: f32, s: u32) -> f32 { return f32(self.hash(x, y, s) >> 8u) * 0.000000059604644775390625 }

        // One of sixteen unit gradients along (dx, dy): four in a quarter
        // turn, and the turn.
        slope_at: fn(x: f32, y: f32, s: u32, dx: f32, dy: f32) -> f32 {
            let k = self.hash(x, y, s)
            let step = k & 3u
            var g = vec2(1.0, 0.0)
            if step == 1u { g = vec2(0.92388, 0.38268) }
            if step == 2u { g = vec2(0.70711, 0.70711) }
            if step == 3u { g = vec2(0.38268, 0.92388) }
            let turn = (k >> 2u) & 3u
            if turn == 0u { return g.x * dx + g.y * dy }
            if turn == 1u { return g.x * dy - g.y * dx }
            if turn == 2u { return 0.0 - (g.x * dx + g.y * dy) }
            return g.y * dx - g.x * dy
        }
        gnoise: fn(u: f32, v: f32, p: f32, s: u32) -> f32 {
            let x = u * p
            let y = v * p
            let tx = x - floor(x)
            let ty = y - floor(y)
            let x0 = self.around(floor(x), p)
            let y0 = self.around(floor(y), p)
            let x1 = self.around(x0 + 1.0, p)
            let y1 = self.around(y0 + 1.0, p)
            let a = self.slope_at(x0, y0, s, tx, ty)
            let b = self.slope_at(x1, y0, s, tx - 1.0, ty)
            let c = self.slope_at(x0, y1, s, tx, ty - 1.0)
            let d = self.slope_at(x1, y1, s, tx - 1.0, ty - 1.0)
            let fx = self.fade(tx)
            return self.between(self.between(a, b, fx), self.between(c, d, fx), self.fade(ty)) * 1.414
        }
        value_noise: fn(u: f32, v: f32, p: f32, s: u32) -> f32 {
            let x = u * p
            let y = v * p
            let x0 = self.around(floor(x), p)
            let y0 = self.around(floor(y), p)
            let x1 = self.around(x0 + 1.0, p)
            let y1 = self.around(y0 + 1.0, p)
            let fx = self.fade(x - floor(x))
            let a = self.between(self.rnd(x0, y0, s), self.rnd(x1, y0, s), fx)
            let b = self.between(self.rnd(x0, y1, s), self.rnd(x1, y1, s), fx)
            return self.between(a, b, self.fade(y - floor(y)))
        }
        // The nearest feature point: its distance, the distance to its cell's
        // border and its id.
        cellular: fn(u: f32, v: f32, count: vec2, jitter: f32, s: u32, hex: f32, border: f32) -> vec3 {
            var row = 1.0
            if hex > 0.5 { row = 0.8660254 }
            let x = u * count.x
            let y = v * count.y * row
            let ix = floor(x)
            let iy = floor(y / row)
            var points = array(vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0), vec2(0.0, 0.0))
            var nearest = vec2(0.0, 0.0)
            var cell = vec2(0.0, 0.0)
            var distance = 100000000.0
            for k in 0..25 {
                let i = f32(k)
                let dy = floor(i / 5.0)
                let c = vec2(ix + (i - dy * 5.0) - 2.0, iy + dy - 2.0)
                let h = vec2(self.around(c.x, count.x), self.around(c.y, count.y))
                var shift = 0.0
                if hex > 0.5 { shift = self.around(c.y, 2.0) * 0.5 }
                let p = vec2(c.x + 0.5 + shift + (self.rnd(h.x, h.y, s ^ 20973u) - 0.5) * jitter,
                    (c.y + 0.5 + (self.rnd(h.x, h.y, s ^ 41667u) - 0.5) * jitter) * row)
                points[k] = p
                let d = (p.x - x) * (p.x - x) + (p.y - y) * (p.y - y)
                if d < distance {
                    distance = d
                    nearest = p
                    cell = h
                }
            }
            let id = self.rnd(cell.x, cell.y, s)
            if border < 0.5 { return vec3(sqrt(distance), 0.0, id) }
            var edge = 100000000.0
            for k in 0..25 {
                let p = points[k]
                let to = p - nearest
                let len = to.x * to.x + to.y * to.y
                if len > 0.0000000001 {
                    edge = min(edge, ((p.x - x) * (p.x - x) + (p.y - y) * (p.y - y) - distance) / (2.0 * sqrt(len)))
                }
            }
            return vec3(sqrt(distance), clamp(edge * 2.0, 0.0, 1.0), id)
        }
        // A line of the brick lattice: whole i, pushed about by its jitter.
        line: fn(i: f32, x: f32, y: f32, jitter: f32, s: u32) -> f32 { return i + (self.rnd(x, y, s) - 0.5) * jitter * 0.5 }
        // Border distance and id of a brick, tile or plank.
        rectangular: fn(u: f32, v: f32, kind: f32, count: vec2, jitter: f32, s: u32) -> vec2 {
            let y = v * count.y
            var row = floor(y)
            if y < self.line(row, 0.0, self.around(row, count.y), jitter, s ^ 13u) {
                row = row - 1.0
            } else if y >= self.line(row + 1.0, 0.0, self.around(row + 1.0, count.y), jitter, s ^ 13u) {
                row = row + 1.0
            }
            let r = self.around(row, count.y)
            var shift = 0.0
            if kind > 1.5 { shift = self.rnd(r, 0.0, s ^ 19u) } else if kind > 0.5 { shift = self.around(row, 2.0) * 0.5 }
            let x = u * count.x + shift
            var col = floor(x)
            if x < self.line(col, self.around(col, count.x), r, jitter, s ^ 17u) {
                col = col - 1.0
            } else if x >= self.line(col + 1.0, self.around(col + 1.0, count.x), r, jitter, s ^ 17u) {
                col = col + 1.0
            }
            let x0 = self.line(col, self.around(col, count.x), r, jitter, s ^ 17u)
            let x1 = self.line(col + 1.0, self.around(col + 1.0, count.x), r, jitter, s ^ 17u)
            let y0 = self.line(row, 0.0, r, jitter, s ^ 13u)
            let y1 = self.line(row + 1.0, 0.0, self.around(row + 1.0, count.y), jitter, s ^ 13u)
            let tx = (x - x0) / (x1 - x0)
            let ty = (y - y0) / (y1 - y0)
            let edge = 2.0 * min(min(tx, 1.0 - tx), min(ty, 1.0 - ty))
            return vec2(clamp(edge, 0.0, 1.0), self.rnd(self.around(col, count.x), r, s))
        }
        speckle: fn(u: f32, v: f32, q: vec4, s: u32) -> f32 {
            let p = q.x
            let x = u * p
            let y = v * p
            var ink = 0.0
            for k in 0..9 {
                let i = f32(k)
                let dy = floor(i / 3.0)
                let c = vec2(floor(x) + (i - dy * 3.0) - 1.0, floor(y) + dy - 1.0)
                let hx = self.around(c.x, p)
                let hy = self.around(c.y, p)
                if self.rnd(hx, hy, s) < q.y {
                    let px = c.x + 0.2 + self.rnd(hx, hy, s ^ 31u) * 0.6
                    let py = c.y + 0.2 + self.rnd(hx, hy, s ^ 37u) * 0.6
                    ink = max(ink, 1.0 - self.smooth(q.z, q.w, sqrt((px - x) * (px - x) + (py - y) * (py - y))))
                }
            }
            return ink
        }
        // The darkest stamp on this texel of the strokes near its cell.
        strokes: fn(g: vec2, first: f32, grid: f32, drips: f32) -> f32 {
            let n = self.target.x
            let cell = floor(g * grid / n)
            let head = self.datum(first + cell.y * grid + cell.x)
            let entries = u32(head.y)
            var ink = 0.0
            for k in 0u..entries {
                let entry = self.datum(head.x + f32(k))
                let a = self.datum(entry.x)
                let b = self.datum(entry.x + 1.0)
                let p = g + entry.yz
                let nearest = ((p.x - a.x) * b.x + (p.y - a.y) * b.y) / a.z * a.w
                // A drip narrows and fades as it runs, so an earlier stamp can
                // be darker than the nearest one; a scratch's stamps are alike.
                var step = floor(nearest)
                if drips > 0.5 { step = floor(nearest - (0.004 * n + 0.5) * a.w / a.z) }
                step = clamp(step, 0.0, a.w)
                let last = clamp(floor(nearest) + 1.0, 0.0, a.w)
                loop {
                    if step > last { break }
                    let t = step / a.w
                    var radius = 0.0015 * n + 0.5
                    var strength = 1.0
                    if drips > 0.5 {
                        radius = 0.004 * (1.0 - t * 0.7) * n + 0.5
                        strength = 1.0 - t * 0.65
                    }
                    let dx = p.x - (a.x + b.x * a.z * t)
                    let dy = p.y - (a.y + b.y * a.z * t)
                    ink = max(ink, (1.0 - self.smooth(radius * 0.2, radius, sqrt(dx * dx + dy * dy))) * strength)
                    step = step + 1.0
                }
            }
            return ink
        }
        colorize: fn(v: f32, first: f32, count: f32) -> vec4 {
            var low = self.datum(first)
            if v <= low.w { return vec4(low.xyz, 0.0) }
            var i = 1.0
            loop {
                if i >= count { break }
                let high = self.datum(first + i)
                if v <= high.w { return vec4(low.xyz + (high.xyz - low.xyz) * ((v - low.w) / (high.w - low.w)), 0.0) }
                low = high
                i = i + 1.0
            }
            return vec4(low.xyz, 0.0)
        }
        blend: fn(a: f32, b: f32, mask: f32, mode: f32, amount: f32) -> f32 {
            var to = b
            var weight = mask * amount
            if mode > 5.5 {
                to = self.between(a, b, self.smooth(0.0 - amount * 0.5, amount * 0.5, b - a))
                weight = mask
            } else if mode > 4.5 {
                if a < 0.5 { to = 2.0 * a * b } else { to = 1.0 - 2.0 * (1.0 - a) * (1.0 - b) }
            } else if mode > 3.5 {
                to = min(a, b)
            } else if mode > 2.5 {
                to = max(a, b)
            } else if mode > 1.5 {
                to = a * b
            } else if mode > 0.5 {
                to = min(a + b, 1.0)
            }
            return self.between(a, to, weight)
        }
        linear: fn(c: f32) -> f32 {
            if c <= 0.04045 { return c / 12.92 }
            return pow((c + 0.055) / 1.055, 2.4)
        }
        power: fn(v: f32, e: f32) -> f32 {
            if v <= 0.0 { return 0.0 }
            return pow(v, e)
        }
        // An operation that makes a field from the texel's place alone.
        generate: fn(op: f32, at: f32, slot_a: f32, slot_b: f32, g: vec2) -> vec4 {
            let n = self.target.x
            let u = g.x / n
            let v = g.y / n
            let q = self.datum(at + 1.0)
            if op < 11.5 { return vec4(self.value_noise(u, v, q.x, self.seed(q.y, q.z)), 0.0, 0.0, 0.0) }
            if op < 12.5 {
                var sum = 0.0
                var weight = 0.0
                var amp = 1.0
                var freq = q.x
                var s = self.seed(q.y, q.z)
                let octaves = u32(q.w)
                for k in 0u..octaves {
                    sum = sum + amp * self.gnoise(u, v, freq, s)
                    weight = weight + amp
                    freq = freq * 2.0
                    amp = amp * 0.5
                    s = s + 7919u
                }
                return vec4(clamp(0.5 + self.datum(at + 2.0).x * sum / weight, 0.0, 1.0), 0.0, 0.0, 0.0)
            }
            if op < 13.5 { return vec4(min(self.cellular(u, v, vec2(q.x, q.x), 1.0, self.seed(q.y, q.z), 0.0, 0.0).x, 1.0), 0.0, 0.0, 0.0) }
            if op < 14.5 {
                let w = self.datum(at + 2.0)
                let s = self.seed(w.x, w.y)
                var cell = vec2(0.0, 0.0)
                if q.x > 2.5 {
                    cell = self.cellular(u, v, q.yz, q.w, s, q.x - 3.0, self.datum(at + 3.0).x).yz
                } else {
                    cell = self.rectangular(u, v, q.x, q.yz, q.w, s)
                }
                return vec4(self.smooth(w.z, w.z + w.w * (1.0 - w.z), cell.x), cell.y, cell.x, 0.0)
            }
            if op < 15.5 {
                let tx = 0.5 - abs(2.0 * u - 1.0)
                let ty = 0.5 - abs(2.0 * v - 1.0)
                return vec4(clamp(0.5 + (q.x * tx + q.y * ty) / (abs(q.x) + abs(q.y)), 0.0, 1.0), 0.0, 0.0, 0.0)
            }
            if op < 16.5 {
                let w = self.datum(at + 2.0)
                return vec4(self.speckle(u, v, q, self.seed(w.x, w.y)), 0.0, 0.0, 0.0)
            }
            if op < 17.5 { return vec4(self.strokes(g, q.x, q.y, q.z), 0.0, 0.0, 0.0) }
            if op < 18.5 { return vec4(1.0 - self.smooth(0.0, q.w, self.cellular(u, v, vec2(q.x, q.x), 1.0, self.seed(q.y, q.z), 0.0, 1.0).y), 0.0, 0.0, 0.0) }
            if op < 19.5 {
                // The second axis reads the driver mirrored in the diagonal.
                let x = g.x + (self.tile(slot_b, g.x, g.y).x - 0.5) * q.x * n
                let y = g.y + (self.tile(slot_b, g.y, g.x).x - 0.5) * q.x * n
                return vec4(self.lerped(slot_a, x, y), 0.0, 0.0, 0.0)
            }
            let dx = (self.tile(slot_b, g.x + 1.0, g.y).x - self.tile(slot_b, g.x - 1.0, g.y).x) * n * 0.5
            let dy = (self.tile(slot_b, g.x, g.y + 1.0).x - self.tile(slot_b, g.x, g.y - 1.0).x) * n * 0.5
            let scale = q.x * n / (1.0 + sqrt(dx * dx + dy * dy))
            var sum = 0.0
            for k in 0..8 {
                let t = f32(k) / 7.0
                sum = sum + self.lerped(slot_a, g.x + dx * scale * t, g.y + dy * scale * t)
            }
            return vec4(sum / 8.0, 0.0, 0.0, 0.0)
        }
        fragment: fn() {
            let g = floor(self.world.xy)
            var r = array(vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0))
            let count = u32(self.code.y)
            for pc in 0u..count {
                let at = self.code.x + f32(pc) * 4.0
                let head = self.datum(at)
                let op = head.x
                var out = vec4(0.0, 0.0, 0.0, 0.0)
                if op > 10.5 {
                    out = self.generate(op, at, head.z, head.w, g)
                } else if op < 0.5 {
                    out = self.tile(head.z, g.x, g.y)
                } else {
                    let q = self.datum(at + 1.0)
                    let a = r[u32(head.z)]
                    let b = r[u32(max(head.w, 0.0))]
                    if op < 1.5 {
                        out = q
                    } else if op < 2.5 {
                        if head.w > 0.5 { out = a } else { out = vec4(dot(a, q), 0.0, 0.0, 0.0) }
                    } else if op < 3.5 {
                        var mask = 1.0
                        if q.x >= 0.0 { mask = r[u32(q.x)].x }
                        out.x = clamp(self.blend(a.x, b.x, mask, q.y, q.z), 0.0, 1.0)
                    } else if op < 4.5 {
                        out.x = clamp(self.power(clamp((a.x - q.x) / (q.y - q.x), 0.0, 1.0), q.z), 0.0, 1.0)
                    } else if op < 5.5 {
                        out.x = clamp(1.0 - a.x, 0.0, 1.0)
                    } else if op < 6.5 {
                        out.x = self.smooth(q.x, q.y, a.x)
                    } else if op < 7.5 {
                        out = self.colorize(a.x, q.x, q.y)
                    } else if op < 8.5 {
                        out = a + (b - a) * r[u32(q.x)].x
                    } else if op < 9.5 {
                        out = vec4(a.x, b.x, 0.0, 0.0)
                    } else {
                        out = vec4(self.linear(a.x), self.linear(a.y), self.linear(a.z), 1.0)
                        if head.w >= 0.0 { out.w = b.x }
                    }
                }
                r[u32(head.y)] = out
            }
            self.fb0 = r[0]
        }
    }

    // ---- one digit of a box blur ----------------------------------------
    mod.draw.BakeBlur = mod.std.set_type_default() do #(BakeBlur::script_shader(vm)){
        ..mod.draw.BakePass
        precise_math: true
        source: texture_2d(float)
        // (1, 0) along rows, (0, 1) down columns.
        along: uniform(vec2(1.0, 0.0))
        // x: samples between taps, y: taps to add, z: samples added so far,
        // w: 1 on an axis's first digit.
        digit: uniform(vec4(1.0, 0.0, 0.0, 1.0))
        // x: how far back the box starts, y: 1 / its samples, z: 1 on the last digit.
        finish: uniform(vec4(0.0, 1.0, 0.0, 0.0))
        at: fn(g: vec2, by: f32) -> vec2 {
            let n = self.target.x
            let p = g + self.along * by
            return self.source.sample_nearest(vec2(self.around(p.x, n) + 0.5, self.around(p.y, n) + 0.5) / n, 0.0).xy
        }
        fragment: fn() {
            let g = floor(self.world.xy)
            let from = 0.0 - self.finish.x
            var box = 0.0
            if self.digit.w < 0.5 { box = self.at(g, from).y }
            for k in 0..16 {
                if f32(k) >= self.digit.y { break }
                box = box + self.at(g, from + self.digit.z + f32(k) * self.digit.x).x
            }
            if self.finish.z > 0.5 {
                self.fb0 = vec4(clamp(box * self.finish.y, 0.0, 1.0), 0.0, 0.0, 0.0)
                return
            }
            var run = 0.0
            for k in 0..16 { run = run + self.at(g, f32(k) * self.digit.x).x }
            self.fb0 = vec4(run, box, 0.0, 0.0)
        }
    }

    // ---- what the height says: normals, or occlusion and roughness --------
    mod.draw.BakeSurface = mod.std.set_type_default() do #(BakeSurface::script_shader(vm)){
        ..mod.draw.BakePass
        fields: texture_2d(float)
        // x: 0 normals and height, 1 occlusion and roughness to the fourth;
        // y: the relief's depth in tiles, z: 1 for the roughness in place of the height.
        surface: uniform(vec4(0.0, 0.01, 0.0, 0.0))
        at: fn(x: f32, y: f32) -> vec2 {
            let n = self.target.x
            return self.fields.sample_nearest(vec2(self.around(x, n) + 0.5, self.around(y, n) + 0.5) / n, 0.0).xy
        }
        fragment: fn() {
            let n = self.target.x
            let g = floor(self.world.xy)
            let here = self.at(g.x, g.y)
            if self.surface.x < 0.5 {
                let k = self.surface.y * n * 0.5
                let dx = (self.at(g.x + 1.0, g.y).x - self.at(g.x - 1.0, g.y).x) * k
                let dy = (self.at(g.x, g.y + 1.0).x - self.at(g.x, g.y - 1.0).x) * k
                // Scaled first: any authored strength stays finite.
                let most = max(max(abs(dx), abs(dy)), 1.0)
                let v = vec3(0.0 - dx / most, dy / most, 1.0 / most)
                var beside = here.x
                if self.surface.z > 0.5 { beside = here.y }
                self.fb0 = vec4(v / sqrt(dot(v, v)), beside)
                return
            }
            // The sky each of eight directions leaves open: the squared cosine
            // of the horizon's height over three rings.
            var open = 0.0
            for d in 0..8 {
                let i = f32(d)
                let half = floor(i * 0.5)
                var way = vec2(1.0, 0.0)
                if i - half * 2.0 > 0.5 { way = vec2(0.70710678, 0.70710678) }
                if half > 2.5 { way = vec2(way.y, 0.0 - way.x) } else if half > 1.5 { way = vec2(0.0 - way.x, 0.0 - way.y) } else if half > 0.5 { way = vec2(0.0 - way.y, way.x) }
                var horizon = 0.0
                var ring = max(n * 0.00390625, 1.0)
                for k in 0..3 {
                    let to = floor(way * ring + vec2(0.5, 0.5))
                    horizon = max(horizon, (self.at(g.x + to.x, g.y + to.y).x - here.x) * self.surface.y * n / sqrt(dot(to, to)))
                    ring = ring * 3.0
                }
                open = open + 1.0 / (1.0 + horizon * horizon)
            }
            let r = here.y * here.y
            self.fb0 = vec4(open * 0.125, r * r, 0.0, 0.0)
        }
    }

    // ---- several mip levels at once --------------------------------------
    // Level j of a source of side s is its (s / 2^j)-sided average, stacked
    // down the target from row s - s / 2^(j - 1).
    mod.draw.BakeMips = mod.std.set_type_default() do #(BakeMips::script_shader(vm)){
        ..mod.draw.BakePass
        source: texture_2d(float)
        // xy: 1 / the source's size, z: the row its level starts at, w: that level's side.
        from: uniform(vec4(1.0, 1.0, 0.0, 1.0))
        // x: levels to make, y: 1 to weight colour by coverage.
        make: uniform(vec4(1.0, 0.0, 0.0, 0.0))
        fragment: fn() {
            let g = floor(self.world.xy)
            var side = self.from.w * 0.5
            var top = 0.0
            var taps = 2.0
            var level = 1.0
            loop {
                if g.y < top + side || level >= self.make.x { break }
                top = top + side
                side = side * 0.5
                taps = taps * 2.0
                level = level + 1.0
            }
            if g.x >= side || g.y >= top + side {
                self.fb0 = vec4(0.0, 0.0, 0.0, 0.0)
                return
            }
            let corner = vec2(g.x, g.y - top) * taps + vec2(0.5, self.from.z + 0.5)
            var sum = vec4(0.0, 0.0, 0.0, 0.0)
            var weight = 0.0
            let count = u32(taps)
            for y in 0u..count {
                for x in 0u..count {
                    let c = self.source.sample_nearest((corner + vec2(f32(x), f32(y))) * self.from.xy, 0.0)
                    var w = 1.0
                    if self.make.y > 0.5 { w = c.w * 0.999 + 0.001 }
                    sum = sum + vec4(c.xyz * w, c.w)
                    weight = weight + w
                }
            }
            self.fb0 = vec4(sum.xyz / weight, sum.w / (taps * taps))
        }
    }

    // ---- the finished maps, as texels -------------------------------------
    // Every encoder writes a whole mip chain, level after level, along the
    // rows of one target. RGBA8 is the plain one: a texel per texel.
    mod.draw.BakeTexels = mod.std.set_type_default() do #(BakeTexels::script_shader(vm)){
        ..mod.draw.BakePass
        color_format: @Bgra8NoBlend
        // A map as its full level, levels 1 and 2, 3 to 6, and the rest; b
        // holds the normals an occlusion and roughness map folds in.
        a0: texture_2d(float)
        a1: texture_2d(float)
        a2: texture_2d(float)
        a3: texture_2d(float)
        b0: texture_2d(float)
        b1: texture_2d(float)
        b2: texture_2d(float)
        b3: texture_2d(float)
        // x: the full level's side; y: 0 colour, 1 normals, 2 occlusion,
        // roughness and metal, 3 normals and roughness; z: the metal.
        map: uniform(vec4(1.0, 0.0, 0.0, 0.0))

        side_of: fn(level: f32) -> f32 {
            var m = self.map.x
            for k in 0..14 {
                if f32(k) >= level { break }
                m = m * 0.5
            }
            return m
        }
        // Where a texel of a level past the first is in the stack it is in.
        stacked: fn(x: f32, y: f32, side: f32, full: f32) -> vec2 {
            return vec2((x + 0.5) / (full * 0.5), (y + full - 2.0 * side + 0.5) / full)
        }
        read_a: fn(level: f32, side: f32, x: f32, y: f32) -> vec4 {
            let n = self.map.x
            if level < 0.5 { return self.a0.sample_nearest(vec2(x + 0.5, y + 0.5) / n, 0.0) }
            if level < 2.5 { return self.a1.sample_nearest(self.stacked(x, y, side, n), 0.0) }
            if level < 6.5 { return self.a2.sample_nearest(self.stacked(x, y, side, n * 0.25), 0.0) }
            return self.a3.sample_nearest(self.stacked(x, y, side, n * 0.015625), 0.0)
        }
        read_b: fn(level: f32, side: f32, x: f32, y: f32) -> vec4 {
            let n = self.map.x
            if level < 0.5 { return self.b0.sample_nearest(vec2(x + 0.5, y + 0.5) / n, 0.0) }
            if level < 2.5 { return self.b1.sample_nearest(self.stacked(x, y, side, n), 0.0) }
            if level < 6.5 { return self.b2.sample_nearest(self.stacked(x, y, side, n * 0.25), 0.0) }
            return self.b3.sample_nearest(self.stacked(x, y, side, n * 0.015625), 0.0)
        }
        srgb: fn(c: f32) -> f32 {
            if c <= 0.0031308 { return c * 12.92 }
            return 1.055 * pow(c, 0.4166666667) - 0.055
        }
        // The texel a map holds, 0..1.
        texel: fn(level: f32, side: f32, x: f32, y: f32) -> vec4 {
            let a = self.read_a(level, side, x, y)
            if self.map.y < 0.5 { return vec4(self.srgb(a.x), self.srgb(a.y), self.srgb(a.z), a.w) }
            if self.map.y < 1.5 || self.map.y > 2.5 { return vec4(a.xyz / max(sqrt(dot(a.xyz, a.xyz)), 0.000001) * 0.5 + vec3(0.5, 0.5, 0.5), a.w) }
            var r4 = min(a.y, 1.0)
            if level > 0.5 && r4 < 0.999999 {
                // Averaged normals are shorter the more they spread, and what
                // they spread is roughness (Toksvig), in Blinn-Phong powers.
                let v = self.read_b(level, side, x, y).xyz
                let len = clamp(sqrt(dot(v, v)), 0.0001, 1.0)
                let inv = r4 / (2.0 * (1.0 - r4)) + (1.0 - len) / len
                r4 = 2.0 * inv / (1.0 + 2.0 * inv)
            }
            return vec4(a.x, sqrt(sqrt(r4)), self.map.z, 1.0)
        }
        // The level holding item i when a level of side m has max(m / unit, 1)^2
        // of them: (level, m, the item's place in it).
        level_of: fn(i: f32, unit: f32) -> vec3 {
            var rest = i
            var m = self.map.x
            var level = 0.0
            loop {
                let across = max(m / unit, 1.0)
                if rest < across * across || m < 1.5 { break }
                rest = rest - across * across
                m = m * 0.5
                level = level + 1.0
            }
            return vec3(level, m, rest)
        }
        fragment: fn() {
            let g = floor(self.world.xy)
            let at = self.level_of(g.y * self.target.x + g.x, 1.0)
            let y = floor(at.z / at.y)
            if y >= at.y {
                self.fb0 = vec4(0.0, 0.0, 0.0, 0.0)
                return
            }
            // Halves round up here as they do in the encoders; a flat normal is
            // one, and GPUs store it either way.
            let c = clamp(self.texel(at.x, at.y, at.z - y * at.y, y), vec4(0.0, 0.0, 0.0, 0.0), vec4(1.0, 1.0, 1.0, 1.0))
            self.fb0 = floor(c * 255.0 + vec4(0.5, 0.5, 0.5, 0.5)) / 255.0
        }
    }

    // ---- 16-byte blocks ----------------------------------------------------
    // A block is a line through its sixteen texels and each texel's step along
    // it. The line is fitted once a block, in a pass of its own; four texels
    // of the encoded target then hold the block's bits, 32 each, little end
    // first. BC7 has a pass between the two: a block one line leaves far off
    // is tried with two, through two groups of its texels, or through its
    // colour and its coverage apart.
    //
    // A fitted block is two endpoints: x and y their colour, 24 bits, z and w
    // their coverage. Two lines are x below zero and four 7-bit colours, the
    // way the texels part above the bits of z and w; or two colours and two
    // coverages, with how they share the bits above y's and the error above z's.
    mod.draw.BakeBlocks = mod.std.set_type_default() do #(BakeBlocks::script_shader(vm)){
        ..mod.draw.BakeTexels
        // The fitted blocks, 1 / their target's size and its width.
        lines: texture_2d(float)
        lines_at: uniform(vec4(1.0, 1.0, 1.0, 0.0))
        // x, y: rounds of fitting and ways of parting to try (a driver that
        // knew them would unroll every loop into the one round it); z: the way
        // of sharing bits to try.
        trials: uniform(vec4(4.0, 16.0, 0.0, 0.0))
        bytes: fn(w: u32) -> vec4 {
            return vec4(f32(w & 255u), f32((w >> 8u) & 255u), f32((w >> 16u) & 255u), f32(w >> 24u)) / 255.0
        }
        // The part of `v`, laid from bit `at` of the block, in one word of it.
        put: fn(word: f32, at: f32, v: u32) -> u32 {
            let s = at - word * 32.0
            if s >= 32.0 || s + 32.0 <= 0.0 { return 0u }
            if s >= 0.0 { return v << u32(s) }
            return v >> u32(0.0 - s)
        }
        // A block's texel k, 0..255. A level under a block wide repeats.
        block_texel: fn(at: vec3, bx: f32, by: f32, k: f32) -> vec4 {
            let y = floor(k * 0.25)
            let c = floor(self.texel(at.x, at.y, self.around(bx * 4.0 + k - y * 4.0, at.y), self.around(by * 4.0 + y, at.y)) * 255.0 + vec4(0.5, 0.5, 0.5, 0.5))
            // Normals keep x and y; z follows from them.
            if self.map.y > 0.5 && self.map.y < 1.5 { return vec4(clamp(c.x, 0.0, 255.0), clamp(c.y, 0.0, 255.0), 255.0, 255.0) }
            if self.map.y > 2.5 { return clamp(vec4(c.x, c.y, 255.0, c.w), vec4(0.0, 0.0, 0.0, 0.0), vec4(255.0, 255.0, 255.0, 255.0)) }
            return clamp(c, vec4(0.0, 0.0, 0.0, 0.0), vec4(255.0, 255.0, 255.0, 255.0))
        }
        line_of: fn(block: f32) -> vec4 {
            let y = floor(block / self.lines_at.z)
            return self.lines.sample_nearest(vec2(block - y * self.lines_at.z + 0.5, y + 0.5) * self.lines_at.xy, 0.0)
        }
        // Three whole numbers under `base` as one.
        join: fn(v: vec3, base: f32) -> f32 { return v.x + (v.y + v.z * base) * base }
        parted_from: fn(v: f32, base: f32) -> vec3 {
            let yz = floor(v / base)
            let z = floor(yz / base)
            return vec3(v - yz * base, yz - z * base, z)
        }
        // The strongest direction of a symmetric matrix, by power iteration.
        strongest: fn(c0: vec3, c1: vec3, c2: vec3, rounds: u32) -> vec3 {
            var axis = c0
            var most = c0.x
            if c1.y > most {
                axis = c1
                most = c1.y
            }
            if c2.z > most { axis = c2 }
            for k in 0u..rounds {
                axis = axis / max(max(abs(axis.x), abs(axis.y)), max(abs(axis.z), 0.00000001))
                axis = c0 * axis.x + c1 * axis.y + c2 * axis.z
            }
            return axis / max(sqrt(dot(axis, axis)), 0.00000001)
        }
        // The squared distance a group keeps from its line.
        off_line: fn(c0: vec3, c1: vec3, c2: vec3) -> f32 {
            let axis = self.strongest(c0, c1, c2, 4u)
            return max(c0.x + c1.y + c2.z - dot(axis, c0 * axis.x + c1 * axis.y + c2 * axis.z), 0.0)
        }
        // Seven bits a channel; `low` 0 or 1 fixes the last of them, and
        // below 0 leaves it free.
        seven: fn(e: vec3, low: f32) -> vec3 {
            let v = clamp(e, vec3(0.0, 0.0, 0.0), vec3(255.0, 255.0, 255.0)) * (127.0 / 255.0)
            var q = floor(v + vec3(0.5, 0.5, 0.5))
            if low >= 0.0 { q = clamp(floor((v - vec3(low, low, low)) * 0.5 + vec3(0.5, 0.5, 0.5)), vec3(0.0, 0.0, 0.0), vec3(63.0, 63.0, 63.0)) * 2.0 + vec3(low, low, low) }
            return q * 2.0 + floor(q / 64.0)
        }

        // Five bits a channel.
        five: fn(e: vec3) -> vec3 {
            let q = floor(clamp(e, vec3(0.0, 0.0, 0.0), vec3(255.0, 255.0, 255.0)) * (31.0 / 255.0) + vec3(0.5, 0.5, 0.5))
            return q * 8.0 + floor(q * 0.25)
        }

        // A way to part the texels in two: the second group's texels in the
        // low 16 bits, then its anchor texel and the number of the way.
        parted: fn(way: u32) -> u32 {
            let ways = array(1035468u, 2066568u, 3141358u, 4189384u, 14679808u, 15728624u, 16773120u, 17957006u, 19427584u, 27420262u, 30937072u, 34581162u, 35647728u, 37237708u, 46295446u, 55560502u)
            return ways[way]
        }
        // Step k's place on a sixteen-step line, in 64ths.
        weight: fn(k: f32) -> f32 { return floor(k * 64.0 / 15.0 + 0.5) }
        // The nearest endpoint the format can hold (0..255).
        snap: fn(e: vec4, opaque: f32) -> vec4 { return floor(clamp(e, vec4(0.0, 0.0, 0.0, 0.0), vec4(255.0, 255.0, 255.0, 255.0)) + vec4(0.5, 0.5, 0.5, 0.5)) }
        // 1 when the format wants the endpoints the other way round.
        turned: fn(e0: vec4, e1: vec4, k0: u32) -> f32 { return 0.0 }
        // A word of the block; `lo` and `hi` hold four bits a texel.
        word_of: fn(word: f32, e0: vec4, e1: vec4, lo: u32, hi: u32, opaque: f32) -> u32 { return 0u }
        // The same of a two-line block, with coverage's steps in s2 and s3.
        two_word: fn(word: f32, opaque: f32, way: u32, kind: f32, a0: vec3, a1: vec3, b0: vec3, b1: vec3, s0: u32, s1: u32, s2: u32, s3: u32) -> u32 { return 0u }
        // What a line runs through: colour, or coverage.
        share: fn(c: vec4, second: f32, opaque: f32) -> vec3 {
            if opaque < 0.5 && second > 0.5 { return vec3(c.w, 0.0, 0.0) }
            return c.xyz
        }
        // The last step of a line: seven for a group; colour and coverage have
        // three each (kind 0), or one of the two seven (coverage in kind 1,
        // colour in kind 2).
        last_of: fn(kind: f32, second: f32, opaque: f32) -> f32 {
            if opaque > 0.5 { return 7.0 }
            if kind > 1.5 && second < 0.5 { return 7.0 }
            if kind > 0.5 && kind < 1.5 && second > 0.5 { return 7.0 }
            return 3.0
        }
        // A 7-bit colour of a fitted two-line block, 0..255.
        seventh: fn(v: f32) -> vec3 {
            let q = self.parted_from(v - floor(v / 2097152.0) * 2097152.0, 128.0)
            return q * 2.0 + floor(q / 64.0)
        }

        fragment: fn() {
            let g = floor(self.world.xy)
            let i = g.y * self.target.x + g.x
            let block = floor(i * 0.25)
            let word = i - block * 4.0
            let at = self.level_of(block, 4.0)
            let across = max(at.y * 0.25, 1.0)
            let by = floor(at.z / across)
            if by >= across {
                self.fb0 = vec4(0.0, 0.0, 0.0, 0.0)
                return
            }
            let bx = at.z - by * across
            var p = array(vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0))
            var least = 255.0
            for k in 0..16 {
                let c = self.block_texel(at, bx, by, f32(k))
                p[k] = c
                least = min(least, c.w)
            }
            var opaque = 0.0
            if least >= 254.5 { opaque = 1.0 }
            let line = self.line_of(block)
            if line.x < 0.0 {
                var way = 0u
                if opaque > 0.5 { way = self.parted(u32(floor(line.z / 2097152.0) + floor(line.w / 2097152.0) * 8.0)) }
                var a0 = self.seventh(0.0 - 1.0 - line.x)
                var a1 = self.seventh(line.y)
                var b0 = vec3(line.z - floor(line.z / 256.0) * 256.0, 0.0, 0.0)
                var b1 = vec3(line.w, 0.0, 0.0)
                var kind = 0.0
                var anchor = 0u
                if opaque < 0.5 {
                    kind = floor(line.y / 2097152.0)
                    if kind > 0.5 {
                        a0 = self.five(a0)
                        a1 = self.five(a1)
                    }
                } else {
                    b0 = self.seventh(line.z)
                    b1 = self.seventh(line.w)
                    anchor = (way >> 16u) & 15u
                }
                // A line's anchor texel lies in its first half, so that its
                // step is stored a bit short.
                if dot(p[0].xyz - a0, a1 - a0) > dot(a1 - a0, a1 - a0) * 0.5 {
                    let swap = a0
                    a0 = a1
                    a1 = swap
                }
                if dot(self.share(p[anchor], 1.0, opaque) - b0, b1 - b0) > dot(b1 - b0, b1 - b0) * 0.5 {
                    let swap = b0
                    b0 = b1
                    b1 = swap
                }
                let a_last = self.last_of(kind, 0.0, opaque)
                let b_last = self.last_of(kind, 1.0, opaque)
                let a_inv = a_last / max(dot(a1 - a0, a1 - a0), 0.0001)
                let b_inv = b_last / max(dot(b1 - b0, b1 - b0), 0.0001)
                var steps = array(0u, 0u, 0u, 0u)
                for k in 0..16 {
                    var a = clamp(floor(dot(p[k].xyz - a0, a1 - a0) * a_inv + 0.5), 0.0, a_last)
                    var b = clamp(floor(dot(self.share(p[k], 1.0, opaque) - b0, b1 - b0) * b_inv + 0.5), 0.0, b_last)
                    if k == 0 { a = min(a, floor(a_last * 0.5)) }
                    if u32(k) == anchor { b = min(b, floor(b_last * 0.5)) }
                    let half = u32(k) >> 3u
                    let by_four = (u32(k) & 7u) * 4u
                    if opaque > 0.5 {
                        if ((way >> u32(k)) & 1u) == 1u { a = b }
                    } else {
                        steps[half + 2u] = steps[half + 2u] | (u32(b) << by_four)
                    }
                    steps[half] = steps[half] | (u32(a) << by_four)
                }
                self.fb0 = self.bytes(self.two_word(word, opaque, way, kind, a0, a1, b0, b1, steps[0], steps[1], steps[2], steps[3]))
                return
            }
            var e0 = vec4(self.parted_from(line.x, 256.0), line.z)
            var e1 = vec4(self.parted_from(line.y, 256.0), line.w)
            let d = e1 - e0
            let inv = 15.0 / max(dot(d, d), 0.0001)
            var lo = 0u
            var hi = 0u
            for k in 0..8 {
                let s = u32(k) * 4u
                lo = lo | (u32(clamp(floor(dot(p[k] - e0, d) * inv + 0.5), 0.0, 15.0)) << s)
                hi = hi | (u32(clamp(floor(dot(p[k + 8] - e0, d) * inv + 0.5), 0.0, 15.0)) << s)
            }
            if self.turned(e0, e1, lo & 15u) > 0.5 {
                let swap = e0
                e0 = e1
                e1 = swap
                lo = lo ^ 4294967295u
                hi = hi ^ 4294967295u
            }
            self.fb0 = self.bytes(self.word_of(word, e0, e1, lo, hi, opaque))
        }
    }

    // The best single line of a block, in BC7 mode 6's endpoints: seven bits
    // a channel and one shared low bit an endpoint.
    mod.draw.BakeLine = mod.std.set_type_default() do #(BakeLine::script_shader(vm)){
        ..mod.draw.BakeBlocks
        color_format: @Rgba32F
        snap: fn(e: vec4, opaque: f32) -> vec4 {
            let odd = clamp(floor((e - vec4(1.0, 1.0, 1.0, 1.0)) * 0.5 + vec4(0.5, 0.5, 0.5, 0.5)), vec4(0.0, 0.0, 0.0, 0.0), vec4(127.0, 127.0, 127.0, 127.0)) * 2.0 + vec4(1.0, 1.0, 1.0, 1.0)
            // Only an odd endpoint reaches full coverage.
            if opaque > 0.5 { return vec4(odd.xyz, 255.0) }
            let even = clamp(floor(e * 0.5 + vec4(0.5, 0.5, 0.5, 0.5)), vec4(0.0, 0.0, 0.0, 0.0), vec4(127.0, 127.0, 127.0, 127.0)) * 2.0
            if dot(e - even, e - even) < dot(e - odd, e - odd) { return even }
            return odd
        }
        fragment: fn() {
            let g = floor(self.world.xy)
            let block = g.y * self.target.x + g.x
            let at = self.level_of(block, 4.0)
            let across = max(at.y * 0.25, 1.0)
            let by = floor(at.z / across)
            if by >= across {
                self.fb0 = vec4(0.0, 0.0, 0.0, 0.0)
                return
            }
            let bx = at.z - by * across
            var p = array(vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0))
            var least = 255.0
            for k in 0..16 {
                let c = self.block_texel(at, bx, by, f32(k))
                p[k] = c
                least = min(least, c.w)
            }
            var opaque = 0.0
            if least >= 254.5 { opaque = 1.0 }
            var mean = vec4(0.0, 0.0, 0.0, 0.0)
            for k in 0..16 { mean = mean + p[k] * 0.0625 }
            // The line: the covariance's strongest direction, by power iteration.
            var c0 = vec4(0.0, 0.0, 0.0, 0.0)
            var c1 = vec4(0.0, 0.0, 0.0, 0.0)
            var c2 = vec4(0.0, 0.0, 0.0, 0.0)
            var c3 = vec4(0.0, 0.0, 0.0, 0.0)
            for k in 0..16 {
                let d = p[k] - mean
                c0 = c0 + d * d.x
                c1 = c1 + d * d.y
                c2 = c2 + d * d.z
                c3 = c3 + d * d.w
            }
            var axis = c0
            var most = c0.x
            if c1.y > most {
                axis = c1
                most = c1.y
            }
            if c2.z > most {
                axis = c2
                most = c2.z
            }
            if c3.w > most {
                axis = c3
                most = c3.w
            }
            var e0 = mean
            var e1 = mean
            if most > 0.0001 {
                for k in 0..8 {
                    axis = c0 * axis.x + c1 * axis.y + c2 * axis.z + c3 * axis.w
                    axis = axis / max(max(abs(axis.x), abs(axis.y)), max(abs(axis.z), max(abs(axis.w), 0.00000001)))
                }
                axis = axis / sqrt(dot(axis, axis))
                var t0 = 0.0
                var t1 = 0.0
                for k in 0..16 {
                    let t = dot(p[k] - mean, axis)
                    t0 = min(t0, t)
                    t1 = max(t1, t)
                }
                e0 = mean + axis * t0
                e1 = mean + axis * t1
            }
            // Round the endpoints, take each texel's nearest step, and solve for
            // the endpoints that suit those steps best; keep the best round.
            var best = 1000000000.0
            var b0 = e0
            var b1 = e1
            let rounds = u32(self.trials.x)
            for round in 0u..rounds {
                let q0 = self.snap(e0, opaque)
                let q1 = self.snap(e1, opaque)
                let d = q1 - q0
                let inv = 15.0 / max(dot(d, d), 0.0001)
                var error = 0.0
                var aa = 0.0
                var ab = 0.0
                var bb = 0.0
                var x0 = vec4(0.0, 0.0, 0.0, 0.0)
                var x1 = vec4(0.0, 0.0, 0.0, 0.0)
                for k in 0..16 {
                    let c = p[k]
                    let w = self.weight(clamp(floor(dot(c - q0, d) * inv + 0.5), 0.0, 15.0)) * 0.015625
                    let off = q0 + d * w - c
                    error = error + dot(off, off)
                    aa = aa + (1.0 - w) * (1.0 - w)
                    ab = ab + (1.0 - w) * w
                    bb = bb + w * w
                    x0 = x0 + c * (1.0 - w)
                    x1 = x1 + c * w
                }
                if error < best {
                    best = error
                    b0 = q0
                    b1 = q1
                }
                let det = aa * bb - ab * ab
                if det < 0.0001 { break }
                e0 = (x0 * bb - x1 * ab) / det
                e1 = (x1 * aa - x0 * ab) / det
            }
            self.fb0 = vec4(self.join(b0.xyz, 256.0), self.join(b1.xyz, 256.0), b0.w, b1.w)
        }
    }
    mod.draw.BakeLineAstc = mod.std.set_type_default() do #(BakeLineAstc::script_shader(vm)){
        ..mod.draw.BakeLine
        weight: fn(k: f32) -> f32 {
            let w = k * 4.0 + floor(k * 0.25)
            if w > 32.0 { return w + 1.0 }
            return w
        }
        // Both ranges are mirrored about the middle.
        snap_one: fn(e: f32, opaque: f32) -> f32 {
            let v = clamp(e, 0.0, 255.0)
            var x = v
            if v > 127.5 { x = 255.0 - v }
            var near = 0.0
            if opaque > 0.5 {
                near = min(floor(x + 0.5), 126.0)
                if near - floor(near * 0.25) * 4.0 > 2.5 {
                    if x < near { near = near - 1.0 } else { near = near + 1.0 }
                }
            } else {
                var off = 1000.0
                for k in 0..3 {
                    let trit = f32(k) * 22.0
                    let c = floor((clamp(floor((x * 4.0 - trit) / 65.0 + 0.5), 0.0, 7.0) * 65.0 + trit) * 0.25)
                    if abs(c - x) < off {
                        off = abs(c - x)
                        near = c
                    }
                }
            }
            if v > 127.5 { return 255.0 - near }
            return near
        }
        snap: fn(e: vec4, opaque: f32) -> vec4 {
            var w = 255.0
            if opaque < 0.5 { w = self.snap_one(e.w, opaque) }
            return vec4(self.snap_one(e.x, opaque), self.snap_one(e.y, opaque), self.snap_one(e.z, opaque), w)
        }
    }

    // Two lines where one leaves a block far off, in mode 1's endpoints (six
    // bits a channel and a low bit a group), or those of modes 5 and 4.
    mod.draw.BakeTwoLines = mod.std.set_type_default() do #(BakeTwoLines::script_shader(vm)){
        ..mod.draw.BakeBlocks
        color_format: @Rgba32F
        // Whether a line runs through texel k: always, but for a parted block.
        in_group: fn(way: u32, k: u32, second: f32, opaque: f32) -> f32 {
            if opaque < 0.5 { return 1.0 }
            let bit = f32((way >> k) & 1u)
            if bit == second { return 1.0 }
            return 0.0
        }
        // An endpoint of colour or of coverage.
        rounded: fn(e: vec3, kind: f32, second: f32) -> vec3 {
            if second < 0.5 {
                if kind > 0.5 { return self.five(e) }
                return self.seven(e, 0.0 - 1.0)
            }
            let v = clamp(e, vec3(0.0, 0.0, 0.0), vec3(255.0, 255.0, 255.0))
            if kind < 0.5 { return floor(v + vec3(0.5, 0.5, 0.5)) }
            let q = floor(v * (63.0 / 255.0) + vec3(0.5, 0.5, 0.5))
            return q * 4.0 + floor(q * 0.0625)
        }
        fragment: fn() {
            let g = floor(self.world.xy)
            let block = g.y * self.target.x + g.x
            let at = self.level_of(block, 4.0)
            let across = max(at.y * 0.25, 1.0)
            let by = floor(at.z / across)
            if by >= across {
                self.fb0 = vec4(0.0, 0.0, 0.0, 0.0)
                return
            }
            let bx = at.z - by * across
            var p = array(vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0), vec4(0.0, 0.0, 0.0, 0.0))
            var least = 255.0
            for k in 0..16 {
                let c = self.block_texel(at, bx, by, f32(k))
                p[k] = c
                least = min(least, c.w)
            }
            var opaque = 0.0
            if least >= 254.5 { opaque = 1.0 }
            let line = self.line_of(block)
            var best = 0.0
            var mean = vec4(0.0, 0.0, 0.0, 0.0)
            let l0 = vec4(self.parted_from(line.x, 256.0), line.z)
            let along_line = vec4(self.parted_from(line.y, 256.0), line.w) - l0
            let line_inv = 15.0 / max(dot(along_line, along_line), 0.0001)
            for k in 0..16 {
                let w = self.weight(clamp(floor(dot(p[k] - l0, along_line) * line_inv + 0.5), 0.0, 15.0)) * 0.015625
                let off = l0 + along_line * w - p[k]
                best = best + dot(off, off)
                mean = mean + p[k] * 0.0625
            }
            var enough = 64.0
            if opaque > 0.5 { enough = 256.0 }
            // An earlier pass already found two.
            if line.x < 0.0 { best = floor(line.z / 256.0) }
            if best <= enough || (opaque > 0.5 && self.trials.z > 0.5) {
                self.fb0 = line
                return
            }
            var c0 = vec3(0.0, 0.0, 0.0)
            var c1 = vec3(0.0, 0.0, 0.0)
            var c2 = vec3(0.0, 0.0, 0.0)
            for k in 0..16 {
                let d = p[k].xyz - mean.xyz
                c0 = c0 + d * d.x
                c1 = c1 + d * d.y
                c2 = c2 + d * d.z
            }
            var way = 0u
            var chosen = 0.0
            if opaque > 0.5 {
                var least_off = 1000000000.0
                let tries = u32(self.trials.y)
                for j in 0u..tries {
                    let entry = self.parted(j)
                    var n = 0.0
                    var s = vec3(0.0, 0.0, 0.0)
                    var a0 = vec3(0.0, 0.0, 0.0)
                    var a1 = vec3(0.0, 0.0, 0.0)
                    var a2 = vec3(0.0, 0.0, 0.0)
                    for k in 0..16 {
                        if ((entry >> u32(k)) & 1u) == 1u {
                            let d = p[k].xyz - mean.xyz
                            n = n + 1.0
                            s = s + d
                            a0 = a0 + d * d.x
                            a1 = a1 + d * d.y
                            a2 = a2 + d * d.z
                        }
                    }
                    // The first group is what the second leaves of the block.
                    let m = 16.0 - n
                    let off = self.off_line(a0 - s * (s.x / n), a1 - s * (s.y / n), a2 - s * (s.z / n))
                        + self.off_line(c0 - a0 - s * (s.x / m), c1 - a1 - s * (s.y / m), c2 - a2 - s * (s.z / m))
                    if off < least_off {
                        least_off = off
                        way = entry
                        chosen = f32(j)
                    }
                }
            }
            var ends = array(vec3(0.0, 0.0, 0.0), vec3(0.0, 0.0, 0.0), vec3(0.0, 0.0, 0.0), vec3(0.0, 0.0, 0.0))
            let kind = self.trials.z
            var total = 0.0
            for side in 0..2 {
                let second = f32(side)
                let last = self.last_of(kind, second, opaque)
                var n = 0.0
                var middle = vec3(0.0, 0.0, 0.0)
                for k in 0..16 {
                    let has = self.in_group(way, u32(k), second, opaque)
                    n = n + has
                    middle = middle + self.share(p[k], second, opaque) * has
                }
                middle = middle / n
                var a0 = vec3(0.0, 0.0, 0.0)
                var a1 = vec3(0.0, 0.0, 0.0)
                var a2 = vec3(0.0, 0.0, 0.0)
                for k in 0..16 {
                    let d = (self.share(p[k], second, opaque) - middle) * self.in_group(way, u32(k), second, opaque)
                    a0 = a0 + d * d.x
                    a1 = a1 + d * d.y
                    a2 = a2 + d * d.z
                }
                let along = self.strongest(a0, a1, a2, 8u)
                var t0 = 0.0
                var t1 = 0.0
                for k in 0..16 {
                    let t = dot(self.share(p[k], second, opaque) - middle, along) * self.in_group(way, u32(k), second, opaque)
                    t0 = min(t0, t)
                    t1 = max(t1, t)
                }
                var f0 = middle + along * t0
                var f1 = middle + along * t1
                var near = 1000000000.0
                var h0 = f0
                var h1 = f1
                let rounds = u32(self.trials.x)
                for round in 0u..rounds {
                    var q0 = f0
                    var q1 = f1
                    if opaque > 0.5 {
                        // A group's two endpoints share their low bit.
                        q0 = self.seven(f0, 0.0)
                        q1 = self.seven(f1, 0.0)
                        let o0 = self.seven(f0, 1.0)
                        let o1 = self.seven(f1, 1.0)
                        if dot(o0 - f0, o0 - f0) + dot(o1 - f1, o1 - f1) < dot(q0 - f0, q0 - f0) + dot(q1 - f1, q1 - f1) {
                            q0 = o0
                            q1 = o1
                        }
                    } else {
                        q0 = self.rounded(f0, kind, second)
                        q1 = self.rounded(f1, kind, second)
                    }
                    let d = q1 - q0
                    let inv = last / max(dot(d, d), 0.0001)
                    var error = 0.0
                    var aa = 0.0
                    var ab = 0.0
                    var bb = 0.0
                    var x0 = vec3(0.0, 0.0, 0.0)
                    var x1 = vec3(0.0, 0.0, 0.0)
                    for k in 0..16 {
                        let c = self.share(p[k], second, opaque)
                        let has = self.in_group(way, u32(k), second, opaque)
                        let step = clamp(floor(dot(c - q0, d) * inv + 0.5), 0.0, last)
                        let w = floor(step * 64.0 / last + 0.5) * 0.015625
                        let off = q0 + d * w - c
                        error = error + dot(off, off) * has
                        aa = aa + (1.0 - w) * (1.0 - w) * has
                        ab = ab + (1.0 - w) * w * has
                        bb = bb + w * w * has
                        x0 = x0 + c * ((1.0 - w) * has)
                        x1 = x1 + c * (w * has)
                    }
                    if error < near {
                        near = error
                        h0 = q0
                        h1 = q1
                    }
                    let det = aa * bb - ab * ab
                    if det < 0.0001 { break }
                    f0 = (x0 * bb - x1 * ab) / det
                    f1 = (x1 * aa - x0 * ab) / det
                }
                total = total + near
                ends[side * 2] = h0
                ends[side * 2 + 1] = h1
            }
            if total >= best {
                self.fb0 = line
                return
            }
            if opaque < 0.5 {
                self.fb0 = vec4(0.0 - 1.0 - self.join(floor(ends[0] * 0.5), 128.0), self.join(floor(ends[1] * 0.5), 128.0) + kind * 2097152.0,
                    ends[2].x + min(floor(total), 65535.0) * 256.0, ends[3].x)
                return
            }
            let high = floor(chosen * 0.125)
            self.fb0 = vec4(0.0 - 1.0 - self.join(floor(ends[0] * 0.5), 128.0), self.join(floor(ends[1] * 0.5), 128.0),
                self.join(floor(ends[2] * 0.5), 128.0) + (chosen - high * 8.0) * 2097152.0, self.join(floor(ends[3] * 0.5), 128.0) + high * 2097152.0)
        }
    }

    // BC7's bits: mode 6 for one line; for two, mode 1 (opaque), or 5 or 4.
    mod.draw.BakeBc7 = mod.std.set_type_default() do #(BakeBc7::script_shader(vm)){
        ..mod.draw.BakeBlocks
        // The first texel's step has three bits.
        turned: fn(e0: vec4, e1: vec4, k0: u32) -> f32 {
            if k0 > 7u { return 1.0 }
            return 0.0
        }
        word_of: fn(word: f32, e0: vec4, e1: vec4, lo: u32, hi: u32, opaque: f32) -> u32 {
            let p0 = u32(e0.x) & 1u
            let p1 = u32(e1.x) & 1u
            if word < 0.5 {
                return ((64u | ((u32(e0.x) >> 1u) << 7u)) | ((u32(e1.x) >> 1u) << 14u)) | (((u32(e0.y) >> 1u) << 21u) | ((u32(e1.y) >> 1u) << 28u))
            }
            if word < 1.5 {
                return (((u32(e1.y) >> 5u) | ((u32(e0.z) >> 1u) << 3u)) | ((u32(e1.z) >> 1u) << 10u)) | ((((u32(e0.w) >> 1u) << 17u) | ((u32(e1.w) >> 1u) << 24u)) | (p0 << 31u))
            }
            if word < 2.5 { return (p1 | ((lo & 7u) << 1u)) | (lo & 4294967280u) }
            return hi
        }
        // Three channels of an endpoint, `drop` low bits left out, `apart`
        // bits from one channel to the next.
        put3: fn(word: f32, at: f32, apart: f32, v: vec3, drop: u32) -> u32 {
            return self.put(word, at, u32(v.x) >> drop) | (self.put(word, at + apart, u32(v.y) >> drop) | self.put(word, at + 2.0 * apart, u32(v.z) >> drop))
        }
        two_word: fn(word: f32, opaque: f32, way: u32, kind: f32, a0: vec3, a1: vec3, b0: vec3, b1: vec3, s0: u32, s1: u32, s2: u32, s3: u32) -> u32 {
            var out = 0u
            if opaque > 0.5 {
                // Mode 1: six bits a channel and a low bit a group.
                out = self.put(word, 0.0, 2u) | self.put(word, 2.0, way >> 20u)
                out = out | (self.put3(word, 8.0, 24.0, a0, 2u) | self.put3(word, 14.0, 24.0, a1, 2u))
                out = out | (self.put3(word, 20.0, 24.0, b0, 2u) | self.put3(word, 26.0, 24.0, b1, 2u))
                out = out | (self.put(word, 80.0, (u32(a0.x) >> 1u) & 1u) | self.put(word, 81.0, (u32(b0.x) >> 1u) & 1u))
                let anchor = f32((way >> 16u) & 15u)
                var at = 82.0
                for k in 0..16 {
                    var from = s0
                    if k > 7 { from = s1 }
                    out = out | self.put(word, at, (from >> ((u32(k) & 7u) * 4u)) & 7u)
                    at = at + 3.0
                    if k == 0 || f32(k) == anchor { at = at - 1.0 }
                }
                return out
            }
            if kind > 0.5 {
                // Mode 4: five bits a colour channel and six of coverage; the
                // two-bit steps come first, whichever line's they are.
                out = self.put(word, 0.0, 16u) | (self.put3(word, 8.0, 10.0, a0, 3u) | self.put3(word, 13.0, 10.0, a1, 3u))
                out = out | (self.put(word, 38.0, u32(b0.x) >> 2u) | self.put(word, 44.0, u32(b1.x) >> 2u))
                if kind > 1.5 { out = out | self.put(word, 7.0, 1u) }
                var at2 = 50.0
                var at3 = 81.0
                for k in 0..16 {
                    var color = s0
                    var cover = s2
                    if k > 7 {
                        color = s1
                        cover = s3
                    }
                    let s = (u32(k) & 7u) * 4u
                    var two = (color >> s) & 7u
                    var three = (cover >> s) & 7u
                    if kind > 1.5 {
                        let swap = two
                        two = three
                        three = swap
                    }
                    out = out | (self.put(word, at2, two) | self.put(word, at3, three))
                    at2 = at2 + 2.0
                    at3 = at3 + 3.0
                    if k == 0 {
                        at2 = at2 - 1.0
                        at3 = at3 - 1.0
                    }
                }
                return out
            }
            // Mode 5: seven bits a colour channel, coverage whole.
            out = self.put(word, 0.0, 32u) | (self.put3(word, 8.0, 14.0, a0, 1u) | self.put3(word, 15.0, 14.0, a1, 1u))
            out = out | (self.put(word, 50.0, u32(b0.x)) | self.put(word, 58.0, u32(b1.x)))
            var at = 66.0
            for k in 0..16 {
                var color = s0
                var cover = s2
                if k > 7 {
                    color = s1
                    cover = s3
                }
                let s = (u32(k) & 7u) * 4u
                out = out | (self.put(word, at, (color >> s) & 3u) | self.put(word, at + 31.0, (cover >> s) & 3u))
                at = at + 2.0
                if k == 0 { at = at - 1.0 }
            }
            return out
        }
    }

    // ASTC 4x4: one block mode (a full grid of 16-step weights), one
    // partition, endpoints direct: RGB in 192 levels, or RGBA in 48.
    mod.draw.BakeAstc = mod.std.set_type_default() do #(BakeAstc::script_shader(vm)){
        ..mod.draw.BakeBlocks
        weight: fn(k: f32) -> f32 {
            let w = k * 4.0 + floor(k * 0.25)
            if w > 32.0 { return w + 1.0 }
            return w
        }
        // The other order means blue contraction.
        turned: fn(e0: vec4, e1: vec4, k0: u32) -> f32 {
            if e1.x + e1.y + e1.z < e0.x + e0.y + e0.z { return 1.0 }
            return 0.0
        }
        // A snapped endpoint's trit (x) and low bits (y).
        code_of: fn(v: f32, opaque: f32) -> vec2 {
            var x = v
            var mirrored = 0.0
            if v > 127.5 {
                x = 255.0 - v
                mirrored = 1.0
            }
            if opaque > 0.5 {
                let h = floor(x * 0.25)
                return vec2(x - h * 4.0, h * 2.0 + mirrored)
            }
            var code = vec2(0.0, mirrored)
            for k in 0..3 {
                let trit = f32(k) * 22.0
                let h = clamp(floor((x * 4.0 - trit) / 65.0 + 0.5), 0.0, 7.0)
                if abs(floor((h * 65.0 + trit) * 0.25) - x) < 0.5 { code = vec2(f32(k), h * 2.0 + mirrored) }
            }
            return code
        }
        reverse_bits: fn(v: u32) -> u32 {
            var x = v
            x = ((x & 1431655765u) << 1u) | ((x >> 1u) & 1431655765u)
            x = ((x & 858993459u) << 2u) | ((x >> 2u) & 858993459u)
            x = ((x & 252645135u) << 4u) | ((x >> 4u) & 252645135u)
            x = ((x & 16711935u) << 8u) | ((x >> 8u) & 16711935u)
            return (x << 16u) | (x >> 16u)
        }
        word_of: fn(word: f32, e0: vec4, e1: vec4, lo: u32, hi: u32, opaque: f32) -> u32 {
            // Weights run down from the block's last bit.
            if word > 2.5 { return self.reverse_bits(lo) }
            if word > 1.5 { return self.reverse_bits(hi) }
            var values = array(self.code_of(e0.x, opaque), self.code_of(e1.x, opaque), self.code_of(e0.y, opaque), self.code_of(e1.y, opaque),
                self.code_of(e0.z, opaque), self.code_of(e1.z, opaque), self.code_of(e0.w, opaque), self.code_of(e1.w, opaque), vec2(0.0, 0.0), vec2(0.0, 0.0))
            var bits = 4.0
            // Block mode 578, then the endpoint mode: 12 RGBA, 8 RGB.
            var out = self.put(word, 0.0, 578u) | self.put(word, 13.0, 12u)
            if opaque > 0.5 {
                bits = 6.0
                out = self.put(word, 0.0, 578u) | self.put(word, 13.0, 8u)
                values[6] = vec2(0.0, 0.0)
                values[7] = vec2(0.0, 0.0)
            }
            // Five values share eight bits of trits, spread between them.
            for k in 0..2 {
                let v0 = values[k * 5]
                let v1 = values[k * 5 + 1]
                let v2 = values[k * 5 + 2]
                let v3 = values[k * 5 + 3]
                let v4 = values[k * 5 + 4]
                let t0 = u32(v0.x)
                let t1 = u32(v1.x)
                let t2 = u32(v2.x)
                let t3 = u32(v3.x)
                let t4 = u32(v4.x)
                var c = ((t2 << 4u) | (t1 << 2u)) | t0
                if t2 == 2u {
                    if t1 == 2u { c = 12u | t0 } else { c = ((t1 << 4u) | (t0 << 2u)) | 3u }
                }
                var t = ((t4 << 7u) | (t3 << 5u)) | c
                if t4 == 2u {
                    if t3 == 2u { t = (((c >> 2u) << 5u) | 28u) | (c & 3u) } else { t = ((t3 << 7u) | 96u) | c }
                }
                let at = 17.0 + f32(k) * (5.0 * bits + 8.0)
                out = out | (self.put(word, at, u32(v0.y)) | self.put(word, at + bits, t & 3u))
                out = out | (self.put(word, at + bits + 2.0, u32(v1.y)) | self.put(word, at + 2.0 * bits + 2.0, (t >> 2u) & 3u))
                out = out | (self.put(word, at + 2.0 * bits + 4.0, u32(v2.y)) | self.put(word, at + 3.0 * bits + 4.0, (t >> 4u) & 1u))
                out = out | (self.put(word, at + 3.0 * bits + 5.0, u32(v3.y)) | self.put(word, at + 4.0 * bits + 5.0, (t >> 5u) & 3u))
                out = out | (self.put(word, at + 4.0 * bits + 7.0, u32(v4.y)) | self.put(word, at + 5.0 * bits + 7.0, t >> 7u))
            }
            return out
        }
    }

    // BC5: x and y, each in eight values between its own two bytes.
    mod.draw.BakeBc5 = mod.std.set_type_default() do #(BakeBc5::script_shader(vm)){
        ..mod.draw.BakeBlocks
        fragment: fn() {
            let g = floor(self.world.xy)
            let i = g.y * self.target.x + g.x
            let block = floor(i * 0.25)
            var word = i - block * 4.0
            let at = self.level_of(block, 4.0)
            let across = max(at.y * 0.25, 1.0)
            let by = floor(at.z / across)
            if by >= across {
                self.fb0 = vec4(0.0, 0.0, 0.0, 0.0)
                return
            }
            let bx = at.z - by * across
            var second = 0.0
            if word > 1.5 {
                second = 1.0
                word = word - 2.0
            }
            var p = array(0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0)
            var e0 = 0.0
            var e1 = 255.0
            for k in 0..16 {
                let y = floor(f32(k) * 0.25)
                let x = f32(k) - y * 4.0
                let c = self.texel(at.x, at.y, self.around(bx * 4.0 + x, at.y), self.around(by * 4.0 + y, at.y))
                var v = c.x
                if second > 0.5 { v = c.y }
                v = clamp(floor(v * 255.0 + 0.5), 0.0, 255.0)
                p[k] = v
                e0 = max(e0, v)
                e1 = min(e1, v)
            }
            var best = 1000000000.0
            var b0 = e0
            var b1 = e1
            for turn in 0..12 {
                let round = f32(turn)
                var q0 = floor(clamp(e0, 0.0, 255.0) + 0.5)
                var q1 = floor(clamp(e1, 0.0, 255.0) + 0.5)
                // Four rounds solve for the endpoints; the others try the
                // bytes next to the best, along each and then along both.
                if round > 3.5 {
                    let side = floor((round - 4.0) * 0.25)
                    let way = round - 4.0 - side * 4.0
                    var d = vec2(1.0, 0.0)
                    if way > 2.5 { d = vec2(0.0, 0.0 - 1.0) } else if way > 1.5 { d = vec2(0.0 - 1.0, 0.0) } else if way > 0.5 { d = vec2(0.0, 1.0) }
                    if side > 0.5 { d = vec2(d.x - d.y, d.x + d.y) }
                    q0 = clamp(b0 + d.x, 0.0, 255.0)
                    q1 = clamp(b1 + d.y, 0.0, 255.0)
                }
                if q0 <= q1 { continue }
                var error = 0.0
                var aa = 0.0
                var ab = 0.0
                var bb = 0.0
                var x0 = 0.0
                var x1 = 0.0
                for k in 0..16 {
                    let w = clamp(floor((q0 - p[k]) / (q0 - q1) * 7.0 + 0.5), 0.0, 7.0) / 7.0
                    let off = floor(q0 + (q1 - q0) * w + 0.5) - p[k]
                    error = error + off * off
                    aa = aa + (1.0 - w) * (1.0 - w)
                    ab = ab + (1.0 - w) * w
                    bb = bb + w * w
                    x0 = x0 + p[k] * (1.0 - w)
                    x1 = x1 + p[k] * w
                }
                if error < best {
                    best = error
                    b0 = q0
                    b1 = q1
                }
                let det = aa * bb - ab * ab
                if det > 0.0001 {
                    e0 = (x0 * bb - x1 * ab) / det
                    e1 = (x1 * aa - x0 * ab) / det
                }
            }
            var out = self.put(word, 0.0, u32(b0)) | self.put(word, 8.0, u32(b1))
            if b0 > b1 {
                for k in 0..16 {
                    let step = u32(clamp(floor((b0 - p[k]) / (b0 - b1) * 7.0 + 0.5), 0.0, 7.0))
                    var code = step + 1u
                    if step == 0u { code = 0u }
                    if step == 7u { code = 1u }
                    out = out | self.put(word, 16.0 + f32(k) * 3.0, code)
                }
            }
            self.fb0 = self.bytes(out)
        }
    }
}

macro_rules! bake_shaders {
    ($($name:ident)*) => {$(
        #[derive(Script, ScriptHook)]
        #[repr(C)]
        pub struct $name {
            #[deref]
            pub draw_super: DrawQuad,
        }
    )*};
}
bake_shaders!(BakePass BakeRun BakeBlur BakeSurface BakeMips BakeTexels BakeBlocks BakeLine BakeLineAstc BakeTwoLines BakeBc7 BakeAstc BakeBc5);
