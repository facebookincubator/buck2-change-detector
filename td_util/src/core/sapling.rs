/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Thin shell-out wrappers around the `sl` CLI for callers that need
//! read-only status / log queries without depending on a full Sapling
//! Rust client. This is the single home for SCM shell-outs across TD, so
//! callers converge on one implementation instead of re-spawning `sl`/`hg`
//! ad hoc. Sync helpers spawn via `std::process::Command`; async helpers
//! (used from `tokio` contexts) spawn via `tokio::process::Command`.

use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use anyhow::Context as _;
use tempfile::NamedTempFile;
use tokio::process::Command as AsyncCommand;

/// Run `sl status --rev FROM --rev TO`, returning the raw stdout.
/// Errors if `sl` fails to spawn or exits non-zero.
pub fn sl_status(from_hash: &str, to_hash: &str) -> anyhow::Result<String> {
    let output = Command::new("sl")
        .args(["status", "--rev", from_hash, "--rev", to_hash])
        .output()?;
    if !output.status.success() {
        anyhow::bail!(
            "sl status --rev {from_hash} --rev {to_hash} failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// The number of commits strictly after `from_hash`, up to and including
/// `to_hash`, on the `from_hash::to_hash` range, run in `cwd` (or the process
/// working directory when `None`). The range is empty, and the result is 0,
/// also when `from_hash` is not an ancestor of `to_hash`.
pub async fn commit_distance(
    from_hash: &str,
    to_hash: &str,
    cwd: Option<&Path>,
) -> anyhow::Result<i64> {
    let stdout = run_sl_async(
        &[
            "log",
            "--rev",
            &format!("{from_hash}::{to_hash}"),
            "-T",
            "x",
        ],
        cwd,
    )
    .await?;
    Ok(count_from_log_output(&stdout))
}

/// A public cache anchor. Its hash and timestamp come from the same SCM record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicAncestor {
    pub commit_hash: String,
    /// The commit date as Unix epoch seconds.
    pub timestamp: i64,
}

/// The hash and timestamp of the last public commit in `::rev`, which is `rev`
/// itself when `rev` is public. Keep the historical `last` selector: changing
/// ancestor policy on merges is independent of returning a consistent hash and
/// timestamp.
pub async fn public_ancestor_identity(
    rev: &str,
    cwd: Option<&Path>,
) -> anyhow::Result<PublicAncestor> {
    // `hgdate` prints the Unix time and the commit's UTC offset. A `strftime`
    // format such as `date(date, '%s')` reads the commit's wall-clock time in
    // the host's timezone, so it shifts commits from other timezones.
    let stdout = run_sl_async(
        &[
            "log",
            "--rev",
            &format!("last(::{rev} & public())"),
            "-T",
            "{node}\t{date|hgdate}\n",
        ],
        cwd,
    )
    .await?;
    parse_public_ancestor(&stdout)
        .map_err(|error| error.context(format!("resolving public ancestor of {rev}")))
}

/// Parse one `<hash>\t<unix seconds> <offset seconds>` record.
fn parse_public_ancestor(stdout: &str) -> anyhow::Result<PublicAncestor> {
    let mut records = stdout.lines();
    let record = records.next().context("no public ancestor")?;
    anyhow::ensure!(records.next().is_none(), "multiple public ancestor records");
    let (hash, date) = record
        .split_once('\t')
        .with_context(|| format!("missing commit date in `{record}`"))?;
    validate_commit_hash(hash)?;
    let (seconds, offset) = date
        .split_once(' ')
        .with_context(|| format!("expected `<seconds> <offset>`, got `{date}`"))?;
    offset
        .parse::<i64>()
        .with_context(|| format!("invalid UTC offset in `{date}`"))?;
    Ok(PublicAncestor {
        commit_hash: hash.to_owned(),
        timestamp: seconds
            .parse()
            .with_context(|| format!("invalid Unix timestamp in `{date}`"))?,
    })
}

/// The repository root (`sl root`), run in `cwd` (or the process working
/// directory when `None`). The async counterpart to
/// [`crate::project::get_repo_root`], for `tokio` callers.
pub async fn repo_root(cwd: Option<&Path>) -> anyhow::Result<PathBuf> {
    let stdout = run_sl_async(&["root"], cwd).await?;
    Ok(PathBuf::from(stdout.trim()))
}

/// The current commit hash (`sl log -r . -T {node}`), run in `cwd` (or the
/// process working directory when `None`). For devserver callers that have
/// no propagated commit input and must read it from the working copy.
pub async fn current_revision(cwd: Option<&Path>) -> anyhow::Result<String> {
    let stdout = run_sl_async(&["log", "-r", ".", "-T", "{node}"], cwd).await?;
    Ok(stdout.trim().to_owned())
}

/// Whether a 40-character commit hash resolves locally. Malformed hashes are
/// rejected before constructing the Sapling revset.
pub async fn has_revision(hash: &str, cwd: Option<&Path>) -> anyhow::Result<bool> {
    let revset = commit_hash_revset(hash)?;
    let stdout = run_sl_async(&["log", "-r", &revset, "-T", "{node}", "--limit", "1"], cwd).await?;
    Ok(!stdout.trim().is_empty())
}

fn commit_hash_revset(hash: &str) -> anyhow::Result<String> {
    validate_commit_hash(hash)?;
    Ok(format!("present({hash})"))
}

fn validate_commit_hash(hash: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        hash.len() == 40 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "expected a 40-character hexadecimal commit hash, got `{hash}`"
    );
    Ok(())
}

/// Whether the requested commit is public, independent of the working copy.
/// Unknown revisions, malformed hashes, and SCM failures are errors, not skips.
pub async fn revision_is_public(hash: &str, cwd: Option<&Path>) -> anyhow::Result<bool> {
    validate_commit_hash(hash)?;
    let phase = run_sl_async(&["log", "-r", hash, "-T", "{phase}"], cwd).await?;
    match phase.trim() {
        "public" => Ok(true),
        "draft" | "secret" => Ok(false),
        other => anyhow::bail!("unexpected commit phase for {hash}: {other:?}"),
    }
}

/// Raw `sl status -amr --root-relative` for the working copy (changes
/// relative to its parent), suitable for BTD's `read_status`.
pub async fn status_working_copy(cwd: Option<&Path>) -> anyhow::Result<String> {
    run_sl_async(&["status", "-amr", "--root-relative"], cwd).await
}

/// Raw `sl status --rev BASE::DIFF -amr --root-relative` — the changeset
/// between two revisions, suitable for BTD's `read_status`.
pub async fn status_range(base: &str, diff: &str, cwd: Option<&Path>) -> anyhow::Result<String> {
    let revset = format!("{base}::{diff}");
    run_sl_async(
        &["status", "--rev", &revset, "-amr", "--root-relative"],
        cwd,
    )
    .await
}

/// Changed file paths for a single revision's changes. `rev == "."` means the
/// current commit *plus* uncommitted edits (`sl status --rev .^`); any other
/// `rev` means that commit's own change set (`sl status --change <rev>`).
pub async fn status_change(rev: &str, cwd: Option<&Path>) -> anyhow::Result<Vec<String>> {
    let stdout = if rev == "." {
        run_sl_async(&["status", "--rev", ".^", "-mar", "--root-relative"], cwd).await?
    } else {
        run_sl_async(&["status", "--change", rev, "-mar", "--root-relative"], cwd).await?
    };
    Ok(parse_changed_files(&stdout))
}

/// Unified git-format diff for `files` between two revisions
/// (`sl diff --rev BASE::DIFF --git --binary <files>`).
///
/// `--binary` is what makes the output a faithful record of the change: with
/// it, a binary file's differing content is emitted as a `GIT binary patch`
/// block, where plain `--git` prints only `Binary file <path> has changed`.
/// That line is identical no matter what the new content is, so any consumer
/// comparing two patches would read two different binaries as the same change.
pub async fn diff_git(
    base: &str,
    diff: &str,
    files: &[&str],
    cwd: Option<&Path>,
) -> anyhow::Result<String> {
    let revset = format!("{base}::{diff}");
    let mut args = vec!["diff", "--rev", revset.as_str(), "--git", "--binary"];
    args.extend_from_slice(files);
    run_sl_async(&args, cwd).await
}

/// [`diff_git`] with `context_lines` of context around each change. A count
/// larger than any file makes every hunk span its whole file, so both versions
/// of each file can be rebuilt from a single invocation.
pub async fn diff_git_with_context(
    base: &str,
    diff: &str,
    files: &[&str],
    context_lines: u32,
    cwd: Option<&Path>,
) -> anyhow::Result<String> {
    let revset = format!("{base}::{diff}");
    let context = format!("--unified={context_lines}");
    let mut args = vec![
        "diff",
        "--rev",
        revset.as_str(),
        "--git",
        "--binary",
        context.as_str(),
    ];
    args.extend_from_slice(files);
    run_sl_async(&args, cwd).await
}

/// Raw `sl status --rev A --rev B -amr --root-relative`: the tree difference
/// between two commits' manifests (two `--rev` flags), unlike
/// [`status_range`]'s `A::B` range form. The two commits do not need to share
/// a line of history, for example two runs on different heads.
pub async fn status_between(a: &str, b: &str, cwd: Option<&Path>) -> anyhow::Result<String> {
    run_sl_async(
        &["status", "--rev", a, "--rev", b, "-amr", "--root-relative"],
        cwd,
    )
    .await
}

/// `sl pull -r <rev>`: make another run's commit resolvable locally. Cheap
/// when the commit is already present; a real fetch when it is not.
pub async fn pull_commit(rev: &str, cwd: Option<&Path>) -> anyhow::Result<()> {
    run_sl_async(&["pull", "-r", rev], cwd).await.map(|_| ())
}

/// Write each of `files` as it is at `rev` to the same relative path under
/// `output_dir` (`sl cat -r REV -o <output_dir>/%p <files>`). A file `rev`
/// does not have is not written; the call fails when `rev` has none of them.
pub async fn cat_files(
    rev: &str,
    files: &[&str],
    output_dir: &Path,
    cwd: Option<&Path>,
) -> anyhow::Result<()> {
    let output = format!("{}/%p", output_dir.display());
    let mut args = vec!["cat", "-r", rev, "-o", output.as_str(), "--"];
    args.extend_from_slice(files);
    run_sl_async(&args, cwd).await.map(|_| ())
}

/// Write the changeset between two revisions to a fresh `NamedTempFile`, the
/// shape BTD consumes (`--changes`). Convenience over [`status_range`].
pub async fn changeset_tempfile(
    base: &str,
    diff: &str,
    cwd: Option<&Path>,
) -> anyhow::Result<NamedTempFile> {
    write_temp(&status_range(base, diff, cwd).await?)
}

/// Write the working-copy changeset to a fresh `NamedTempFile`.
/// Convenience over [`status_working_copy`].
pub async fn working_copy_changeset_tempfile(cwd: Option<&Path>) -> anyhow::Result<NamedTempFile> {
    write_temp(&status_working_copy(cwd).await?)
}

/// Parse `sl status` output (root-relative, e.g. `M fbcode/foo`) into changed
/// file paths, dropping the two-character `<status> ` prefix. Lines too short
/// to carry a path are skipped.
pub fn parse_changed_files(status_stdout: &str) -> Vec<String> {
    status_stdout
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            (line.len() > 2).then(|| line[2..].to_owned())
        })
        .collect()
}

/// `sl log -T x` emits one `x` per commit in the inclusive revset range
/// `from..=to`. We want the exclusive count (commits strictly after
/// `from`), so subtract 1. Empty stdout saturates at 0 instead of
/// underflowing.
fn count_from_log_output(stdout: &str) -> i64 {
    let inclusive = stdout.trim().chars().count();
    inclusive.saturating_sub(1) as i64
}

/// Run `sl <args>` with `HGPLAIN=1` for deterministic output, optionally in
/// `cwd`, returning stdout. Errors if `sl` fails to spawn or exits non-zero.
async fn run_sl_async(args: &[&str], cwd: Option<&Path>) -> anyhow::Result<String> {
    let mut cmd = AsyncCommand::new("sl");
    cmd.env("HGPLAIN", "1").args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    // Debug formatting keeps an argument that contains a tab or a newline,
    // such as a template, on one line of the error text.
    let command = || format!("sl {args:?}");
    let output = cmd
        .output()
        .await
        .with_context(|| format!("running {}", command()))?;
    if !output.status.success() {
        anyhow::bail!(
            "{} failed ({}):\n{}",
            command(),
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    String::from_utf8(output.stdout)
        .with_context(|| format!("decoding the output of {}", command()))
}

fn write_temp(contents: &str) -> anyhow::Result<NamedTempFile> {
    let mut tmp = NamedTempFile::new()?;
    tmp.write_all(contents.as_bytes())?;
    Ok(tmp)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

    /// The second date field is the commit's offset in seconds west of UTC. It
    /// must not change the Unix timestamp.
    #[rstest::rstest]
    #[case::utc(1797264409, 0)]
    #[case::east_of_utc(1797264409, -3600)]
    #[case::west_of_utc(1797264409, 18000)]
    #[case::epoch(0, 0)]
    #[case::before_epoch(-1, -28800)]
    fn public_ancestor_timestamp_is_the_unix_time_of_any_offset(
        #[case] seconds: i64,
        #[case] offset: i64,
    ) {
        assert_eq!(
            parse_public_ancestor(&format!("{HASH}\t{seconds} {offset}\n")).unwrap(),
            PublicAncestor {
                commit_hash: HASH.to_owned(),
                timestamp: seconds
            },
        );
    }

    #[test]
    fn public_ancestor_record_requires_one_complete_identity() {
        for malformed in [
            String::new(),
            format!("{HASH}\n"),
            "bad-hash\t1797264409 0\n".to_owned(),
            format!("{HASH}\t1797264409\n"),
            format!("{HASH}\tnot-a-timestamp 0\n"),
            format!("{HASH}\t1797264409 UTC\n"),
            format!("{HASH}\t1797264409 0 0\n"),
            format!("{HASH} 1797264409 0\n"),
            format!("{HASH}\t1797264409 0\n{HASH}\t1797264410 0\n"),
        ] {
            assert!(parse_public_ancestor(&malformed).is_err(), "{malformed:?}");
        }
    }

    #[test]
    fn count_from_log_output_returns_inclusive_minus_one() {
        assert_eq!(count_from_log_output("xxxxx\n"), 4);
        assert_eq!(count_from_log_output("x"), 0);
    }

    #[test]
    fn count_from_log_output_saturates_at_zero_for_empty_stdout() {
        assert_eq!(count_from_log_output(""), 0);
        assert_eq!(count_from_log_output("\n"), 0);
    }

    #[test]
    fn commit_hash_revset_requires_a_full_hex_hash() {
        assert_eq!(
            commit_hash_revset(HASH).expect("full hash should parse"),
            format!("present({HASH})")
        );
        for invalid in [
            "",
            "1",
            ".",
            "master",
            "g123456789abcdef0123456789abcdef01234567",
        ] {
            assert!(
                commit_hash_revset(invalid).is_err(),
                "`{invalid}` must not be treated as a commit hash"
            );
        }
    }

    #[test]
    fn parse_changed_files_strips_status_prefix() {
        let stdout = "M fbcode/foo.rs\nA fbcode/bar.rs\nR fbcode/baz.rs\n";
        assert_eq!(
            parse_changed_files(stdout),
            vec!["fbcode/foo.rs", "fbcode/bar.rs", "fbcode/baz.rs"],
            "each line should drop its two-char `<status> ` prefix"
        );
    }

    #[test]
    fn parse_changed_files_skips_short_and_blank_lines() {
        // Empty input, blank lines, and lines too short to carry a path
        // (<= 2 chars after trim) must not produce entries.
        assert!(parse_changed_files("").is_empty());
        assert!(parse_changed_files("\n\n").is_empty());
        assert!(
            parse_changed_files("M\n").is_empty(),
            "a bare status char with no path should be skipped"
        );
    }
}
