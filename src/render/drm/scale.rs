/// Policy controlling how a source size is scaled to a target size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalePolicy {
    /// Keep the source dimensions unchanged (factor `1.0`).
    Native,
    /// Use the smaller width/height ratio so the scaled size fits within the target.
    Fit,
    /// Use the larger width/height ratio so the scaled size covers the target.
    Fill,
}

/// Computes the largest uniform scale factor across a set of target resolutions.
///
/// For each `(tw, th)` in `resolutions`, evaluates `f` with source dimensions
/// `(sw, sh)` and returns the maximum, capped at `1.0` so the source is never
/// upscaled. An empty `resolutions` slice yields `0.0`.
pub fn f_master(sw: f64, sh: f64, scale_policy: ScalePolicy, resolutions: &[(i32, i32)]) -> f64 {
    resolutions
        .iter()
        .map(|r| f(scale_policy, sw, sh, r.0 as f64, r.1 as f64))
        .fold(0.0, f64::max)
        .min(1.0)
}

/// Computes the uniform, aspect-preserving scale factor for a single target.
///
/// `sw` and `sh` are the source dimensions, `tw` and `th` the target dimensions.
/// [`ScalePolicy::Native`] always returns `1.0`; `Fit` uses the smaller of the
/// two ratios and `Fill` the larger, both capped at `1.0`. The same factor is
/// applied to width and height, so the target aspect ratio is not enforced here.
fn f(policy: ScalePolicy, sw: f64, sh: f64, tw: f64, th: f64) -> f64 {
    match policy {
        ScalePolicy::Native => 1.0,
        ScalePolicy::Fit => (tw / sw).min(th / sh).min(1.0),
        ScalePolicy::Fill => (tw / sw).max(th / sh).min(1.0),
    }
}

/// Scales the dimensions `(sw, sh)` by `f`, rounding each down to an even integer.
///
/// Expects `f` in `(0.0, 1.0]`; truncation toward zero followed by clearing the
/// least significant bit means a factor small enough to bring a dimension below
/// `2` yields `0` for that dimension.
pub fn scale(sw: i32, sh: i32, f: f64) -> (i32, i32) {
    (((sw as f64 * f) as i32) & !1, ((sh as f64 * f) as i32) & !1)
}

#[cfg(test)]
mod tests {
    use super::{ScalePolicy, f, scale};

    #[test]
    fn native_returns_one_for_larger_target() {
        assert_eq!(f(ScalePolicy::Native, 1920.0, 1080.0, 3840.0, 2160.0), 1.0);
    }

    #[test]
    fn fit_uses_smaller_ratio() {
        assert_eq!(
            f(ScalePolicy::Fit, 1920.0, 1080.0, 1280.0, 1024.0),
            1280.0 / 1920.0
        );
    }

    #[test]
    fn fill_uses_larger_ratio() {
        assert_eq!(
            f(ScalePolicy::Fill, 1920.0, 1080.0, 1280.0, 1024.0),
            1024.0 / 1080.0
        );
    }

    #[test]
    fn fit_and_fill_never_upscale() {
        for policy in [ScalePolicy::Fit, ScalePolicy::Fill] {
            assert_eq!(f(policy, 1920.0, 1080.0, 3840.0, 2160.0), 1.0);
        }
    }

    #[test]
    fn scale_applies_factor() {
        assert_eq!(scale(1920, 1080, 0.5), (960, 540));
    }

    #[test]
    fn scale_forces_even_dimensions() {
        assert_eq!(scale(1921, 1081, 1.0), (1920, 1080));
    }
}
