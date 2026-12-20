#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

impl Point {
    pub const ZERO: Self = Self { x: 0.0, y: 0.0 };

    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Size {
    pub width: f32,
    pub height: f32,
}

impl Size {
    pub const ZERO: Self = Self { width: 0.0, height: 0.0 };

    pub const fn new(width: f32, height: f32) -> Self {
        Self { width, height }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub const ZERO: Self = Self { x: 0.0, y: 0.0, width: 0.0, height: 0.0 };

    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self { x, y, width, height }
    }

    pub fn right(self) -> f32 {
        self.x + self.width
    }

    pub fn bottom(self) -> f32 {
        self.y + self.height
    }

    pub fn contains(self, p: Point) -> bool {
        p.x >= self.x && p.x < self.right() && p.y >= self.y && p.y < self.bottom()
    }

    pub fn intersects(self, other: Rect) -> bool {
        self.x < other.right()
            && self.right() > other.x
            && self.y < other.bottom()
            && self.bottom() > other.y
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EdgeSizes {
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub left: f32,
}

impl EdgeSizes {
    pub const ZERO: Self = Self { top: 0.0, right: 0.0, bottom: 0.0, left: 0.0 };

    pub const fn all(v: f32) -> Self {
        Self { top: v, right: v, bottom: v, left: v }
    }

    /// Constructs physical edges in CSS order, clockwise from the top.
    pub const fn from_sides([top, right, bottom, left]: [f32; 4]) -> Self {
        Self { top, right, bottom, left }
    }

    /// The physical edges in CSS order: top, right, bottom, left.
    pub const fn sides(self) -> [f32; 4] {
        [self.top, self.right, self.bottom, self.left]
    }

    pub fn horizontal(self) -> f32 {
        self.left + self.right
    }

    pub fn vertical(self) -> f32 {
        self.top + self.bottom
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BorderRadii {
    pub tl: f32,
    pub tr: f32,
    pub br: f32,
    pub bl: f32,
}

impl BorderRadii {
    pub const ZERO: Self = Self { tl: 0.0, tr: 0.0, br: 0.0, bl: 0.0 };

    pub const fn all(r: f32) -> Self {
        Self { tl: r, tr: r, br: r, bl: r }
    }

    /// These radii on a `width` by `height` box (CSS Backgrounds 3 §4.5): a negative or NaN
    /// radius is zero, an infinite one the largest length, and all four shrink by one factor
    /// when two on a side would overlap.
    pub fn fit(self, width: f32, height: f32) -> Self {
        let c = |v: f32| v.max(0.0).min(f32::MAX);
        let (tl, tr, br, bl) = (c(self.tl), c(self.tr), c(self.br), c(self.bl));
        let f = radius_overlap_factor([(tl, tr, width), (bl, br, width), (tl, bl, height), (tr, br, height)]);
        let k = |v: f32| (f64::from(v) * f) as f32;
        Self { tl: k(tl), tr: k(tr), br: k(br), bl: k(bl) }
    }
}

/// The factor that shrinks corner radii so that the two on each side, `(a, b, side)`, fit it
/// (CSS Backgrounds 3 §4.5): the least `side / (a + b)`, or `1` when they all fit. The sums
/// are taken in `f64`: two radii near `f32::MAX` (a `calc(infinity * 1px)` pill) overflow `f32`,
/// which would make the factor zero and the corners square.
pub fn radius_overlap_factor(sides: [(f32, f32, f32); 4]) -> f64 {
    sides.iter().fold(1.0f64, |f, &(a, b, side)| {
        let sum = f64::from(a) + f64::from(b);
        if sum > f64::from(side) && sum > 0.0 { f.min(f64::from(side.max(0.0)) / sum) } else { f }
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const TRANSPARENT: Self = Self { r: 0, g: 0, b: 0, a: 0 };
    pub const BLACK: Self = Self { r: 0, g: 0, b: 0, a: 255 };
    pub const WHITE: Self = Self { r: 255, g: 255, b: 255, a: 255 };

    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum BorderStyle {
    #[default]
    None,
    Hidden,
    Solid,
    Dashed,
    Dotted,
    Double,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edges_run_clockwise_from_the_top() {
        let edges = EdgeSizes { top: 1.0, right: -2.0, bottom: 3.0, left: 4.0 };
        assert_eq!(edges.sides(), [1.0, -2.0, 3.0, 4.0]);
        assert_eq!(EdgeSizes::from_sides(edges.sides()), edges);
    }

    #[test]
    fn pill_radii_near_the_largest_length_fit_without_overflow() {
        // Tailwind's `rounded-full`: `calc(infinity * 1px)`, serialized as 3.40282e38px.
        let pill = BorderRadii::all(3.40282e38).fit(120.0, 40.0);
        assert_eq!(pill, BorderRadii::all(20.0));
        assert_eq!(BorderRadii::all(f32::INFINITY).fit(120.0, 40.0), BorderRadii::all(20.0));
        assert_eq!(BorderRadii { tl: f32::NAN, tr: -3.0, br: 4.0, bl: 5.0 }.fit(120.0, 40.0),
            BorderRadii { tl: 0.0, tr: 0.0, br: 4.0, bl: 5.0 });
        let uneven = BorderRadii { tl: 30.0, tr: 10.0, br: 0.0, bl: 10.0 }.fit(20.0, 100.0);
        assert_eq!(uneven, BorderRadii { tl: 15.0, tr: 5.0, br: 0.0, bl: 5.0 });
        assert!(radius_overlap_factor([(f32::MAX, f32::MAX, 40.0); 4]) > 0.0, "two largest radii still shrink, not vanish");
    }

    #[test]
    fn rect_contains_and_intersects() {
        let r = Rect::new(10.0, 20.0, 100.0, 50.0);
        assert!(r.contains(Point::new(10.0, 20.0)));
        assert!(!r.contains(Point::new(110.0, 20.0)));
        assert!(!r.contains(Point::new(10.0, 70.0)));
        assert!(r.intersects(Rect::new(50.0, 40.0, 10.0, 10.0)));
        assert!(!r.intersects(Rect::new(110.0, 20.0, 10.0, 10.0)));
    }
}
