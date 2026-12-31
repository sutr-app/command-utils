use std::fmt::Display;
use std::ops::RangeInclusive;

/// The values a numeric setting accepts, and its default.
///
/// A value outside of the range is replaced, not refused: one wrong setting must not keep the
/// process from starting.
#[derive(Clone, Debug)]
pub struct SettingRange<T> {
    allowed: RangeInclusive<T>,
    default: T,
}

/// A value outside of a [`SettingRange`]. Its text says what is used instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{value} is {side} {limit}; using {replacement}")]
pub struct OutsideOfRange<T: Display> {
    value: T,
    side: &'static str,
    limit: T,
    pub replacement: T,
}

impl<T: Copy + Display + PartialOrd> SettingRange<T> {
    pub const fn new(allowed: RangeInclusive<T>, default: T) -> Self {
        Self { allowed, default }
    }

    pub const fn default_value(&self) -> T {
        self.default
    }

    /// `value` if the range has it. A lower value, or one without an order such as NaN, is to be
    /// replaced by the default, a higher one by the maximum.
    pub fn check(&self, value: T) -> Result<T, OutsideOfRange<T>> {
        let (min, max) = (*self.allowed.start(), *self.allowed.end());
        if value < min {
            Err(OutsideOfRange {
                value,
                side: "below",
                limit: min,
                replacement: self.default,
            })
        } else if value > max {
            Err(OutsideOfRange {
                value,
                side: "above",
                limit: max,
                replacement: max,
            })
        } else if self.allowed.contains(&value) {
            Ok(value)
        } else {
            Err(OutsideOfRange {
                value,
                side: "not comparable with",
                limit: min,
                replacement: self.default,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RANGE: SettingRange<u64> = SettingRange::new(5..=600, 10);

    #[test]
    fn a_value_in_the_range_is_kept() {
        for value in [5, 10, 599, 600] {
            assert_eq!(RANGE.check(value), Ok(value));
        }
    }

    #[test]
    fn a_value_below_the_range_is_replaced_by_the_default() {
        for value in [0, 4] {
            let outside = RANGE.check(value).unwrap_err();
            assert_eq!(outside.replacement, 10);
            assert_eq!(outside.to_string(), format!("{value} is below 5; using 10"));
        }
    }

    #[test]
    fn a_value_above_the_range_is_replaced_by_the_maximum() {
        for value in [601, u64::MAX] {
            let outside = RANGE.check(value).unwrap_err();
            assert_eq!(outside.replacement, 600);
            assert_eq!(
                outside.to_string(),
                format!("{value} is above 600; using 600")
            );
        }
    }

    #[test]
    fn a_value_without_an_order_is_replaced_by_the_default() {
        let range = SettingRange::new(0.0..=1.0, 0.5);
        for value in [0.0, 0.25, 1.0] {
            assert_eq!(range.check(value), Ok(value));
        }
        let outside = range.check(f64::NAN).unwrap_err();
        assert_eq!(outside.replacement, 0.5);
        assert_eq!(
            outside.to_string(),
            "NaN is not comparable with 0; using 0.5"
        );
    }

    #[test]
    fn zero_is_kept_when_the_range_has_it() {
        assert_eq!(SettingRange::new(0..=600, 10).check(0), Ok(0));
    }

    #[test]
    fn a_range_may_have_no_upper_limit() {
        let range = SettingRange::new(1..=usize::MAX, 1024);
        assert_eq!(range.check(usize::MAX), Ok(usize::MAX));
        assert_eq!(range.check(0).unwrap_err().replacement, 1024);
    }
}
