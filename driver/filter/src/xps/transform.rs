//! Minimal 2D affine transform support for XPS `RenderTransform`.
//!
//! XPS expresses a 2D affine transform as the comma-separated string
//! `"m11,m12,m21,m22,dx,dy"`, applied to a column vector `[x, y, 1]ᵀ`:
//!
//! ```text
//!   x'   m11 m21 dx     x
//!   y' = m12 m22 dy  *  y
//!   1     0   0   1     1
//! ```
//!
//! That matches WPF / Direct2D / Cairo conventions. We use it to fold the
//! enclosing `<Canvas RenderTransform=…>` chain into the (x, y) coordinates
//! of nested `<Glyphs>` and `<Path>` elements before they reach pdfium.
//!
//! The implementation is small on purpose — XPS only needs affine, not
//! perspective — and stays within `f32` (XPS coordinates are 1/96 inch px
//! and source XML rarely carries more than 4 decimal places).

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Affine {
    pub m11: f32,
    pub m12: f32,
    pub m21: f32,
    pub m22: f32,
    pub dx: f32,
    pub dy: f32,
}

impl Affine {
    pub const IDENTITY: Self = Self::identity();

    pub const fn identity() -> Self {
        Self {
            m11: 1.0,
            m12: 0.0,
            m21: 0.0,
            m22: 1.0,
            dx: 0.0,
            dy: 0.0,
        }
    }
}

impl Default for Affine {
    fn default() -> Self {
        Self::identity()
    }
}

impl Affine {
    /// `self * rhs` — composes `rhs` then `self` when transforming a point.
    /// In XPS terms, when descending into a child `Canvas` whose own
    /// transform is `child`, the new CTM is `parent.compose(child)`.
    pub fn compose(self, rhs: Affine) -> Affine {
        Affine {
            m11: self.m11 * rhs.m11 + self.m21 * rhs.m12,
            m12: self.m12 * rhs.m11 + self.m22 * rhs.m12,
            m21: self.m11 * rhs.m21 + self.m21 * rhs.m22,
            m22: self.m12 * rhs.m21 + self.m22 * rhs.m22,
            dx: self.m11 * rhs.dx + self.m21 * rhs.dy + self.dx,
            dy: self.m12 * rhs.dx + self.m22 * rhs.dy + self.dy,
        }
    }

    /// Apply to a point in source units; returns the transformed point.
    pub fn apply(self, x: f32, y: f32) -> (f32, f32) {
        (
            self.m11 * x + self.m21 * y + self.dx,
            self.m12 * x + self.m22 * y + self.dy,
        )
    }

    /// Approximate uniform scale factor from the linear part. Used to scale
    /// font em sizes so transformed text isn't rendered at the literal source
    /// em. A non-uniform scale picks the geometric mean of the two principal
    /// scales, which is good enough for plain print output.
    pub fn approx_uniform_scale(self) -> f32 {
        let sx = (self.m11 * self.m11 + self.m12 * self.m12).sqrt();
        let sy = (self.m21 * self.m21 + self.m22 * self.m22).sqrt();
        (sx * sy).sqrt().max(1e-6)
    }
}

/// Parse an XPS `RenderTransform="m11,m12,m21,m22,dx,dy"` attribute or a
/// `<MatrixTransform Matrix="…">` value. Returns `None` for malformed input
/// so callers can fall back to identity instead of aborting the page.
pub fn parse_matrix(s: &str) -> Option<Affine> {
    let parts: Vec<&str> = s.trim().split(',').collect();
    if parts.len() != 6 {
        return None;
    }
    let f: Vec<f32> = parts.iter().filter_map(|p| p.trim().parse().ok()).collect();
    if f.len() != 6 {
        return None;
    }
    Some(Affine {
        m11: f[0],
        m12: f[1],
        m21: f[2],
        m22: f[3],
        dx: f[4],
        dy: f[5],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_neutral() {
        let p = Affine::IDENTITY.apply(10.0, 20.0);
        assert_eq!(p, (10.0, 20.0));
    }

    #[test]
    fn parse_six_numbers() {
        let m = parse_matrix("1,0,0,1,5,7").unwrap();
        assert_eq!(m.apply(0.0, 0.0), (5.0, 7.0));
        assert_eq!(m.apply(1.0, 1.0), (6.0, 8.0));
    }

    #[test]
    fn parse_rejects_wrong_arity() {
        assert!(parse_matrix("1,0,0,1,5").is_none());
        assert!(parse_matrix("1,0,0,1,5,7,9").is_none());
        assert!(parse_matrix("nope").is_none());
    }

    #[test]
    fn compose_translation_then_scale() {
        // Scale 2× then translate (10, 20).
        let s = Affine {
            m11: 2.0,
            m22: 2.0,
            ..Affine::IDENTITY
        };
        let t = Affine {
            dx: 10.0,
            dy: 20.0,
            ..Affine::IDENTITY
        };
        // Parent applied first, child second: parent.compose(child) = T after S
        // with column-vector convention means apply S, then T.
        let m = t.compose(s);
        assert_eq!(m.apply(3.0, 4.0), (3.0 * 2.0 + 10.0, 4.0 * 2.0 + 20.0));
    }

    #[test]
    fn approx_scale_recovers_uniform() {
        let m = Affine {
            m11: 3.0,
            m22: 3.0,
            ..Affine::IDENTITY
        };
        assert!((m.approx_uniform_scale() - 3.0).abs() < 1e-3);
    }
}
