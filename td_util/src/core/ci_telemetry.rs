/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Process-wide telemetry disable flag and CI-only telemetry gate.

use std::ffi::OsStr;
use std::sync::LazyLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

static DISABLED: AtomicBool = AtomicBool::new(false);

static IS_SANDCASTLE_ENV: LazyLock<bool> = LazyLock::new(|| {
    std::env::var("SANDCASTLE_INSTANCE_ID")
        .ok()
        .and_then(|id| workflow_identifier(&id))
        .is_some()
});

/// Disable telemetry logging (`supertd_events` and all CI telemetry) for the
/// rest of this process.
pub fn disable() {
    DISABLED.store(true, Ordering::SeqCst);
}

/// Whether CI-only telemetry should emit in this process: only with a numeric
/// `SANDCASTLE_INSTANCE_ID`, outside the test runner, and when neither
/// [`disable`] nor `NOSUPERTDLOG=1` turned telemetry off.
pub fn is_enabled() -> bool {
    !is_disabled() && !is_test_run() && *IS_SANDCASTLE_ENV
}

/// Whether [`disable`] or `NOSUPERTDLOG=1` turns off logging for this process.
#[doc(hidden)]
pub fn is_disabled() -> bool {
    DISABLED.load(Ordering::SeqCst)
        || is_disabled_value(std::env::var_os("NOSUPERTDLOG").as_deref())
}

fn is_disabled_value(value: Option<&OsStr>) -> bool {
    value.is_some_and(|value| value == "1")
}

/// Whether this process runs as a test. The test runner (TPX) sets
/// `TPX_IS_TEST_EXECUTION` for each test and for every process that the test
/// starts.
#[doc(hidden)]
pub fn is_test_run() -> bool {
    is_test_run_value(std::env::var_os("TPX_IS_TEST_EXECUTION").as_deref())
}

fn is_test_run_value(value: Option<&OsStr>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

#[doc(hidden)]
pub fn workflow_identifier(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())).then(|| value.to_owned())
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::unset(None, false)]
    #[case::empty(Some(""), false)]
    #[case::one(Some("1"), true)]
    #[case::text(Some("true"), true)]
    fn test_is_test_run_value(#[case] value: Option<&str>, #[case] expected: bool) {
        assert_eq!(is_test_run_value(value.map(OsStr::new)), expected);
    }

    #[rstest]
    #[case::unset(None, false)]
    #[case::empty(Some(""), false)]
    #[case::one(Some("1"), true)]
    #[case::zero(Some("0"), false)]
    #[case::text(Some("true"), false)]
    fn test_is_disabled_value(#[case] value: Option<&str>, #[case] expected: bool) {
        assert_eq!(is_disabled_value(value.map(OsStr::new)), expected);
    }

    #[test]
    fn workflow_identifiers_must_be_ascii_digits() {
        assert_eq!(workflow_identifier("123\n").as_deref(), Some("123"));
        for invalid in ["", " \n", "123 action", "１２３"] {
            assert_eq!(workflow_identifier(invalid), None);
        }
    }
}
