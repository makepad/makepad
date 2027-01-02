/// A complex double.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Cx {
    pub re: f64,
    pub im: f64,
}

impl Cx {
    pub const I: Cx = Cx { re: 0.0, im: 1.0 };

    pub const fn new(re: f64, im: f64) -> Self {
        Cx { re, im }
    }

    pub const fn real(re: f64) -> Self {
        Cx { re, im: 0.0 }
    }

    pub fn polar(r: f64, angle: f64) -> Self {
        Cx::new(r * angle.cos(), r * angle.sin())
    }

    pub fn abs(self) -> f64 {
        self.re.hypot(self.im)
    }

    pub fn arg(self) -> f64 {
        self.im.atan2(self.re)
    }

    pub fn conj(self) -> Self {
        Cx::new(self.re, -self.im)
    }

    pub fn is_finite(self) -> bool {
        self.re.is_finite() && self.im.is_finite()
    }

    pub fn scale(self, k: f64) -> Self {
        Cx::new(self.re * k, self.im * k)
    }

    pub fn exp(self) -> Self {
        Self::polar(self.re.exp(), self.im)
    }

    /// The principal logarithm.
    pub fn ln(self) -> Self {
        Cx::new(self.abs().ln(), self.arg())
    }

    /// The principal square root.
    pub fn sqrt(self) -> Self {
        let r = self.abs();
        if r == 0.0 {
            return Cx::default();
        }
        let t = ((r + self.re.abs()) * 0.5).sqrt();
        if self.re >= 0.0 {
            Cx::new(t, self.im / (2.0 * t))
        } else {
            Cx::new(self.im.abs() / (2.0 * t), t.copysign(self.im))
        }
    }

    pub fn powi(self, n: i32) -> Self {
        let (mut base, mut acc, mut k) = (self, Cx::real(1.0), n.unsigned_abs());
        while k > 0 {
            if k & 1 == 1 {
                acc = acc * base;
            }
            base = base * base;
            k >>= 1;
        }
        if n < 0 { Cx::real(1.0) / acc } else { acc }
    }

    pub fn powc(self, e: Cx) -> Self {
        if self == Cx::default() {
            return if e.re > 0.0 { Cx::default() } else if e == Cx::default() { Cx::real(1.0) } else { Cx::real(f64::NAN) };
        }
        (e * self.ln()).exp()
    }

    pub fn sin(self) -> Self {
        Cx::new(self.re.sin() * self.im.cosh(), self.re.cos() * self.im.sinh())
    }

    pub fn cos(self) -> Self {
        Cx::new(self.re.cos() * self.im.cosh(), -self.re.sin() * self.im.sinh())
    }
}

impl std::ops::Add for Cx {
    type Output = Cx;
    fn add(self, o: Cx) -> Cx {
        Cx::new(self.re + o.re, self.im + o.im)
    }
}

impl std::ops::Sub for Cx {
    type Output = Cx;
    fn sub(self, o: Cx) -> Cx {
        Cx::new(self.re - o.re, self.im - o.im)
    }
}

impl std::ops::Mul for Cx {
    type Output = Cx;
    fn mul(self, o: Cx) -> Cx {
        Cx::new(self.re * o.re - self.im * o.im, self.re * o.im + self.im * o.re)
    }
}

impl std::ops::Div for Cx {
    type Output = Cx;
    /// Smith's algorithm: no overflow in the squares.
    fn div(self, o: Cx) -> Cx {
        if o.re.abs() >= o.im.abs() {
            let r = o.im / o.re;
            let d = o.re + o.im * r;
            Cx::new((self.re + self.im * r) / d, (self.im - self.re * r) / d)
        } else {
            let r = o.re / o.im;
            let d = o.re * r + o.im;
            Cx::new((self.re * r + self.im) / d, (self.im * r - self.re) / d)
        }
    }
}

impl std::ops::Neg for Cx {
    type Output = Cx;
    fn neg(self) -> Cx {
        Cx::new(-self.re, -self.im)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn functions_agree_with_their_identities() {
        let near = |a: Cx, b: Cx| (a - b).abs() < 1e-12;
        let z = Cx::new(0.7, -1.3);
        assert!(near(z.sqrt() * z.sqrt(), z));
        assert!(near((-z).sqrt() * (-z).sqrt(), -z));
        assert!(near(z.ln().exp(), z));
        assert!(near(z.sin() * z.sin() + z.cos() * z.cos(), Cx::real(1.0)));
        assert!(near(z.powi(-3) * z.powi(3), Cx::real(1.0)));
        assert!(near(Cx::I.powc(Cx::real(2.0)), Cx::real(-1.0)));
        assert!(near(z / z, Cx::real(1.0)));
    }
}
