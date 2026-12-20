//! Splash draws for repeated calls and 3D texture loads.

pub const REPEATED: &str = "use mod.pod.*\nuse mod.math.*\nuse mod.shader\nlet sh = {\n\
        geom: shader.vertex_buffer(vec2f, nil)\nvertex_pos: shader.vertex_position(vec4f)\npixel: shader.fragment_output(0, vec4f)\n\
        u_n: shader.uniform(0.0)\ntex: shader.texture_2d(float)\n\
        half: fn(x: float) -> float { return x * 0.5 }\n\
        fetch: fn(uv: vec2) -> vec4 { return self.tex.sample(uv) * self.half(uv.x) }\n\
        vertex: fn() { self.vertex_pos = vec4(self.geom.x, self.geom.y, 0.0, 1.0) }\n\
        fragment: fn() {\n\
          if self.u_n > 0.5 { self.pixel = self.fetch(vec2(self.u_n, 0.25)) * self.half(self.u_n) }\n\
          else { self.pixel = self.fetch(vec2(0.5, self.u_n)) * self.half(0.75) }\n\
        }\n}";

pub fn volume(body: &str) -> String {
    format!(r#"
use mod.pod.*
use mod.math.*
use mod.shader
let sh = {{
    vertex_pos: shader.vertex_position(vec4f)
    pixel: shader.fragment_output(0, vec4f)
    tex: shader.texture_3d(float)
    vertex: fn() {{ self.vertex_pos = vec4(0.0, 0.0, 0.0, 1.0) }}
    fragment: fn() {{ {body} }}
}}"#)
}

pub const DIRECT: &str = "
        let dims = self.tex.size()
        let point = vec3i(i32(dims.x) - 1i, i32(dims.y) - 1i, i32(dims.z) - 1i)
        self.pixel = self.tex.load(point)";

pub const CHAIN: &str = "
        var point = vec3i(0i, 0i, 0i)
        var texel = vec4(0.0)
        for step in 0..24 {
            texel = self.tex.load(point)
            point = vec3i(i32(round(texel.r * 255.0)), point.z, point.y)
        }
        self.pixel = texel";
