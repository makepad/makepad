#![forbid(unsafe_code)]

//! Lightweight fallback WGSL reflection scanner used ONLY when `GpuDevice::compile_wgsl_module`
//! returns an empty `entry_points` list (e.g. default `MockGpuBackend` in standalone tests).
//! When a real shader compiler (`HalGpuBackend`) or explicit mock reflection populates
//! `WgslModuleReflection::entry_points`, that authoritative reflection is used untouched.

use std::collections::BTreeMap;

use makepad_web_types::{
    GpuBindGroupLayoutEntry, GpuBindingType, GpuShaderStage, GpuTextureFormat,
    GpuTextureSampleType, GpuTextureViewDimension, WgslEntryPointInfo, WgslModuleReflection,
};

use crate::layout_compat::TextureAccess;
use crate::parse::DescriptorEnum;

pub(crate) fn fallback_reflect_wgsl(source: &str) -> WgslModuleReflection {
    let cleaned = strip_wgsl_comments(source);
    let bindings = scan_module_bindings(&cleaned);
    let entry_points = scan_entry_points(&cleaned, &bindings);
    WgslModuleReflection { entry_points, ..Default::default() }
}

fn strip_wgsl_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let mut block_depth = 0usize;
    while i < bytes.len() {
        if block_depth > 0 {
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                block_depth += 1;
                i += 2;
            } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                block_depth -= 1;
                i += 2;
            } else {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            block_depth = 1;
            i += 2;
            continue;
        }
        let ch = src[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// The binding types `source` declares, by `(group, binding)`, with each storage texture's
/// access: what a compiler's reflection may not carry (a multisampled texture, a storage
/// texture's dimension, read-only versus write-only access) the declarations still name.
pub(crate) fn scan_binding_decls(source: &str) -> BTreeMap<(u32, u32), (GpuBindingType, Option<TextureAccess>)> {
    scan_module_bindings(&strip_wgsl_comments(source)).into_iter().map(|b| ((b.group, b.binding), (b.ty, b.access))).collect()
}

#[derive(Clone, Debug)]
struct ScannedBinding {
    group: u32,
    binding: u32,
    name: String,
    ty: GpuBindingType,
    access: Option<TextureAccess>,
}

fn scan_module_bindings(src: &str) -> Vec<ScannedBinding> {
    let mut out = Vec::new();
    let mut pos = 0;
    let bytes = src.as_bytes();
    while pos < bytes.len() {
        if bytes[pos] == b'@' {
            let mut cursor = pos;
            let mut group: Option<u32> = None;
            let mut binding: Option<u32> = None;
            while cursor < bytes.len() {
                cursor = skip_ws(src, cursor);
                if cursor < bytes.len() && bytes[cursor] == b'@' {
                    let (attr, arg_str, next) = parse_attr(src, cursor);
                    if attr == "group" {
                        group = arg_str.trim().parse::<u32>().ok();
                    } else if attr == "binding" {
                        binding = arg_str.trim().parse::<u32>().ok();
                    }
                    cursor = next;
                } else {
                    break;
                }
            }
            if let (Some(g), Some(b)) = (group, binding) {
                cursor = skip_ws(src, cursor);
                if src[cursor..].starts_with("var")
                    && src[cursor + 3..].chars().next().is_some_and(|c| c.is_whitespace() || c == '<')
                {
                    let stmt_end = src[cursor..].find(';').map(|off| cursor + off).unwrap_or(src.len());
                    let decl = &src[cursor + 3..stmt_end];
                    if let Some((name, (ty, access))) = parse_var_decl(decl) {
                        out.push(ScannedBinding { group: g, binding: b, name, ty, access });
                    }
                    pos = stmt_end.saturating_add(1).min(bytes.len());
                    continue;
                }
            }
            pos = cursor.max(pos + 1);
        } else {
            pos += 1;
        }
    }
    out
}

fn parse_var_decl(decl: &str) -> Option<(String, (GpuBindingType, Option<TextureAccess>))> {
    let s = decl.trim();
    let (addr_space, rest) = if let Some(inner) = s.strip_prefix('<') {
        let close = inner.find('>')?;
        (Some(inner[..close].trim()), inner[close + 1..].trim())
    } else {
        (None, s)
    };
    let colon = rest.find(':')?;
    let name = rest[..colon].trim().to_string();
    let ty_str = rest[colon + 1..].trim();
    let ty = classify_wgsl_binding_type(addr_space, ty_str)?;
    Some((name, ty))
}

fn classify_wgsl_binding_type(addr_space: Option<&str>, ty_str: &str) -> Option<(GpuBindingType, Option<TextureAccess>)> {
    if let Some(space) = addr_space {
        let parts: Vec<&str> = space.split(',').map(str::trim).collect();
        match parts.first().copied()? {
            "uniform" => {
                return Some((GpuBindingType::UniformBuffer {
                    has_dynamic_offset: false,
                    min_binding_size: 0,
                }, None));
            }
            "storage" => {
                let read_only = !matches!(parts.get(1).copied(), Some("read_write"));
                return Some((GpuBindingType::StorageBuffer {
                    read_only,
                    has_dynamic_offset: false,
                    min_binding_size: 0,
                }, None));
            }
            _ => return None,
        }
    }
    let t = ty_str.trim();
    if t == "sampler" {
        return Some((GpuBindingType::Sampler { comparison: false, non_filtering: false }, None));
    }
    if t == "sampler_comparison" {
        return Some((GpuBindingType::Sampler { comparison: true, non_filtering: false }, None));
    }
    if t == "texture_external" {
        let ty = GpuBindingType::Texture { dimension: GpuTextureViewDimension::D2, sample_type: GpuTextureSampleType::Float, multisampled: false };
        return Some((ty, Some(TextureAccess::External)));
    }
    let storage_dims = [
        ("texture_storage_1d<", GpuTextureViewDimension::D1),
        ("texture_storage_2d_array<", GpuTextureViewDimension::D2Array),
        ("texture_storage_2d<", GpuTextureViewDimension::D2),
        ("texture_storage_3d<", GpuTextureViewDimension::D3),
    ];
    for (prefix, dimension) in storage_dims {
        let Some(inner) = t.strip_prefix(prefix).and_then(|x| x.strip_suffix('>')) else { continue };
        let mut parts = inner.split(',').map(str::trim);
        let format = parts.next().and_then(GpuTextureFormat::parse).unwrap_or(GpuTextureFormat::Rgba8Unorm);
        let access = match parts.next() {
            Some("read") => TextureAccess::ReadOnly,
            Some("read_write") => TextureAccess::ReadWrite,
            _ => TextureAccess::WriteOnly,
        };
        let read_write = access == TextureAccess::ReadWrite;
        return Some((GpuBindingType::StorageTexture { format, dimension, read_write }, Some(access)));
    }
    let (dim, multisampled, is_depth, rest) = if let Some(r) = t.strip_prefix("texture_depth_2d_array") {
        (GpuTextureViewDimension::D2Array, false, true, r)
    } else if let Some(r) = t.strip_prefix("texture_depth_cube_array") {
        (GpuTextureViewDimension::CubeArray, false, true, r)
    } else if let Some(r) = t.strip_prefix("texture_depth_cube") {
        (GpuTextureViewDimension::Cube, false, true, r)
    } else if let Some(r) = t.strip_prefix("texture_depth_multisampled_2d") {
        (GpuTextureViewDimension::D2, true, true, r)
    } else if let Some(r) = t.strip_prefix("texture_depth_2d") {
        (GpuTextureViewDimension::D2, false, true, r)
    } else if let Some(r) = t.strip_prefix("texture_multisampled_2d") {
        (GpuTextureViewDimension::D2, true, false, r)
    } else if let Some(r) = t.strip_prefix("texture_2d_array") {
        (GpuTextureViewDimension::D2Array, false, false, r)
    } else if let Some(r) = t.strip_prefix("texture_cube_array") {
        (GpuTextureViewDimension::CubeArray, false, false, r)
    } else if let Some(r) = t.strip_prefix("texture_cube") {
        (GpuTextureViewDimension::Cube, false, false, r)
    } else if let Some(r) = t.strip_prefix("texture_3d") {
        (GpuTextureViewDimension::D3, false, false, r)
    } else if let Some(r) = t.strip_prefix("texture_1d") {
        (GpuTextureViewDimension::D1, false, false, r)
    } else if let Some(r) = t.strip_prefix("texture_2d") {
        (GpuTextureViewDimension::D2, false, false, r)
    } else {
        return None;
    };
    let sample_type = if is_depth {
        GpuTextureSampleType::Depth
    } else {
        match rest.trim().strip_prefix('<').and_then(|x| x.strip_suffix('>')).map(str::trim) {
            Some("u32") => GpuTextureSampleType::Uint,
            Some("i32") => GpuTextureSampleType::Sint,
            _ => GpuTextureSampleType::Float,
        }
    };
    Some((GpuBindingType::Texture { dimension: dim, sample_type, multisampled }, None))
}

fn scan_entry_points(src: &str, bindings: &[ScannedBinding]) -> Vec<WgslEntryPointInfo> {
    let mut out = Vec::new();
    let bytes = src.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        if bytes[pos] == b'@' {
            let mut cursor = pos;
            let mut stage: Option<GpuShaderStage> = None;
            let mut wg_size = [1u32, 1, 1];
            while cursor < bytes.len() {
                cursor = skip_ws(src, cursor);
                if cursor < bytes.len() && bytes[cursor] == b'@' {
                    let (attr, arg_str, next) = parse_attr(src, cursor);
                    match attr {
                        "vertex" => stage = Some(GpuShaderStage::VERTEX),
                        "fragment" => stage = Some(GpuShaderStage::FRAGMENT),
                        "compute" => stage = Some(GpuShaderStage::COMPUTE),
                        "workgroup_size" => {
                            let nums: Vec<u32> = arg_str
                                .split(',')
                                .filter_map(|p| p.trim().parse::<u32>().ok())
                                .collect();
                            if let Some(&x) = nums.first() { wg_size[0] = x.max(1); }
                            if let Some(&y) = nums.get(1) { wg_size[1] = y.max(1); }
                            if let Some(&z) = nums.get(2) { wg_size[2] = z.max(1); }
                        }
                        _ => {}
                    }
                    cursor = next;
                } else {
                    break;
                }
            }
            if let Some(st) = stage {
                cursor = skip_ws(src, cursor);
                if src[cursor..].starts_with("fn")
                    && src[cursor + 2..].chars().next().is_some_and(char::is_whitespace)
                {
                    let name_start = skip_ws(src, cursor + 2);
                    let name_end = scan_ident_end(src, name_start);
                    let name = src[name_start..name_end].to_string();
                    let body = extract_fn_body(src, name_end);
                    let bind_groups = collect_referenced_bindings(bindings, body, st);
                    out.push(WgslEntryPointInfo {
                        name,
                        stage: st,
                        workgroup_size: wg_size,
                        workgroup_storage_size: 0,
                        bind_groups,
                        vertex_locations: Vec::new(),
                        color_outputs: Vec::new(),
                        sampled_pairs: Vec::new(),
                    });
                    pos = name_end;
                    continue;
                }
            }
            pos = cursor.max(pos + 1);
        } else {
            pos += 1;
        }
    }
    out
}

fn collect_referenced_bindings(
    bindings: &[ScannedBinding],
    body: &str,
    stage: GpuShaderStage,
) -> Vec<(u32, Vec<GpuBindGroupLayoutEntry>)> {
    let mut grouped: BTreeMap<u32, Vec<GpuBindGroupLayoutEntry>> = BTreeMap::new();
    let any_mentioned = bindings.iter().any(|b| ident_in_text(body, &b.name));
    for b in bindings {
        if !any_mentioned || ident_in_text(body, &b.name) {
            grouped.entry(b.group).or_default().push(GpuBindGroupLayoutEntry {
                binding: b.binding,
                visibility: stage,
                ty: b.ty,
            });
        }
    }
    for entries in grouped.values_mut() {
        entries.sort_by_key(|e| e.binding);
        entries.dedup_by_key(|e| e.binding);
    }
    grouped.into_iter().collect()
}

fn ident_in_text(text: &str, ident: &str) -> bool {
    let Some(first) = ident.chars().next() else { return false };
    let mut search = 0;
    while let Some(rel) = text[search..].find(ident) {
        let start = search + rel;
        let end = start + ident.len();
        let left_ok = !text[..start].chars().next_back().is_some_and(is_ident_char);
        let right_ok = !text[end..].chars().next().is_some_and(is_ident_char);
        if left_ok && right_ok {
            return true;
        }
        search = start + first.len_utf8();
    }
    false
}

fn extract_fn_body(src: &str, start: usize) -> &str {
    let Some(rel_brace) = src[start..].find('{') else { return "" };
    let open = start + rel_brace;
    let bytes = src.as_bytes();
    let mut depth = 0usize;
    for (off, &b) in bytes[open..].iter().enumerate() {
        if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth -= 1;
            if depth == 0 {
                return &src[open..=open + off];
            }
        }
    }
    &src[open..]
}

fn skip_ws(src: &str, mut i: usize) -> usize {
    let bytes = src.as_bytes();
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// A WGSL identifier character: XID_Continue, approximated by the Unicode alphanumeric property
/// and `_` as the WGSL lexer reads it.
fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn scan_ident_end(src: &str, i: usize) -> usize {
    src[i..].find(|c: char| !is_ident_char(c)).map_or(src.len(), |n| i + n)
}

fn parse_attr(src: &str, at_pos: usize) -> (&str, &str, usize) {
    let name_start = at_pos + 1;
    let name_end = scan_ident_end(src, name_start);
    let attr = &src[name_start..name_end];
    let next = skip_ws(src, name_end);
    if next < src.len() && src.as_bytes()[next] == b'(' {
        let mut depth = 0usize;
        let bytes = src.as_bytes();
        for (off, &b) in bytes[next..].iter().enumerate() {
            if b == b'(' {
                depth += 1;
            } else if b == b')' {
                depth -= 1;
                if depth == 0 {
                    let close = next + off;
                    return (attr, &src[next + 1..close], close + 1);
                }
            }
        }
    }
    (attr, "", name_end)
}
