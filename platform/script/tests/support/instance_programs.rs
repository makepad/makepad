//! Splash draw programs shared by the instance layout and binary round-trip tests.

/// 40 mat4s (640 words), then a vec3, a vec2i (on a 4-word boundary), a
/// u32 and a float: past every backend's vertex attributes. Fields enter
/// the record in the order the shader first reads them.
const FIELDS: &str = "m0: shader.instance(mat4x4f)\n";

const BASE: &str = "use mod.pod.*\nuse mod.math.*\nuse mod.shader\nlet base = {\ngeom: shader.vertex_buffer(vec2f, nil)\nvertex_pos: shader.vertex_position(vec4f)\npixel: shader.fragment_output(0, vec4f)\n";

pub fn large() -> String {
    let mut fields = String::new();
    let mut sum = String::from("self.m0");
    for k in 0..40 {
        fields.push_str(&FIELDS.replace("m0", &format!("m{k}")));
        if k > 0 {
            sum.push_str(&format!(" + self.m{k}"));
        }
    }
    format!(
        "{BASE}\
         vertex: fn() {{ self.vertex_pos = ({sum}) * vec4(self.geom.x, self.geom.y, 0.0, 1.0) }}\n}}\n\
         let sh = base{{\n{fields}\
         f: shader.instance(0.5)\nn: shader.instance(vec2i)\nu: shader.instance(u32)\np: shader.instance(vec3f)\n\
         fragment: fn() {{ self.pixel = vec4(self.p.z, float(self.n.y), float(self.u), self.f) }}\n}}"
    )
}

pub fn flat() -> String {
    format!(
        "{BASE}\
         vertex: fn() {{ self.vertex_pos = vec4(self.geom.x, self.geom.y, self.depth, 1.0) }}\n}}\n\
         let sh = base{{\nkind: shader.instance(u32)\nscale: shader.instance(0.5)\ndepth: shader.instance(0.25)\n\
         fragment: fn() {{ self.pixel = vec4(self.scale, float(self.kind), 0.0, 1.0) }}\n}}"
    )
}
