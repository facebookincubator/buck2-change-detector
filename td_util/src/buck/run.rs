/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::LazyLock;

use anyhow::Context as _;
use audit::audit_cell_arguments;
use audit::audit_config_arguments;
use td_util_core::command::BuckClient;
use td_util_core::command::create_at_file_arg;
use td_util_core::command::with_command;
use thiserror::Error;
use tracing::info;

use crate::cancellation::CancellableReader;
use crate::cancellation::Cancellation;
use crate::cells::CellInfo;
use crate::process::BuckCommand;
use crate::process::BuckDiagnostics;
use crate::types::CellPath;
use crate::types::Package;
use crate::types::ProjectRelativePath;
use crate::types::TargetPattern;

/// A struct to represent running Buck2 commands.
/// All methods are `&mut` to avoid simultaneous Buck2 commands.
pub struct Buck2 {
    /// The program to invoke, normally `buck2`.
    program: String,
    /// The result of running `root`, if we have done so yet.
    root: Option<PathBuf>,
    /// The isolation directory to always use when invoking buck
    isolation_dir: Option<String>,
    /// The component Buck attributes every invocation to.
    client: BuckClient,
    /// How the incremental graph update's `targets` command reports diagnostics.
    targets_diagnostics: BuckDiagnostics,
    targets_cancellation: Option<Cancellation>,
}

#[derive(Error, Debug)]
enum Buck2Error {
    #[error("Output of `root` was `{}`, which does not exist", .0.display())]
    RootDoesNotExist(PathBuf),
}

impl Buck2 {
    pub fn new(program: String, isolation_dir: Option<String>, client: BuckClient) -> Self {
        Self {
            program,
            root: None,
            isolation_dir,
            client,
            targets_diagnostics: BuckDiagnostics::Inherit,
            targets_cancellation: None,
        }
    }

    /// Configure diagnostics for the incremental graph update's `targets` command.
    pub fn with_targets_diagnostics(mut self, targets_diagnostics: BuckDiagnostics) -> Self {
        self.targets_diagnostics = targets_diagnostics;
        self
    }

    pub fn targets_command(&self) -> anyhow::Result<BuckCommand> {
        Ok(BuckCommand::targets(
            &self.program,
            self.isolation_dir.as_deref(),
            self.client,
            self.targets_diagnostics,
        )?
        .with_cancellation(self.targets_cancellation.clone()))
    }

    /// Cancellation covers graph targets commands, not audit/owner queries.
    pub fn with_targets_cancellation(mut self, cancellation: Option<Cancellation>) -> Self {
        self.targets_cancellation = cancellation;
        self
    }

    /// Keep cancellation active while parsing a completed targets command's file.
    pub fn targets_reader<R>(&self, reader: R) -> CancellableReader<R> {
        CancellableReader::new(reader, self.targets_cancellation.clone())
    }

    pub fn command(&self) -> Command {
        let mut command = self.client.command(&self.program);
        if let Some(isolation_dir) = &self.isolation_dir {
            command.args(["--isolation-dir", isolation_dir]);
        }
        command
    }

    pub fn root(&mut self) -> anyhow::Result<PathBuf> {
        match &mut self.root {
            None => {
                let res = self.root_uncached()?;
                self.root = Some(res.clone());
                Ok(res)
            }
            Some(x) => Ok(x.clone()),
        }
    }

    fn root_uncached(&mut self) -> anyhow::Result<PathBuf> {
        let mut command = self.command();
        command.args(["root", "--kind=project"]);
        let res = with_command(command, |mut command| {
            let res = command.output()?;
            res.status.exit_ok().with_context(|| {
                format!("Buck2 stderr: {}", String::from_utf8_lossy(&res.stderr))
            })?;
            Ok(res)
        })?;
        let path = PathBuf::from(String::from_utf8(res.stdout)?.trim());
        // Sanity check the output
        if !path.exists() {
            Err(Buck2Error::RootDoesNotExist(path).into())
        } else {
            Ok(path)
        }
    }

    pub fn cells(&mut self) -> anyhow::Result<String> {
        let mut command = self.command();
        command.args(audit_cell_arguments());
        command.current_dir(self.root()?);
        let res = with_command(command, |mut command| {
            let res = command.output()?;
            res.status.exit_ok().with_context(|| {
                format!("Buck2 stderr: {}", String::from_utf8_lossy(&res.stderr))
            })?;
            Ok(res)
        })?;
        Ok(String::from_utf8(res.stdout)?)
    }

    pub fn audit_config(&mut self) -> anyhow::Result<String> {
        let mut command = self.command();
        command.args(audit_config_arguments());
        command.current_dir(self.root()?);
        let res = with_command(command, |mut command| {
            let res = command.output()?;
            res.status.exit_ok().with_context(|| {
                format!("Buck2 stderr: {}", String::from_utf8_lossy(&res.stderr))
            })?;
            Ok(res)
        })?;
        Ok(String::from_utf8(res.stdout)?)
    }

    /// Does a package exist. Doesn't actually invoke Buck2, but does look at the file system.
    pub fn does_package_exist(&mut self, cells: &CellInfo, x: &Package) -> anyhow::Result<bool> {
        let root = self.root()?;
        for build_file in cells.build_files(&x.cell())? {
            let cell_path = x.join_path(build_file);
            if !cells.is_ignored(&cell_path)
                && root.join(cells.resolve(&cell_path)?.as_str()).exists()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Does a directory exist for recursive queries. Doesn't actually invoke Buck2, but does look at the file system.
    pub fn does_directory_exist(&mut self, cells: &CellInfo, x: &Package) -> anyhow::Result<bool> {
        let root = self.root()?;
        let cell_path = CellPath::new(x.as_str());
        let resolved = cells.resolve(&cell_path)?;
        Ok(root.join(resolved.as_str()).is_dir())
    }

    pub fn targets(
        &mut self,
        extra_args: &[String],
        targets: &[TargetPattern],
        output: &Path,
    ) -> anyhow::Result<()> {
        assert!(!targets.is_empty());

        let (_file, at_file) = create_at_file_arg(targets, "\n")?;

        let mut command = self.command();
        command
            .args(targets_arguments())
            .arg("--output")
            .arg(output)
            .arg(at_file)
            .args(extra_args);

        with_command(command, |mut command| Ok(command.status()?.exit_ok()?))
    }

    /// Run a `buck2` subcommand whose per-line inputs stream via an `@atfile`,
    /// with explicit `current_dir(root)` and stderr-context error handling.
    /// Shared by [`owners`] (uquery, `%s`-substituted per atfile line) and
    /// [`audit_package_values`] (positional packages). Streaming via the file
    /// (not inline CLI args) keeps large input sets well under `ARG_MAX`.
    fn run_with_atfile<T: AsRef<str>>(
        &mut self,
        static_args: Vec<&str>,
        items: &[T],
        extra_args: &[String],
        log_label: &str,
    ) -> anyhow::Result<String> {
        assert!(!items.is_empty());

        let (_file, at_file) = create_at_file_arg(items, "\n")?;

        let mut command = self.command();
        command.args(static_args).arg(at_file).args(extra_args);
        command.current_dir(self.root()?);

        info!("Running {log_label}: {command:?}");

        let res = with_command(command, |mut command| {
            let res = command.output()?;
            res.status.exit_ok().with_context(|| {
                format!("Buck2 stderr: {}", String::from_utf8_lossy(&res.stderr))
            })?;
            Ok(res)
        })?;
        Ok(String::from_utf8(res.stdout)?)
    }

    pub fn owners(
        &mut self,
        extra_args: &[String],
        changes: &[ProjectRelativePath],
    ) -> anyhow::Result<String> {
        self.run_with_atfile(owners_arguments(), changes, extra_args, "owners query")
    }

    pub fn target_attributes<T: AsRef<str>>(
        &mut self,
        extra_args: &[String],
        targets: &[T],
    ) -> anyhow::Result<String> {
        self.run_with_atfile(
            target_attributes_arguments(),
            targets,
            extra_args,
            "target attributes lookup",
        )
    }

    /// Read package values (including `visibility_cap`) for a set of packages.
    /// Returns package-keyed JSON: `{"cell//pkg": {"visibility_cap": ...}, ...}`.
    ///
    /// Built as `buck2 audit package-values @atfile`; packages stream via the
    /// atfile to stay under `ARG_MAX` on large changesets.
    pub fn audit_package_values(
        &mut self,
        extra_args: &[String],
        packages: &[Package],
    ) -> anyhow::Result<String> {
        // PACKAGE files can read config. Do not inherit a previous invocation's
        // configuration, even when this caller supplies no flags.
        let arguments = [&["audit", "package-values"][..], HASH_NORMALIZED_CONFIGS].concat();
        self.run_with_atfile(arguments, packages, extra_args, "audit package-values")
    }
}

/// Buckconfig keys blanked to stabilize the unconfigured target hash.
///
/// These values get baked into the hash at parse time. Without normalization,
/// different schedule types or worker environments produce different hashes.
///
/// Consumers:
/// - `cache_mode` reads `cache.schedule_type`, `user.sandcastle_alias`, `cache.http_mode`
/// - CI build macros (`android_ci_build`, `_ios_ci_build`) read `user.schedule_type`
///   and `user.sandcastle` via `COMMON_ATTRIBUTES` in `xplat/ci/mobile/common.bzl`
/// - `robolectric_test` reads `user.sandcastle` via `is_sandcastle()` in
///   `sandcastle_helpers.bzl`
const HASH_NORMALIZED_CONFIGS: &[&str] = &[
    "--config=cache.schedule_type=",
    "--config=user.sandcastle_alias=",
    "--config=cache.http_mode=",
    "--config=user.schedule_type=",
    "--config=user.sandcastle=",
];

pub fn targets_arguments() -> Vec<&'static str> {
    const PREFIX: &[&str] = &[
        "targets",
        "--streaming",
        "--keep-going",
        "--no-cache",
        "--show-unconfigured-target-hash",
        "--json-lines",
        "--output-attribute=^buck\\.|^name$|^labels$|^ci_srcs$|^ci_srcs_must_match$|^ci_deps$|^remote_execution$|^tests$",
        "--imports",
        "--package-values-regex=^citadel\\.labels$|^test_config_unification\\.rollout$",
    ];
    [PREFIX, HASH_NORMALIZED_CONFIGS].concat()
}

/// Static arguments for the `buck2 uquery owner(...)` invocation used by BTD.
///
/// Appends [`HASH_NORMALIZED_CONFIGS`] so the daemon's parse-time config
/// snapshot matches [`targets_arguments`] / [`targets_arguments_v2`]. Without
/// these blanks, alternating `targets` and `uquery owner(...)` calls inside
/// the same daemon flip the env-derived `user.*` / `cache.*` keys back and
/// forth, triggering buck2 `new_configs_used` warnings on every transition.
pub fn owners_arguments() -> Vec<&'static str> {
    const PREFIX: &[&str] = &["uquery", "--json", "owner(\"%s\")"];
    [PREFIX, HASH_NORMALIZED_CONFIGS].concat()
}

static TARGET_ATTRIBUTES_OUTPUT_ATTRIBUTE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "--output-attribute=^buck\\.type$|^buck\\.package$|^buck\\.package_values$|^buck\\.oncall$|^buck\\.deps$|^name$|^labels$|^ci_srcs_must_match$|{}",
        crate::ci_attributes::ci_attributes_regex()
    )
});

pub fn target_attributes_arguments() -> Vec<&'static str> {
    [
        &["targets", "--json-lines"][..],
        &[TARGET_ATTRIBUTES_OUTPUT_ATTRIBUTE.as_str()],
        &["--package-values-regex=^citadel\\.labels$"],
        HASH_NORMALIZED_CONFIGS,
    ]
    .concat()
}

/// Optimized variant of `targets_arguments` for BTDv2/graph_compressor.
///
/// Excludes `buck.inputs`, `tests`, and `remote_execution` from the output
/// attributes since graph_compressor's `RawBuckTarget` does not use them.
/// This avoids serializing large per-target input lists (~10% of output).
pub fn targets_arguments_v2() -> Vec<&'static str> {
    std::iter::once("targets")
        .chain(targets_options_v2())
        .collect()
}

/// The attributes that BTDv2 reads from every target, including
/// `ci_attributes::CI_ATTRIBUTES`, which the graph stores for CI targets.
static OUTPUT_ATTRIBUTE_V2: LazyLock<String> = LazyLock::new(|| {
    format!(
        "--output-attribute=^buck\\.deps$|^buck\\.type$|^buck\\.package$|^buck\\.package_values$|^buck\\.oncall$|^buck\\.target_hash$|^name$|^labels$|^ci_srcs$|^ci_srcs_must_match$|^ci_deps$|{}",
        crate::ci_attributes::ci_attributes_regex()
    )
});

/// Options shared by BTDv2 `buck2 targets` invocations, excluding the subcommand.
pub fn targets_options_v2() -> Vec<&'static str> {
    [
        &[
            "--streaming",
            "--keep-going",
            "--no-cache",
            "--show-unconfigured-target-hash",
            "--json-lines",
        ][..],
        &[OUTPUT_ATTRIBUTE_V2.as_str()],
        &[
            "--imports",
            "--package-values-regex=^citadel\\.labels$|^test_config_unification\\.rollout$",
        ],
        HASH_NORMALIZED_CONFIGS,
    ]
    .concat()
}

#[cfg(test)]
mod tests {

    use serde_json::json;

    use super::*;

    #[test]
    fn test_target_attributes_fail_on_any_broken_target_and_read_the_gate() {
        let arguments = target_attributes_arguments();
        assert_eq!(arguments[0], "targets");
        assert!(
            !arguments.contains(&"--keep-going"),
            "a broken owner must fail the lookup, not drop out of it"
        );
        assert!(
            arguments
                .iter()
                .any(|argument| argument.contains("^ci_srcs_must_match$"))
        );
        assert!(
            HASH_NORMALIZED_CONFIGS
                .iter()
                .all(|config| arguments.contains(config)),
            "the lookup keeps the owners query's daemon configuration"
        );
    }

    #[test]
    fn test_owners_command() {
        let mut buck = Buck2::new("buck2".to_string(), None, BuckClient::SupertdBtd);
        let changes = vec![ProjectRelativePath::new(
            "fbcode/target_determinator/td_util/src/buck/run.rs",
        )];
        let extra_args = vec![];

        let result = buck.owners(&extra_args, &changes);

        match result {
            Ok(output) => {
                let expected_output = json!({
                    "fbcode/target_determinator/td_util/src/buck/run.rs": [
                        "fbcode//target_determinator/td_util:buck-unittest",
                        "fbcode//target_determinator/td_util:buck"
                    ]
                });
                let expected_string = serde_json::to_string_pretty(&expected_output).unwrap();
                assert_eq!(output.trim(), expected_string.trim());
            }
            Err(e) => {
                println!("Command failed: {}", e);
            }
        }
    }

    #[test]
    fn buck2_query_commands_normalize_buckconfig_for_cache_mode_stability() {
        for (label, args) in [
            ("targets v1", targets_arguments()),
            ("targets v2", targets_arguments_v2()),
            ("owners", owners_arguments()),
        ] {
            for entry in HASH_NORMALIZED_CONFIGS {
                assert!(args.contains(entry), "{label} must include {entry}",);
            }
        }
    }

    #[test]
    fn targets_v2_separates_subcommand_from_options() {
        let options = targets_options_v2();

        assert!(!options.contains(&"targets"));
        assert_eq!(
            targets_arguments_v2(),
            std::iter::once("targets")
                .chain(options)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_owners_command_with_equals_in_path() {
        let mut buck = Buck2::new("buck2".to_string(), None, BuckClient::SupertdBtd);

        let path_with_equals = "fbcode/test/foo/param=value/test.txt";
        let files_to_check = vec![ProjectRelativePath::new(path_with_equals)];

        let query_result = buck.owners(&[], &files_to_check);

        match &query_result {
            Ok(json_output) => {
                let parsed_json: Result<serde_json::Value, _> = serde_json::from_str(json_output);
                assert!(parsed_json.is_ok(), "Output should be valid JSON");
            }
            Err(error) => {
                let error_message = format!("{:?}", error);
                let equals_sign_syntax_error = "expected ')', found =";
                assert!(
                    !error_message.contains(equals_sign_syntax_error),
                    "Command should not fail with equals sign syntax error: {}",
                    error_message
                );
            }
        }
    }
}
