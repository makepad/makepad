// OBJ file I/O (simple subset - vertices and faces only)

use crate::mesh::TriMesh;
use makepad_csg_math::dvec3;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Write};

/// Write a mesh to OBJ format.
pub fn write_obj(mesh: &TriMesh, path: &str) -> io::Result<()> {
    let f = File::create(path)?;
    let mut w = BufWriter::new(f);

    writeln!(w, "# CSG mesh output")?;
    writeln!(w, "# Vertices: {}", mesh.vertex_count())?;
    writeln!(w, "# Triangles: {}", mesh.triangle_count())?;

    for v in &mesh.vertices {
        writeln!(w, "v {} {} {}", v.x, v.y, v.z)?;
    }

    // OBJ uses 1-based indices
    for &[a, b, c] in &mesh.triangles {
        writeln!(w, "f {} {} {}", a + 1, b + 1, c + 1)?;
    }

    w.flush()?;
    Ok(())
}

/// How [`write_obj_with_options`] writes a mesh.
#[derive(Clone, Copy, Debug)]
pub struct ObjOptions<'a> {
    /// The object's name, written as an `o` line; none without one.
    pub object: Option<&'a str>,
    /// Write normals (`vn`) and `f v//vn` faces: the mesh's exact corner normals where it has
    /// them, else each triangle's own.
    pub include_normals: bool,
    /// The `.mtl` file an `mtllib` line names; none without one.
    pub mtl_name: Option<&'a str>,
    /// The material a `usemtl` line names; none without one.
    pub material: Option<&'a str>,
    /// How many `v` lines the output already holds: this mesh's indices follow them.
    pub vertex_offset: usize,
    /// How many `vn` lines the output already holds.
    pub normal_offset: usize,
}

impl Default for ObjOptions<'_> {
    fn default() -> Self {
        Self { object: None, include_normals: true, mtl_name: None, material: None, vertex_offset: 0, normal_offset: 0 }
    }
}

/// A name as one OBJ token: whitespace and control characters become `_`; `unnamed` when empty.
pub fn obj_name(name: &str) -> String {
    let token: String = name.trim().chars().map(|c| if c.is_whitespace() || c.is_control() { '_' } else { c }).collect();
    if token.is_empty() { "unnamed".into() } else { token }
}

/// Write a mesh as one OBJ object to `out`: `mtllib`, `o`, `v`, `usemtl`, then `vn` and
/// `f v//vn` (or plain `f v` without normals). Indices are 1-based and continue after the
/// offsets in `opts`, so several meshes written one after another make one file.
pub fn write_obj_with_options(mesh: &TriMesh, opts: &ObjOptions<'_>, out: &mut impl Write) -> io::Result<()> {
    if let Some(mtl) = opts.mtl_name {
        writeln!(out, "mtllib {}", obj_name(mtl))?;
    }
    if let Some(object) = opts.object {
        writeln!(out, "o {}", obj_name(object))?;
    }
    for v in &mesh.vertices {
        writeln!(out, "v {} {} {}", v.x, v.y, v.z)?;
    }
    if let Some(material) = opts.material {
        writeln!(out, "usemtl {}", obj_name(material))?;
    }
    let v0 = opts.vertex_offset + 1;
    if !opts.include_normals {
        for &[a, b, c] in &mesh.triangles {
            writeln!(out, "f {} {} {}", v0 + a as usize, v0 + b as usize, v0 + c as usize)?;
        }
        return Ok(());
    }
    let exact = mesh.exact_normals();
    let mut n = opts.normal_offset + 1;
    for (i, &[a, b, c]) in mesh.triangles.iter().enumerate() {
        match exact {
            Some(all) => {
                for corner in &all[3 * i..3 * i + 3] {
                    writeln!(out, "vn {} {} {}", corner.x, corner.y, corner.z)?;
                }
                writeln!(out, "f {}//{} {}//{} {}//{}", v0 + a as usize, n, v0 + b as usize, n + 1, v0 + c as usize, n + 2)?;
                n += 3;
            }
            None => {
                let face = mesh.triangle_normal(i);
                writeln!(out, "vn {} {} {}", face.x, face.y, face.z)?;
                writeln!(out, "f {}//{n} {}//{n} {}//{n}", v0 + a as usize, v0 + b as usize, v0 + c as usize)?;
                n += 1;
            }
        }
    }
    Ok(())
}

/// Read a mesh from OBJ format (simple: only v and f lines, triangulated faces).
pub fn read_obj(path: &str) -> io::Result<TriMesh> {
    let f = File::open(path)?;
    let reader = BufReader::new(f);
    let mut mesh = TriMesh::new();

    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.is_empty() {
            continue;
        }

        match parts[0] {
            "v" if parts.len() >= 4 => {
                let x: f64 = parts[1].parse().unwrap_or(0.0);
                let y: f64 = parts[2].parse().unwrap_or(0.0);
                let z: f64 = parts[3].parse().unwrap_or(0.0);
                mesh.add_vertex(dvec3(x, y, z));
            }
            "f" if parts.len() >= 4 => {
                // Parse face indices (OBJ is 1-based, may have v/vt/vn format)
                let vert_count = mesh.vertex_count() as u32;
                let indices: Vec<u32> = parts[1..]
                    .iter()
                    .filter_map(|s| {
                        // Handle v/vt/vn format: take only the vertex index
                        let idx_str = s.split('/').next()?;
                        let i = idx_str.parse::<u32>().ok()?;
                        if i == 0 || i > vert_count {
                            return None; // invalid index
                        }
                        Some(i - 1) // 1-based to 0-based
                    })
                    .collect();

                // Fan triangulate if more than 3 vertices
                if indices.len() >= 3 {
                    for i in 1..indices.len() - 1 {
                        mesh.add_triangle(indices[0], indices[i], indices[i + 1]);
                    }
                }
            }
            _ => {} // skip other lines
        }
    }

    Ok(mesh)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::make_unit_cube;
    use std::fs;

    #[test]
    fn test_obj_roundtrip() {
        let cube = make_unit_cube();
        let path = "/tmp/csg_test_cube.obj";
        write_obj(&cube, path).unwrap();

        let loaded = read_obj(path).unwrap();
        assert_eq!(loaded.vertex_count(), 8);
        assert_eq!(loaded.triangle_count(), 12);

        let bb = loaded.bounding_box();
        assert!((bb.min.x - (-0.5)).abs() < 1e-12);
        assert!((bb.max.x - 0.5).abs() < 1e-12);

        fs::remove_file(path).ok();
    }

    /// Two meshes written one after another are one file: named objects, a material each,
    /// a normal per face and indices that run on, which reads back as both meshes.
    #[test]
    fn obj_with_options_writes_objects_normals_and_running_indices() {
        let cube = make_unit_cube();
        let mut out = Vec::new();
        write_obj_with_options(&cube, &ObjOptions { object: Some("left cube"), mtl_name: Some("two.mtl"), material: Some("red"), ..Default::default() }, &mut out).unwrap();
        write_obj_with_options(&cube, &ObjOptions { object: Some("right"), material: Some("blue"), vertex_offset: 8, normal_offset: 12, ..Default::default() }, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines = |head: &str| text.lines().filter(|l| l.split(' ').next() == Some(head)).collect::<Vec<_>>();
        assert_eq!(lines("mtllib"), ["mtllib two.mtl"]);
        assert_eq!(lines("o"), ["o left_cube", "o right"], "names are single tokens");
        assert_eq!(lines("usemtl"), ["usemtl red", "usemtl blue"]);
        assert_eq!((lines("v").len(), lines("vn").len(), lines("f").len()), (16, 24, 24), "8 vertices, 12 face normals and 12 faces each");
        let last = lines("f")[23].split(' ').skip(1).map(|c| c.split_once("//").unwrap()).map(|(v, n)| (v.parse::<usize>().unwrap(), n.parse::<usize>().unwrap())).collect::<Vec<_>>();
        assert!(last.iter().all(|(v, n)| (9..=16).contains(v) && *n == 24), "the second cube's last face uses its own vertices and normal: {last:?}");
        let path = format!("{}/csg_test_options_{}.obj", std::env::temp_dir().display(), std::process::id());
        fs::write(&path, &text).unwrap();
        let loaded = read_obj(&path).unwrap();
        fs::remove_file(&path).ok();
        assert_eq!((loaded.vertex_count(), loaded.triangle_count()), (16, 24), "both cubes read back");
        let plain = {
            let mut out = Vec::new();
            write_obj_with_options(&cube, &ObjOptions { include_normals: false, ..Default::default() }, &mut out).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert!(!plain.contains("vn ") && !plain.contains("//") && plain.lines().filter(|l| l.starts_with("f ")).count() == 12, "without normals: plain faces");
    }
}
