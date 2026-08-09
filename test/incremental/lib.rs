//! A crate built with LTO, which is what turns incremental compilation off.
//!
//! Thin LTO re-optimizes across the whole graph when the test binary is
//! linked, which is most of what an incremental cache was going to save --
//! and older rustc versions reject the two options together outright. The
//! runner has to notice and say so rather than pass both.

pub fn double(value: i32) -> i32 {
    value * 2
}

pub fn negate(value: i32) -> i32 {
    -value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doubles() {
        assert_eq!(double(3), 6);
        assert_eq!(double(-4), -8);
    }

    #[test]
    fn negates() {
        assert_eq!(negate(3), -3);
        assert_eq!(negate(0), 0);
    }
}
