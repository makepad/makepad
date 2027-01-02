//! Colours and colour maps.

use crate::error::MathsError;
use crate::expr::numeric::to_real;
use crate::expr::{Expr, Registry};
use std::sync::OnceLock;

/// Red, green, blue and opacity from 0 to 1, sRGB encoded.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Color {
    pub r: f64,
    pub g: f64,
    pub b: f64,
    pub a: f64,
}

const WHEEL_STEPS: usize = 720;

/// The colours of [`Color::of_phase`], evenly around the circle.
fn wheel() -> Vec<Color> {
    // Red's hue angle in Oklab, and gold's.
    const RED: f64 = 0.51;
    const GOLD: f64 = 1.6;
    let linear = |k: usize, chroma: f64| {
        let hue = k as f64 / WHEEL_STEPS as f64 * std::f64::consts::TAU + RED;
        let light = 0.72 + 0.05 * (hue - GOLD).cos();
        let (a, b) = (chroma * hue.cos(), chroma * hue.sin());
        let long = (light + 0.3963377774 * a + 0.2158037573 * b).powi(3);
        let middle = (light - 0.1055613458 * a - 0.0638541728 * b).powi(3);
        let short = (light - 0.0894841775 * a - 1.2914855480 * b).powi(3);
        [
            4.0767416621 * long - 3.3077115913 * middle + 0.2309699292 * short,
            -1.2684380046 * long + 2.6097574011 * middle - 0.3413193965 * short,
            -0.0041960863 * long - 0.7034186147 * middle + 1.7076147010 * short,
        ]
    };
    // As much colour as the screen has at each hue, up to a common strength.
    let most: Vec<f64> = (0..WHEEL_STEPS).map(|k| {
        let (mut chroma, mut beyond) = (0.0, 0.21);
        for _ in 0..30 {
            let middle = 0.5 * (chroma + beyond);
            if linear(k, middle).iter().all(|x| (0.0..=1.0).contains(x)) { chroma = middle } else { beyond = middle }
        }
        chroma
    }).collect();
    // The screen's corners would show as spokes. The mean of the least values around stays below the limit everywhere.
    const REACH: usize = 24;
    let around = |all: &[f64], k: usize| -> Vec<f64> { (0..=2 * REACH).map(|i| all[(k + WHEEL_STEPS + i - REACH) % WHEEL_STEPS]).collect() };
    let least: Vec<f64> = (0..WHEEL_STEPS).map(|k| around(&most, k).into_iter().fold(f64::INFINITY, f64::min)).collect();
    (0..WHEEL_STEPS).map(|k| {
        let near = around(&least, k);
        let encoded = linear(k, near.iter().sum::<f64>() / near.len() as f64).map(|x| if x <= 0.0031308 { 12.92 * x } else { 1.055 * x.powf(1.0 / 2.4) - 0.055 });
        let [r, g, b] = encoded.map(|x| x.clamp(0.0, 1.0));
        Color::rgb(r, g, b)
    }).collect()
}

const NAMED: &[(&str, u32)] = &[
    ("Black", 0x000000), ("White", 0xFFFFFF), ("Gray", 0x808080), ("LightGray", 0xD3D3D3), ("Red", 0xFF0000), ("Green", 0x00FF00),
    ("Blue", 0x0000FF), ("Cyan", 0x00FFFF), ("Magenta", 0xFF00FF), ("Yellow", 0xFFFF00), ("Orange", 0xFF8000), ("Purple", 0x800080),
    ("Pink", 0xFF8080), ("Brown", 0x996633), ("Coral", 0xFF7F50), ("Teal", 0x008080), ("Navy", 0x000080), ("Gold", 0xFFD700),
    ("Crimson", 0xDC143C), ("Indigo", 0x4B0082), ("Turquoise", 0x40E0D0), ("Violet", 0xEE82EE), ("Olive", 0x808000), ("Salmon", 0xFA8072),
];

impl Color {
    pub fn rgb(r: f64, g: f64, b: f64) -> Color {
        Color { r, g, b, a: 1.0 }
    }

    pub fn from_hex(rgb: u32) -> Color {
        let part = |shift: u32| f64::from(rgb >> shift & 255) / 255.0;
        Color::rgb(part(16), part(8), part(0))
    }

    /// The colour a name stands for: `Red`, `Coral`.
    pub fn named(name: &str) -> Option<Color> {
        NAMED.iter().find(|c| c.0 == name).map(|c| Color::from_hex(c.1))
    }

    /// The colours that have a name.
    pub fn names() -> impl Iterator<Item = &'static str> {
        NAMED.iter().map(|c| c.0)
    }

    /// Hue around the circle from 0 to 1, saturation, brightness.
    pub fn hsb(h: f64, s: f64, b: f64) -> Color {
        let part = |n: f64| {
            let k = (n + 6.0 * h).rem_euclid(6.0);
            b - b * s * k.min(4.0 - k).clamp(0.0, 1.0)
        };
        Color::rgb(part(5.0), part(3.0), part(1.0))
    }

    /// `t` of the way from this colour to `o`.
    pub fn mix(self, o: Color, t: f64) -> Color {
        let m = |a: f64, b: f64| a + (b - a) * t;
        Color { r: m(self.r, o.r), g: m(self.g, o.g), b: m(self.b, o.b), a: m(self.a, o.a) }
    }

    /// The vivid colour of an angle in turns: red at 0, through gold, emerald, cyan and violet to magenta. The hue goes around
    /// the circle of the Oklab space, with nearly the same light everywhere: a little more for gold and a little less for
    /// violet, where a screen has its strong colours.
    pub fn of_phase(turns: f64) -> Color {
        static WHEEL: OnceLock<Vec<Color>> = OnceLock::new();
        let wheel = WHEEL.get_or_init(wheel);
        let place = (turns - turns.floor()) * WHEEL_STEPS as f64;
        let i = place as usize;
        wheel[i % WHEEL_STEPS].mix(wheel[(i + 1) % WHEEL_STEPS], place - i as f64)
    }

    pub fn with_alpha(self, a: f64) -> Color {
        Color { a, ..self }
    }

    /// The colours of the curves of one plot, apart from each other also for most colour-blind readers.
    pub fn of_series(i: usize) -> Color {
        const SERIES: [u32; 8] = [0x3B7DD8, 0xE8743B, 0x2FA77C, 0xC94A7A, 0x8B6BD1, 0xC9A227, 0x3FB4C6, 0x7A7F8A];
        Color::from_hex(SERIES[i % SERIES.len()])
    }

    /// Red, green, blue, opacity as bytes.
    pub fn to_bytes(self) -> [u8; 4] {
        [self.r, self.g, self.b, self.a].map(|x| (x.clamp(0.0, 1.0) * 255.0).round() as u8)
    }

    /// Reads `Blue`, `rgb(r, g, b, a)`, `rgb("#3b7dd8")`, `hue(h, s, b, a)`, `gray(g, a)`.
    pub fn from_expr(e: &Expr) -> Option<Color> {
        if let Expr::Sym(s) = e {
            return Color::named(s.name());
        }
        let (name, args) = e.as_call()?;
        if let ("RGBColor", [Expr::Str(hex)]) = (name, args) {
            let hex = hex.strip_prefix('#').filter(|h| h.len() == 6)?;
            return u32::from_str_radix(hex, 16).ok().map(Color::from_hex);
        }
        let n = args.iter().map(to_real).collect::<Option<Vec<f64>>>()?;
        match (name, &n[..]) {
            ("RGBColor", [r, g, b]) => Some(Color::rgb(*r, *g, *b)),
            ("RGBColor", [r, g, b, a]) => Some(Color { r: *r, g: *g, b: *b, a: *a }),
            ("Hue", [h]) => Some(Color::hsb(*h, 1.0, 1.0)),
            ("Hue", [h, s, b]) => Some(Color::hsb(*h, *s, *b)),
            ("Hue", [h, s, b, a]) => Some(Color::hsb(*h, *s, *b).with_alpha(*a)),
            ("GrayLevel", [g]) => Some(Color::rgb(*g, *g, *g)),
            ("GrayLevel", [g, a]) => Some(Color { r: *g, g: *g, b: *g, a: *a }),
            _ => None,
        }
    }

    pub fn to_expr(self) -> Expr {
        if let Some((name, _)) = NAMED.iter().find(|c| Color::from_hex(c.1) == self) {
            return Expr::sym(name);
        }
        let mut parts = vec![Expr::Real(self.r), Expr::Real(self.g), Expr::Real(self.b)];
        if self.a != 1.0 {
            parts.push(Expr::Real(self.a));
        }
        Expr::call("RGBColor", parts)
    }
}

/// Colours for the numbers from 0 to 1.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum ColorMap {
    /// Dark violet over green to yellow; as bright as the number is large, so it survives printing in gray.
    #[default]
    Viridis,
    /// Black over red to light yellow.
    Inferno,
    /// Cyclic: the ends meet, for angles.
    Twilight,
    /// Dark red to white heat.
    Solar,
    /// Deep blue to pale green.
    Ocean,
    Gray,
    /// Evenly spaced colours, at least one.
    Custom(Vec<Color>),
}

impl ColorMap {
    pub const NAMED: [(&'static str, ColorMap); 6] = [
        ("Viridis", ColorMap::Viridis),
        ("Inferno", ColorMap::Inferno),
        ("Twilight", ColorMap::Twilight),
        ("Solar", ColorMap::Solar),
        ("Ocean", ColorMap::Ocean),
        ("Gray", ColorMap::Gray),
    ];

    /// The colour at `t`; the ends' colours beyond them, and clear for NaN.
    pub fn at(&self, t: f64) -> Color {
        let stops: &[u32] = match self {
            ColorMap::Viridis => &[0x440154, 0x3B528B, 0x21918C, 0x5EC962, 0xFDE725],
            ColorMap::Inferno => &[0x000004, 0x420A68, 0x932667, 0xDD513A, 0xFCA50A, 0xFCFFA4],
            ColorMap::Twilight => &[0xE2D9E2, 0x7FA1C4, 0x5A4FA0, 0x2F1437, 0x8B2F4F, 0xC98A6E, 0xE2D9E2],
            ColorMap::Solar => &[0x2B0703, 0x7A1B0C, 0xC64A12, 0xF29A2E, 0xFFE9A8],
            ColorMap::Ocean => &[0x071330, 0x0F3F6E, 0x1E7FA0, 0x5FBFB0, 0xDDF3DF],
            ColorMap::Gray => &[0x000000, 0xFFFFFF],
            ColorMap::Custom(colors) => return between(colors.len(), t, |i| colors[i]),
        };
        between(stops.len(), t, |i| Color::from_hex(stops[i]))
    }

    pub fn from_expr(e: &Expr) -> Option<ColorMap> {
        match e {
            Expr::Str(name) if matches!(&**name, "Grayscale" | "GrayLevel") => Some(ColorMap::Gray),
            Expr::Str(name) => ColorMap::NAMED.into_iter().find(|m| m.0 == &**name).map(|m| m.1),
            _ => e.items()?.iter().map(Color::from_expr).collect::<Option<Vec<_>>>().filter(|c| !c.is_empty()).map(ColorMap::Custom),
        }
    }

    pub fn to_expr(&self) -> Expr {
        match self {
            ColorMap::Custom(colors) => Expr::list(colors.iter().map(|c| c.to_expr()).collect::<Vec<_>>()),
            _ => Expr::string(ColorMap::NAMED.iter().find(|m| m.1 == *self).map_or("Viridis", |m| m.0)),
        }
    }
}

fn between(n: usize, t: f64, at: impl Fn(usize) -> Color) -> Color {
    if n == 0 || t.is_nan() {
        return Color::rgb(0.0, 0.0, 0.0).with_alpha(0.0);
    }
    let place = t.clamp(0.0, 1.0) * (n - 1) as f64;
    let i = (place as usize).min(n.saturating_sub(2));
    if n == 1 { at(0) } else { at(i).mix(at(i + 1), place - i as f64) }
}

pub(super) fn register(r: &mut Registry) {
    r.function("Lighter", "lighter(color, amount): mixed with white", |_, args| Ok(toward(args, Color::rgb(1.0, 1.0, 1.0))));
    r.function("Darker", "darker(color, amount): mixed with black", |_, args| Ok(toward(args, Color::rgb(0.0, 0.0, 0.0))));
    r.function("Blend", "blend([color, color, ...], t): the colour at t between evenly spaced ones", |_, args| {
        let [colors, t] = args else { return Ok(None) };
        let Some(map) = ColorMap::from_expr(colors) else { return Err(MathsError::Argument("Blend takes a list of colours".into())) };
        Ok(to_real(t).map(|t| map.at(t).to_expr()))
    });
    r.function("ColorData", "color_data(\"Viridis\", t): a colour of a named map, for t from 0 to 1", |_, args| match args {
        [name, t] => match ColorMap::from_expr(name) {
            Some(map) => Ok(to_real(t).map(|t| map.at(t).to_expr())),
            None => Err(MathsError::Argument(format!("the colour maps are {}", ColorMap::NAMED.map(|m| m.0).join(", ")))),
        },
        _ => Ok(None),
    });
}

fn toward(args: &[Expr], end: Color) -> Option<Expr> {
    let color = Color::from_expr(args.first()?)?;
    let amount = args.get(1).map_or(Some(1.0 / 3.0), to_real)?;
    Some(color.mix(end.with_alpha(color.a), amount).to_expr())
}
