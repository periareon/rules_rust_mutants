//! A crate one of whose sources is generated.
//!
//! A generated file lives at two different paths: an exec-root one, which is
//! where a build action reads it, and a runfiles-relative one, which is what
//! its mutants have to be named after so the campaign can match them against
//! the tree it stages. Enumeration happens in the first place and is used in
//! the second, so the two must not be confused.

mod generated;

pub fn scale_twice(value: i32) -> i32 {
    generated::scale(value) * 2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_twice() {
        assert_eq!(scale_twice(2), 12);
        assert_eq!(scale_twice(0), 0);
    }
}
