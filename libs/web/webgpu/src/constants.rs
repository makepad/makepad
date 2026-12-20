#![forbid(unsafe_code)]

//! WebGPU bitflag namespaces (`GPUBufferUsage`, `GPUTextureUsage`, `GPUShaderStage`,
//! `GPUColorWrite`, `GPUMapMode`).

use makepad_js::vm::Vm;
use makepad_js::{JsValue, PropFlags};

pub const MAP_MODE_READ: u32 = 0x0001;
pub const MAP_MODE_WRITE: u32 = 0x0002;

pub const BUFFER_USAGE_MAP_READ: u32 = 0x0001;
pub const BUFFER_USAGE_MAP_WRITE: u32 = 0x0002;
pub const BUFFER_USAGE_COPY_SRC: u32 = 0x0004;
pub const BUFFER_USAGE_COPY_DST: u32 = 0x0008;
pub const BUFFER_USAGE_INDEX: u32 = 0x0010;
pub const BUFFER_USAGE_VERTEX: u32 = 0x0020;
pub const BUFFER_USAGE_UNIFORM: u32 = 0x0040;
pub const BUFFER_USAGE_STORAGE: u32 = 0x0080;
pub const BUFFER_USAGE_INDIRECT: u32 = 0x0100;
pub const BUFFER_USAGE_QUERY_RESOLVE: u32 = 0x0200;
pub const BUFFER_USAGE_ALL_KNOWN: u32 = 0x03FF;

pub const TEXTURE_USAGE_COPY_SRC: u32 = 0x01;
pub const TEXTURE_USAGE_COPY_DST: u32 = 0x02;
pub const TEXTURE_USAGE_TEXTURE_BINDING: u32 = 0x04;
pub const TEXTURE_USAGE_STORAGE_BINDING: u32 = 0x08;
pub const TEXTURE_USAGE_RENDER_ATTACHMENT: u32 = 0x10;
pub const TEXTURE_USAGE_TRANSIENT_ATTACHMENT: u32 = 0x20;
/// The usages a texture combines freely (a transient attachment takes only RENDER_ATTACHMENT).
pub const TEXTURE_USAGE_ALL_KNOWN: u32 = 0x1F;

pub const SHADER_STAGE_VERTEX: u32 = 0x1;
pub const SHADER_STAGE_FRAGMENT: u32 = 0x2;
pub const SHADER_STAGE_COMPUTE: u32 = 0x4;
pub const SHADER_STAGE_ALL_KNOWN: u32 = 0x7;

pub const COLOR_WRITE_RED: u32 = 0x1;
pub const COLOR_WRITE_GREEN: u32 = 0x2;
pub const COLOR_WRITE_BLUE: u32 = 0x4;
pub const COLOR_WRITE_ALPHA: u32 = 0x8;
pub const COLOR_WRITE_ALL: u32 = 0xF;

/// What separates a core adapter or device from a compatibility one.
pub(crate) const CORE_FEATURES: &str = "core-features-and-limits";

/// Supported WebGPU features exposed by `GPUAdapter.features`.
/// Anti-fingerprinting / side-channel policy: NEVER includes `"timestamp-query"`.
pub const SUPPORTED_FEATURES: &[&str] = &[
    CORE_FEATURES,
    "depth-clip-control",
    "depth32float-stencil8",
    "indirect-first-instance",
    "float32-filterable",
    "bgra8unorm-storage",
    "rg11b10ufloat-renderable",
];

fn install_namespace(vm: &mut Vm, name: &str, entries: &[(&str, i32)]) {
    let obj = vm.new_object();
    let const_flags = PropFlags(PropFlags::ENUMERABLE);
    for &(k, v) in entries {
        let key = vm.atoms.intern(k);
        vm.define_value(obj, key, JsValue::from_i32(v), const_flags);
    }
    vm.define_tag(obj, name);
    let global_key = vm.atoms.intern(name);
    vm.define_value(vm.global, global_key, JsValue::from_obj(obj), PropFlags::HIDDEN);
}

pub(crate) fn install_namespaces(vm: &mut Vm) {
    install_namespace(
        vm,
        "GPUBufferUsage",
        &[
            ("MAP_READ", BUFFER_USAGE_MAP_READ as i32),
            ("MAP_WRITE", BUFFER_USAGE_MAP_WRITE as i32),
            ("COPY_SRC", BUFFER_USAGE_COPY_SRC as i32),
            ("COPY_DST", BUFFER_USAGE_COPY_DST as i32),
            ("INDEX", BUFFER_USAGE_INDEX as i32),
            ("VERTEX", BUFFER_USAGE_VERTEX as i32),
            ("UNIFORM", BUFFER_USAGE_UNIFORM as i32),
            ("STORAGE", BUFFER_USAGE_STORAGE as i32),
            ("INDIRECT", BUFFER_USAGE_INDIRECT as i32),
            ("QUERY_RESOLVE", BUFFER_USAGE_QUERY_RESOLVE as i32),
        ],
    );
    install_namespace(
        vm,
        "GPUTextureUsage",
        &[
            ("COPY_SRC", TEXTURE_USAGE_COPY_SRC as i32),
            ("COPY_DST", TEXTURE_USAGE_COPY_DST as i32),
            ("TEXTURE_BINDING", TEXTURE_USAGE_TEXTURE_BINDING as i32),
            ("STORAGE_BINDING", TEXTURE_USAGE_STORAGE_BINDING as i32),
            ("RENDER_ATTACHMENT", TEXTURE_USAGE_RENDER_ATTACHMENT as i32),
            ("TRANSIENT_ATTACHMENT", TEXTURE_USAGE_TRANSIENT_ATTACHMENT as i32),
        ],
    );
    install_namespace(
        vm,
        "GPUShaderStage",
        &[
            ("VERTEX", SHADER_STAGE_VERTEX as i32),
            ("FRAGMENT", SHADER_STAGE_FRAGMENT as i32),
            ("COMPUTE", SHADER_STAGE_COMPUTE as i32),
        ],
    );
    install_namespace(
        vm,
        "GPUColorWrite",
        &[
            ("RED", COLOR_WRITE_RED as i32),
            ("GREEN", COLOR_WRITE_GREEN as i32),
            ("BLUE", COLOR_WRITE_BLUE as i32),
            ("ALPHA", COLOR_WRITE_ALPHA as i32),
            ("ALL", COLOR_WRITE_ALL as i32),
        ],
    );
    install_namespace(
        vm,
        "GPUMapMode",
        &[
            ("READ", MAP_MODE_READ as i32),
            ("WRITE", MAP_MODE_WRITE as i32),
        ],
    );
}
