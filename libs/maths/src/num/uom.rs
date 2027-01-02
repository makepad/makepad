//! Units of measure: exact dimensions, exact conversion factors, affine temperatures, logarithmic levels and the physical
//! constants.
//!
//! A [`Quantity`] holds its magnitude **in its own unit**, so `3 ft` is the number 3 and stays exact; without a unit it is
//! in coherent SI units. Factors of pi are kept apart from the fraction ([`Scale`]), so `90 deg` is exactly `5400 arcmin`.

use crate::error::{MathsError, Result};
use crate::num::{BigInt, BigRat, Interval};
use std::collections::HashMap;
use std::f64::consts::PI;
use std::fmt;
use std::sync::OnceLock;

/// An exact small fraction: the power of a base dimension or of a unit.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Exponent {
    num: i16,
    den: u16,
}

impl Exponent {
    pub const ZERO: Exponent = Exponent { num: 0, den: 1 };
    pub const ONE: Exponent = Exponent { num: 1, den: 1 };

    /// `num / den` in lowest terms; `None` when `den` is 0 or it does not fit.
    pub fn new(num: i64, den: i64) -> Option<Self> {
        if den == 0 {
            return None;
        }
        let (mut a, mut b) = (num.unsigned_abs(), den.unsigned_abs());
        while b != 0 {
            (a, b) = (b, a % b);
        }
        let g = a.max(1) as i64;
        let sign = den.signum();
        Some(Exponent { num: (sign * num / g).try_into().ok()?, den: (sign * den / g).try_into().ok()? })
    }

    pub fn from_rat(r: &BigRat) -> Option<Self> {
        Self::new(r.num().to_i64()?, r.den().to_i64()?)
    }

    pub fn to_rat(self) -> BigRat {
        BigRat::from_ratio(self.num as i64, self.den as i64).unwrap_or_else(BigRat::zero)
    }

    pub fn num(self) -> i16 {
        self.num
    }

    pub fn den(self) -> u16 {
        self.den
    }

    pub fn is_zero(self) -> bool {
        self.num == 0
    }

    fn add(self, o: Self) -> Option<Self> {
        Self::new(self.num as i64 * o.den as i64 + o.num as i64 * self.den as i64, self.den as i64 * o.den as i64)
    }

    fn mul(self, o: Self) -> Option<Self> {
        Self::new(self.num as i64 * o.num as i64, self.den as i64 * o.den as i64)
    }
}

impl fmt::Display for Exponent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.den == 1 { write!(f, "{}", self.num) } else { write!(f, "({}/{})", self.num, self.den) }
    }
}

impl fmt::Debug for Exponent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// The powers of the nine base dimensions: length, mass, time, current, temperature, amount, luminous intensity, angle and
/// information.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Dim(pub [Exponent; 9]);

/// The coherent unit of each base dimension.
pub const BASE_UNITS: [&str; 9] = ["m", "kg", "s", "A", "K", "mol", "cd", "rad", "bit"];
const BASE_NAMES: [&str; 9] = ["length", "mass", "time", "current", "temperature", "amount", "luminosity", "angle", "information"];

fn too_large() -> MathsError {
    MathsError::Domain("a unit's power is out of range".into())
}

impl Dim {
    pub const NONE: Dim = Dim([Exponent::ZERO; 9]);

    const fn ints(d: [i16; 9]) -> Dim {
        let mut out = [Exponent::ZERO; 9];
        let mut i = 0;
        while i < 9 {
            out[i] = Exponent { num: d[i], den: 1 };
            i += 1;
        }
        Dim(out)
    }

    pub fn is_none(&self) -> bool {
        *self == Self::NONE
    }

    pub fn mul(&self, o: &Dim) -> Result<Dim> {
        let mut out = *self;
        for (a, b) in out.0.iter_mut().zip(o.0) {
            *a = a.add(b).ok_or_else(too_large)?;
        }
        Ok(out)
    }

    pub fn pow(&self, e: Exponent) -> Result<Dim> {
        let mut out = *self;
        for a in &mut out.0 {
            *a = a.mul(e).ok_or_else(too_large)?;
        }
        Ok(out)
    }

    /// What the dimension is called: `length`, `force`, or a product of base dimensions.
    pub fn name(&self) -> String {
        if self.is_none() {
            return "dimensionless".into();
        }
        if let Some((_, name, _)) = NAMED.iter().find(|n| Dim::ints(n.2) == *self) {
            return (*name).into();
        }
        product(BASE_NAMES.iter().copied().zip(self.0), "·")
    }

    /// The dimension in coherent units: `kg m/s^2`.
    pub fn units(&self) -> String {
        let order = [1, 0, 2, 3, 4, 5, 6, 7, 8];
        let text = product(order.iter().map(|&i| (BASE_UNITS[i], self.0[i])), " ");
        if text.is_empty() { "1".into() } else { text }
    }
}

/// `m kg [name]`: how an error names a dimension.
impl fmt::Display for Dim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} [{}]", self.units(), self.name())
    }
}

/// A product of powers with the negative ones after a slash.
fn product<'a>(factors: impl Iterator<Item = (&'a str, Exponent)>, join: &str) -> String {
    let (mut top, mut bottom) = (Vec::new(), Vec::new());
    for (name, e) in factors.filter(|(_, e)| !e.is_zero()) {
        let shown = Exponent { num: e.num.saturating_abs(), ..e };
        let text = if shown == Exponent::ONE { name.to_string() } else { format!("{name}^{shown}") };
        if e.num > 0 { top.push(text) } else { bottom.push(text) }
    }
    let over = match bottom.len() {
        0 => return top.join(join),
        1 => bottom.remove(0),
        _ => format!("({})", bottom.join(join)),
    };
    format!("{}/{over}", if top.is_empty() { "1".into() } else { top.join(join) })
}

/// Derived units that name their dimension, in the order they are preferred for display.
const NAMED: &[(&str, &str, [i16; 9])] = &[
    ("Hz", "frequency", [0, 0, -1, 0, 0, 0, 0, 0, 0]),
    ("N", "force", [1, 1, -2, 0, 0, 0, 0, 0, 0]),
    ("Pa", "pressure", [-1, 1, -2, 0, 0, 0, 0, 0, 0]),
    ("J", "energy", [2, 1, -2, 0, 0, 0, 0, 0, 0]),
    ("W", "power", [2, 1, -3, 0, 0, 0, 0, 0, 0]),
    ("C", "charge", [0, 0, 1, 1, 0, 0, 0, 0, 0]),
    ("V", "voltage", [2, 1, -3, -1, 0, 0, 0, 0, 0]),
    ("ohm", "resistance", [2, 1, -3, -2, 0, 0, 0, 0, 0]),
    ("S", "conductance", [-2, -1, 3, 2, 0, 0, 0, 0, 0]),
    ("F", "capacitance", [-2, -1, 4, 2, 0, 0, 0, 0, 0]),
    ("Wb", "magnetic flux", [2, 1, -2, -1, 0, 0, 0, 0, 0]),
    ("T", "magnetic flux density", [0, 1, -2, -1, 0, 0, 0, 0, 0]),
    ("H", "inductance", [2, 1, -2, -2, 0, 0, 0, 0, 0]),
    ("m", "length", [1, 0, 0, 0, 0, 0, 0, 0, 0]),
    ("kg", "mass", [0, 1, 0, 0, 0, 0, 0, 0, 0]),
    ("s", "time", [0, 0, 1, 0, 0, 0, 0, 0, 0]),
    ("A", "current", [0, 0, 0, 1, 0, 0, 0, 0, 0]),
    ("K", "temperature", [0, 0, 0, 0, 1, 0, 0, 0, 0]),
    ("mol", "amount", [0, 0, 0, 0, 0, 1, 0, 0, 0]),
    ("cd", "luminosity", [0, 0, 0, 0, 0, 0, 1, 0, 0]),
    ("rad", "angle", [0, 0, 0, 0, 0, 0, 0, 1, 0]),
    ("bit", "information", [0, 0, 0, 0, 0, 0, 0, 0, 1]),
    ("m/s", "speed", [1, 0, -1, 0, 0, 0, 0, 0, 0]),
    ("m/s^2", "acceleration", [1, 0, -2, 0, 0, 0, 0, 0, 0]),
    ("m^2", "area", [2, 0, 0, 0, 0, 0, 0, 0, 0]),
    ("m^3", "volume", [3, 0, 0, 0, 0, 0, 0, 0, 0]),
];

/// A quantity's magnitude: exact, a double, or an enclosure. An operation keeps the strongest claim its operands allow:
/// exact with exact is exact, anything with an interval is an interval, else a double.
#[derive(Clone, Debug, PartialEq)]
pub enum ScalarVal {
    Exact(BigRat),
    Real(f64),
    Interval(Interval),
}

impl ScalarVal {
    pub fn from_i64(n: i64) -> Self {
        ScalarVal::Exact(BigRat::from_i64(n))
    }

    pub fn to_f64(&self) -> f64 {
        match self {
            ScalarVal::Exact(r) => r.to_f64(),
            ScalarVal::Real(x) => *x,
            ScalarVal::Interval(i) => i.midpoint(),
        }
    }

    pub fn to_interval(&self) -> Interval {
        match self {
            ScalarVal::Exact(r) => Interval::from_rat(r),
            ScalarVal::Real(x) => Interval::point(*x),
            ScalarVal::Interval(i) => *i,
        }
    }

    pub fn is_zero(&self) -> bool {
        match self {
            ScalarVal::Exact(r) => r.is_zero(),
            ScalarVal::Real(x) => *x == 0.0,
            ScalarVal::Interval(i) => i.contains(0.0),
        }
    }

    fn zip(&self, o: &Self, exact: fn(&BigRat, &BigRat) -> BigRat, real: fn(f64, f64) -> f64, interval: fn(Interval, Interval) -> Interval) -> Self {
        match (self, o) {
            (ScalarVal::Exact(a), ScalarVal::Exact(b)) => ScalarVal::Exact(exact(a, b)),
            (ScalarVal::Interval(_), _) | (_, ScalarVal::Interval(_)) => ScalarVal::Interval(interval(self.to_interval(), o.to_interval())),
            _ => ScalarVal::Real(real(self.to_f64(), o.to_f64())),
        }
    }

    pub fn add(&self, o: &Self) -> Self {
        self.zip(o, |a, b| a + b, |a, b| a + b, |a, b| a + b)
    }

    pub fn sub(&self, o: &Self) -> Self {
        self.zip(o, |a, b| a - b, |a, b| a - b, |a, b| a - b)
    }

    pub fn mul(&self, o: &Self) -> Self {
        self.zip(o, |a, b| a * b, |a, b| a * b, |a, b| a * b)
    }

    pub fn div(&self, o: &Self) -> Result<Self> {
        if o.is_zero() {
            return Err(MathsError::DivisionByZero);
        }
        if let (ScalarVal::Exact(a), ScalarVal::Exact(b)) = (self, o) {
            return Ok(ScalarVal::Exact(a.div(b)?));
        }
        Ok(self.zip(o, |a, _| a.clone(), |a, b| a / b, |a, b| a / b))
    }

    /// `self^e`: exact while the root is.
    pub fn pow(&self, e: Exponent) -> Result<Self> {
        if let ScalarVal::Exact(r) = self {
            if r.is_zero() && e.num < 0 {
                return Err(MathsError::DivisionByZero);
            }
            if let Some(root) = r.root(e.den as u32) {
                return Ok(ScalarVal::Exact(root.pow(e.num as i32)?));
            }
        }
        if e.den != 1 && self.to_interval().hi() < 0.0 {
            return Err(MathsError::Domain("a fractional power of a negative quantity is not real".into()));
        }
        Ok(match self {
            ScalarVal::Interval(i) => ScalarVal::Interval(i.pow(Interval::from_rat(&e.to_rat()))?),
            _ => ScalarVal::Real(self.to_f64().powf(e.num as f64 / e.den as f64)),
        })
    }
}

impl fmt::Display for ScalarVal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScalarVal::Exact(r) => f.write_str(&show_rat(r)),
            ScalarVal::Real(x) => f.write_str(&crate::syntax::printer::real_text(*x)),
            ScalarVal::Interval(i) => write!(f, "({i})"),
        }
    }
}

/// A fraction as a reader of measurements expects it: a finite decimal when it is short, else about its value.
fn show_rat(r: &BigRat) -> String {
    if r.is_integer() && r.num().bit_len() <= 64 {
        return r.to_string();
    }
    for places in 1..=12u32 {
        let scaled = r * &BigRat::from_int(BigInt::from_u64(10).pow(places));
        if scaled.is_integer() {
            let digits = scaled.num().abs().to_string();
            if digits.len() > 15 {
                break;
            }
            let digits = format!("{digits:0>width$}", width = places as usize + 1);
            let (whole, fraction) = digits.split_at(digits.len() - places as usize);
            return format!("{}{whole}.{fraction}", if r.is_negative() { "-" } else { "" });
        }
    }
    crate::syntax::printer::real_text(r.to_f64())
}

/// A conversion factor `value * pi^pi`.
#[derive(Clone, Debug, PartialEq)]
pub struct Scale {
    value: ScalarVal,
    pi: i32,
}

impl Scale {
    fn one() -> Self {
        Scale { value: ScalarVal::from_i64(1), pi: 0 }
    }

    fn mul(&self, o: &Scale) -> Scale {
        Scale { value: self.value.mul(&o.value), pi: self.pi + o.pi }
    }

    fn pow(&self, e: Exponent) -> Result<Scale> {
        let pi = self.pi * e.num as i32;
        if pi % e.den as i32 == 0 {
            return Ok(Scale { value: self.value.pow(e)?, pi: pi / e.den as i32 });
        }
        let whole = ScalarVal::Real(self.value.to_f64() * PI.powi(self.pi));
        Ok(Scale { value: whole.pow(e)?, pi: 0 })
    }

    fn div(&self, o: &Scale) -> Result<Scale> {
        Ok(Scale { value: self.value.div(&o.value)?, pi: self.pi - o.pi })
    }

    /// `x` times the factor; pi makes an exact number a double and an enclosure one that holds it.
    fn apply(&self, x: &ScalarVal) -> ScalarVal {
        let y = x.mul(&self.value);
        match (self.pi, &y) {
            (0, _) => y,
            (n, ScalarVal::Interval(i)) => ScalarVal::Interval(*i * Interval::pi().powi(n)),
            (n, _) if y.is_zero() || n == 0 => y,
            (n, _) => ScalarVal::Real(y.to_f64() * PI.powi(n)),
        }
    }
}

/// How a unit's magnitude maps to coherent units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnitKind {
    Linear,
    /// `x` of the unit is `(x + offset) * scale`, the offset an exact fraction (a temperature with its own zero).
    Affine { num: i64, den: i64 },
    /// `x` of the unit is `scale * 10^(x/10)`.
    Decibel,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Prefixes {
    None,
    Si,
    /// SI and binary prefixes (information).
    Both,
}

struct UnitDef {
    name: &'static str,
    scale: Scale,
    dim: Dim,
    kind: UnitKind,
    prefixes: Prefixes,
}

/// (symbol, power of ten).
const SI: &[(&str, i32)] = &[
    ("da", 1), ("y", -24), ("z", -21), ("a", -18), ("f", -15), ("p", -12), ("n", -9), ("u", -6), ("µ", -6), ("μ", -6), ("m", -3), ("c", -2),
    ("d", -1), ("h", 2), ("k", 3), ("M", 6), ("G", 9), ("T", 12), ("P", 15), ("E", 18), ("Z", 21), ("Y", 24),
];
/// (symbol, power of two).
const IEC: &[(&str, u32)] = &[("Ki", 10), ("Mi", 20), ("Gi", 30), ("Ti", 40), ("Pi", 50), ("Ei", 60)];

/// Every unit: its names, its factor to coherent units (a product of decimals, fractions and `pi`), its dimension by the
/// name of a named unit or `L^a..` products, and its prefixes. Definitions: the SI Brochure (9th edition), the 1959 yard and
/// pound agreement, and IAU 2012/2015 resolutions.
const UNITS: &[(&str, &str, &str, Prefixes)] = &[
    ("m meter metre meters metres", "1", "m", Prefixes::Si),
    ("in inch inches", "0.0254", "m", Prefixes::None),
    ("ft foot feet", "0.3048", "m", Prefixes::None),
    ("yd yard yards", "0.9144", "m", Prefixes::None),
    ("mi mile miles", "1609.344", "m", Prefixes::None),
    ("nmi", "1852", "m", Prefixes::None),
    ("mil", "0.0000254", "m", Prefixes::None),
    ("angstrom Å", "1e-10", "m", Prefixes::None),
    ("AU au", "149597870700", "m", Prefixes::None),
    ("ly lightyear lightyears", "9460730472580800", "m", Prefixes::None),
    ("pc parsec parsecs", "648000 149597870700 /pi", "m", Prefixes::Si),
    ("ha hectare hectares", "10000", "m^2", Prefixes::None),
    ("acre acres", "4046.8564224", "m^2", Prefixes::None),
    ("L l liter litre liters litres", "0.001", "m^3", Prefixes::Si),
    ("gal gallon gallons", "0.003785411784", "m^3", Prefixes::None),
    ("qt quart quarts", "0.000946352946", "m^3", Prefixes::None),
    ("pt pint pints", "0.000473176473", "m^3", Prefixes::None),
    ("cup cups", "0.0002365882365", "m^3", Prefixes::None),
    ("floz", "0.0000295735295625", "m^3", Prefixes::None),
    ("tbsp", "0.00001478676478125", "m^3", Prefixes::None),
    ("tsp", "0.00000492892159375", "m^3", Prefixes::None),
    ("g gram grams", "0.001", "kg", Prefixes::Si),
    ("t tonne tonnes", "1000", "kg", Prefixes::Si),
    ("lb lbs pound pounds", "0.45359237", "kg", Prefixes::None),
    ("oz ounce ounces", "0.028349523125", "kg", Prefixes::None),
    ("u amu Da", "1.66053906892e-27", "kg", Prefixes::None),
    ("carat ct", "0.0002", "kg", Prefixes::None),
    ("s sec second seconds", "1", "s", Prefixes::Si),
    ("min minute minutes", "60", "s", Prefixes::None),
    ("h hr hour hours", "3600", "s", Prefixes::None),
    ("d day days", "86400", "s", Prefixes::None),
    ("week weeks", "604800", "s", Prefixes::None),
    ("yr year years", "31557600", "s", Prefixes::Si),
    ("Hz hertz", "1", "Hz", Prefixes::Si),
    ("rpm", "1 /60", "Hz", Prefixes::None),
    ("N newton newtons", "1", "N", Prefixes::Si),
    ("lbf", "4.4482216152605", "N", Prefixes::None),
    ("dyn", "0.00001", "N", Prefixes::None),
    ("J joule joules", "1", "J", Prefixes::Si),
    ("cal calorie calories", "4.184", "J", Prefixes::Si),
    ("Wh", "3600", "J", Prefixes::Si),
    ("eV", "1.602176634e-19", "J", Prefixes::Si),
    ("erg ergs", "1e-7", "J", Prefixes::None),
    ("BTU Btu", "1055.05585262", "J", Prefixes::None),
    ("W watt watts", "1", "W", Prefixes::Si),
    ("hp horsepower", "745.69987158227022", "W", Prefixes::None),
    ("Pa pascal pascals", "1", "Pa", Prefixes::Si),
    ("bar bars", "100000", "Pa", Prefixes::Si),
    ("atm", "101325", "Pa", Prefixes::None),
    ("Torr torr", "101325 /760", "Pa", Prefixes::None),
    ("mmHg", "133.322387415", "Pa", Prefixes::None),
    ("psi", "4.4482216152605 /0.00064516", "Pa", Prefixes::None),
    ("A amp ampere amps amperes", "1", "A", Prefixes::Si),
    ("V volt volts", "1", "V", Prefixes::Si),
    ("ohm ohms Ω Ω", "1", "ohm", Prefixes::Si),
    ("S siemens", "1", "S", Prefixes::Si),
    ("C coulomb coulombs", "1", "C", Prefixes::Si),
    ("F farad farads", "1", "F", Prefixes::Si),
    ("H henry henries", "1", "H", Prefixes::Si),
    ("Wb weber webers", "1", "Wb", Prefixes::Si),
    ("T tesla teslas", "1", "T", Prefixes::Si),
    ("G_gauss gauss", "0.0001", "T", Prefixes::None),
    ("K kelvin kelvins", "1", "K", Prefixes::Si),
    ("deltaC delta_degC Δ°C", "1", "K", Prefixes::None),
    ("deltaF delta_degF Δ°F", "5 /9", "K", Prefixes::None),
    ("mol mole moles", "1", "mol", Prefixes::Si),
    ("cd candela candelas", "1", "cd", Prefixes::Si),
    ("rad radian radians", "1", "rad", Prefixes::Si),
    ("deg degree degrees °", "1 /180 pi", "rad", Prefixes::None),
    ("arcmin", "1 /10800 pi", "rad", Prefixes::None),
    ("arcsec", "1 /648000 pi", "rad", Prefixes::Si),
    ("turn turns rev", "2 pi", "rad", Prefixes::None),
    ("bit bits b", "1", "bit", Prefixes::Both),
    ("byte bytes B", "8", "bit", Prefixes::Both),
    ("bps", "1", "bit/s", Prefixes::Both),
    ("mph", "0.44704", "m/s", Prefixes::None),
    ("kph", "1000 /3600", "m/s", Prefixes::None),
    ("knot knots kn", "1852 /3600", "m/s", Prefixes::None),
    ("percent", "0.01", "1", Prefixes::None),
];

/// Physical and astronomical constants: names, value, unit. Exact by the 2019 SI where a definition fixes them; the measured
/// ones carry CODATA 2022 and IAU nominal values.
const CONSTANTS: &[(&str, &str, &str)] = &[
    ("c c_light", "299792458", "m/s"),
    ("h h_planck", "6.62607015e-34", "J s"),
    ("hbar", "6.62607015e-34 /2 /pi", "J s"),
    ("e_charge", "1.602176634e-19", "C"),
    ("k_B", "1.380649e-23", "J/K"),
    ("N_A", "6.02214076e23", "1/mol"),
    ("R_gas", "6.02214076e23 1.380649e-23", "J/(mol K)"),
    ("sigma_sb", "5.670374419e-8", "W/(m^2 K^4)"),
    ("G G_grav", "6.67430e-11", "m^3/(kg s^2)"),
    ("g0", "9.80665", "m/s^2"),
    ("eps0", "8.8541878188e-12", "F/m"),
    ("mu0", "1.25663706127e-6", "H/m"),
    ("m_e", "9.1093837139e-31", "kg"),
    ("m_p", "1.67262192595e-27", "kg"),
    ("M_earth", "5.9722e24", "kg"),
    ("R_earth", "6371000", "m"),
    ("M_sun", "1.98841e30", "kg"),
    ("R_sun", "695700000", "m"),
    ("M_moon", "7.346e22", "kg"),
];

struct Registry {
    units: Vec<UnitDef>,
    names: HashMap<&'static str, u16>,
    constants: HashMap<&'static str, Quantity>,
}

fn table_scale(text: &str) -> Scale {
    let mut out = Scale::one();
    for word in text.split(' ') {
        let (word, inverse) = word.strip_prefix('/').map_or((word, false), |w| (w, true));
        if word == "pi" {
            out.pi += if inverse { -1 } else { 1 };
            continue;
        }
        let factor = ScalarVal::Exact(BigRat::parse_decimal(word).expect("the unit table holds decimals"));
        out.value = if inverse { out.value.div(&factor).expect("the unit table holds no zero") } else { out.value.mul(&factor) };
    }
    out
}

fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let named = |name: &str| NAMED.iter().find(|n| n.0 == name).map(|n| Dim::ints(n.2));
        let mut units = Vec::new();
        let mut names = HashMap::new();
        let mut add = |unit_names: &'static str, scale: Scale, dim: Dim, kind: UnitKind, prefixes: Prefixes| {
            for name in unit_names.split(' ') {
                names.insert(name, units.len() as u16);
            }
            units.push(UnitDef { name: unit_names.split(' ').next().unwrap_or(unit_names), scale, dim, kind, prefixes });
        };
        for &(unit_names, scale, dim, prefixes) in UNITS {
            let dim = named(dim).unwrap_or(if dim == "1" { Dim::NONE } else { Dim::ints([0, 0, -1, 0, 0, 0, 0, 0, 1]) });
            add(unit_names, table_scale(scale), dim, UnitKind::Linear, prefixes);
        }
        let kelvin = named("K").unwrap_or(Dim::NONE);
        add("°C degC celsius", Scale::one(), kelvin, UnitKind::Affine { num: 27315, den: 100 }, Prefixes::None);
        add("°F degF fahrenheit", table_scale("5 /9"), kelvin, UnitKind::Affine { num: 45967, den: 100 }, Prefixes::None);
        add("dB decibel decibels", Scale::one(), Dim::NONE, UnitKind::Decibel, Prefixes::None);
        add("dBm", table_scale("0.001"), named("W").unwrap_or(Dim::NONE), UnitKind::Decibel, Prefixes::None);
        add("dBW", Scale::one(), named("W").unwrap_or(Dim::NONE), UnitKind::Decibel, Prefixes::None);
        let mut registry = Registry { units, names, constants: HashMap::new() };
        let mut constants = HashMap::new();
        for &(constant_names, value, unit) in CONSTANTS {
            let unit = parse_unit_in(&registry, unit).expect("the constant table holds units");
            let scale = table_scale(value);
            let dim = unit.dim_in(&registry).expect("the constant table holds units");
            let quantity = Quantity { value: scale.apply(&ScalarVal::from_i64(1)), dim, unit_hint: Some(unit) };
            for name in constant_names.split(' ') {
                constants.insert(name, quantity.clone());
            }
        }
        registry.constants = constants;
        registry
    })
}

/// A physical constant by name (`c`, `M_earth`).
pub fn constant(name: &str) -> Option<Quantity> {
    registry().constants.get(name).cloned()
}

/// The names of every unit and of every constant, for completion.
pub fn known_names() -> (Vec<&'static str>, Vec<&'static str>) {
    let r = registry();
    let (mut units, mut constants): (Vec<_>, Vec<_>) = (r.names.keys().copied().collect(), r.constants.keys().copied().collect());
    units.sort_unstable();
    constants.sort_unstable();
    (units, constants)
}

/// One unit with its prefix.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct UnitRef {
    unit: u16,
    /// An index into the SI prefixes, then the binary ones.
    prefix: Option<u8>,
}

impl UnitRef {
    fn find(r: &Registry, name: &str) -> Option<UnitRef> {
        if let Some(&unit) = r.names.get(name) {
            return Some(UnitRef { unit, prefix: None });
        }
        let prefixes = SI.iter().map(|p| p.0).chain(IEC.iter().map(|p| p.0));
        prefixes.enumerate().find_map(|(i, prefix)| {
            let unit = *r.names.get(name.strip_prefix(prefix)?)?;
            let allowed = match r.units[unit as usize].prefixes {
                Prefixes::None => false,
                Prefixes::Si => i < SI.len(),
                Prefixes::Both => true,
            };
            allowed.then_some(UnitRef { unit, prefix: Some(i as u8) })
        })
    }

    fn scale(self, r: &Registry) -> Scale {
        let base = r.units[self.unit as usize].scale.clone();
        let Some(prefix) = self.prefix.map(usize::from) else { return base };
        let factor = match SI.get(prefix) {
            Some(&(_, ten)) => BigRat::from_i64(10).pow(ten).unwrap_or_else(|_| BigRat::one()),
            None => BigRat::from_int(BigInt::one() << IEC[prefix - SI.len()].1 as usize),
        };
        Scale { value: base.value.mul(&ScalarVal::Exact(factor)), pi: base.pi }
    }

    fn name(self) -> String {
        let prefix = self.prefix.map_or("", |i| SI.get(i as usize).map_or_else(|| IEC[i as usize - SI.len()].0, |p| p.0));
        format!("{prefix}{}", registry().units[self.unit as usize].name)
    }
}

/// A product of powers of units, in the order written.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
pub struct UnitExpr {
    factors: Vec<(UnitRef, Exponent)>,
}

impl UnitExpr {
    /// The unit called `name`, with an SI or binary prefix if it takes one.
    pub fn named(name: &str) -> Option<UnitExpr> {
        UnitRef::find(registry(), name).map(|unit| UnitExpr { factors: vec![(unit, Exponent::ONE)] })
    }

    /// Whether `name` is a unit.
    pub fn is_name(name: &str) -> bool {
        UnitRef::find(registry(), name).is_some()
    }

    /// Parses `km/h`, `kg m^2/s^2`, `J/(mol K)`.
    pub fn parse(text: &str) -> Result<UnitExpr> {
        parse_unit_in(registry(), text)
    }

    pub fn is_none(&self) -> bool {
        self.factors.is_empty()
    }

    pub fn factors(&self) -> &[(UnitRef, Exponent)] {
        &self.factors
    }

    pub fn mul(&self, o: &UnitExpr) -> Result<UnitExpr> {
        let mut out = self.clone();
        for &(unit, e) in &o.factors {
            match out.factors.iter_mut().find(|f| f.0 == unit) {
                Some(f) => f.1 = f.1.add(e).ok_or_else(too_large)?,
                None => out.factors.push((unit, e)),
            }
        }
        out.factors.retain(|f| !f.1.is_zero());
        Ok(out)
    }

    pub fn pow(&self, e: Exponent) -> Result<UnitExpr> {
        let mut out = self.clone();
        for f in &mut out.factors {
            f.1 = f.1.mul(e).ok_or_else(too_large)?;
        }
        out.factors.retain(|f| !f.1.is_zero());
        Ok(out)
    }

    pub fn dim(&self) -> Result<Dim> {
        self.dim_in(registry())
    }

    fn dim_in(&self, r: &Registry) -> Result<Dim> {
        self.factors.iter().try_fold(Dim::NONE, |d, &(unit, e)| d.mul(&r.units[unit.unit as usize].dim.pow(e)?))
    }

    fn scale(&self) -> Result<Scale> {
        self.factors.iter().try_fold(Scale::one(), |s, &(unit, e)| Ok(s.mul(&unit.scale(registry()).pow(e)?)))
    }

    /// The kind of a unit standing alone; within a product every unit is linear (a temperature there is a difference).
    fn kind(&self) -> UnitKind {
        match self.factors[..] {
            [(unit, Exponent::ONE)] => registry().units[unit.unit as usize].kind,
            _ => UnitKind::Linear,
        }
    }

    /// A temperature scale with its own zero, or a level in decibels: its magnitudes do not multiply.
    pub fn is_linear(&self) -> bool {
        self.kind() == UnitKind::Linear
    }

    /// `x` of this unit in coherent units.
    fn to_base(&self, x: &ScalarVal) -> Result<ScalarVal> {
        let scale = self.scale()?;
        Ok(match self.kind() {
            UnitKind::Linear => scale.apply(x),
            UnitKind::Affine { num, den } => scale.apply(&x.add(&offset(num, den))),
            UnitKind::Decibel => scale.apply(&ten_to(&x.div(&ScalarVal::from_i64(10))?)),
        })
    }

    /// The coherent magnitude `x` in this unit.
    fn from_base(&self, x: &ScalarVal) -> Result<ScalarVal> {
        let inverse = Scale::one().div(&self.scale()?)?;
        Ok(match self.kind() {
            UnitKind::Linear => inverse.apply(x),
            UnitKind::Affine { num, den } => inverse.apply(x).sub(&offset(num, den)),
            UnitKind::Decibel => log_ten(&inverse.apply(x))?.mul(&ScalarVal::from_i64(10)),
        })
    }
}

fn offset(num: i64, den: i64) -> ScalarVal {
    ScalarVal::Exact(BigRat::from_ratio(num, den).unwrap_or_else(BigRat::zero))
}

fn ten_to(x: &ScalarVal) -> ScalarVal {
    match x {
        ScalarVal::Exact(r) if r.is_integer() && r.num().bit_len() < 10 => {
            ScalarVal::Exact(BigRat::from_i64(10).pow(r.num().to_i64().unwrap_or(0) as i32).unwrap_or_else(|_| BigRat::one()))
        }
        ScalarVal::Interval(i) => ScalarVal::Interval((*i * Interval::point(10.0).ln().unwrap_or(Interval::ALL)).exp()),
        _ => ScalarVal::Real(10f64.powf(x.to_f64())),
    }
}

fn log_ten(x: &ScalarVal) -> Result<ScalarVal> {
    if let ScalarVal::Interval(i) = x {
        return Ok(ScalarVal::Interval(i.ln()?.div(Interval::point(10.0).ln()?)?));
    }
    let y = x.to_f64();
    if y <= 0.0 {
        return Err(MathsError::Domain("a level in decibels needs a positive quantity".into()));
    }
    let guess = y.log10();
    // An exact power of ten has an exact logarithm.
    if let (ScalarVal::Exact(r), Ok(p)) = (x, BigRat::from_i64(10).pow(guess.round().clamp(-400.0, 400.0) as i32)) {
        if *r == p {
            return Ok(ScalarVal::from_i64(guess.round() as i64));
        }
    }
    Ok(ScalarVal::Real(guess))
}

impl fmt::Display for UnitExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<(String, Exponent)> = self.factors.iter().map(|&(unit, e)| (unit.name(), e)).collect();
        f.write_str(&product(names.iter().map(|(n, e)| (n.as_str(), *e)), " "))
    }
}

/// The unit grammar: factors separated by spaces, `*` or `·`; `/` divides by the next factor; `^` with an optional fraction.
fn parse_unit_in(r: &Registry, text: &str) -> Result<UnitExpr> {
    struct P<'a> {
        r: &'a Registry,
        text: &'a str,
        at: usize,
    }
    impl P<'_> {
        fn bad<T>(&self, what: &str) -> Result<T> {
            Err(MathsError::parse(self.at.min(self.text.len())..self.text.len(), what))
        }
        fn peek(&self) -> Option<char> {
            self.text[self.at..].chars().next()
        }
        fn skip(&mut self) {
            while let Some(c) = self.peek().filter(|c| c.is_whitespace()) {
                self.at += c.len_utf8();
            }
        }
        fn eat(&mut self, c: char) -> bool {
            self.skip();
            let found = self.peek() == Some(c);
            if found {
                self.at += c.len_utf8();
            }
            found
        }
        fn product(&mut self, depth: usize) -> Result<UnitExpr> {
            let mut out = self.power(depth)?;
            loop {
                self.skip();
                match self.peek() {
                    None | Some(')') => return Ok(out),
                    Some('/') => {
                        self.at += 1;
                        let over = self.power(depth)?;
                        out = out.mul(&over.pow(Exponent { num: -1, den: 1 })?)?;
                    }
                    Some(c) => {
                        if matches!(c, '*' | '·') {
                            self.at += c.len_utf8();
                        }
                        out = out.mul(&self.power(depth)?)?;
                    }
                }
            }
        }
        fn power(&mut self, depth: usize) -> Result<UnitExpr> {
            self.skip();
            let base = if self.eat('(') {
                if depth > 16 {
                    return Err(MathsError::TooDeep);
                }
                let inner = self.product(depth + 1)?;
                if !self.eat(')') {
                    return self.bad("expected `)`");
                }
                inner
            } else {
                let start = self.at;
                while let Some(c) = self.peek().filter(|c| c.is_alphanumeric() || matches!(c, '_' | '°')) {
                    if matches!(c, '²' | '³') {
                        break;
                    }
                    self.at += c.len_utf8();
                }
                match &self.text[start..self.at] {
                    "" => return self.bad("expected a unit"),
                    "1" => UnitExpr::default(),
                    name => {
                        let Some(unit) = UnitRef::find(self.r, name) else { return Err(MathsError::UnknownUnit(name.into())) };
                        UnitExpr { factors: vec![(unit, Exponent::ONE)] }
                    }
                }
            };
            for (c, n) in [('²', 2), ('³', 3)] {
                if self.eat(c) {
                    return base.pow(Exponent { num: n, den: 1 });
                }
            }
            if !self.eat('^') {
                return Ok(base);
            }
            let grouped = self.eat('(');
            let num = self.int()?;
            let den = if grouped && self.eat('/') { self.int()? } else { 1 };
            if grouped && !self.eat(')') {
                return self.bad("expected `)`");
            }
            base.pow(Exponent::new(num, den).ok_or_else(too_large)?)
        }
        fn int(&mut self) -> Result<i64> {
            let negative = self.eat('-');
            self.skip();
            let start = self.at;
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.at += 1;
            }
            match self.text[start..self.at].parse::<i64>() {
                Ok(n) => Ok(if negative { -n } else { n }),
                Err(_) => self.bad("expected a whole number"),
            }
        }
    }
    let mut p = P { r, text, at: 0 };
    let out = p.product(0)?;
    if p.at < text.len() {
        return p.bad("expected a unit");
    }
    Ok(out)
}

/// A number with a dimension.
#[derive(Clone, Debug, PartialEq)]
pub struct Quantity {
    /// The magnitude in `unit_hint`, or in coherent SI units without one.
    pub value: ScalarVal,
    pub dim: Dim,
    /// The unit the quantity is written in.
    pub unit_hint: Option<UnitExpr>,
}

impl Quantity {
    /// `value` of `unit`.
    pub fn new(value: ScalarVal, unit: UnitExpr) -> Result<Self> {
        let dim = unit.dim()?;
        Ok(Quantity { value, dim, unit_hint: (!unit.is_none()).then_some(unit) })
    }

    pub fn dimensionless(value: ScalarVal) -> Self {
        Quantity { value, dim: Dim::NONE, unit_hint: None }
    }

    /// `value` in coherent SI units of `dim`.
    pub fn coherent(value: ScalarVal, dim: Dim) -> Self {
        Quantity { value, dim, unit_hint: None }
    }

    /// The magnitude in coherent SI units.
    pub fn base_value(&self) -> Result<ScalarVal> {
        match &self.unit_hint {
            Some(unit) => unit.to_base(&self.value),
            None => Ok(self.value.clone()),
        }
    }

    pub fn to_base(&self) -> Result<Quantity> {
        Ok(Quantity::coherent(self.base_value()?, self.dim))
    }

    fn kind(&self) -> UnitKind {
        self.unit_hint.as_ref().map_or(UnitKind::Linear, UnitExpr::kind)
    }

    /// Itself when its unit multiplies, else its value in coherent units.
    fn linear(&self) -> Result<Quantity> {
        if self.kind() == UnitKind::Linear { Ok(self.clone()) } else { self.to_base() }
    }

    fn mismatch<T>(&self, action: &'static str, o: &Quantity) -> Result<T> {
        Err(MathsError::Dimension { action, left: self.dim.to_string(), right: o.dim.to_string() })
    }

    /// The value of `o` in this quantity's unit.
    fn matched(&self, o: &Quantity) -> Result<ScalarVal> {
        if self.unit_hint == o.unit_hint {
            return Ok(o.value.clone());
        }
        let base = o.base_value()?;
        self.unit_hint.as_ref().map_or_else(|| Ok(base.clone()), |u| u.from_base(&base))
    }

    /// The sum in this quantity's unit. A temperature on a scale (`20 °C`) takes a difference (`5 K`, `5 deltaC`) and stays on
    /// its scale; two readings on a scale have no sum.
    pub fn add(&self, o: &Quantity) -> Result<Quantity> {
        self.combine(o, false)
    }

    /// The difference; of two readings on a temperature scale, a temperature difference in kelvin.
    pub fn sub(&self, o: &Quantity) -> Result<Quantity> {
        self.combine(o, true)
    }

    fn combine(&self, o: &Quantity, minus: bool) -> Result<Quantity> {
        let apply = |a: &ScalarVal, b: &ScalarVal| if minus { a.sub(b) } else { a.add(b) };
        let with = |value: ScalarVal| Quantity { value, ..self.clone() };
        match (self.kind(), o.kind()) {
            // A gain in dB adds to any level.
            (UnitKind::Decibel, UnitKind::Decibel) if o.dim.is_none() => return Ok(with(apply(&self.value, &o.value))),
            (UnitKind::Decibel, UnitKind::Decibel) if self.dim.is_none() && !minus => return Ok(Quantity { value: o.value.add(&self.value), ..o.clone() }),
            (UnitKind::Decibel, UnitKind::Decibel) if self.dim == o.dim && minus => {
                let ratio = self.base_value()?.div(&o.base_value()?)?;
                let db = UnitExpr::named("dB").unwrap_or_default();
                return Quantity::new(db.from_base(&ratio)?, db);
            }
            _ => {}
        }
        if self.dim != o.dim {
            return self.mismatch(if minus { "subtract" } else { "add" }, o);
        }
        let affine = |k: UnitKind| matches!(k, UnitKind::Affine { .. });
        match (affine(self.kind()), affine(o.kind())) {
            (true, true) if minus => Ok(Quantity::coherent(self.base_value()?.sub(&o.base_value()?), self.dim)),
            (true, true) => Err(MathsError::Domain("two readings on a temperature scale have no sum: write the difference in K, deltaC or deltaF".into())),
            (true, false) => {
                let scale = self.unit_hint.as_ref().map_or_else(|| Ok(Scale::one()), UnitExpr::scale)?;
                let step = Scale::one().div(&scale)?.apply(&o.base_value()?);
                Ok(with(apply(&self.value, &step)))
            }
            (false, true) if !minus => o.add(self),
            _ => Ok(with(apply(&self.value, &self.matched(o)?))),
        }
    }

    pub fn mul(&self, o: &Quantity) -> Result<Quantity> {
        let (a, b) = (self.linear()?, o.linear()?);
        let dim = a.dim.mul(&b.dim)?;
        // A quantity in coherent units joins one with a unit in coherent units.
        if a.unit_hint.is_none() && !a.dim.is_none() || b.unit_hint.is_none() && !b.dim.is_none() {
            return Ok(Quantity::coherent(a.base_value()?.mul(&b.base_value()?), dim));
        }
        let unit = a.unit_hint.unwrap_or_default().mul(&b.unit_hint.unwrap_or_default())?;
        let value = a.value.mul(&b.value);
        if dim.is_none() && !unit.is_none() {
            // Units that cancel leave a number.
            return Ok(Quantity::dimensionless(unit.to_base(&value)?));
        }
        Ok(Quantity { value, dim, unit_hint: (!unit.is_none()).then_some(unit) })
    }

    pub fn div(&self, o: &Quantity) -> Result<Quantity> {
        self.mul(&o.pow(Exponent { num: -1, den: 1 })?)
    }

    pub fn pow(&self, e: Exponent) -> Result<Quantity> {
        let a = self.linear()?;
        let unit_hint = a.unit_hint.map(|u| u.pow(e)).transpose()?.filter(|u| !u.is_none());
        Ok(Quantity { value: a.value.pow(e)?, dim: a.dim.pow(e)?, unit_hint })
    }

    pub fn neg(&self) -> Quantity {
        Quantity { value: ScalarVal::from_i64(0).sub(&self.value), ..self.clone() }
    }

    /// Which is larger, for quantities of one dimension that are not overlapping enclosures.
    pub fn compare(&self, o: &Quantity) -> Result<Option<std::cmp::Ordering>> {
        if self.dim != o.dim {
            return self.mismatch("compare", o);
        }
        let (a, b) = (self.base_value()?, o.base_value()?);
        Ok(match (&a, &b) {
            (ScalarVal::Exact(x), ScalarVal::Exact(y)) => Some(x.cmp(y)),
            (ScalarVal::Interval(_), _) | (_, ScalarVal::Interval(_)) => {
                let (x, y) = (a.to_interval(), b.to_interval());
                x.is_disjoint(&y).then(|| x.lo().total_cmp(&y.lo()))
            }
            _ => a.to_f64().partial_cmp(&b.to_f64()),
        })
    }

    /// The quantity as text in the unit it is written in when that unit is a named one, else in the coherent unit named for
    /// its dimension: `N` rather than `kg m/s^2`.
    pub fn format_auto(&self) -> String {
        let (value, unit) = self.shown();
        if unit.is_empty() { value.to_string() } else { format!("{value} {unit}") }
    }

    /// The magnitude and the unit that [`Quantity::format_auto`] writes.
    pub fn shown(&self) -> (ScalarVal, String) {
        if let Some(unit) = &self.unit_hint {
            let simple = unit.factors.len() <= 1 || self.dim.name().contains('·') || !NAMED[..13].iter().any(|n| Dim::ints(n.2) == self.dim);
            if simple {
                return (self.value.clone(), unit.to_string());
            }
        }
        if self.dim.is_none() {
            return (self.value.clone(), String::new());
        }
        let value = self.base_value().unwrap_or_else(|_| self.value.clone());
        let named = NAMED[..13].iter().find(|n| Dim::ints(n.2) == self.dim);
        (value, named.map_or_else(|| self.dim.units(), |n| n.0.to_string()))
    }
}

impl fmt::Display for Quantity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_auto())
    }
}

/// Expresses a quantity in another unit of its dimension.
pub fn convert(quantity: &Quantity, unit: &UnitExpr) -> Result<Quantity> {
    let dim = unit.dim()?;
    if dim != quantity.dim {
        return Err(MathsError::Dimension { action: "convert", left: quantity.dim.to_string(), right: format!("{unit} = {dim}") });
    }
    if quantity.unit_hint.as_ref() == Some(unit) {
        return Ok(quantity.clone());
    }
    // One factor between two linear units keeps pi out of the numbers where it cancels.
    let value = match &quantity.unit_hint {
        Some(from) if from.is_linear() && unit.is_linear() => from.scale()?.div(&unit.scale()?)?.apply(&quantity.value),
        _ => unit.from_base(&quantity.base_value()?)?,
    };
    Ok(Quantity { value, dim, unit_hint: (!unit.is_none()).then(|| unit.clone()) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(value: &str, unit: &str) -> Quantity {
        Quantity::new(ScalarVal::Exact(BigRat::parse_decimal(value).unwrap()), UnitExpr::parse(unit).unwrap()).unwrap()
    }

    fn to(quantity: &Quantity, unit: &str) -> String {
        convert(quantity, &UnitExpr::parse(unit).unwrap()).unwrap().to_string()
    }

    #[test]
    fn conversions_are_exact() {
        assert_eq!(to(&q("1", "in"), "cm"), "2.54 cm");
        assert_eq!(to(&q("3", "ft").add(&q("4", "in")).unwrap(), "cm"), "101.6 cm");
        assert_eq!(to(&q("100", "°C"), "°F"), "212 °F");
        assert_eq!(to(&q("-40", "degF"), "degC"), "-40 °C");
        assert_eq!(to(&q("0", "K"), "degC"), "-273.15 °C");
        assert_eq!(to(&q("20", "dBm"), "mW"), "100 mW");
        assert_eq!(to(&q("1", "W"), "dBm"), "30 dBm");
        assert_eq!(to(&q("90", "deg"), "arcmin"), "5400 arcmin");
        assert_eq!(to(&q("180", "deg"), "rad"), "3.141592653589793 rad");
        assert_eq!(to(&q("1", "GiB"), "B"), "1073741824 byte");
        assert_eq!(to(&q("36", "km/h"), "m/s"), "10 m/s");
        assert_eq!(to(&q("1", "ly"), "km"), "9460730472580.8 km");
        assert_eq!(to(&q("4", "m^2").pow(Exponent::new(1, 2).unwrap()).unwrap(), "cm"), "200 cm");
    }

    #[test]
    fn named_units_and_dimension_errors() {
        assert_eq!(q("2", "kg").mul(&q("3", "m/s^2")).unwrap().to_string(), "6 N");
        assert_eq!(q("12", "V").div(&q("4", "ohm")).unwrap().to_base().unwrap().to_string(), "3 A");
        assert_eq!(q("6", "J").div(&q("2", "s")).unwrap().to_string(), "3 W");
        let error = q("3", "m").add(&q("5", "s")).unwrap_err().to_string();
        assert!(error.contains("m [length]") && error.contains("s [time]"), "{error}");
        assert!(convert(&q("1", "m"), &UnitExpr::parse("kg").unwrap()).is_err());
        let half = q("1", "m").pow(Exponent::new(1, 2).unwrap()).unwrap();
        assert_eq!(half.to_string(), "1 m^(1/2)");
        for bad in ["", "m/", "(m", "m^", "m^(1/0)", "blorp", "kin", "m)"] {
            assert!(UnitExpr::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn temperatures_and_levels_combine_as_readings() {
        assert_eq!(q("20", "degC").add(&q("5", "K")).unwrap().to_string(), "25 °C");
        assert_eq!(q("20", "degC").sub(&q("5", "degC")).unwrap().to_string(), "15 K");
        assert!(q("20", "degC").add(&q("5", "degC")).is_err());
        assert_eq!(q("9", "deltaF").add(&q("0", "K")).unwrap().to_base().unwrap().to_string(), "5 K");
        assert_eq!(q("20", "dBm").add(&q("3", "dB")).unwrap().to_string(), "23 dBm");
        assert_eq!(q("20", "dBm").sub(&q("17", "dBm")).unwrap().to_string().split('.').next(), Some("3"));
        // Within a product a temperature is on the absolute scale.
        assert_eq!(q("0", "degC").mul(&q("1", "J/K")).unwrap().to_string(), "273.15 J");
    }

    #[test]
    fn every_table_entry_resolves() {
        let (units, constants) = known_names();
        assert!(units.len() > 150 && constants.len() >= 22);
        for name in units {
            let unit = UnitExpr::parse(name).unwrap();
            let one = Quantity::new(ScalarVal::from_i64(1), unit.clone()).unwrap();
            let back = convert(&one.to_base().unwrap(), &unit).unwrap();
            assert!((back.value.to_f64() - 1.0).abs() < 1e-9, "{name}");
        }
        assert_eq!(constant("c").unwrap().value, ScalarVal::from_i64(299_792_458));
        assert!((constant("hbar").unwrap().value.to_f64() - 1.054_571_817e-34).abs() < 1e-42);
        for (prefixed, factor) in [("km", 1e3), ("µs", 1e-6), ("dam", 10.0), ("Mbps", 1e6), ("Kibit", 1024.0), ("mL", 1e-6), ("kWh", 3.6e6), ("kcal", 4184.0)] {
            let base = Quantity::new(ScalarVal::from_i64(1), UnitExpr::parse(prefixed).unwrap()).unwrap().base_value().unwrap();
            assert!((base.to_f64() / factor - 1.0).abs() < 1e-12, "{prefixed}");
        }
    }
}
