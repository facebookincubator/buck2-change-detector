/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![forbid(unsafe_code)]

use std::process::ExitCode;
use std::process::Termination;

use clap::CommandFactory;
use clap::FromArgMatches;
use clap::Parser;
use fbinit::FacebookInit;
use td_util::cli::get_args;
use td_util::logging::Phase;
use td_util::logging::init_logger_start_time;
use td_util::supertd_events::tracing::info;
use td_util::workflow_error::WorkflowError;

/// Generic binary for the pieces of the new target-determinator framework.
#[allow(clippy::large_enum_variant)] // Only one instance, so not a big deal
#[derive(Parser)]
#[command(name = "supertd", version = get_version())]
enum Args {
    Audit(audit::Args),
    Btd(btd::Args),
    #[cfg(fbcode_build)]
    BtdV2(target_graph::select::args::Args),
    #[cfg(fbcode_build)]
    Citadel(verifiable_matcher::Args),
    #[cfg(fbcode_build)]
    GraphCompressor(target_graph::build::Args),
    #[cfg(fbcode_build)]
    Graph(target_graph::Args),
    #[cfg(all(fbcode_build, target_os = "linux"))]
    GraphFetch(target_graph::fetch::Args),
    #[cfg(fbcode_build)]
    MetadataFetcher(selection::metadata_fetcher::Args),
    #[cfg(fbcode_build)]
    VerifiableMatcher(verifiable_matcher::Args),
    #[cfg(fbcode_build)]
    Ranker(selection::Args),
    #[cfg(fbcode_build)]
    Rerun(rerun::Args),
    #[cfg(fbcode_build)]
    ResolveScope(resolve_scope::args::Args),
    #[cfg(fbcode_build)]
    Scheduler(scheduler::Args),
    #[cfg(fbcode_build)]
    SchedulerRehydrate(scheduler::rehydrate::RehydrateArgs),
    Targets(targets::Args),
    #[cfg(all(fbcode_build, target_os = "linux"))]
    Selection(verse_citadel_adaptor::selection_cli::Args),
    #[cfg(all(fbcode_build, target_os = "linux"))]
    Verse(verse_citadel_adaptor::Args),
    #[cfg(all(fbcode_build, target_os = "linux"))]
    CheckAdmissionPolicies(selection::check::Args),
    #[cfg(all(fbcode_build, target_os = "linux"))]
    CheckByotConfigs(selection::check_byot::Args),
    #[cfg(all(fbcode_build, target_os = "linux"))]
    LlmSelect(llm_select::Args),
    #[cfg(all(fbcode_build, target_os = "linux"))]
    Orchestrator(orchestrator::Args),
    #[cfg(all(fbcode_build, target_os = "linux"))]
    XplatOrchestrator(orchestrator::XplatArgs),
    #[cfg(all(fbcode_build, target_os = "linux"))]
    Ptd(ptd::Args),
    #[cfg(all(fbcode_build, target_os = "linux"))]
    PtdAudit(ptd::audit::Args),
    #[cfg(all(fbcode_build, target_os = "linux"))]
    ProofStore(proof_store_cli::Args),
    #[cfg(fbcode_build)]
    Select(select::Args),
    #[cfg(fbcode_build)]
    Execute(execute::Args),
    #[cfg(fbcode_build)]
    Validate(citadel_validate::Args),
    #[cfg(all(fbcode_build, target_os = "linux"))]
    VersionDelta(version_delta::step::Args),
    #[cfg(all(fbcode_build, target_os = "linux"))]
    LocalValidationFilter(local_validation_filter::Args),
    #[cfg(fbcode_build)]
    Summary(citrace_v2::cli::SummaryArgs),
}

#[fbinit::main(set_var = "OMP_NUM_THREADS=1")]
pub async fn main(fb: FacebookInit) -> ExitCode {
    init_logger_start_time();

    #[cfg(fbcode_build)]
    let raw_preflight =
        std::env::args_os().any(|arg| selection::is_model_selection_preflight_arg(&arg));
    let args = match get_args() {
        Ok(args) => args,
        Err(err) => {
            #[cfg(fbcode_build)]
            if raw_preflight {
                selection::emit_model_selection_preflight_error(err);
                return ExitCode::SUCCESS;
            }
            eprintln!("{:?}", err.context("Error parsing arguments"));
            return ExitCode::FAILURE;
        }
    };

    #[cfg(fbcode_build)]
    if raw_preflight
        || args
            .iter()
            .any(|arg| selection::is_model_selection_preflight_arg(arg))
    {
        match Args::try_parse_from(args) {
            Ok(Args::Ranker(args)) if args.is_model_selection_preflight() => {
                args.emit_model_selection_preflight();
            }
            #[cfg(target_os = "linux")]
            Ok(Args::Selection(args)) if args.is_model_selection_preflight() => {
                args.emit_model_selection_preflight();
            }
            Ok(_) => selection::emit_model_selection_preflight_error(
                "expected ranker or selection preflight",
            ),
            Err(error) => selection::emit_model_selection_preflight_error(error),
        }
        return ExitCode::SUCCESS;
    }

    let mut command = Args::command();
    if std::env::var_os("SUPERTD_IGNORE_EXTRA_ARGUMENTS") == Some("1".into()) {
        // We don't want to turn on ignore_errors unconditionally for a few reasons:
        // 1. It means we won't stop mistakes.
        // 2. It breaks the nested `--help` output.
        // But we might want to have it briefly on for a rollout.
        command = command.ignore_errors(true);
    }
    let args = match Args::from_arg_matches(&command.get_matches_from(args)) {
        Err(err) => {
            eprintln!("{}", err.format(&mut Args::command()));
            return ExitCode::FAILURE;
        }
        Ok(args) => args,
    };

    // Initialize tracing after arg parsing so subcommands with their own
    // verbosity flag (validate / select / execute) can pick the level. Other
    // subcommands keep the workspace default (INFO + TD-crate debug bumps).
    let _guard = match &args {
        #[cfg(fbcode_build)]
        Args::Validate(a) => td_util::init_from_verbose(fb, a.verbose),
        #[cfg(fbcode_build)]
        Args::Select(a) => td_util::init_from_verbose(fb, a.verbose),
        #[cfg(fbcode_build)]
        Args::Execute(a) => td_util::init_from_verbose(fb, a.verbose),
        _ => td_util::init(fb),
    };

    info!("Supertd started");

    // Before any use of the global rayon pool, which would build it with
    // default stacks. After argument parsing, so that `--help` and the
    // `--version` flags, also the graph cache's `graph build --version`
    // probe, build no pool.
    {
        let mut phase = Phase::main("rayon_pool");
        if let Err(err) = td_util::rayon_pool::init_global() {
            phase.done_with("failed");
            return WorkflowError::infra_failure(format!("{err:#}")).report();
        }
    }

    let ret = match args {
        Args::Audit(args) => audit::main(args),
        Args::Btd(args) => btd::main(args),
        #[cfg(fbcode_build)]
        Args::BtdV2(args) => target_graph::run(fb, target_graph::Command::Select(args)).await,
        #[cfg(fbcode_build)]
        Args::Citadel(args) => verifiable_matcher::main(args).await,
        #[cfg(fbcode_build)]
        Args::GraphCompressor(args) => {
            target_graph::run(fb, target_graph::Command::Build(args)).await
        }
        #[cfg(fbcode_build)]
        Args::Graph(args) => target_graph::main(fb, args).await,
        #[cfg(all(fbcode_build, target_os = "linux"))]
        Args::GraphFetch(args) => target_graph::run(fb, target_graph::Command::Fetch(args)).await,
        #[cfg(fbcode_build)]
        Args::MetadataFetcher(args) => selection::metadata_fetcher::main(fb, args).await,
        #[cfg(fbcode_build)]
        Args::VerifiableMatcher(args) => verifiable_matcher::main(args).await,
        #[cfg(fbcode_build)]
        Args::Ranker(args) => selection::main(fb, args).await,
        #[cfg(fbcode_build)]
        Args::Rerun(args) => rerun::main(fb, args).await,
        #[cfg(fbcode_build)]
        Args::ResolveScope(args) => resolve_scope::main(fb, args),
        #[cfg(fbcode_build)]
        Args::Scheduler(args) => scheduler::main(fb, args).await,
        #[cfg(fbcode_build)]
        Args::SchedulerRehydrate(args) => scheduler::rehydrate::rehydrate(fb, args).await,
        Args::Targets(args) => targets::main(args),
        #[cfg(all(fbcode_build, target_os = "linux"))]
        Args::Selection(args) => verse_citadel_adaptor::selection_cli::main(fb, args).await,
        #[cfg(all(fbcode_build, target_os = "linux"))]
        Args::Verse(args) => verse_citadel_adaptor::main(fb, args).await,
        #[cfg(all(fbcode_build, target_os = "linux"))]
        Args::CheckAdmissionPolicies(args) => selection::check::main(fb, args).await,
        #[cfg(all(fbcode_build, target_os = "linux"))]
        Args::CheckByotConfigs(args) => selection::check_byot::main(args),
        #[cfg(all(fbcode_build, target_os = "linux"))]
        Args::LlmSelect(args) => llm_select::main(fb, args).await,
        #[cfg(all(fbcode_build, target_os = "linux"))]
        Args::Orchestrator(args) => orchestrator::main(fb, args).await,
        #[cfg(all(fbcode_build, target_os = "linux"))]
        Args::XplatOrchestrator(args) => orchestrator::xplat_main(fb, args).await,
        #[cfg(all(fbcode_build, target_os = "linux"))]
        Args::Ptd(args) => ptd::main(args).await,
        #[cfg(all(fbcode_build, target_os = "linux"))]
        Args::PtdAudit(args) => ptd::audit::main(args),
        #[cfg(all(fbcode_build, target_os = "linux"))]
        Args::ProofStore(args) => proof_store_cli::main(fb, args).await,
        #[cfg(fbcode_build)]
        Args::Select(args) => select::main(fb, args).await,
        #[cfg(fbcode_build)]
        Args::Execute(args) => execute::main(fb, args).await,
        #[cfg(fbcode_build)]
        Args::Validate(args) => citadel_validate::main(fb, args).await,
        #[cfg(all(fbcode_build, target_os = "linux"))]
        Args::VersionDelta(args) => version_delta::step::main(args).await,
        #[cfg(all(fbcode_build, target_os = "linux"))]
        Args::LocalValidationFilter(args) => local_validation_filter::main(fb, args).await,
        #[cfg(fbcode_build)]
        Args::Summary(args) => citrace_v2::summary::run_summary(args),
    };

    let exit_code = match ret {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => err.report(),
    };
    #[cfg(all(fbcode_build, target_os = "linux"))]
    citadel_ci::drain_exposures_on_exit(fb).await;
    exit_code
}

#[cfg(fbcode_build)]
fn get_version() -> &'static str {
    cli_version::get_version()
}

#[cfg(not(fbcode_build))]
fn get_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use clap::Command;

    use super::*;

    #[test]
    fn test_args_valid() {
        // Ensure invalid arguments give us errors,
        // work around https://github.com/clap-rs/clap/issues/3133
        fn check(x: &mut Command) {
            x.render_long_help();
            for x in x.get_subcommands_mut() {
                check(x);
            }
        }
        check(&mut Args::command());
    }

    #[cfg(fbcode_build)]
    #[test]
    fn graph_commands_are_grouped_with_compatibility_aliases() {
        let command = Args::command();
        let graph = command.find_subcommand("graph").unwrap();
        let nested = graph
            .get_subcommands()
            .map(|command| command.get_name())
            .collect::<Vec<_>>();

        assert!(nested.contains(&"build"));
        assert!(nested.contains(&"select"));
        #[cfg(target_os = "linux")]
        assert!(nested.contains(&"fetch"));
        #[cfg(target_os = "linux")]
        assert!(nested.contains(&"prepare"));

        for alias in ["btd-v2", "graph-compressor"] {
            assert!(command.find_subcommand(alias).is_some());
        }
        #[cfg(target_os = "linux")]
        assert!(command.find_subcommand("graph-fetch").is_some());
        assert!(command.find_subcommand("log-graph-cache").is_none());
    }
}
