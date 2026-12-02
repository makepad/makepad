//! Shared coordinate conventions (see gps.md): `f64` lon/lat at public API
//! boundaries, normalized web mercator (0..1) internally, and u32 fixed
//! point (norm × 2³²) in the file formats.

pub const EQUATOR_CIRCUMFERENCE_M: f64 = 40_075_016.686;
pub const EARTH_RADIUS_M: f64 = 6_371_000.0;
pub const MAX_MERCATOR_LAT: f64 = 85.051_128_78;
/// Maximum route geometry accepted on either side of the hosted API.
pub const MAX_ROUTE_POINTS: usize = 20_000;

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct LonLat {
    pub lon: f64,
    pub lat: f64,
}

impl LonLat {
    pub fn new(lon: f64, lat: f64) -> Self {
        Self { lon, lat }
    }
}

/// Lon/lat to normalized web mercator (x, y) in 0..1, y down.
pub fn lon_lat_to_norm(p: LonLat) -> (f64, f64) {
    let x = (p.lon + 180.0) / 360.0;
    let lat = p.lat.clamp(-MAX_MERCATOR_LAT, MAX_MERCATOR_LAT);
    let sin_lat = lat.to_radians().sin();
    let y = 0.5 - ((1.0 + sin_lat) / (1.0 - sin_lat)).ln() / (4.0 * std::f64::consts::PI);
    (x, y)
}

/// The latitude in degrees of a Mercator ordinate (radians): atan(sinh(merc)).
/// sinh is computed from expm1, accurate near 0, because libm's sinh raises the
/// binary's glibc floor to 2.44.
pub fn mercator_lat_deg(merc: f64) -> f64 {
    (0.5 * (merc.exp_m1() - (-merc).exp_m1())).atan().to_degrees()
}

pub fn norm_to_lon_lat(x: f64, y: f64) -> LonLat {
    let lon = x * 360.0 - 180.0;
    let lat = mercator_lat_deg(std::f64::consts::PI * (1.0 - 2.0 * y));
    LonLat::new(lon, lat)
}

/// Normalized 0..1 to u32 fixed point (norm × 2³²).
pub fn norm_to_fixed(v: f64) -> u32 {
    let scaled = (v.clamp(0.0, 1.0) * 4_294_967_296.0) as u64;
    scaled.min(u32::MAX as u64) as u32
}

pub fn fixed_to_norm(v: u32) -> f64 {
    v as f64 / 4_294_967_296.0
}

pub fn lon_lat_to_fixed(p: LonLat) -> (u32, u32) {
    let (x, y) = lon_lat_to_norm(p);
    (norm_to_fixed(x), norm_to_fixed(y))
}

pub fn fixed_to_lon_lat(x: u32, y: u32) -> LonLat {
    norm_to_lon_lat(fixed_to_norm(x), fixed_to_norm(y))
}

/// Great-circle distance in meters.
pub fn haversine_m(a: LonLat, b: LonLat) -> f64 {
    let (lat1, lat2) = (a.lat.to_radians(), b.lat.to_radians());
    let dlat = lat2 - lat1;
    let dlon = (b.lon - a.lon).to_radians();
    let h = (dlat * 0.5).sin().powi(2) + lat1.cos() * lat2.cos() * (dlon * 0.5).sin().powi(2);
    2.0 * EARTH_RADIUS_M * h.sqrt().asin()
}

/// Cumulative great-circle distance for every point in a polyline.
pub fn cumulative_distances(line: &[LonLat]) -> Option<Vec<f64>> {
    if line.is_empty() || line.len() > MAX_ROUTE_POINTS {
        return None;
    }
    let mut cumulative = Vec::with_capacity(line.len());
    cumulative.push(0.0);
    let mut total = 0.0;
    for segment in line.windows(2) {
        total += haversine_m(segment[0], segment[1]);
        if !total.is_finite() {
            return None;
        }
        cumulative.push(total);
    }
    Some(cumulative)
}

/// Samples a polyline at fixed great-circle-distance intervals. The caller's
/// distance metadata is deliberately irrelevant: segment lengths are always
/// recomputed from the geometry.
pub fn sample_polyline(line: &[LonLat], spacing_m: f64) -> Vec<(LonLat, f64)> {
    let mut samples = Vec::new();
    if line.is_empty() || !spacing_m.is_finite() || spacing_m <= 0.0 {
        return samples;
    }
    samples.push((line[0], 0.0));
    let mut cumulative = 0.0;
    let mut next_at = spacing_m;
    for segment in line.windows(2) {
        let length = haversine_m(segment[0], segment[1]);
        if !length.is_finite() || length <= 0.0 {
            continue;
        }
        while next_at <= cumulative + length {
            let fraction = (next_at - cumulative) / length;
            samples.push((
                LonLat::new(
                    segment[0].lon + (segment[1].lon - segment[0].lon) * fraction,
                    segment[0].lat + (segment[1].lat - segment[0].lat) * fraction,
                ),
                next_at,
            ));
            next_at += spacing_m;
        }
        cumulative += length;
    }
    if cumulative - samples.last().expect("start sample").1 > spacing_m * 0.5 {
        samples.push((*line.last().expect("non-empty polyline"), cumulative));
    }
    samples
}

/// Initial bearing from `a` to `b` in degrees, 0 = north, clockwise, 0..360.
pub fn bearing_deg(a: LonLat, b: LonLat) -> f64 {
    let (lat1, lat2) = (a.lat.to_radians(), b.lat.to_radians());
    let dlon = (b.lon - a.lon).to_radians();
    let y = dlon.sin() * lat2.cos();
    let x = lat1.cos() * lat2.sin() - lat1.sin() * lat2.cos() * dlon.cos();
    (y.atan2(x).to_degrees() + 360.0) % 360.0
}

/// Signed smallest angle from bearing `from` to bearing `to`, in -180..180.
/// Positive = clockwise (right turn).
pub fn bearing_delta_deg(from: f64, to: f64) -> f64 {
    let mut d = (to - from) % 360.0;
    if d > 180.0 {
        d -= 360.0;
    } else if d < -180.0 {
        d += 360.0;
    }
    d
}

/// Ground meters covered by one normalized-mercator unit at this latitude
/// (locally; mercator is conformal so it holds for both axes).
pub fn meters_per_norm_unit(lat: f64) -> f64 {
    EQUATOR_CIRCUMFERENCE_M * lat.clamp(-MAX_MERCATOR_LAT, MAX_MERCATOR_LAT).to_radians().cos()
}

/// Project point `p` onto segment `a`-`b` (all in one planar space).
/// Returns the projected point and the clamped parameter t in 0..1.
pub fn project_on_segment(
    p: (f64, f64),
    a: (f64, f64),
    b: (f64, f64),
) -> ((f64, f64), f64) {
    let ab = (b.0 - a.0, b.1 - a.1);
    let len_sq = ab.0 * ab.0 + ab.1 * ab.1;
    if len_sq <= 0.0 {
        return (a, 0.0);
    }
    let ap = (p.0 - a.0, p.1 - a.1);
    let t = ((ap.0 * ab.0 + ap.1 * ab.1) / len_sq).clamp(0.0, 1.0);
    ((a.0 + ab.0 * t, a.1 + ab.1 * t), t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mercator_lat_matches_libm_sinh() {
        for magnitude in [0.0, 1e-12, 1e-6, 0.1, 0.5, 1.0, 2.0, 3.0, std::f64::consts::PI] {
            for x in [magnitude, -magnitude] {
                let expected_sinh = x.sinh();
                let sinh = 0.5 * (x.exp_m1() - (-x).exp_m1());
                assert!(
                    (sinh - expected_sinh).abs() <= 1e-15 * expected_sinh.abs(),
                    "sinh({x}) gave {sinh}, expected {expected_sinh}"
                );
                let expected_lat = expected_sinh.atan().to_degrees();
                let lat = mercator_lat_deg(x);
                assert!(
                    (lat - expected_lat).abs() <= 1e-15 * expected_lat.abs(),
                    "mercator_lat_deg({x}) gave {lat}, expected {expected_lat}"
                );
            }
        }
    }

    #[test]
    fn mercator_roundtrip() {
        let p = LonLat::new(4.9041, 52.3676);
        let (x, y) = lon_lat_to_norm(p);
        let back = norm_to_lon_lat(x, y);
        assert!((back.lon - p.lon).abs() < 1e-9);
        assert!((back.lat - p.lat).abs() < 1e-9);
    }

    #[test]
    fn fixed_roundtrip() {
        let p = LonLat::new(4.9041, 52.3676);
        let (fx, fy) = lon_lat_to_fixed(p);
        let back = fixed_to_lon_lat(fx, fy);
        // 2^-32 of the world is ~9mm; expect well under 1e-6 degrees error.
        assert!((back.lon - p.lon).abs() < 1e-6);
        assert!((back.lat - p.lat).abs() < 1e-6);
    }

    #[test]
    fn haversine_known_distance() {
        // Amsterdam Centraal to Dam square is roughly 700m.
        let centraal = LonLat::new(4.9003, 52.3791);
        let dam = LonLat::new(4.8932, 52.3731);
        let d = haversine_m(centraal, dam);
        assert!(d > 600.0 && d < 900.0, "distance {}", d);
    }

    #[test]
    fn bearing_cardinals() {
        let origin = LonLat::new(4.9, 52.37);
        let north = LonLat::new(4.9, 52.38);
        let east = LonLat::new(4.92, 52.37);
        assert!(bearing_deg(origin, north).abs() < 1.0);
        assert!((bearing_deg(origin, east) - 90.0).abs() < 1.5);
        assert!((bearing_delta_deg(350.0, 10.0) - 20.0).abs() < 1e-9);
        assert!((bearing_delta_deg(10.0, 350.0) + 20.0).abs() < 1e-9);
    }

    #[test]
    fn segment_projection() {
        let (p, t) = project_on_segment((0.5, 1.0), (0.0, 0.0), (1.0, 0.0));
        assert_eq!(p, (0.5, 0.0));
        assert_eq!(t, 0.5);
        let (p, t) = project_on_segment((-1.0, 1.0), (0.0, 0.0), (1.0, 0.0));
        assert_eq!(p, (0.0, 0.0));
        assert_eq!(t, 0.0);
    }

    #[test]
    fn sampling_recomputes_segment_distances() {
        let line = [
            LonLat::new(0.0, 0.0),
            LonLat::new(0.045, 0.0),
            LonLat::new(0.09, 0.0),
        ];
        let cumulative = cumulative_distances(&line).unwrap();
        assert!(cumulative[1] > 4_900.0 && cumulative[1] < 5_100.0);
        let samples = sample_polyline(&line, 3_000.0);
        assert_eq!(samples[1].1, 3_000.0);
        assert!(samples[1].0.lon < line[1].lon, "3 km must land in the first segment");
    }

    #[test]
    fn sampling_half_spacing_boundary_uses_shared_earth_radius() {
        let line = [LonLat::new(0.0, 0.0), LonLat::new(0.004496606231, 0.0)];
        assert!(haversine_m(line[0], line[1]) < 500.0);
        assert_eq!(sample_polyline(&line, 1_000.0), vec![(line[0], 0.0)]);
    }
}
