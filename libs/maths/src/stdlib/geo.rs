//! Places on the Earth: distances and directions on the WGS 84 ellipsoid, great circles, and some of the world's cities.
//!
//! A place is `geo_position([latitude, longitude])` in degrees, a plain `[latitude, longitude]`, or the name of a city.

use super::fft::number;
use super::Module;
use crate::error::{MathsError, Result};
use crate::expr::arith::to_quantity;
use crate::expr::functions::bad;
use crate::expr::numeric::to_real;
use crate::expr::{Env, Expr, Registry};
use crate::num::{convert, Quantity, ScalarVal, UnitExpr};
use std::f64::consts::PI;

type Outcome = Result<Option<Expr>>;

pub const MODULE: Module = Module { register, numeric: &[], derivatives: &[], partials: &[] };

/// Latitude and longitude in degrees.
type Place = [f64; 2];

// The ellipsoid

/// The half axis at the equator in metres, and the flattening, of WGS 84.
const EQUATOR: f64 = 6_378_137.0;
const FLATTENING: f64 = 1.0 / 298.257223563;
const POLE: f64 = EQUATOR * (1.0 - FLATTENING);
/// The mean radius in metres, for a sphere.
const RADIUS: f64 = 6_371_008.8;

/// The sine and cosine of the latitude on the sphere around the ellipsoid.
fn reduced(latitude: f64) -> (f64, f64) {
    let t = ((1.0 - FLATTENING) * latitude.to_radians().tan()).atan();
    t.sin_cos()
}

/// Vincenty's series for the length of an arc: the factor of its angle, and what the angle is off by.
fn series(cos2_alpha: f64, sin: f64, cos: f64, cos_mid: f64) -> (f64, f64) {
    let u2 = cos2_alpha * (EQUATOR * EQUATOR - POLE * POLE) / (POLE * POLE);
    let a = 1.0 + u2 / 16384.0 * (4096.0 + u2 * (-768.0 + u2 * (320.0 - 175.0 * u2)));
    let b = u2 / 1024.0 * (256.0 + u2 * (-128.0 + u2 * (74.0 - 47.0 * u2)));
    let mid2 = cos_mid * cos_mid;
    let off = b * sin * (cos_mid + b / 4.0 * (cos * (2.0 * mid2 - 1.0) - b / 6.0 * cos_mid * (4.0 * sin * sin - 3.0) * (4.0 * mid2 - 3.0)));
    (a, off)
}

/// The part of the longitude that the flattening takes.
fn longitude_off(sin_alpha: f64, cos2_alpha: f64, angle: f64, sin: f64, cos: f64, cos_mid: f64) -> f64 {
    let c = FLATTENING / 16.0 * cos2_alpha * (4.0 + FLATTENING * (4.0 - 3.0 * cos2_alpha));
    (1.0 - c) * FLATTENING * sin_alpha * (angle + c * sin * (cos_mid + c * cos * (2.0 * cos_mid * cos_mid - 1.0)))
}

/// Vincenty's inverse method: metres and the direction at the start in radians. `None` for places almost opposite each other,
/// where it does not settle.
fn vincenty(a: Place, b: Place) -> Option<(f64, f64)> {
    let ((su1, cu1), (su2, cu2)) = (reduced(a[0]), reduced(b[0]));
    let across = turned(b[1] - a[1]).to_radians();
    let mut l = across;
    for _ in 0..200 {
        let (sl, cl) = l.sin_cos();
        let (x, y) = (cu2 * sl, cu1 * su2 - su1 * cu2 * cl);
        let (sin, cos) = (x.hypot(y), su1 * su2 + cu1 * cu2 * cl);
        if sin == 0.0 {
            return (cos > 0.0).then_some((0.0, 0.0));
        }
        let angle = sin.atan2(cos);
        let sin_alpha = cu1 * cu2 * sl / sin;
        let cos2_alpha = 1.0 - sin_alpha * sin_alpha;
        // Along the equator there is no middle.
        let cos_mid = if cos2_alpha > 1e-15 { cos - 2.0 * su1 * su2 / cos2_alpha } else { 0.0 };
        let next = across + longitude_off(sin_alpha, cos2_alpha, angle, sin, cos, cos_mid);
        if next.abs() > PI {
            return None;
        }
        if (next - l).abs() < 1e-13 {
            let (factor, off) = series(cos2_alpha, sin, cos, cos_mid);
            return Some((POLE * factor * (angle - off), x.atan2(y)));
        }
        l = next;
    }
    None
}

/// Vincenty's direct method: where `metres` in a direction (radians) lead.
fn destination(from: Place, metres: f64, direction: f64) -> Place {
    let (su1, cu1) = reduced(from[0]);
    let (sd, cd) = direction.sin_cos();
    let start = su1.atan2(cu1 * cd);
    let sin_alpha = cu1 * sd;
    let cos2_alpha = 1.0 - sin_alpha * sin_alpha;
    let mut angle = metres / POLE;
    for _ in 0..200 {
        let (sin, cos) = angle.sin_cos();
        let (factor, off) = series(cos2_alpha, sin, cos, (2.0 * start + angle).cos());
        let next = metres / (POLE * factor) + off;
        let still = (next - angle).abs() < 1e-14;
        angle = next;
        if still {
            break;
        }
    }
    let (sin, cos) = angle.sin_cos();
    let y = su1 * cos + cu1 * sin * cd;
    let x = (1.0 - FLATTENING) * sin_alpha.hypot(su1 * sin - cu1 * cos * cd);
    let across = (sin * sd).atan2(cu1 * cos - su1 * sin * cd);
    let l = across - longitude_off(sin_alpha, cos2_alpha, angle, sin, cos, (2.0 * start + angle).cos());
    [y.atan2(x).to_degrees(), turned(from[1] + l.to_degrees())]
}

/// The same longitude, from -180 up to 180.
fn turned(longitude: f64) -> f64 {
    if (-180.0..=180.0).contains(&longitude) { longitude } else { (longitude + 180.0).rem_euclid(360.0) - 180.0 }
}

// The sphere

/// The angle between two places seen from the middle of a sphere, by the haversine formula.
fn haversine(a: Place, b: Place) -> f64 {
    let half = |x: f64| (x.to_radians() * 0.5).sin().powi(2);
    let h = half(b[0] - a[0]) + a[0].to_radians().cos() * b[0].to_radians().cos() * half(b[1] - a[1]);
    2.0 * h.min(1.0).sqrt().asin()
}

fn spherical_direction(a: Place, b: Place) -> f64 {
    let (p, q, l) = (a[0].to_radians(), b[0].to_radians(), (b[1] - a[1]).to_radians());
    (l.sin() * q.cos()).atan2(p.cos() * q.sin() - p.sin() * q.cos() * l.cos())
}

/// Metres and direction (radians) from `a` to `b`.
fn between(a: Place, b: Place, env: &mut Env) -> (f64, f64) {
    vincenty(a, b).unwrap_or_else(|| {
        env.note("the places are almost opposite each other: measured on a sphere");
        (haversine(a, b) * RADIUS, spherical_direction(a, b))
    })
}

/// The longest step of a path, in radians: the two degrees at which maps draw a great circle, so they add nothing to one from here.
const STEP: f64 = 2.0 * PI / 180.0;

/// Adds the places on the great circle from `a` to `b`, without `a`.
fn great_circle(a: Place, b: Place, env: &mut Env, out: &mut Vec<Place>) -> Result<()> {
    let angle = haversine(a, b);
    // Steps that are only longer by rounding stay whole, so a path that has its places gets no more.
    let n = (angle / STEP - 1e-6).ceil().max(1.0);
    env.charge(n as u64)?;
    let unit = |p: Place| {
        let ((s, c), (sl, cl)) = (p[0].to_radians().sin_cos(), p[1].to_radians().sin_cos());
        [c * cl, c * sl, s]
    };
    let (u, v) = (unit(a), unit(b));
    let dot = |a: &[f64; 3], b: &[f64; 3]| a.iter().zip(b).map(|(a, b)| a * b).sum::<f64>();
    // The direction at u towards v; between opposite places every way is as short, and this one goes by a pole.
    let towards = |v: [f64; 3]| {
        let k = dot(&u, &v);
        let w: [f64; 3] = std::array::from_fn(|i| v[i] - k * u[i]);
        let size = dot(&w, &w).sqrt();
        (size > 1e-9).then(|| w.map(|x| x / size))
    };
    let w = towards(v).or_else(|| towards([0.0, 0.0, 1.0])).unwrap_or([1.0, 0.0, 0.0]);
    for i in 1..n as usize {
        let (s, c) = (angle * i as f64 / n).sin_cos();
        let p: [f64; 3] = std::array::from_fn(|k| c * u[k] + s * w[k]);
        out.push([p[2].atan2(p[0].hypot(p[1])).to_degrees(), p[1].atan2(p[0]).to_degrees()]);
    }
    out.push(b);
    Ok(())
}

// Cities

struct City {
    name: &'static str,
    country: &'static str,
    place: Place,
    /// Of the city itself, not of the region around it; rounded.
    population: i64,
}

const fn city(name: &'static str, country: &'static str, latitude: f64, longitude: f64, population: i64) -> City {
    City { name, country, place: [latitude, longitude], population }
}

static CITIES: &[City] = &[
    city("Accra", "Ghana", 5.6037, -0.1870, 2_000_000),
    city("Addis Ababa", "Ethiopia", 9.0300, 38.7400, 3_900_000),
    city("Amsterdam", "Netherlands", 52.3676, 4.9041, 930_000),
    city("Anchorage", "United States", 61.2181, -149.9003, 290_000),
    city("Athens", "Greece", 37.9838, 23.7275, 640_000),
    city("Auckland", "New Zealand", -36.8509, 174.7645, 1_480_000),
    city("Baghdad", "Iraq", 33.3152, 44.3661, 7_000_000),
    city("Bangkok", "Thailand", 13.7563, 100.5018, 8_300_000),
    city("Barcelona", "Spain", 41.3874, 2.1686, 1_660_000),
    city("Beijing", "China", 39.9042, 116.4074, 21_900_000),
    city("Berlin", "Germany", 52.5200, 13.4050, 3_680_000),
    city("Bogota", "Colombia", 4.7110, -74.0721, 7_700_000),
    city("Boston", "United States", 42.3601, -71.0589, 675_000),
    city("Brussels", "Belgium", 50.8503, 4.3517, 1_220_000),
    city("Budapest", "Hungary", 47.4979, 19.0402, 1_700_000),
    city("Buenos Aires", "Argentina", -34.6037, -58.3816, 3_120_000),
    city("Cairo", "Egypt", 30.0444, 31.2357, 10_000_000),
    city("Cape Town", "South Africa", -33.9249, 18.4241, 4_700_000),
    city("Casablanca", "Morocco", 33.5731, -7.5898, 3_300_000),
    city("Chicago", "United States", 41.8781, -87.6298, 2_700_000),
    city("Copenhagen", "Denmark", 55.6761, 12.5683, 650_000),
    city("Dakar", "Senegal", 14.7167, -17.4677, 1_200_000),
    city("Delhi", "India", 28.7041, 77.1025, 16_800_000),
    city("Denver", "United States", 39.7392, -104.9903, 715_000),
    city("Dhaka", "Bangladesh", 23.8103, 90.4125, 10_300_000),
    city("Dubai", "United Arab Emirates", 25.2048, 55.2708, 3_600_000),
    city("Dublin", "Ireland", 53.3498, -6.2603, 590_000),
    city("Edinburgh", "United Kingdom", 55.9533, -3.1883, 510_000),
    city("Hanoi", "Vietnam", 21.0278, 105.8342, 8_300_000),
    city("Helsinki", "Finland", 60.1699, 24.9384, 670_000),
    city("Hong Kong", "China", 22.3193, 114.1694, 7_500_000),
    city("Honolulu", "United States", 21.3069, -157.8583, 350_000),
    city("Istanbul", "Turkey", 41.0082, 28.9784, 15_700_000),
    city("Jakarta", "Indonesia", -6.2088, 106.8456, 10_600_000),
    city("Jerusalem", "Israel", 31.7683, 35.2137, 980_000),
    city("Johannesburg", "South Africa", -26.2041, 28.0473, 4_800_000),
    city("Karachi", "Pakistan", 24.8607, 67.0011, 18_900_000),
    city("Kathmandu", "Nepal", 27.7172, 85.3240, 860_000),
    city("Kyiv", "Ukraine", 50.4501, 30.5234, 2_950_000),
    city("Kyoto", "Japan", 35.0116, 135.7681, 1_450_000),
    city("Lagos", "Nigeria", 6.5244, 3.3792, 15_400_000),
    city("Lima", "Peru", -12.0464, -77.0428, 10_000_000),
    city("Lisbon", "Portugal", 38.7223, -9.1393, 550_000),
    city("London", "United Kingdom", 51.5074, -0.1278, 8_900_000),
    city("Los Angeles", "United States", 34.0522, -118.2437, 3_820_000),
    city("Madrid", "Spain", 40.4168, -3.7038, 3_330_000),
    city("Manila", "Philippines", 14.5995, 120.9842, 1_850_000),
    city("Melbourne", "Australia", -37.8136, 144.9631, 5_200_000),
    city("Mexico City", "Mexico", 19.4326, -99.1332, 9_200_000),
    city("Montreal", "Canada", 45.5019, -73.5674, 1_760_000),
    city("Moscow", "Russia", 55.7558, 37.6173, 13_000_000),
    city("Mumbai", "India", 19.0760, 72.8777, 12_400_000),
    city("Nairobi", "Kenya", -1.2921, 36.8219, 4_400_000),
    city("New York", "United States", 40.7128, -74.0060, 8_300_000),
    city("Nuuk", "Greenland", 64.1814, -51.6941, 20_000),
    city("Oslo", "Norway", 59.9139, 10.7522, 710_000),
    city("Paris", "France", 48.8566, 2.3522, 2_100_000),
    city("Perth", "Australia", -31.9505, 115.8605, 2_200_000),
    city("Prague", "Czech Republic", 50.0755, 14.4378, 1_360_000),
    city("Quito", "Ecuador", -0.1807, -78.4678, 1_800_000),
    city("Reykjavik", "Iceland", 64.1466, -21.9426, 140_000),
    city("Rio de Janeiro", "Brazil", -22.9068, -43.1729, 6_200_000),
    city("Rome", "Italy", 41.9028, 12.4964, 2_750_000),
    city("San Francisco", "United States", 37.7749, -122.4194, 810_000),
    city("Santiago", "Chile", -33.4489, -70.6693, 6_200_000),
    city("Sao Paulo", "Brazil", -23.5505, -46.6333, 11_500_000),
    city("Seattle", "United States", 47.6062, -122.3321, 750_000),
    city("Seoul", "South Korea", 37.5665, 126.9780, 9_400_000),
    city("Shanghai", "China", 31.2304, 121.4737, 24_900_000),
    city("Singapore", "Singapore", 1.3521, 103.8198, 5_900_000),
    city("Stockholm", "Sweden", 59.3293, 18.0686, 980_000),
    city("Sydney", "Australia", -33.8688, 151.2093, 5_300_000),
    city("Taipei", "Taiwan", 25.0330, 121.5654, 2_500_000),
    city("Tehran", "Iran", 35.6892, 51.3890, 9_000_000),
    city("Tokyo", "Japan", 35.6762, 139.6503, 14_000_000),
    city("Toronto", "Canada", 43.6532, -79.3832, 2_800_000),
    city("Ushuaia", "Argentina", -54.8019, -68.3030, 80_000),
    city("Vancouver", "Canada", 49.2827, -123.1207, 660_000),
    city("Vienna", "Austria", 48.2082, 16.3738, 2_000_000),
    city("Warsaw", "Poland", 52.2297, 21.0122, 1_860_000),
    city("Washington", "United States", 38.9072, -77.0369, 680_000),
    city("Wellington", "New Zealand", -41.2866, 174.7756, 215_000),
    city("Zurich", "Switzerland", 47.3769, 8.5417, 430_000),
];

/// A city by its name, in any case and with or without accents.
fn find_city(name: &str) -> Result<&'static City> {
    let plain = |c: char| match c {
        'á' | 'à' | 'â' | 'ã' | 'ä' => 'a',
        'é' | 'è' | 'ê' => 'e',
        'í' | 'ì' => 'i',
        'ó' | 'ô' | 'õ' | 'ö' => 'o',
        'ú' | 'ü' => 'u',
        c => c,
    };
    let key: String = name.trim().to_lowercase().chars().map(plain).collect();
    let key = match &key[..] {
        "new york city" | "nyc" => "new york",
        "new delhi" => "delhi",
        "washington, d.c." | "washington dc" => "washington",
        key => key,
    };
    CITIES.iter().find(|c| c.name.eq_ignore_ascii_case(key)).ok_or_else(|| MathsError::Argument(format!("there are no data about \"{name}\": CityData[] lists the cities")))
}

fn city_data(args: &[Expr]) -> Outcome {
    let property = |c: &City, name: &str| {
        Ok(match name {
            "Name" => Expr::string(c.name),
            "Country" => Expr::string(c.country),
            "Population" => Expr::int(c.population),
            "Coordinates" => Expr::vector(c.place.to_vec()),
            _ => return bad(format!("a city has \"name\", \"country\", \"population\" and \"coordinates\", but no \"{}\"", crate::syntax::names::of_head(name))),
        })
    };
    match args {
        [] => Ok(Some(Expr::list(CITIES.iter().map(|c| Expr::string(c.name)).collect::<Vec<_>>()))),
        [Expr::Str(name)] => {
            let c = find_city(name)?;
            let pairs = ["Name", "Country", "Population", "Coordinates"].iter().map(|p| Ok((Expr::string(p), property(c, p)?))).collect::<Result<_>>()?;
            Ok(Some(Expr::Assoc(pairs)))
        }
        [Expr::Str(name), Expr::Str(p)] => property(find_city(name)?, p).map(Some),
        _ => Ok(None),
    }
}

// Arguments and results

fn in_unit(e: &Expr, unit: &str) -> Result<f64> {
    match e {
        Expr::Quantity(q) => Ok(convert(q, &UnitExpr::parse(unit)?)?.value.to_f64()),
        _ => number(e),
    }
}

fn quantity(x: f64, unit: &str) -> Result<Expr> {
    Ok(Expr::quantity(Quantity::new(ScalarVal::Real(x), UnitExpr::parse(unit)?)?))
}

/// The place that an expression names; `None` while it has symbols in it.
fn place(e: &Expr) -> Result<Option<Place>> {
    if let Expr::Str(name) = e {
        return find_city(name).map(|c| Some(c.place));
    }
    if let Some([inner]) = e.args_of("GeoPosition") {
        return place(inner);
    }
    let Some(items) = e.items().filter(|i| i.len() == 2) else { return Ok(None) };
    if !items.iter().all(|x| to_real(x).is_some() || to_quantity(x).is_some()) {
        return Ok(None);
    }
    let p = [in_unit(&items[0], "deg")?, in_unit(&items[1], "deg")?];
    if !(-90.0..=90.0).contains(&p[0]) || !p[1].is_finite() {
        return Err(MathsError::Domain(format!("`{e}` is no place on the Earth: the latitude is from -90 to 90")));
    }
    Ok(Some(p))
}

fn position(p: Place) -> Expr {
    Expr::call("GeoPosition", [Expr::vector(p.to_vec())])
}

fn on_two(args: &[Expr], env: &mut Env, f: impl FnOnce(f64, f64) -> Result<Expr>) -> Outcome {
    let [a, b] = args else { return Ok(None) };
    let (Some(a), Some(b)) = (place(a)?, place(b)?) else { return Ok(None) };
    let (metres, direction) = between(a, b, env);
    f(metres, direction).map(Some)
}

fn register(r: &mut Registry) {
    r.function("GeoPosition", "geo_position([latitude, longitude]) in degrees, geo_position(\"Paris\")", |_, args| {
        let [e] = args else { return Ok(None) };
        let p = place(e)?;
        // Numbers stay as they were written.
        let named = matches!(e, Expr::Str(_)) || e.args_of("GeoPosition").is_some() || e.items().is_some_and(|i| i.iter().any(|x| matches!(x, Expr::Quantity(_))));
        Ok(p.filter(|_| named).map(position))
    });
    r.function("CityData", "city_data(\"Paris\", \"Population\"), city_data(\"Paris\"), city_data(): the names of all cities", |_, args| city_data(args));
    r.function("GeoDistance", "geo_distance(a, b): the shortest way over the ground, in km", |env, args| on_two(args, env, |metres, _| quantity(metres / 1000.0, "km")));
    r.function("GeoDirection", "geo_direction(a, b): the direction at a in degrees, from north over east", |env, args| {
        on_two(args, env, |_, direction| quantity((direction.to_degrees() + 0.0).rem_euclid(360.0), "deg"))
    });
    r.function("GeoDestination", "geo_destination(a, [distance, direction]): where one arrives; plain numbers are metres and degrees", |_, args| {
        let [a, way] = args else { return Ok(None) };
        let (Some(a), Some(way)) = (place(a)?, way.items().filter(|w| w.len() == 2)) else { return Ok(None) };
        if !way.iter().all(|x| to_real(x).is_some() || to_quantity(x).is_some()) {
            return Ok(None);
        }
        Ok(Some(position(destination(a, in_unit(&way[0], "m")?, in_unit(&way[1], "deg")?.to_radians()))))
    });
    r.function("GeoPath", "geo_path([a, b, ...]): the great circles from each place to the next, for `geo_graphics`", |env, args| {
        let Some(places) = args.first().filter(|_| args.len() == 1).and_then(|a| a.items()) else { return Ok(None) };
        let Some(places) = places.iter().map(place).collect::<Result<Option<Vec<_>>>>()? else { return Ok(None) };
        let Some(first) = places.first() else { return Ok(None) };
        let mut path = vec![*first];
        for w in places.windows(2) {
            great_circle(w[0], w[1], env, &mut path)?;
        }
        Ok(Some(Expr::call("GeoPath", [Expr::matrix(2, path.into_iter().flatten().collect())])))
    });
}
