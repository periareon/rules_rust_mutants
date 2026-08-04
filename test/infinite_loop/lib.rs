//! Fixture whose mutants include one that never terminates.
//!
//! Replacing `countdown`'s `-` with `+` makes the loop condition unreachable,
//! so the test hangs. Before timeouts existed, this hung until Bazel killed
//! the whole target and no report was produced at all.

pub fn countdown(mut n: u64) -> u64 {
    let mut steps = 0;
    while n > 0 {
        n = n - 1;
        steps += 1;
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_every_step() {
        assert_eq!(countdown(3), 3);
    }
}
