#![forbid(unsafe_code)]

//! Version-dependent word classes of GLSL ES 1.00 and 3.00: built-in type
//! names and the words reserved for future use.

pub(crate) enum WordClass {
    Ident,
    Type,
    Reserved,
}

const RESERVED: &[&str] = &[
    "asm", "class", "union", "enum", "typedef", "template", "this", "goto", "inline", "noinline",
    "volatile", "public", "static", "extern", "external", "interface", "long", "short", "double",
    "half", "fixed", "unsigned", "superp", "input", "output", "hvec2", "hvec3", "hvec4", "dvec2",
    "dvec3", "dvec4", "fvec2", "fvec3", "fvec4", "sampler1D", "sampler1DShadow", "sampler2DRect",
    "sampler3DRect", "sampler2DRectShadow", "sizeof", "cast", "namespace", "using",
];

const ES3_RESERVED: &[&str] = &[
    "coherent", "restrict", "readonly", "writeonly", "resource", "atomic_uint", "noperspective",
    "patch", "sample", "subroutine", "common", "partition", "active", "filter",
    "image1D", "image2D", "image3D", "imageCube", "iimage1D", "iimage2D", "iimage3D", "iimageCube",
    "uimage1D", "uimage2D", "uimage3D", "uimageCube", "image1DArray", "image2DArray",
    "iimage1DArray", "iimage2DArray", "uimage1DArray", "uimage2DArray", "image1DShadow",
    "image2DShadow", "image1DArrayShadow", "image2DArrayShadow", "imageBuffer", "iimageBuffer",
    "uimageBuffer", "sampler1DArray", "sampler1DArrayShadow", "isampler1D", "isampler1DArray",
    "usampler1D", "usampler1DArray", "isampler2DRect", "usampler2DRect", "samplerBuffer",
    "isamplerBuffer", "usamplerBuffer", "sampler2DMS", "isampler2DMS", "usampler2DMS",
    "sampler2DMSArray", "isampler2DMSArray", "usampler2DMSArray",
];

/// Classifies a word that is not one of the lexer's keyword tokens.
pub(crate) fn classify_word(word: &str, es3: bool) -> WordClass {
    if crate::glsl_ast::GlslBaseType::constructor(word, es3).is_some() {
        WordClass::Type
    } else if RESERVED.contains(&word)
        || (es3 && ES3_RESERVED.contains(&word))
        || (!es3 && word == "packed")
        || word.contains("__")
    {
        WordClass::Reserved
    } else {
        WordClass::Ident
    }
}

pub(crate) const BUILTIN_INT_CONSTS: &[&str] = &[
    "gl_MaxVertexAttribs", "gl_MaxVertexUniformVectors", "gl_MaxVaryingVectors",
    "gl_MaxVertexTextureImageUnits", "gl_MaxCombinedTextureImageUnits",
    "gl_MaxTextureImageUnits", "gl_MaxFragmentUniformVectors", "gl_MaxDrawBuffers",
    "gl_MaxVertexOutputVectors", "gl_MaxFragmentInputVectors",
    "gl_MinProgramTexelOffset", "gl_MaxProgramTexelOffset", "gl_MaxSamples",
    "gl_MaxClipDistances", "gl_MaxCullDistances", "gl_MaxCombinedClipAndCullDistances",
];

/// The extension a shader must enable to use a built-in constant.
pub(crate) fn const_extension(name: &str) -> Option<&'static str> {
    match name {
        "gl_MaxSamples" => Some("GL_OES_sample_variables"),
        "gl_MaxClipDistances" | "gl_MaxCullDistances" | "gl_MaxCombinedClipAndCullDistances" => Some("GL_ANGLE_clip_cull_distance"),
        _ => None,
    }
}

/// The colour outputs a fragment shader can write.
pub const MAX_DRAW_BUFFERS: u32 = 8;

/// Value of a built-in integer constant. They mirror the limits a WebGL context reports;
/// `draw_buffers` says whether the shader may write more than one colour output.
pub(crate) fn builtin_int_const(name: &str, es3: bool, draw_buffers: bool) -> Option<i64> {
    Some(match name {
        "gl_MaxVertexAttribs" | "gl_MaxTextureImageUnits" | "gl_MaxVertexTextureImageUnits" => 16,
        "gl_MaxCombinedTextureImageUnits" => 32,
        "gl_MaxVertexUniformVectors" | "gl_MaxFragmentUniformVectors" => crate::glsl_check_link::WEBGL_MAX_UNIFORM_VECTORS as i64,
        "gl_MaxVaryingVectors" => crate::glsl_check_link::WEBGL_MAX_VARYING_VECTORS as i64,
        "gl_MaxDrawBuffers" => if es3 || draw_buffers { i64::from(MAX_DRAW_BUFFERS) } else { 1 },
        "gl_MaxVertexOutputVectors" | "gl_MaxFragmentInputVectors" if es3 => crate::glsl_check_link::WEBGL_MAX_VARYING_VECTORS as i64,
        "gl_MinProgramTexelOffset" if es3 => -8,
        "gl_MaxProgramTexelOffset" if es3 => 7,
        "gl_MaxSamples" if es3 => i64::from(makepad_web_types::WEBGL_MAX_SAMPLES),
        "gl_MaxClipDistances" if es3 => i64::from(makepad_web_types::WEBGL_MAX_CLIP_DISTANCES),
        "gl_MaxCullDistances" | "gl_MaxCombinedClipAndCullDistances" if es3 => 0,
        _ => return None,
    })
}
