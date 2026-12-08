#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalePolicy {
    Native,
    Fit,
    Fill,
}

pub fn scale_factor(
    policy: ScalePolicy,
    frame_width: f64,
    frame_height: f64,
    target_width: f64,
    target_height: f64,
) -> f64 {
    match policy {
        ScalePolicy::Native => 1.0,
        ScalePolicy::Fit => (target_width / frame_width)
            .min(target_height / frame_height)
            .min(1.0),
        ScalePolicy::Fill => (target_width / frame_width)
            .max(target_height / frame_height)
            .min(1.0),
    }
}

pub fn scaled_dimensions(frame_width: i32, frame_height: i32, factor: f64) -> (i32, i32) {
    (
        ((frame_width as f64 * factor) as i32) & !1,
        ((frame_height as f64 * factor) as i32) & !1,
    )
}

#[cfg(test)]
mod tests {
    use super::{ScalePolicy, scale_factor, scaled_dimensions};

    #[test]
    fn native_returns_one_for_larger_target() {
        assert_eq!(
            scale_factor(ScalePolicy::Native, 1920.0, 1080.0, 3840.0, 2160.0),
            1.0
        );
    }

    #[test]
    fn fit_uses_smaller_ratio() {
        assert_eq!(
            scale_factor(ScalePolicy::Fit, 1920.0, 1080.0, 1280.0, 1024.0),
            1280.0 / 1920.0
        );
    }

    #[test]
    fn fill_uses_larger_ratio() {
        assert_eq!(
            scale_factor(ScalePolicy::Fill, 1920.0, 1080.0, 1280.0, 1024.0),
            1024.0 / 1080.0
        );
    }

    #[test]
    fn fit_and_fill_never_upscale() {
        for policy in [ScalePolicy::Fit, ScalePolicy::Fill] {
            assert_eq!(scale_factor(policy, 1920.0, 1080.0, 3840.0, 2160.0), 1.0);
        }
    }

    #[test]
    fn scaled_dimensions_applies_factor() {
        assert_eq!(scaled_dimensions(1920, 1080, 0.5), (960, 540));
    }

    #[test]
    fn scaled_dimensions_forces_even_dimensions() {
        assert_eq!(scaled_dimensions(1921, 1081, 1.0), (1920, 1080));
    }
}
