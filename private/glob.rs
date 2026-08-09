//! File globs for selecting which sources to mutate.
//!
//! Port of cargo-mutants' `glob.rs`. This is one of the few filters we have to
//! reimplement rather than delegate: `--file`/`--exclude` are applied during
//! cargo-mutants' *tree discovery*, which `--Zmutate-file` bypasses entirely,
//! so passing them through would silently do nothing.
//!
//! Reimplementing here is also a speedup — a file that is filtered out never
//! gets a cargo-mutants subprocess at all.
//!
//! The matching rule is upstream's: a glob containing a slash matches the
//! whole path; one without matches a filename (or directory) anywhere in the
//! tree. `*` never matches `/`.

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

/// Build a globset, or `None` when no globs were given (meaning "match all").
pub fn build_glob_set<S, I>(globs: I) -> Result<Option<GlobSet>, String>
where
    S: AsRef<str>,
    I: IntoIterator<Item = S>,
{
    let mut has_globs = false;
    let mut builder = GlobSetBuilder::new();
    for glob_str in globs {
        has_globs = true;
        let glob_str = glob_str.as_ref();
        let match_whole_path = glob_str.contains('/');
        let adjusted: Vec<String> = if match_whole_path {
            vec![glob_str.to_string()]
        } else {
            // A bare name matches that file anywhere, and also a directory of
            // that name together with everything under it.
            vec![format!("**/{}", glob_str), format!("**/{}/**", glob_str)]
        };
        for g in adjusted {
            builder.add(
                GlobBuilder::new(&g)
                    .literal_separator(true) // `*` does not match `/`
                    .build()
                    .map_err(|e| format!("Failed to build glob from {:?}: {}", glob_str, e))?,
            );
        }
    }
    if has_globs {
        Ok(Some(
            builder
                .build()
                .map_err(|e| format!("Failed to build glob set: {}", e))?,
        ))
    } else {
        Ok(None)
    }
}

/// Apply `--file` then `--exclude` semantics to a list of paths.
///
/// Upstream's ordering: files to examine are matched first, then exclusions
/// are removed from that set.
pub fn filter_paths<'a, P>(
    paths: impl IntoIterator<Item = &'a P>,
    include: Option<&GlobSet>,
    exclude: Option<&GlobSet>,
) -> Vec<&'a P>
where
    P: AsRef<std::path::Path> + 'a + ?Sized,
{
    paths
        .into_iter()
        .filter(|path| {
            let path = path.as_ref();
            if let Some(include) = include {
                if !include.is_match(path) {
                    return false;
                }
            }
            if let Some(exclude) = exclude {
                if exclude.is_match(path) {
                    return false;
                }
            }
            true
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn set(globs: &[&str]) -> GlobSet {
        build_glob_set(globs)
            .expect("globs should build")
            .expect("globs should be non-empty")
    }

    #[test]
    fn no_globs_means_match_everything() {
        assert!(build_glob_set(&[] as &[&str])
            .expect("empty globs build")
            .is_none());
    }

    #[test]
    fn a_bare_filename_matches_anywhere() {
        let set = set(&["foo.rs"]);
        assert!(set.is_match("foo.rs"));
        assert!(set.is_match("src/foo.rs"));
        assert!(set.is_match("src/bar/foo.rs"));
        assert!(!set.is_match("src/bar/foo.rs~"));
        assert!(!set.is_match("src/bar/bar.rs"));
    }

    #[test]
    fn a_bare_name_matches_a_directory_and_its_contents() {
        let set = set(&["console"]);
        assert!(set.is_match("console"));
        assert!(set.is_match("src/console"));
        assert!(set.is_match("src/bar/console/mod.rs"));
        assert!(set.is_match("src/console/ansi.rs"));
    }

    #[test]
    fn a_glob_with_a_slash_matches_the_whole_path() {
        let set = set(&["src/*.rs"]);
        assert!(set.is_match("src/foo.rs"));
        // `*` does not cross a directory separator.
        assert!(!set.is_match("src/bar/foo.rs"));
        assert!(!set.is_match("other/foo.rs"));
    }

    #[test]
    fn a_bare_star_glob_matches_anywhere_but_not_across_a_separator() {
        let bare = set(&["*.rs"]);
        assert!(bare.is_match("foo.rs"));
        assert!(bare.is_match("src/foo.rs"), "bare globs match anywhere");
        // A bare glob also matches a *directory* of that name and everything
        // under it, which is upstream's intent, so this does match.
        assert!(bare.is_match("foo.rs/bar.txt"));
        // But `*` itself never crosses a separator: the match above comes from
        // the directory form, not from `*` spanning `foo.rs/bar`.
        let scoped = set(&["src/*.rs"]);
        assert!(!scoped.is_match("src/nested/foo.rs"));
    }

    #[test]
    fn an_invalid_glob_is_an_error_not_a_panic() {
        let err = build_glob_set(["src/[".to_string()]).expect_err("unclosed class is invalid");
        assert!(err.contains("Failed to build glob"), "{}", err);
    }

    #[test]
    fn include_then_exclude() {
        let paths: Vec<PathBuf> = ["src/lib.rs", "src/generated.rs", "tests/it.rs"]
            .iter()
            .map(PathBuf::from)
            .collect();

        let include = set(&["src/*.rs"]);
        let exclude = set(&["generated.rs"]);
        let kept = filter_paths(paths.iter(), Some(&include), Some(&exclude));
        assert_eq!(kept, vec![&PathBuf::from("src/lib.rs")]);
    }

    #[test]
    fn exclude_alone_keeps_everything_else() {
        let paths: Vec<PathBuf> = ["src/lib.rs", "src/generated.rs"]
            .iter()
            .map(PathBuf::from)
            .collect();
        let exclude = set(&["generated.rs"]);
        let kept = filter_paths(paths.iter(), None, Some(&exclude));
        assert_eq!(kept, vec![&PathBuf::from("src/lib.rs")]);
    }

    #[test]
    fn no_filters_keeps_everything() {
        let paths: Vec<PathBuf> = ["a.rs", "b.rs"].iter().map(PathBuf::from).collect();
        let kept = filter_paths(paths.iter(), None, None);
        assert_eq!(kept.len(), 2);
    }
}
