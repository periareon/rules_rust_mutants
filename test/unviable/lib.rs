//! Fixture whose mutants include one that cannot compile.
//!
//! `NotDefault` deliberately does not implement `Default`, so cargo-mutants'
//! `Default::default()` replacement for `make` fails to build. Upstream scores
//! that as `unviable` rather than `caught`.

pub struct NotDefault {
    value: i32,
}

impl NotDefault {
    pub fn value(&self) -> i32 {
        self.value
    }
}

pub fn make(value: i32) -> NotDefault {
    NotDefault { value }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn make_preserves_value() {
        assert_eq!(make(7).value(), 7);
    }
}
