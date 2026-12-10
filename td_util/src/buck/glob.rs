/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Equivalent to the Buck2 `glob` to the greatest extent possible.

use bitvec::prelude::*;
use glob::MatchOptions;
use glob::Pattern;
use itertools::Either;
use itertools::Itertools;

use crate::types::Glob;
use crate::types::GlobInclusion;
use crate::types::ProjectRelativePath;

pub struct GlobSpec {
    include: GlobSet,
    exclude: GlobSet,
}

pub struct GlobSet(Vec<Pattern>);

impl GlobSet {
    pub fn new(globs: &[&str]) -> Self {
        Self(globs.iter().flat_map(|x| Pattern::new(x)).collect())
    }

    pub fn matches(&self, path: &ProjectRelativePath) -> bool {
        let options = MatchOptions {
            require_literal_separator: true,
            require_literal_leading_dot: true,
            // Buck2 is currently case insensitive, but they want to fix that, so we should be more picky
            case_sensitive: true,
        };
        self.0
            .iter()
            .any(|x| x.matches_with(path.as_str(), options))
    }
}

impl GlobSpec {
    pub fn new(globs: &[Glob]) -> Self {
        // We just throw away any inaccurate globs for now, and rely on the macro layer spotting them.
        // We probably want a lint pass sooner or later.
        let (include, exclude): (Vec<_>, Vec<_>) =
            globs.iter().partition_map(|x| match x.unpack() {
                (GlobInclusion::Include, x) => Either::Left(x),
                (GlobInclusion::Exclude, x) => Either::Right(x),
            });

        Self {
            include: GlobSet::new(&include),
            exclude: GlobSet::new(&exclude),
        }
    }

    pub fn matches(&self, path: &ProjectRelativePath) -> bool {
        self.include.matches(path) && !self.exclude.matches(path)
    }
}

/// Which changed files one `ci_srcs` pattern matches. A pattern that starts
/// with `!` excludes the files that it matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobMatchResult {
    pub is_negated: bool,
    pub matching_files: BitVec,
}

impl GlobMatchResult {
    pub fn new(pattern_string: &str, changed_files: &[&ProjectRelativePath]) -> Self {
        let (is_negated, pattern) = match pattern_string.strip_prefix('!') {
            Some(pattern) => (true, pattern),
            None => (false, pattern_string),
        };
        let glob_set = GlobSet::new(&[pattern]);
        let matching_files = changed_files
            .iter()
            .map(|file| glob_set.matches(file))
            .collect();
        Self {
            is_negated,
            matching_files,
        }
    }
}

/// The changed files that some pattern of `results` includes and no pattern
/// excludes.
pub fn passing_files<'r>(
    results: impl Iterator<Item = &'r GlobMatchResult>,
    num_changed_files: usize,
) -> BitVec {
    let mut include_bits = BitVec::repeat(false, num_changed_files);
    let mut exclude_bits = BitVec::repeat(false, num_changed_files);

    for result in results {
        if result.is_negated {
            exclude_bits |= &result.matching_files;
        } else {
            include_bits |= &result.matching_files;
        }
    }

    include_bits & !exclude_bits
}

/// Whether a target with `ci_srcs_must_match` `patterns` passes its gate for
/// `changed_files`: no patterns, or a changed file that the patterns pass.
pub fn passes_ci_srcs_must_match(
    patterns: &[String],
    changed_files: &[&ProjectRelativePath],
) -> bool {
    if patterns.is_empty() {
        return true;
    }
    let results: Vec<_> = patterns
        .iter()
        .map(|pattern| GlobMatchResult::new(pattern, changed_files))
        .collect();
    passing_files(results.iter(), changed_files.len()).any()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn many(globs: &[&str], path: &str, res: bool) {
        assert_eq!(
            res,
            GlobSpec::new(&globs.iter().map(|x| Glob::new(x)).collect::<Vec<_>>())
                .matches(&ProjectRelativePath::new(path)),
            "With {globs:?} and {path:?}"
        )
    }

    fn one(glob: &str, path: &str, res: bool) {
        many(&[glob], path, res);
    }

    #[test]
    fn test_glob() {
        one("abc*", "abcxyz", true);
        one("abc*", "abcxyz/bar", false);
        one("foo/*", "foo/abc", true);
        one("foo/*", "foo/abc/bar", false);
        one("**/*.java", "foo/bar/baz/me.java", true);
        one("**/*.java", "foo/bar/baz/me.jar", false);
        one("simple", "simple", true);
        one("foo/bar/**", "foo/bar/baz/qux.txt", true);
        one("foo/bar/**", "foo/bar/magic", true);
        one("foo/bar/**", "foo/bard", false);
        one("foo/bar/**", "elsewhere", false);
    }

    #[test]
    fn test_glob_negation() {
        many(
            &["foo/bar/**", "!foo/bar/baz/**"],
            "foo/bar/hello/file.txt",
            true,
        );
        many(
            &["foo/bar/**", "!foo/bar/baz/**"],
            "foo/bar/baz/file.txt",
            false,
        );
        many(
            &["!foo/bar/baz/**", "foo/bar/**"],
            "foo/bar/baz/file.txt",
            false,
        );
        // Only exclusions: with no include pattern nothing matches, not even
        // a path that no exclusion covers.
        many(&["!foo/bar/baz/**"], "foo/bar/hello/file.txt", false);
        many(
            &["!foo/bar/baz/**", "!**/*.md"],
            "elsewhere/file.txt",
            false,
        );
    }

    #[test]
    fn test_dot_handling() {
        // require_literal_leading_dot is true, so this fails
        // This test is to document the behavior - don't take
        // it as an endorsement
        many(
            &["www/**/*", "www/**/.*"],
            "www/.llms/rules/mvwa_integrity_config.md",
            false,
        );
        // Globs that cover literally everything in wwww
        many(
            &["www/**/*", "www/**/.*/**/*", "www/**/.*", "www/**/.*/**/.*"],
            "www/.llms/rules/mvwa_integrity_config.md",
            true,
        );
        many(
            &["www/**/*", "www/**/.*/**/*", "www/**/.*", "www/**/.*/**/.*"],
            "www/foo/bar/.llms/rules/mvwa_integrity_config.md",
            true,
        );
        many(
            &["www/**/*", "www/**/.*/**/*", "www/**/.*", "www/**/.*/**/.*"],
            "www/foo/bar/.llms/rules/.mvwa_integrity_config.md",
            true,
        );
        // Proof that all are needed
        many(
            &["www/**/.*/**/*", "www/**/.*", "www/**/.*/**/.*"],
            "www/foo/bar/llms/rules/mvwa_integrity_config.md",
            false,
        );
        many(
            &["www/**/*", "www/**/.*", "www/**/.*/**/.*"],
            "www/foo/bar/.llms/rules/mvwa_integrity_config.md",
            false,
        );
        many(
            &["www/**/*", "www/**/.*/**/*", "www/**/.*/**/.*"],
            "www/foo/bar/llms/rules/.mvwa_integrity_config.md",
            false,
        );
        many(
            &["www/**/*", "www/**/.*/**/*", "www/**/.*"],
            "www/foo/bar/.llms/rules/.mvwa_integrity_config.md",
            false,
        );
        // A literal final segment does not exempt the pattern from
        // require_literal_leading_dot: the `**` still refuses to cross a
        // dot-prefixed component, so the leaf never gets a chance to match.
        many(&["www/**/BUCK"], "www/.llms/BUCK", false);
        many(
            &[
                "www/**/BUCK",
                "www/**/.*/**/BUCK",
                "www/**/.*/**/.*/**/BUCK",
            ],
            "www/foo/.llms/.rules/BUCK",
            true,
        );
        // Proof that the match above comes from the two-dot pattern, whose
        // second and third `**` both consume zero components.
        many(
            &["www/**/BUCK", "www/**/.*/**/BUCK"],
            "www/foo/.llms/.rules/BUCK",
            false,
        );
        // The dot directory sitting directly under the base, so EVERY `**` in
        // the pattern is driven to zero at once — including the leading one.
        // The cases above all root at `www/foo/...`, which lets the leading
        // `**` consume a real component, so none of them exercise this.
        one("www/**/.*/**/BUCK", "www/.llms/BUCK", true);
    }
}
