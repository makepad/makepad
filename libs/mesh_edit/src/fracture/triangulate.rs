//! Stitch directed cut edges and triangulate only the material between
//! contours. Keep collinear boundary vertices shared with adjacent faces.
use super::{FractureError::InvalidCut, Result, V};
use crate::geometry::orient;

type Point = [f64; 2];
type Ring = Vec<usize>;

fn contours(mut edges: Vec<[V; 2]>) -> Result<(Vec<V>, Vec<Ring>)> {
    let mut points = Vec::with_capacity(edges.len());
    let mut rings = Vec::new();
    while let Some([start, mut next]) = edges.pop() {
        let first = points.len();
        points.push(start);
        while next != start {
            points.push(next);
            let j = edges.iter().position(|e| e[0] == next).ok_or(InvalidCut)?;
            next = edges.swap_remove(j)[1];
        }
        if points.len() - first < 3 {
            return Err(InvalidCut);
        }
        rings.push((first..points.len()).collect());
    }
    Ok((points, rings))
}

fn sides(ring: &[usize]) -> impl Iterator<Item = (usize, usize)> + '_ {
    ring.iter().copied().zip(ring.iter().cycle().skip(1).copied())
}

fn contains(p: &[Point], ring: &[usize], q: Point) -> bool {
    let mut inside = false;
    for (i, j) in sides(ring) {
        let (a, b) = (p[i], p[j]);
        if (a[1] > q[1]) != (b[1] > q[1])
            && (orient(a, b, q) > 0.0) == (b[1] > a[1])
        {
            inside = !inside;
        }
    }
    inside
}

// Join an inner ring to a visible vertex. A bridge occurs twice in the
// walk, in opposite directions, with the same indices at both ends.
fn bridge(p: &[Point], outer: &mut Ring, hole: &[usize], holes: &[Ring]) -> Result<()> {
    let h = (0..hole.len()).max_by(|&a, &b| p[hole[a]][0].total_cmp(&p[hole[b]][0])).unwrap();
    let a = p[hole[h]];
    let mut best = None;
    let mut length = f64::INFINITY;
    for (k, &v) in outer.iter().enumerate() {
        let b = p[v];
        let dx = a[0] - b[0];
        let dy = a[1] - b[1];
        let dist = dx * dx + dy * dy;
        if dist >= length {
            continue;
        }
        let intersects = |(i, j): (usize, usize)| {
            if i == v || j == v || i == hole[h] || j == hole[h] {
                return false;
            }
            let (c, d) = (p[i], p[j]);
            orient(a, b, c) * orient(a, b, d) <= 0.0
                && orient(c, d, a) * orient(c, d, b) <= 0.0
                && (0..2).all(|s| a[s].min(b[s]) <= c[s].max(d[s]) && c[s].min(d[s]) <= a[s].max(b[s]))
        };
        let mid = [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5];
        if contains(p, outer, mid) && !sides(outer).any(intersects)
            && !holes.iter().any(|r| contains(p, r, mid) || sides(r).any(intersects))
        {
            best = Some(k);
            length = dist;
        }
    }
    let k = best.ok_or(InvalidCut)?;
    let v = outer[k];
    outer.splice(k + 1..k + 1, hole[h..].iter().chain(&hole[..=h]).copied().chain([v]));
    Ok(())
}

fn ears(p: &[Point], mut ring: Ring, out: &mut Vec<[usize; 3]>) -> Result<()> {
    // Collinear runs on original triangle seams must not be clipped off as
    // sliver ears. Account for rounding in the preceding plane intersections.
    let origin = p[ring[0]];
    let scale = ring.iter().fold(0.0f64, |s, &i| {
        s.max((p[i][0] - origin[0]).abs()).max((p[i][1] - origin[1]).abs())
    });
    let tolerance = 32.0 * f64::EPSILON * scale * scale;
    while ring.len() > 3 {
        let n = ring.len();
        let mut ear = None;
        for i in 0..n {
            let tri = [ring[(i + n - 1) % n], ring[i], ring[(i + 1) % n]];
            let [a, b, c] = tri.map(|j| p[j]);
            if orient(a, b, c) <= tolerance {
                continue;
            }
            if !ring.iter().any(|&j| {
                !tri.contains(&j) && orient(a, b, p[j]) >= -tolerance
                    && orient(b, c, p[j]) >= -tolerance && orient(c, a, p[j]) >= -tolerance
            }) {
                ear = Some((i, tri));
                break;
            }
        }
        let (i, tri) = ear.ok_or(InvalidCut)?;
        out.push(tri);
        ring.remove(i);
    }
    out.push([ring[0], ring[1], ring[2]]);
    Ok(())
}

pub(super) fn triangles(edges: Vec<[V; 2]>, normal: V) -> Result<(Vec<V>, Vec<[usize; 3]>)> {
    let (vertices, rings) = contours(edges)?;
    if vertices.len() == 3 {
        return Ok((vertices, vec![[0, 1, 2]]));
    }
    let axis = normal.dominant_axis();
    let sign = normal.component(axis).signum();
    let p: Vec<Point> = vertices.iter().map(|v| {
        [v.component((axis + 1) % 3), sign * v.component((axis + 2) % 3)]
    }).collect();
    let mut triangles = Vec::with_capacity(vertices.len());
    if rings.len() == 1 {
        ears(&p, rings.into_iter().next().unwrap(), &mut triangles)?;
    } else {
        let area = |r: &Ring| sides(r).map(|(i, j)| orient(p[r[0]], p[i], p[j])).sum::<f64>();
        let (mut solids, holes): (Vec<_>, Vec<_>) = rings.into_iter().partition(|r| area(r) > 0.0);
        // A nested island can have holes of its own. Assign each hole
        // to the smallest enclosing outer boundary before bridging.
        let mut groups = vec![Vec::new(); solids.len()];
        for hole in holes {
            let i = (0..solids.len()).filter(|&i| contains(&p, &solids[i], p[hole[0]]))
                .min_by(|&i, &j| area(&solids[i]).total_cmp(&area(&solids[j]))).ok_or(InvalidCut)?;
            groups[i].push(hole);
        }
        for (mut solid, group) in solids.drain(..).zip(groups) {
            for hole in &group {
                bridge(&p, &mut solid, hole, &group)?;
            }
            ears(&p, solid, &mut triangles)?;
        }
    }
    Ok((vertices, triangles))
}
