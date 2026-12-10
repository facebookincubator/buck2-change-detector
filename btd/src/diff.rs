/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::collections::hash_map::Entry;
use std::mem;
use std::sync::Arc;

use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use td_util_buck::config::is_buckconfig_change;
use td_util_buck::config::should_exclude_bzl_file_from_rule_impact;
use td_util_buck::glob::GlobSpec;
use td_util_buck::labels::Labels;
use td_util_buck::target_map::TargetMap;
use td_util_buck::targets::BuckTarget;
use td_util_buck::targets::Targets;
use td_util_buck::types::CellPath;
use td_util_buck::types::Glob;
use td_util_buck::types::Package;
use td_util_buck::types::RuleType;
use td_util_buck::types::TargetLabel;
use td_util_buck::types::TargetLabelKeyRef;
use td_util_buck::types::TargetName;
use tracing::info;
use tracing::warn;

use crate::changes::Changes;
use crate::sapling::status::Status;

const CI_DANGEROUSLY_SKIP_UPSTREAM_LABEL: &str = "ci:dangerously_skip_upstream";

/// Opt-in label marking a target as terminal for `ci_srcs`/hint impact: its rdeps
/// are not fanned out for those reasons (Hash/Package/Rule still propagate).
const CI_TERMINAL_FOR_CI_SRCS_LABEL: &str = "ci:terminal-for-ci-srcs";

/// JustKnob gating the terminal-for-ci-srcs rdeps barrier (T275166280); default off until ramped.
pub const TERMINAL_FOR_CI_SRCS_KNOB: &str = "ci_efficiency/citadel:enable_terminal_for_ci_srcs";

/// Whether the terminal-for-ci-srcs rdeps barrier is on. Every BTD caller
/// reads the barrier through this function, so all of them see one value.
pub fn terminal_for_ci_srcs_enabled() -> bool {
    td_util::knobs::check_boolean_knob(TERMINAL_FOR_CI_SRCS_KNOB)
}

/// Given the state, which .bzl files have changed, either directly or by transitive dependencies
fn changed_bzl_files<'a>(
    state: &'a Targets,
    changes: &Changes,
    track_prelude_changes: bool,
) -> FxHashSet<&'a CellPath> {
    let mut rdeps: FxHashMap<&CellPath, Vec<&CellPath>> = FxHashMap::default();
    let mut todo = Vec::new();
    for x in state.imports() {
        // Always track regular rule changes, but ignore buck2 prelude changes
        // unless specifically requested.
        if !track_prelude_changes && x.file.is_prelude_bzl_file() {
            continue;
        }

        // There are certain macros whose impact we can track more accurately
        // without tracing transitively impacted bzl files e.g. via their changes
        // to package values, target attributes etc. This escape hatch
        // helps keep the blast radius of such included bzl files more reasonable.
        if should_exclude_bzl_file_from_rule_impact(x.file.as_str()) {
            continue;
        }

        if changes.contains_cell_path(&x.file) {
            todo.push(&x.file);
        }
        for y in x.imports.iter() {
            rdeps.entry(y).or_default().push(&x.file);
        }
    }

    let mut res: FxHashSet<_> = todo.iter().copied().collect();
    while let Some(x) = todo.pop() {
        if let Some(rdep) = rdeps.get(x) {
            for r in rdep {
                if res.insert(*r) {
                    todo.push(*r);
                }
            }
        }
    }

    res
}

fn is_changed_ci_srcs(file_deps: &[Glob], changes: &Changes) -> bool {
    if file_deps.is_empty() || changes.is_empty() {
        return false;
    }
    let glob = GlobSpec::new(file_deps);
    changes.project_paths().any(|x| glob.matches(x))
}

/// If target has `ci_srcs_must_match` set, it could be picked only if changes match any
/// of the globs in `ci_srcs_must_match`.
/// Checks if the target is allowed to be considered based on this rule.
fn matches_ci_srcs_must_match(globs: &[Glob], changes: &Changes) -> bool {
    if globs.is_empty() || changes.is_empty() {
        return true;
    }
    let glob = GlobSpec::new(globs);
    changes.project_paths().any(|x| glob.matches(x))
}

/// The result of `immediate_changes`.
#[derive(Debug, Default)]
pub struct GraphImpact<'a> {
    /// Targets which changed, and whose change is expected to impact
    /// things that depend on them (they changed recursively).
    recursive: Vec<(&'a BuckTarget, ImpactTraceData)>,
    /// Targets which changed in a way that won't impact things recursively.
    /// Currently only package value changes and label changes.
    non_recursive: Vec<(&'a BuckTarget, ImpactTraceData)>,
    /// Targets which are removed.
    removed: Vec<(&'a BuckTarget, ImpactTraceData)>,
}

impl<'a> GraphImpact<'a> {
    pub fn from_recursive(recursive: Vec<(&'a BuckTarget, ImpactTraceData)>) -> Self {
        Self {
            recursive,
            ..Default::default()
        }
    }

    pub fn from_non_recursive(non_recursive: Vec<(&'a BuckTarget, ImpactTraceData)>) -> Self {
        Self {
            non_recursive,
            ..Default::default()
        }
    }

    pub fn len(&self) -> usize {
        self.recursive.len() + self.non_recursive.len()
    }

    pub fn iter(&'a self) -> impl Iterator<Item = (&'a BuckTarget, ImpactTraceData)> {
        self.recursive
            .iter()
            .chain(self.non_recursive.iter())
            .cloned()
    }

    /// Sort all the fields, ensuring they are in a deterministic order.
    pub fn sort(&mut self) {
        self.recursive.sort_by_key(|(t, _)| t.label_key());
        self.non_recursive.sort_by_key(|(t, _)| t.label_key());
        self.removed.sort_by_key(|(t, _)| t.label_key());
    }
}

/// Contains metadata about why a target was impacted and information on the
/// targets place in the dependency graph.
#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
#[derive(serde::Serialize, serde::Deserialize)]
pub struct ImpactTraceData {
    /// The target name of the direct dependency which
    /// caused this target to be impacted.
    pub affected_dep: Arc<String>, // parent_target_name
    /// The target name of the dependency which actually changed
    pub root_cause_target: Arc<String>,
    /// The type of change that we detected in it.
    pub root_cause_reason: RootImpactKind,
    /// Whether the node is a root in the dependency graph.
    pub is_terminal: bool,
    /// New labels added to the target.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub added_labels: Vec<Arc<String>>,
    /// labels that were removed from the target.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub removed_labels: Vec<Arc<String>>,
    /// True iff BTD's combined BFS traversed at least one `ci_hint` or
    /// `ci_deps` edge to reach this target. Older BTD outputs (no field)
    /// deserialise to `false`; the value is omitted from the wire when
    /// it's the default to keep the JSON quiet.
    #[serde(default, skip_serializing_if = "is_default")]
    pub via_hints: bool,
    /// Per-trace divergence info from BTD's combined BFS. `Some` iff
    /// the target was first reached by a hinted path AND later also by
    /// a real-edge path (carries the real-edge reach: depth +
    /// affected_dep). Older BTD outputs (no field) deserialise to
    /// `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub without_hints: Option<WithoutHintsImpactTrace>,
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

/// Real-edge reach data attached to a BTD output entry when the combined
/// BFS first reached the target via a hint but a real-edge path also
/// reached it. Mirrors `btd_v2`'s per-trace `WithoutHintsImpactTrace`.
#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
#[derive(serde::Serialize, serde::Deserialize)]
pub struct WithoutHintsImpactTrace {
    /// Depth of first real-edge reach.
    pub depth: usize,
    /// Target name of the real-edge parent that produced first reach.
    pub affected_dep: Arc<String>,
}

impl ImpactTraceData {
    pub fn new(target: &BuckTarget, kind: RootImpactKind) -> Self {
        ImpactTraceData {
            affected_dep: Arc::new(String::new()),
            root_cause_target: Arc::new(format!(
                "{}:{}",
                target.package.as_str(),
                target.name.as_str()
            )),
            root_cause_reason: kind,
            is_terminal: false,
            added_labels: vec![],
            removed_labels: vec![],
            via_hints: false,
            without_hints: None,
        }
    }

    #[cfg(test)]
    pub fn testing() -> Self {
        ImpactTraceData {
            affected_dep: Arc::new("cell//foo:bar".to_owned()),
            root_cause_target: Arc::new("cell//baz:qux".to_owned()),
            root_cause_reason: RootImpactKind::Inputs,
            is_terminal: false,
            added_labels: vec![],
            removed_labels: vec![],
            via_hints: false,
            without_hints: None,
        }
    }
}

/// Categorization of the kind of immediate target change which caused BTD to
/// report a target as impacted. These reasons are propagated down through
/// rdeps, so they indicate that a target *or one of its dependencies* changed
/// in the indicated way.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd)]
#[derive(serde::Serialize, serde::Deserialize, parse_display::Display)]
#[serde(rename_all = "snake_case")]
#[display(style = "snake_case")]
/// When adding a new impact kind, ensure you also update
/// [`RootImpactKindReason`](https://fburl.com/code/qqk3abaz) in the `www` repository.
/// After making changes, run `meerkat` to apply the updates.
pub enum RootImpactKind {
    /// This target is new.
    New,
    /// This target was impacted because a target's package changed.
    Package,
    /// The hash of a target changed.
    Hash,
    /// Labels configured by users have changed
    Labels,
    /// The sources a target points at changed.
    Inputs,
    /// The `ci_srcs` of a target (used as additional triggers) changed.
    CiSrcs,
    /// The Buck rule used to define a target changed.
    Rule,
    /// The `buck.package_values` of a target changed.
    PackageValues,
    /// The target is removed
    Remove,
    /// When we want to manually rerun the target.
    ManualForRerun,
    /// Universal file is touched
    UniversalFile,
    /// We want to select all targets.
    SelectAll,
}

impl RootImpactKind {
    /// Returns whether this root impact kind should propagate recursively to reverse dependencies.
    pub const fn is_recursive(self) -> bool {
        match self {
            Self::Labels | Self::PackageValues | Self::UniversalFile | Self::SelectAll => false,
            Self::New
            | Self::Package
            | Self::Hash
            | Self::Inputs
            | Self::CiSrcs
            | Self::Rule
            | Self::Remove
            | Self::ManualForRerun => true,
        }
    }

    /// True for Labels and PackageValues reasons.
    pub const fn is_label_kind(self) -> bool {
        matches!(self, Self::Labels | Self::PackageValues)
    }

    /// Higher value wins when multiple reasons apply to the same target.
    ///
    /// `CiSrcs` is intentionally the lowest-priority recursive reason: the
    /// `ci:terminal-for-ci-srcs` barrier stops rdep fan-out only for `CiSrcs`
    /// impact, so any co-occurring Hash/Package/Rule reason must win to keep
    /// propagating through the barrier.
    pub const fn priority(self) -> u8 {
        match self {
            Self::New | Self::Remove | Self::ManualForRerun => 7,
            Self::Inputs => 6,
            Self::Labels => 5,
            Self::Hash => 4,
            Self::Package => 3,
            Self::Rule => 2,
            Self::CiSrcs => 1,
            Self::PackageValues | Self::UniversalFile | Self::SelectAll => 0,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ImmediateChangeOptions {
    pub track_prelude_changes: bool,
    pub buckconfig_select_all: bool,
}

pub fn immediate_target_changes<'a>(
    base: &'a Targets,
    diff: &'a Targets,
    changes: &Changes,
    options: ImmediateChangeOptions,
) -> GraphImpact<'a> {
    let ImmediateChangeOptions {
        track_prelude_changes,
        buckconfig_select_all,
    } = options;
    // Newly-added buckconfig/mode files cannot affect existing targets — they didn't
    // exist in the base revision, so no target references them. Only modifications or
    // deletions of existing buckconfigs should trigger the universal fallback.
    let has_buckconfig_change = buckconfig_select_all
        && changes.status_cell_paths().any(|s| match s {
            Status::Modified(path) | Status::Removed(path) => is_buckconfig_change(path),
            Status::Added(_) => false,
        });
    if has_buckconfig_change {
        let mut ret = GraphImpact::from_non_recursive(
            diff.targets()
                .map(|t| (t, ImpactTraceData::new(t, RootImpactKind::UniversalFile)))
                .filter(|(t, _)| {
                    is_target_with_buck_dependencies(t)
                        || is_target_with_changed_ci_srcs(t, changes)
                })
                .filter(|(t, _)| matches_ci_srcs_must_match(&t.ci_srcs_must_match, changes))
                .collect(),
        );
        ret.sort();
        return ret;
    }

    // If there is no base graph, then everything is new.
    if base.len_targets_upperbound() == 0 {
        let all_targets = diff
            .targets()
            .map(|t| (t, ImpactTraceData::new(t, RootImpactKind::SelectAll)))
            .collect();
        return GraphImpact::from_non_recursive(all_targets);
    }

    // Find those targets which are different
    let mut old = base.targets_by_label_key();

    // Find those .bzl files that have changed, including transitive changes
    let bzl_change = changed_bzl_files(diff, changes, track_prelude_changes);

    // Track the reason we determined a target to have changed
    let some_if = |reason, changed| if changed { Some(reason) } else { None };

    let mut res = GraphImpact::default();
    for target in diff.targets() {
        let old_target = match old.remove(&target.label_key()) {
            Some(x) => x,
            None => {
                res.recursive
                    .push((target, ImpactTraceData::new(target, RootImpactKind::New)));
                continue;
            }
        };

        // "hidden feature" that allows using btd to find rdeps of a "package" (directory)
        // by including directory paths in the changes input
        let change_package = || {
            some_if(
                RootImpactKind::Package,
                changes.contains_package(&target.package),
            )
        };

        // Did the hash of the target change
        let change_hash = || some_if(RootImpactKind::Hash, old_target.hash != target.hash);

        // Did any of the target labels change
        let change_target_ci_labels = || {
            some_if(
                RootImpactKind::Labels,
                change_hash().is_some() && !ci_labels_unchanged(&target.labels, &old_target.labels),
            )
        };
        // Did the package labels change (this is separated from target labels to add package value changes to non-recursive)
        // Only package values we read are citadel.labels
        let change_package_ci_labels = || {
            some_if(
                RootImpactKind::Labels,
                !ci_labels_unchanged(
                    &target.package_values.labels,
                    &old_target.package_values.labels,
                ),
            )
        };

        // Did the package values change (this is only package labels changes that are not ci labels)
        let change_package_values = || {
            some_if(
                RootImpactKind::PackageValues,
                old_target.package_values != target.package_values,
            )
        };
        // Did any of the sources we point at change
        let change_inputs = || {
            some_if(
                RootImpactKind::Inputs,
                target.inputs.iter().any(|x| changes.contains_cell_path(x)),
            )
        };
        let change_ci_srcs = || {
            some_if(
                RootImpactKind::CiSrcs,
                is_changed_ci_srcs(&target.ci_srcs, changes)
                    && matches_ci_srcs_must_match(&target.ci_srcs_must_match, changes),
            )
        };
        // Did the rule we point at change
        let change_rule = || {
            some_if(
                RootImpactKind::Rule,
                !bzl_change.is_empty() && bzl_change.contains(&target.rule_type.file()),
            )
        };

        // The ordering here is important and goes from fine -> coarse.
        // We prioritize source file to cover code changes (most relevant)
        // Then target-level changes detected via label changes - these are added to non_recursive
        // so they won't impact things that depend on them recursively.
        // Then additional trigger conditions based on hash and package changes,
        // then rule-based matching (coarse: we can't infer true impact just from the
        // parsed graph and must schedule at least analysis).
        // `ci_srcs` is intentionally last (lowest priority): the `ci:terminal-for-ci-srcs`
        // barrier stops rdep fan-out only for `CiSrcs` impact, so any co-occurring
        // Hash/Package/Rule reason must win to keep propagating through the barrier.
        if let Some(reason) = change_inputs() {
            res.recursive
                .push((target, ImpactTraceData::new(target, reason)));
        } else if let Some(reason) = change_target_ci_labels() {
            let (added_labels, removed_labels) = if reason == RootImpactKind::Labels {
                compute_ci_label_changes(&old_target.labels, &target.labels)
            } else {
                (vec![], vec![])
            };
            res.non_recursive.push((
                target,
                ImpactTraceData {
                    // We want to add addded and removed labels to trace data so we can flag key differences later on, this only gets included if reason is labels.
                    added_labels,
                    removed_labels,
                    ..ImpactTraceData::new(target, reason)
                },
            ));
        } else if let Some(reason) = change_hash()
            .or_else(change_package)
            .or_else(change_rule)
            .or_else(change_ci_srcs)
        {
            res.recursive
                .push((target, ImpactTraceData::new(target, reason)));
        } else if let Some(reason) = change_package_ci_labels().or_else(change_package_values) {
            let (added_labels, removed_labels) = if reason == RootImpactKind::Labels {
                compute_ci_label_changes(
                    &old_target.package_values.labels,
                    &target.package_values.labels,
                )
            } else {
                (vec![], vec![])
            };
            res.non_recursive.push((
                target,
                ImpactTraceData {
                    added_labels,
                    removed_labels,
                    ..ImpactTraceData::new(target, reason)
                },
            ));
        }
    }
    // We remove targets from `old` when iterating `diff` above.
    // At this point, only removed targets are left in `old`.
    res.removed = old
        .into_values()
        .map(|target| (target, ImpactTraceData::new(target, RootImpactKind::Remove)))
        .collect();

    // Sort to ensure deterministic output
    res.sort();
    res
}

pub fn is_ci_target(buck_target: &BuckTarget) -> bool {
    let ci_srcs_rule_types = ["ci_skycastle", "ci_sandcastle", "ci_translator_workflow"];

    ci_srcs_rule_types.contains(&buck_target.rule_type.short())
}

pub fn ci_labels_unchanged(labels: &Labels, old_labels: &Labels) -> bool {
    Labels::filter_ci_labels(labels).eq(&Labels::filter_ci_labels(old_labels))
}

fn compute_ci_label_changes(
    old_labels: &Labels,
    new_labels: &Labels,
) -> (Vec<Arc<String>>, Vec<Arc<String>>) {
    let old_ci = Labels::filter_ci_labels(old_labels);
    let new_ci = Labels::filter_ci_labels(new_labels);
    let old_set: FxHashSet<_> = old_ci.iter().map(|l| l.as_str()).collect();
    let new_set: FxHashSet<_> = new_ci.iter().map(|l| l.as_str()).collect();
    let added = new_ci
        .iter()
        .filter(|l| !old_set.contains(l.as_str()))
        .map(|l| Arc::new(l.to_string()))
        .collect();
    let removed = old_ci
        .iter()
        .filter(|l| !new_set.contains(l.as_str()))
        .map(|l| Arc::new(l.to_string()))
        .collect();
    (added, removed)
}

pub fn is_target_with_changed_ci_srcs(buck_target: &BuckTarget, changes: &Changes) -> bool {
    if is_ci_target(buck_target) {
        return is_changed_ci_srcs(&buck_target.ci_srcs, changes);
    }
    true
}

pub fn is_target_with_buck_dependencies(buck_target: &BuckTarget) -> bool {
    if is_ci_target(buck_target) {
        !buck_target.ci_deps.is_empty()
    } else {
        true
    }
}

fn hint_applies_to(target: &BuckTarget) -> Option<(&Package, TargetName)> {
    // for hints, the name will be `foo//bar:ci_hint@baz` which means
    // we need to test `foo//bar:baz`.
    Some((
        &target.package,
        TargetName::new(target.name.as_str().strip_prefix("ci_hint@")?),
    ))
}
pub fn recursive_target_changes<'a>(
    diff: &'a Targets,
    changes: &Changes,
    impact: &GraphImpact<'a>,
    depth: Option<usize>,
    follow_rule_type: impl Fn(&RuleType) -> bool,
    barrier_enabled: bool,
) -> Vec<Vec<(&'a BuckTarget, ImpactTraceData)>> {
    // Just an optimisation, but saves building the reverse mapping
    if impact.recursive.is_empty() && impact.removed.is_empty() {
        info!("No recursive target changes");
        let mut res = if impact.non_recursive.is_empty() {
            Vec::new()
        } else {
            vec![impact.non_recursive.clone()]
        };
        // We use a empty list sentinel to show nothing missing
        res.push(Vec::new());
        res.truncate(depth.unwrap_or(usize::MAX));
        return res;
    }

    // We expect most things will have at least one dependency, so a reasonable approximate size
    let mut rdeps: TargetMap<&BuckTarget> = TargetMap::with_capacity(diff.len_targets_upperbound());
    let mut hints: FxHashMap<(&Package, TargetName), TargetLabel> = FxHashMap::default();
    for target in diff
        .targets()
        .filter(|t| matches_ci_srcs_must_match(&t.ci_srcs_must_match, changes))
    {
        for d in target.deps.iter() {
            rdeps.insert(d, target)
        }
        for d in target.ci_deps.iter() {
            if let Some(label) = d.as_target_label() {
                if label.is_package_relative() {
                    rdeps.insert(&target.package.join(&label.target_name()), target);
                } else {
                    rdeps.insert(&label, target);
                }
            } else {
                rdeps.insert_pattern(d, target);
            }
        }
        if target.rule_type.short() == "ci_hint" {
            match hint_applies_to(target) {
                Some(dest) => {
                    hints.insert(dest, target.label());
                }
                None => warn!("`ci_hint` target has invalid name: `{}`", target.label()),
            }
        }
    }
    // We record the hints going through (while we don't have the targets to hand),
    // then fill them in later with this loop
    if !hints.is_empty() {
        for target in diff.targets() {
            if let Some(hint) = hints.remove(&(&target.package, target.name.clone())) {
                rdeps.insert(&hint, target);
                if hints.is_empty() {
                    break;
                }
            }
        }
    }

    // The code below is carefully optimised to avoid multiple lookups and reuse memory allocations.
    // We use `done` to record which elements have been queued for adding to the results, to avoid duplicates.
    // We use `todo` for things we are looping over that will become results at the end of this loop.
    // We use `next` for things we want to loop over in the next loop.
    // At the end of each loop, we add `todo` to the results and make `todo = next`.
    //
    // All non-recursive changes are already queued for adding to results, but haven't been recursively explored.
    // We record them with `done[target] = false` and add them to `next_silent` (which becomes `todo_silent`).
    // This ensures we iterate over them if reached recursively, but don't add them to results twice.

    let mut todo = impact.recursive.clone();
    let mut non_recursive_changes = impact.non_recursive.clone();

    let mut done: FxHashMap<TargetLabelKeyRef, bool> = impact
        .recursive
        .iter()
        .map(|(x, _)| (x.label_key(), true))
        .chain(
            impact
                .non_recursive
                .iter()
                .map(|(x, _)| (x.label_key(), false)),
        )
        .collect();

    let mut result = Vec::new();

    // Track targets depending on removed targets, but we don't add removed targets
    // to results
    let mut todo_silent: Vec<(&BuckTarget, ImpactTraceData)> = impact.removed.clone();
    let mut next_silent: Vec<(&BuckTarget, ImpactTraceData)> = Vec::new();

    fn add_result<'a>(
        results: &mut Vec<Vec<(&'a BuckTarget, ImpactTraceData)>>,
        mut items: Vec<(&'a BuckTarget, ImpactTraceData)>,
    ) {
        // Sort to ensure deterministic output
        items.sort_by_key(|(x, _)| x.label_key());
        results.push(items);
    }

    for _ in 0..depth.unwrap_or(usize::MAX) {
        if todo.is_empty() && todo_silent.is_empty() {
            if !non_recursive_changes.is_empty() {
                add_result(&mut result, non_recursive_changes);
            }
            break;
        }

        let mut next = Vec::new();

        for (lbl, reason) in todo.iter().chain(todo_silent.iter()) {
            if lbl.labels.contains(CI_DANGEROUSLY_SKIP_UPSTREAM_LABEL) {
                continue;
            }
            // Don't fan `ci_srcs`/hint impact past targets opted in via the terminal label;
            // Hash/Package/Rule still propagate.
            if barrier_enabled
                && lbl.labels.contains(CI_TERMINAL_FOR_CI_SRCS_LABEL)
                && (reason.root_cause_reason == RootImpactKind::CiSrcs || reason.via_hints)
            {
                continue;
            }
            if follow_rule_type(&lbl.rule_type) {
                let updated_reason = ImpactTraceData {
                    affected_dep: Arc::new(lbl.label().to_string()),
                    root_cause_target: reason.root_cause_target.clone(),
                    root_cause_reason: reason.root_cause_reason,
                    is_terminal: false,
                    added_labels: reason.added_labels.clone(),
                    removed_labels: reason.removed_labels.clone(),
                    via_hints: reason.via_hints,
                    without_hints: reason.without_hints.clone(),
                };
                for rdep in rdeps.get(&lbl.label()) {
                    match done.entry(rdep.label_key()) {
                        Entry::Vacant(e) => {
                            next.push((*rdep, updated_reason.clone()));
                            e.insert(true);
                        }
                        Entry::Occupied(mut e) => {
                            if !e.get() {
                                next_silent.push((*rdep, updated_reason.clone()));
                                e.insert(true);
                            }
                        }
                    }
                }
            }
        }
        if !non_recursive_changes.is_empty() {
            non_recursive_changes.extend(todo.iter().cloned());
            add_result(&mut result, mem::take(&mut non_recursive_changes));
        } else if !todo.is_empty() {
            add_result(&mut result, mem::take(&mut todo));
        }
        todo = next;

        // Do a swap so that we reuse the capacity of the buffer next time around
        mem::swap(&mut todo_silent, &mut next_silent);
        next_silent.clear();
    }

    // an empty todo list might be added to the result here, indicating to
    // the user (in Text output mode) that there are no additional levels
    add_result(&mut result, todo);
    annotate_terminal_nodes(&mut result, &rdeps);
    result
}

/// For all nodes that are affected, mark the ones which are terminal in the
/// target graph. We do not mark nodes cut off by depth as terminal.
fn annotate_terminal_nodes(
    result: &mut [Vec<(&BuckTarget, ImpactTraceData)>],
    rdeps: &TargetMap<&BuckTarget>,
) {
    for level in result.iter_mut() {
        for (target, trace) in level.iter_mut() {
            if rdeps.is_terminal_node(&target.label()) {
                trace.is_terminal = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {

    use itertools::Itertools;
    use td_util::prelude::*;
    use td_util_buck::cells::CellInfo;
    use td_util_buck::labels::Labels;
    use td_util_buck::targets::BuckImport;
    use td_util_buck::targets::TargetsEntry;
    use td_util_buck::types::PackageValues;
    use td_util_buck::types::ProjectRelativePath;
    use td_util_buck::types::TargetHash;
    use td_util_buck::types::TargetPattern;

    use super::*;
    use crate::sapling::status::Status;

    fn target_with_package_values(
        pkg: &str,
        name: &str,
        inputs: &[&CellPath],
        hash: &str,
        package_values: &PackageValues,
    ) -> TargetsEntry {
        TargetsEntry::Target(BuckTarget {
            inputs: inputs.iter().map(|x| (*x).clone()).collect(),
            hash: TargetHash::new(hash),
            package_values: package_values.clone(),
            ..BuckTarget::testing(name, pkg, "prelude//rules.bzl:cxx_library")
        })
    }

    fn basic_changes() -> Changes {
        Changes::testing(&[Status::Modified(CellPath::new("foo//irrelevant_file"))])
    }

    #[test]
    fn test_immediate_changes() {
        let file1 = CellPath::new("foo//bar/file1.txt");
        let file2 = CellPath::new("foo//bar/file2.txt");
        let file3 = CellPath::new("foo//bar/file3.txt");
        let file4 = CellPath::new("foo//bar/file4.txt");

        // We could get a change because the hash changes or the input changes, or both
        // Or because the target is new.
        let default_package_value = PackageValues::new(&["default"]);
        let base = Targets::new(vec![
            target_with_package_values(
                "foo//bar",
                "aaa",
                &[&file1, &file2],
                "123",
                &default_package_value,
            ),
            target_with_package_values("foo//baz", "aaa", &[&file2], "123", &default_package_value),
            target_with_package_values("foo//bar", "bbb", &[&file3], "123", &default_package_value),
            target_with_package_values("foo//bar", "ccc", &[&file4], "123", &default_package_value),
            target_with_package_values("foo//bar", "ddd", &[], "123", &default_package_value),
            target_with_package_values("foo//bar", "eee", &[], "123", &default_package_value),
            target_with_package_values("foo//bar", "ggg", &[&file4], "123", &default_package_value),
            target_with_package_values(
                "foo//bar",
                "zzz",
                &[&file4],
                "123",
                &PackageValues::new(&["val1"]),
            ),
        ]);
        let diff = Targets::new(vec![
            target_with_package_values(
                "foo//bar",
                "aaa",
                &[&file1, &file4],
                "123",
                &default_package_value,
            ),
            target_with_package_values("foo//baz", "aaa", &[&file2], "123", &default_package_value),
            target_with_package_values("foo//bar", "bbb", &[&file3], "123", &default_package_value),
            target_with_package_values("foo//bar", "ccc", &[&file4], "123", &default_package_value),
            target_with_package_values("foo//bar", "ddd", &[], "123", &default_package_value),
            target_with_package_values("foo//bar", "fff", &[], "123", &default_package_value),
            target_with_package_values("foo//bar", "ggg", &[&file4], "321", &default_package_value),
            // only package value changed
            target_with_package_values(
                "foo//bar",
                "zzz",
                &[&file4],
                "123",
                &PackageValues::new(&["val2"]),
            ),
        ]);
        let res = immediate_target_changes(
            &base,
            &diff,
            &Changes::testing(&[
                Status::Modified(file1),
                Status::Added(file2),
                Status::Removed(file3),
            ]),
            ImmediateChangeOptions {
                track_prelude_changes: false,
                buckconfig_select_all: false,
            },
        );
        let recursive = res.recursive.map(|(x, _)| x.label().to_string());
        let non_recursive = res.non_recursive.map(|(x, _)| x.label().to_string());
        assert_eq!(
            recursive.map(|x| x.as_str()),
            &[
                "foo//bar:aaa",
                "foo//bar:bbb",
                "foo//bar:fff",
                "foo//bar:ggg",
                "foo//baz:aaa",
            ]
        );
        assert_eq!(non_recursive.map(|x| x.as_str()), &["foo//bar:zzz",]);
    }

    #[test]
    fn test_everything_is_immediate_on_universal_changes() {
        let file1 = CellPath::new("fbsource//tools/buckconfigs/file1.bcfg");
        let file2 = CellPath::new("foo//bar/file2.txt");
        let file3 = CellPath::new("foo//bar/file3.txt");

        let default_package_value = PackageValues::new(&["default"]);
        let base = Targets::new(vec![
            target_with_package_values("foo//bar", "aaa", &[], "123", &default_package_value),
            target_with_package_values("foo//baz", "bbb", &[&file2], "123", &default_package_value),
            target_with_package_values("foo//bar", "ccc", &[&file3], "123", &default_package_value),
        ]);
        let res = immediate_target_changes(
            &base,
            &base,
            &Changes::testing(&[Status::Modified(file1), Status::Removed(file2)]),
            ImmediateChangeOptions {
                track_prelude_changes: false,
                buckconfig_select_all: true,
            },
        );
        assert!(res.recursive.is_empty());
        let non_recursive = res.non_recursive.map(|(x, _)| x.label().to_string());
        assert_eq!(
            non_recursive.map(|x| x.as_str()),
            &["foo//bar:aaa", "foo//bar:ccc", "foo//baz:bbb"]
        );
    }

    #[test]
    fn test_immediate_changes_with_removed() {
        let file1 = CellPath::new("foo//bar/file1.txt");
        let file2 = CellPath::new("foo//bar/file2.txt");
        let file3 = CellPath::new("foo//bar/file3.txt");
        let file4 = CellPath::new("foo//bar/file4.txt");

        // We could get a change because the hash changes or the input changes, or both
        // Or because the target is new.
        let default_package_value = PackageValues::new(&["default"]);
        let base = Targets::new(vec![
            target_with_package_values(
                "foo//bar",
                "aaa",
                &[&file1, &file2],
                "123",
                &default_package_value,
            ),
            target_with_package_values("foo//baz", "aaa", &[&file2], "123", &default_package_value),
            target_with_package_values("foo//bar", "bbb", &[&file3], "123", &default_package_value),
            target_with_package_values("foo//bar", "ccc", &[&file4], "123", &default_package_value),
            target_with_package_values("foo//bar", "ddd", &[], "123", &default_package_value),
            target_with_package_values("foo//bar", "eee", &[], "123", &default_package_value),
            target_with_package_values("foo//bar", "ggg", &[&file4], "123", &default_package_value),
            target_with_package_values(
                "foo//bar",
                "zzz",
                &[&file4],
                "123",
                &PackageValues::new(&["val1"]),
            ),
        ]);
        let diff = Targets::new(vec![
            target_with_package_values(
                "foo//bar",
                "aaa",
                &[&file1, &file4],
                "123",
                &default_package_value,
            ),
            target_with_package_values("foo//baz", "aaa", &[&file2], "123", &default_package_value),
            target_with_package_values("foo//bar", "bbb", &[&file3], "123", &default_package_value),
            target_with_package_values("foo//bar", "ccc", &[&file4], "123", &default_package_value),
            target_with_package_values("foo//bar", "ddd", &[], "123", &default_package_value),
            target_with_package_values("foo//bar", "fff", &[], "123", &default_package_value),
            target_with_package_values("foo//bar", "ggg", &[&file4], "321", &default_package_value),
            // only package value changed
            target_with_package_values(
                "foo//bar",
                "zzz",
                &[&file4],
                "123",
                &PackageValues::new(&["val2"]),
            ),
        ]);
        let res = immediate_target_changes(
            &base,
            &diff,
            &Changes::testing(&[
                Status::Modified(file1),
                Status::Added(file2),
                Status::Removed(file3),
            ]),
            ImmediateChangeOptions {
                track_prelude_changes: false,
                buckconfig_select_all: false,
            },
        );
        let recursive = res.recursive.map(|(x, _)| x.label().to_string());
        let non_recursive = res.non_recursive.map(|(x, _)| x.label().to_string());
        let removed = res.removed.map(|(x, _)| x.label().to_string());
        assert_eq!(
            recursive.map(|x| x.as_str()),
            &[
                "foo//bar:aaa",
                "foo//bar:bbb",
                "foo//bar:fff",
                "foo//bar:ggg",
                "foo//baz:aaa",
            ]
        );
        assert_eq!(non_recursive.map(|x| x.as_str()), &["foo//bar:zzz",]);
        assert_eq!(removed.map(|x| x.as_str()), &["foo//bar:eee"]);
    }

    #[test]
    fn test_package_changes() {
        fn target(pkg: &str, name: &str, inputs: &[&CellPath], hash: &str) -> TargetsEntry {
            TargetsEntry::Target(BuckTarget {
                inputs: inputs.iter().map(|x| (*x).clone()).collect(),
                hash: TargetHash::new(hash),
                ..BuckTarget::testing(name, pkg, "prelude//rules.bzl:cxx_library")
            })
        }

        let file1 = CellPath::new("foo//bar/file1.txt");
        let file2 = CellPath::new("foo//bar/file2.txt");
        let package = CellPath::new("foo//bar");

        let base = Targets::new(vec![
            target("foo//bar", "aaa", &[&file1, &file2], "123"),
            target("foo//baz", "aaa", &[&file2], "123"),
            target("foo//bar", "bbb", &[], "123"),
        ]);
        let res = immediate_target_changes(
            &base,
            &base,
            &Changes::testing(&[Status::Modified(package)]),
            ImmediateChangeOptions {
                track_prelude_changes: false,
                buckconfig_select_all: false,
            },
        );
        let mut res = res.recursive.map(|(x, _)| x.label().to_string());
        res.sort();
        let res = res.map(|x| x.as_str());
        assert_eq!(&res, &["foo//bar:aaa", "foo//bar:bbb",]);
    }

    #[test]
    fn test_recursive_changes_non_recursive_only() {
        fn target(name: &str, deps: &[&str], package_values: &PackageValues) -> TargetsEntry {
            let pkg = Package::new("foo//");
            TargetsEntry::Target(BuckTarget {
                deps: deps.iter().map(|x| pkg.join(&TargetName::new(x))).collect(),
                package_values: package_values.clone(),
                ..BuckTarget::testing(name, pkg.as_str(), "prelude//rules.bzl:cxx_library")
            })
        }

        let diff = Targets::new(vec![target("a", &[], &PackageValues::new(&["val"]))]);

        let impact = GraphImpact {
            recursive: Vec::new(),
            non_recursive: vec![(diff.targets().next().unwrap(), ImpactTraceData::testing())],
            ..Default::default()
        };
        let res =
            recursive_target_changes(&diff, &basic_changes(), &impact, Some(2), |_| true, true);
        let res = res.map(|xs| {
            let mut xs = xs.map(|(x, _)| x.name.as_str());
            xs.sort();
            xs
        });
        assert_eq!(res, vec![vec!["a"], vec![]]);
    }

    #[test]
    fn test_recursive_changes_with_package_values_only_changes() {
        fn target(name: &str, deps: &[&str], package_values: &PackageValues) -> TargetsEntry {
            let pkg = Package::new("foo//");
            TargetsEntry::Target(BuckTarget {
                deps: deps.iter().map(|x| pkg.join(&TargetName::new(x))).collect(),
                package_values: package_values.clone(),
                ..BuckTarget::testing(name, pkg.as_str(), "prelude//rules.bzl:cxx_library")
            })
        }

        let diff = Targets::new(vec![
            target("a", &[], &PackageValues::new(&["val"])),
            target("b", &["a"], &PackageValues::new(&["non_recursive_change"])),
            target("c", &["b"], &PackageValues::new(&["val"])),
        ]);

        let impact = GraphImpact {
            recursive: vec![(diff.targets().next().unwrap(), ImpactTraceData::testing())],
            non_recursive: vec![(diff.targets().nth(1).unwrap(), ImpactTraceData::testing())],
            ..Default::default()
        };
        let res =
            recursive_target_changes(&diff, &basic_changes(), &impact, Some(2), |_| true, true);
        let res = res.map(|xs| {
            let mut xs = xs.map(|(x, _)| x.name.as_str());
            xs.sort();
            xs
        });
        assert_eq!(res, vec![vec!["a", "b"], vec!["c"]]);
    }

    #[test]
    fn test_recursive_changes() {
        // We should be able to deal with cycles, and pieces that aren't on the graph
        fn target(name: &str, deps: &[&str]) -> TargetsEntry {
            let pkg = Package::new("foo//");
            TargetsEntry::Target(BuckTarget {
                deps: deps.iter().map(|x| pkg.join(&TargetName::new(x))).collect(),
                ..BuckTarget::testing(name, pkg.as_str(), "prelude//rules.bzl:cxx_library")
            })
        }
        let diff = Targets::new(vec![
            target("a", &["1"]),
            target("1", &[]),
            target("b", &["a"]),
            target("c", &["a", "d"]),
            target("d", &["b", "c"]),
            target("e", &["d", "b"]),
            target("f", &["e"]),
            target("g", &["f", "1"]),
            target("z", &[]),
            target("package_value_only", &[]),
        ]);

        let impact = GraphImpact::from_recursive(vec![(
            diff.targets().next().unwrap(),
            ImpactTraceData::testing(),
        )]);
        let res =
            recursive_target_changes(&diff, &basic_changes(), &impact, Some(3), |_| true, true);
        let res = res.map(|xs| {
            let mut xs = xs.map(|(x, _)| x.name.as_str());
            xs.sort();
            xs
        });
        assert_eq!(
            res,
            vec![vec!["a"], vec!["b", "c"], vec!["d", "e"], vec!["f"],]
        );
    }

    #[test]
    fn test_recursive_with_removed_targets() {
        fn target(name: &str, deps: &[&str]) -> TargetsEntry {
            let pkg = Package::new("foo//");
            TargetsEntry::Target(BuckTarget {
                deps: deps.iter().map(|x| pkg.join(&TargetName::new(x))).collect(),
                ..BuckTarget::testing(name, pkg.as_str(), "prelude//rules.bzl:cxx_library")
            })
        }

        let removed = BuckTarget::testing("removed", "foo//", "prelude//rules.bzl:cxx_library");
        let diff = Targets::new(vec![
            target("a", &[]),
            target("b", &["a"]),
            target("c", &["a", "d"]),
            target("d", &["b"]),
            target("e", &[removed.name.as_str()]),
            target("f", &["e"]),
        ]);

        let changed_target = diff.targets().find(|t| t.name.as_str() == "a").unwrap();
        let impact = GraphImpact {
            recursive: vec![(
                changed_target,
                ImpactTraceData::new(changed_target, RootImpactKind::Inputs),
            )],
            removed: vec![(
                &removed,
                ImpactTraceData::new(&removed, RootImpactKind::Remove),
            )],
            ..Default::default()
        };
        let res =
            recursive_target_changes(&diff, &basic_changes(), &impact, Some(2), |_| true, true);
        let res = res.map(|xs| {
            let mut xs = xs.map(|(x, _)| x.name.as_str());
            xs.sort();
            xs
        });
        assert_eq!(res, vec![vec!["a"], vec!["b", "c", "e"], vec!["d", "f"]]);
    }

    #[test]
    fn test_recursive_relative_ci_deps() {
        let diff = Targets::new(vec![
            TargetsEntry::Target(BuckTarget {
                ci_deps: Box::new([TargetPattern::new(":dep")]),
                ..BuckTarget::testing("bar", "code//foo", "prelude//rules.bzl:cxx_library")
            }),
            TargetsEntry::Target(BuckTarget::testing(
                "dep",
                "code//foo",
                "prelude//rules.bzl:cxx_library",
            )),
            TargetsEntry::Target(BuckTarget::testing(
                "foo",
                "code//foo",
                "prelude//rules.bzl:cxx_library",
            )),
        ]);

        let change_target =
            BuckTarget::testing("dep", "code//foo", "prelude//rules.bzl:cxx_library");
        let impact =
            GraphImpact::from_recursive(vec![(&change_target, ImpactTraceData::testing())]);
        let res =
            recursive_target_changes(&diff, &basic_changes(), &impact, Some(1), |_| true, true);
        let res = res.map(|xs| {
            let mut xs = xs.map(|(x, _)| x.name.as_str());
            xs.sort();
            xs
        });
        assert_eq!(res, vec![vec!["dep"], vec!["bar"]]);
    }

    #[test]
    fn test_recursive_changes_custom_workflows() {
        let diff = Targets::new(vec![
            // ci_deps not affected, target ignored
            create_buck_target(
                "a",
                "ci_sandcastle",
                None,
                None,
                Some(&["foo//bar:other_dep"]),
            ),
            // ci_deps affected, target selected
            create_buck_target("b", "ci_skycastle", None, None, Some(&["foo//bar:dep"])),
            // ci_deps affected, ci_srcs_must_match matches, target included
            create_buck_target(
                "c",
                "ci_translator_workflow",
                None,
                Some(&["changed"]),
                Some(&["foo//bar:dep"]),
            ),
            // ci_deps affected, ci_srcs_must_match does not match, target ignored
            create_buck_target(
                "d",
                "ci_sandcastle",
                None,
                Some(&["missing"]),
                Some(&["foo//bar:dep"]),
            ),
        ]);

        let change_target =
            BuckTarget::testing("dep", "foo//bar", "prelude//rules.bzl:cxx_library");
        let impact =
            GraphImpact::from_recursive(vec![(&change_target, ImpactTraceData::testing())]);
        let changes = Changes::testing(&[Status::Modified(CellPath::new("foo//changed"))]);
        let res = recursive_target_changes(&diff, &changes, &impact, Some(1), |_| true, true);
        let res = res.map(|xs| {
            let mut xs = xs.map(|(x, _)| x.name.as_str());
            xs.sort();
            xs
        });
        assert_eq!(res, vec![vec!["dep"], vec!["b", "c"]]);
    }

    #[test]
    fn test_recursive_changes_returns_unique_targets() {
        fn target(name: &str, deps: &[&str]) -> TargetsEntry {
            let pkg = Package::new("foo//");
            TargetsEntry::Target(BuckTarget {
                deps: deps.iter().map(|x| pkg.join(&TargetName::new(x))).collect(),
                ..BuckTarget::testing(name, pkg.as_str(), "prelude//rules.bzl:cxx_library")
            })
        }
        let diff = Targets::new(vec![
            target("a", &["1"]),
            target("b", &["a", "c"]),
            target("1", &[]),
            target("c", &["a"]),
            target("d", &["a", "c"]),
        ]);

        let impact = GraphImpact::from_recursive(
            diff.targets()
                .take(2)
                .map(|x| (x, ImpactTraceData::testing()))
                .collect(),
        );
        let res = recursive_target_changes(&diff, &basic_changes(), &impact, None, |_| true, true);
        let res = res.map(|xs| xs.map(|(x, _)| x.name.as_str()));
        assert_eq!(res, vec![vec!["a", "b"], vec!["c", "d"], vec![]]);
    }

    #[test]
    fn test_prelude_rule_changes() {
        // prelude.bzl imports rules.bzl which imports foo.bzl
        let targets = Targets::new(vec![
            TargetsEntry::Import(BuckImport {
                file: CellPath::new("prelude//prelude.bzl"),
                imports: Box::new([CellPath::new("prelude//native.bzl")]),
                package: None,
            }),
            TargetsEntry::Import(BuckImport {
                file: CellPath::new("prelude//native.bzl"),
                imports: Box::new([
                    CellPath::new("prelude//rules.bzl"),
                    CellPath::new("prelude//unrelated.bzl"),
                ]),
                package: None,
            }),
            TargetsEntry::Import(BuckImport {
                file: CellPath::new("prelude//rules.bzl"),
                imports: Box::new([CellPath::new("prelude//utils.bzl")]),
                package: None,
            }),
            TargetsEntry::Import(BuckImport {
                file: CellPath::new("prelude//utils.bzl"),
                imports: Box::new([]),
                package: None,
            }),
            TargetsEntry::Import(BuckImport {
                file: CellPath::new("prelude//unrelated.bzl"),
                imports: Box::new([]),
                package: None,
            }),
            TargetsEntry::Target(BuckTarget::testing(
                "foo",
                "code//bar",
                "prelude//rules.bzl:genrule",
            )),
        ]);
        let check = |file, check, expect: usize| {
            assert_eq!(
                immediate_target_changes(
                    &targets,
                    &targets,
                    &Changes::testing(&[Status::Modified(CellPath::new(file))]),
                    ImmediateChangeOptions {
                        track_prelude_changes: check,
                        buckconfig_select_all: false
                    },
                )
                .len(),
                expect
            )
        };
        check("prelude//rules.bzl", false, 0);
        check("prelude//rules.bzl", true, 1);
        check("prelude//utils.bzl", true, 1);
        check("prelude//prelude.bzl", true, 0);
        check("prelude//unrelated.bzl", true, 0);
    }

    #[test]
    fn test_prelude_change_impact_on_ci_udr() {
        let targets = Targets::new(vec![
            TargetsEntry::Import(BuckImport {
                file: CellPath::new("fbcode//bar/BUCK"),
                imports: Box::new([
                    CellPath::new("fbsource//tools/target_determinator/macros/ci_sandcastle.bzl"),
                    CellPath::new("fbcode//my_rules.bzl"),
                ]),
                package: None,
            }),
            TargetsEntry::Import(BuckImport {
                file: CellPath::new("fbcode//my_rules.bzl"),
                imports: Box::new([
                    CellPath::new("fbsource//tools/target_determinator/macros/ci_sandcastle.bzl"),
                    CellPath::new("prelude//prelude.bzl"),
                ]),
                package: None,
            }),
            TargetsEntry::Import(BuckImport {
                file: CellPath::new("fbsource//tools/target_determinator/macros/ci_sandcastle.bzl"),
                imports: Box::new([CellPath::new("prelude//prelude.bzl")]),
                package: None,
            }),
            TargetsEntry::Import(BuckImport {
                file: CellPath::new("prelude//prelude.bzl"),
                imports: Box::new([CellPath::new("prelude//rules.bzl")]),
                package: None,
            }),
            TargetsEntry::Import(BuckImport {
                file: CellPath::new("prelude//rules.bzl"),
                imports: Box::new([CellPath::new("prelude//utils.bzl")]),
                package: None,
            }),
            TargetsEntry::Import(BuckImport {
                file: CellPath::new("prelude//utils.bzl"),
                imports: Box::new([]),
                package: None,
            }),
            TargetsEntry::Target(BuckTarget::testing(
                "ci",
                "fbcode//bar",
                "fbsource//tools/target_determinator/macros/ci_sandcastle.bzl:ci_sandcastle",
            )),
            TargetsEntry::Target(BuckTarget::testing(
                "foo",
                "fbcode//bar",
                "fbcode//my_rules.bzl:my_rule",
            )),
            TargetsEntry::Target(BuckTarget::testing(
                "baz",
                "fbcode//bar",
                "prelude//rules.bzl:genrule",
            )),
        ]);

        let check = |file, check, expect: usize| {
            let res = immediate_target_changes(
                &targets,
                &targets,
                &Changes::testing(&[Status::Modified(CellPath::new(file))]),
                ImmediateChangeOptions {
                    track_prelude_changes: check,
                    buckconfig_select_all: false,
                },
            );
            assert_eq!(res.len(), expect);
        };
        // Changes to non-prelude rules still tracks rule changes.
        check("fbcode//my_rules.bzl", false, 1);
        check("fbcode//my_rules.bzl", true, 1);
        // CI defs are excluded.
        check(
            "fbsource//tools/target_determinator/macros/ci_sandcastle.bzl",
            false,
            0,
        );
        check(
            "fbsource//tools/target_determinator/macros/ci_sandcastle.bzl",
            true,
            0,
        );
        // Changes from prelude are only tracked if the boolean is set.
        check("prelude//rules.bzl", false, 0);
        check("prelude//rules.bzl", true, 1);
        check("prelude//utils.bzl", false, 0);
        check("prelude//utils.bzl", true, 1);
    }

    #[test]
    fn test_non_prelude_rule_changes() {
        // test.bzl imports my_rules.bzl which imports prelude//rules.bzl
        let targets = Targets::new(vec![
            TargetsEntry::Import(BuckImport {
                file: CellPath::new("fbcode//test.bzl"),
                imports: Box::new([CellPath::new("fbcode//my_rules.bzl")]),
                package: None,
            }),
            TargetsEntry::Import(BuckImport {
                file: CellPath::new("fbcode//my_rules.bzl"),
                imports: Box::new([CellPath::new("prelude//rules.bzl")]),
                package: None,
            }),
            TargetsEntry::Import(BuckImport {
                file: CellPath::new("prelude//rules.bzl"),
                imports: Box::new([CellPath::new("prelude//utils.bzl")]),
                package: None,
            }),
            TargetsEntry::Import(BuckImport {
                file: CellPath::new("prelude//utils.bzl"),
                imports: Box::new([]),
                package: None,
            }),
            TargetsEntry::Target(BuckTarget::testing(
                "foo",
                "fbcode//bar",
                "fbcode//my_rules.bzl:my_rule",
            )),
            TargetsEntry::Target(BuckTarget::testing(
                "baz",
                "fbcode//bar",
                "prelude//rules.bzl:genrule",
            )),
        ]);
        let check = |file, check, expect: usize| {
            assert_eq!(
                immediate_target_changes(
                    &targets,
                    &targets,
                    &Changes::testing(&[Status::Modified(CellPath::new(file))]),
                    ImmediateChangeOptions {
                        track_prelude_changes: check,
                        buckconfig_select_all: false
                    },
                )
                .len(),
                expect
            )
        };
        // Changes to non-prelude rules still tracks rule changes.
        check("fbcode//my_rules.bzl", false, 1);
        check("fbcode//my_rules.bzl", true, 1);
        // Changes from prelude are only tracked if the boolean is set.
        check("prelude//rules.bzl", false, 0);
        check("prelude//rules.bzl", true, 2);
        check("prelude//utils.bzl", false, 0);
        check("prelude//utils.bzl", true, 2);
    }

    #[test]
    fn test_file_deps() {
        // prelude.bzl imports rules.bzl which imports foo.bzl
        let targets = Targets::new(vec![TargetsEntry::Target(BuckTarget {
            ci_srcs: Box::new([Glob::new("test/*.txt")]),
            ..BuckTarget::testing("foo", "code//bar", "prelude//rules.bzl:genrule")
        })]);
        let check = |file, expect: usize| {
            assert_eq!(
                immediate_target_changes(
                    &targets,
                    &targets,
                    &Changes::testing(&[Status::Modified(CellPath::new(&format!("root//{file}")))]),
                    ImmediateChangeOptions {
                        track_prelude_changes: false,
                        buckconfig_select_all: false
                    },
                )
                .len(),
                expect
            )
        };
        check("prelude/rules.bzl", 0);
        check("test/foo.java", 0);
        check("test/foo.txt", 1);
    }

    #[test]
    fn test_package_values() {
        // prelude.bzl imports rules.bzl which imports foo.bzl
        let before = Targets::new(vec![TargetsEntry::Target(BuckTarget::testing(
            "foo",
            "code//bar",
            "prelude//rules.bzl:genrule",
        ))]);
        let after = Targets::new(vec![TargetsEntry::Target(BuckTarget {
            package_values: PackageValues::new(&["foo"]),
            ..BuckTarget::testing("foo", "code//bar", "prelude//rules.bzl:genrule")
        })]);
        // The hash of the target doesn't change, but the package.value does
        assert_eq!(
            immediate_target_changes(
                &before,
                &after,
                &Changes::testing(&[]),
                ImmediateChangeOptions {
                    track_prelude_changes: false,
                    buckconfig_select_all: false
                }
            )
            .len(),
            1
        );
    }

    #[test]
    fn test_graph_with_node_cycles() {
        let src = CellPath::new("foo//src.txt");

        // You can get a graph which has cycles because the uquery graph has cycles, but cquery doesn't.
        // Or because the graph is broken but Buck2 won't see that with streaming targets.
        let targets = Targets::new(vec![
            TargetsEntry::Target(BuckTarget {
                deps: Box::new([TargetLabel::new("foo//:b")]),
                inputs: Box::new([src.clone()]),
                ..BuckTarget::testing("a", "foo//", "")
            }),
            TargetsEntry::Target(BuckTarget {
                deps: Box::new([TargetLabel::new("foo//:a")]),
                ..BuckTarget::testing("b", "foo//", "")
            }),
        ]);
        let changes = Changes::testing(&[Status::Modified(src)]);
        let mut impact = immediate_target_changes(
            &targets,
            &targets,
            &changes,
            ImmediateChangeOptions {
                track_prelude_changes: false,
                buckconfig_select_all: false,
            },
        );
        assert_eq!(impact.recursive.len(), 1);

        assert_eq!(
            recursive_target_changes(&targets, &changes, &impact, None, |_| true, true)
                .iter()
                .flatten()
                .count(),
            2
        );
        impact.recursive.push((
            targets.targets().nth(1).unwrap(),
            ImpactTraceData::testing(),
        ));
        assert_eq!(
            recursive_target_changes(&targets, &changes, &impact, None, |_| true, true)
                .iter()
                .flatten()
                .count(),
            2
        );
    }

    #[test]
    fn test_recursive_changes_hint() {
        // We should be able to deal with cycles, and pieces that aren't on the graph
        let diff = Targets::new(vec![
            TargetsEntry::Target(BuckTarget {
                ..BuckTarget::testing(
                    "ci_hint@baz",
                    "foo//bar",
                    "fbsource//tools/target_determinator/macros/rules/ci_hint.bzl:ci_hint",
                )
            }),
            TargetsEntry::Target(BuckTarget {
                ..BuckTarget::testing("baz", "foo//bar", "prelude//rules.bzl:cxx_library")
            }),
        ]);

        let impact = GraphImpact::from_recursive(vec![(
            diff.targets().next().unwrap(),
            ImpactTraceData::testing(),
        )]);
        let res =
            recursive_target_changes(&diff, &basic_changes(), &impact, Some(3), |_| true, true);
        assert_eq!(res[0].len(), 1);
        assert_eq!(res[1].len(), 1);
        assert_eq!(res[1][0].0.name, TargetName::new("baz"));
        assert_eq!(res.iter().flatten().count(), 2);
    }

    #[test]
    fn test_terminal_nodes() {
        fn target(name: &str, deps: &[&str]) -> TargetsEntry {
            let pkg = Package::new("foo//");
            TargetsEntry::Target(BuckTarget {
                deps: deps.iter().map(|x| pkg.join(&TargetName::new(x))).collect(),
                ..BuckTarget::testing(name, pkg.as_str(), "prelude//rules.bzl:cxx_library")
            })
        }

        // a, x, y, z are terminal nodes.
        let entries = vec![
            target("a", &["b"]),
            target("b", &["c", "d"]),
            target("c", &["e", "f"]),
            target("d", &["e"]),
            target("e", &["g"]),
            target("f", &[]),
            target("g", &[]),
            target("x", &["c"]),
            target("y", &["d"]),
            target("z", &["g"]),
        ];
        let diff = Targets::new(entries);

        let check = |impact: &GraphImpact, depth: usize, expected: &[&str]| {
            let res = recursive_target_changes(
                &diff,
                &basic_changes(),
                impact,
                Some(depth),
                |_| true,
                true,
            );
            let mut terminal = res
                .iter()
                .flatten()
                .filter(|(_, impact)| impact.is_terminal)
                .map(|(t, _)| t.name.as_str())
                .collect::<Vec<_>>();
            terminal.sort();
            assert_eq!(&terminal, expected);
        };

        let changes = GraphImpact::from_recursive(vec![(
            diff.targets().find(|t| t.name.as_str() == "g").unwrap(),
            ImpactTraceData::testing(),
        )]);
        // All terminal nodes are within traversal distance.
        check(&changes, 5, &["a", "x", "y", "z"]);
        // Due to truncated distance, only 1 terminal node is returned.
        check(&changes, 1, &["z"]);

        let changes = GraphImpact::from_recursive(vec![(
            diff.targets().find(|t| t.name.as_str() == "c").unwrap(),
            ImpactTraceData::testing(),
        )]);
        check(&changes, 5, &["a", "x"]);
        check(&changes, 1, &["x"]);
    }

    fn create_buck_target(
        name: &str,
        rule_type: &str,
        ci_srcs: Option<&[&str]>,
        ci_srcs_must_match: Option<&[&str]>,
        ci_deps: Option<&[&str]>,
    ) -> TargetsEntry {
        let bt = BuckTarget {
            name: TargetName::new(name),
            package: Package::new("myPackage"),
            package_values: PackageValues::default(),
            rule_type: RuleType::new(rule_type),
            oncall: None,
            deps: Box::new([]),
            tests: Box::new([]),
            inputs: Box::new([]),
            hash: TargetHash::new("myTargetHash"),
            labels: Labels::default(),
            ci_srcs: match ci_srcs {
                Some(srcs) => srcs.iter().map(|&src| Glob::new(src)).collect(),
                None => Box::new([]),
            },
            ci_srcs_must_match: match ci_srcs_must_match {
                Some(srcs) => srcs.iter().map(|&src| Glob::new(src)).collect(),
                None => Box::new([]),
            },
            ci_deps: match ci_deps {
                Some(deps) => deps.iter().map(|&dep| TargetPattern::new(dep)).collect(),
                None => Box::new([]),
            },
        };
        TargetsEntry::Target(bt)
    }

    #[test]
    fn test_immediate_target_changes_returns_correct_targets_when_buckconfig_changes() {
        fn create_test_targets() -> Targets {
            Targets::new(vec![
                create_buck_target("a", "cpp_binary", None, None, Some(&["dep1", "dep2"])),
                create_buck_target("b", "python_library", None, None, None),
                create_buck_target("c", "ci_translator_workflow", None, None, None), // Target contains no deps and no srcs and should be ignored
                create_buck_target("d", "ci_translator_workflow", None, None, Some(&["/dep"])),
                create_buck_target(
                    "e",
                    "ci_skycastle",
                    Some(&["path/to/changed/file2"]),
                    None,
                    None,
                ),
                create_buck_target("f", "ci_sandcastle", None, None, None),
                // Target contains ci_srcs_must_match which matches a change, target should be selected
                create_buck_target(
                    "g",
                    "ci_sandcastle",
                    Some(&["path/to/changed/file2"]),
                    Some(&["path/to/changed/file2"]),
                    None,
                ),
                // Target contains ci_srcs_must_match which matches a change, target should be selected
                create_buck_target(
                    "h",
                    "ci_skycastle",
                    None,
                    Some(&["path/to/changed/file2"]),
                    Some(&["/dep"]),
                ),
                // Target contains ci_srcs_must_match which does not match any changes, target should be ignored
                create_buck_target(
                    "i",
                    "ci_translator_workflow",
                    Some(&["path/to/changed/file2"]),
                    Some(&["path/to/changed/missing"]),
                    None,
                ),
                // Target contains ci_srcs_must_match which does not match any changes, target should be ignored
                create_buck_target(
                    "j",
                    "ci_sandcastle",
                    None,
                    Some(&["path/to/changed/missing"]),
                    Some(&["/dep"]),
                ),
            ])
        }
        fn create_buckconfig_changes() -> Changes {
            let cell_json = serde_json::json!(
                {
                    "fbsource//tools/buckconfigs": "/fbsource-common.bcfg",
                }
            );
            let cells = CellInfo::parse(&cell_json.to_string()).unwrap();
            Changes::new(
                &cells,
                vec![
                    Status::Modified(ProjectRelativePath::new("fbsource//tools/buckconfigs/")),
                    Status::Added(ProjectRelativePath::new("path/to/changed/file2")),
                ],
            )
            .unwrap()
        }

        // Initialize
        let test_targets = create_test_targets();
        let test_changes = create_buckconfig_changes();

        // Act
        let result = immediate_target_changes(
            &test_targets,
            &test_targets,
            &test_changes,
            ImmediateChangeOptions {
                track_prelude_changes: true,
                buckconfig_select_all: true,
            },
        );

        // Verify
        let expected_target_names = vec!["a", "b", "d", "e", "g", "h"];
        let result_targets = result
            .iter()
            .map(|(target, _)| target.name.as_str())
            .collect_vec();
        assert_eq!(expected_target_names, result_targets)
    }

    #[test]
    fn test_immediate_target_changes_skips_universal_fallback_for_added_buckconfigs() {
        // When buckconfig/mode files are only Added (not Modified), the universal
        // fallback should NOT fire. This is the fix for the blast radius problem
        // where adding new mode files (e.g., TSAN modes) triggered 1M+ CI jobs.
        let targets = Targets::new(vec![
            create_buck_target("a", "cpp_binary", None, None, Some(&["dep1"])),
            create_buck_target("b", "python_library", None, None, None),
        ]);

        // Only Added buckconfig files — should NOT trigger universal fallback
        let added_only_changes = Changes::testing(&[
            Status::Added(CellPath::new(
                "fbsource//arvr/mode/android/apk/linux/dev-tsan",
            )),
            Status::Added(CellPath::new(
                "fbsource//tools/buckconfigs/fbsource/generated/platforms.bcfg",
            )),
        ]);

        let result = immediate_target_changes(
            &targets,
            &targets,
            &added_only_changes,
            ImmediateChangeOptions {
                track_prelude_changes: true,
                buckconfig_select_all: true,
            },
        );

        // No targets should be affected — the universal fallback should not fire,
        // and no other changes exist to trigger normal change detection.
        assert_eq!(
            result.len(),
            0,
            "Added-only buckconfig changes should not trigger universal fallback, \
             but {} targets were marked as affected",
            result.len()
        );

        // Verify that Modified buckconfig still triggers the universal fallback
        let modified_changes = Changes::testing(&[Status::Modified(CellPath::new(
            "fbsource//arvr/mode/android/apk/linux/dev-tsan",
        ))]);

        let result = immediate_target_changes(
            &targets,
            &targets,
            &modified_changes,
            ImmediateChangeOptions {
                track_prelude_changes: true,
                buckconfig_select_all: true,
            },
        );

        assert!(
            result.len() > 0,
            "Modified buckconfig changes should still trigger universal fallback"
        );
    }

    #[test]
    fn test_immediate_target_changes_buckconfig_select_all_opt_in() {
        // With buckconfig_select_all = false (the default), a Modified buckconfig
        // must NOT trigger the universal fallback. Only targets whose definitions
        // actually changed get marked -- here base == diff and no source files
        // changed, so nothing is affected.
        let targets = Targets::new(vec![
            create_buck_target("a", "cpp_binary", None, None, Some(&["dep1"])),
            create_buck_target("b", "python_library", None, None, None),
        ]);
        let modified_changes = Changes::testing(&[Status::Modified(CellPath::new(
            "fbsource//arvr/mode/android/apk/linux/dev-tsan",
        ))]);

        let off = immediate_target_changes(
            &targets,
            &targets,
            &modified_changes,
            ImmediateChangeOptions {
                track_prelude_changes: true,
                buckconfig_select_all: false,
            },
        );
        assert_eq!(
            off.len(),
            0,
            "buckconfig_select_all=false must not trigger the universal fallback, \
             but {} targets were marked as affected",
            off.len()
        );

        // With buckconfig_select_all = true, the same change triggers the fallback.
        let on = immediate_target_changes(
            &targets,
            &targets,
            &modified_changes,
            ImmediateChangeOptions {
                track_prelude_changes: true,
                buckconfig_select_all: true,
            },
        );
        assert!(
            on.len() > 0,
            "buckconfig_select_all=true should trigger the universal fallback"
        );
    }

    #[test]
    fn test_immediate_target_changes_for_custom_workflows() {
        fn create_test_targets() -> Targets {
            Targets::new(vec![
                // No ci_srcs, target should be ignored
                create_buck_target("a", "ci_sandcastle", None, None, None),
                // ci_srcs matches a change, target should be selected
                create_buck_target(
                    "b",
                    "ci_skycastle",
                    Some(&["path/to/changed/file1"]),
                    None,
                    None,
                ),
                // ci_srcs matches a change, ci_srcs_must_match also matches, target should be selected
                create_buck_target(
                    "c",
                    "ci_translator_workflow",
                    Some(&["path/to/changed/file1"]),
                    Some(&["path/to/changed/file2"]),
                    None,
                ),
                // ci_srcs matches a change, ci_srcs_must_match does not match, target should be ignored
                create_buck_target(
                    "d",
                    "ci_sandcastle",
                    Some(&["path/to/changed/file1"]),
                    Some(&["path/to/changed/missing"]),
                    None,
                ),
            ])
        }

        // Initialize
        let test_targets = create_test_targets();
        let test_changes = Changes::new(
            &CellInfo::testing(),
            vec![
                Status::Added(ProjectRelativePath::new("path/to/changed/file1")),
                Status::Added(ProjectRelativePath::new("path/to/changed/file2")),
            ],
        )
        .unwrap();

        // Act
        let result = immediate_target_changes(
            &test_targets,
            &test_targets,
            &test_changes,
            ImmediateChangeOptions {
                track_prelude_changes: true,
                buckconfig_select_all: false,
            },
        );

        // Verify
        let expected_target_names = vec!["b", "c"];
        let result_targets = result
            .iter()
            .map(|(target, _)| target.name.as_str())
            .collect_vec();
        assert_eq!(expected_target_names, result_targets)
    }

    fn run_is_target_with_dependency_test(
        rule_types: &[&str],
        deps: Option<&[&str]>,
        expected: bool,
    ) {
        fn create_buck_target(rule_type: &str, ci_deps: Option<&[&str]>) -> BuckTarget {
            BuckTarget {
                name: TargetName::new("myTargetName"),
                package: Package::new("myPackage"),
                package_values: PackageValues::default(),
                rule_type: RuleType::new(rule_type),
                oncall: None,
                deps: Box::new([]),
                tests: Box::new([]),
                inputs: Box::new([]),
                hash: TargetHash::new("myTargetHash"),
                labels: Labels::default(),
                ci_srcs: Box::new([]),
                ci_srcs_must_match: Box::new([]),
                ci_deps: match ci_deps {
                    Some(deps) => deps.iter().map(|&dep| TargetPattern::new(dep)).collect(),
                    None => Box::new([]),
                },
            }
        }

        let test_targets = rule_types
            .iter()
            .map(|&rule_type| create_buck_target(rule_type, deps))
            .collect::<Vec<_>>();

        for target in test_targets {
            assert_eq!(is_target_with_buck_dependencies(&target), expected);
        }
    }

    #[test]
    fn test_is_target_with_buck_dependencies_returns_true_when_deps_are_set() {
        let rule_types = ["ci_translator_workflow"];
        run_is_target_with_dependency_test(&rule_types, Some(&["ci_dep1", "ci_dep2"]), true);
    }

    #[test]
    fn test_is_target_with_buck_dependencies_returns_true_when_deps_are_not_set_and_is_custom_rule_type()
     {
        let rule_types = ["my_custom_rule_type"];
        run_is_target_with_dependency_test(&rule_types, None, true);
    }

    #[test]
    fn test_is_target_with_buck_dependencies_returns_false_when_deps_are_not_set() {
        let rule_types = ["ci_translator_workflow"];
        run_is_target_with_dependency_test(&rule_types, None, false);
    }

    fn run_is_target_with_ci_srcs_test(
        rule_types: &[&str],
        ci_srcs: Option<&[&str]>,
        changes: &Changes,
        expected: bool,
    ) {
        fn create_buck_target(rule_type: &str, ci_srcs: Option<&[&str]>) -> BuckTarget {
            BuckTarget {
                name: TargetName::new("myTargetName"),
                package: Package::new("myPackage"),
                package_values: PackageValues::default(),
                rule_type: RuleType::new(rule_type),
                oncall: None,
                deps: Box::new([]),
                tests: Box::new([]),
                inputs: Box::new([]),
                hash: TargetHash::new("myTargetHash"),
                labels: Labels::default(),
                ci_srcs: match ci_srcs {
                    Some(srcs) => srcs.iter().map(|&src| Glob::new(src)).collect(),
                    None => Box::new([]),
                },
                ci_srcs_must_match: Box::new([]),
                ci_deps: Box::new([]),
            }
        }

        let test_targets = rule_types
            .iter()
            .map(|&rule_type| create_buck_target(rule_type, ci_srcs))
            .collect::<Vec<_>>();

        for target in test_targets {
            assert_eq!(is_target_with_changed_ci_srcs(&target, changes), expected);
        }
    }

    #[test]
    fn test_is_target_with_ci_srcs_returns_true_when_ci_srcs_are_set() {
        let cell_info = CellInfo::testing();
        let project_paths = vec![
            Status::Modified(ProjectRelativePath::new("src1/lib.rs")),
            Status::Modified(ProjectRelativePath::new("src1/main.rs")),
        ];
        let changes = Changes::new(&cell_info, project_paths).unwrap();
        run_is_target_with_ci_srcs_test(
            &["ci_skycastle"],
            Some(&["src1/lib.rs", "src2"]),
            &changes,
            true,
        );
    }

    #[test]
    fn test_is_target_with_ci_srcs_returns_false_when_ci_srcs_are_not_set() {
        run_is_target_with_ci_srcs_test(&["ci_skycastle"], None, &Changes::default(), false);
    }

    #[test]
    fn test_is_target_with_ci_srcs_returns_true_for_non_ci_skycastle_rule_type() {
        run_is_target_with_ci_srcs_test(&["other_rule_type"], None, &Changes::default(), true);
    }

    #[test]
    fn test_dangerously_skip_upstream_prevents_rdeps_traversal() {
        fn target(name: &str, deps: &[&str]) -> TargetsEntry {
            let pkg = Package::new("foo//");
            TargetsEntry::Target(BuckTarget {
                deps: deps.iter().map(|x| pkg.join(&TargetName::new(x))).collect(),
                ..BuckTarget::testing(name, pkg.as_str(), "prelude//rules.bzl:cxx_library")
            })
        }

        let pkg = Package::new("foo//");
        let diff = Targets::new(vec![
            TargetsEntry::Target(BuckTarget {
                labels: Labels::new(&["ci:dangerously_skip_upstream"]),
                ..BuckTarget::testing("a", pkg.as_str(), "prelude//rules.bzl:cxx_library")
            }),
            target("b", &["a"]),
        ]);

        let impact = GraphImpact::from_recursive(vec![(
            diff.targets().next().unwrap(),
            ImpactTraceData::testing(),
        )]);
        let res = recursive_target_changes(&diff, &basic_changes(), &impact, None, |_| true, true);

        assert_eq!(res[0].len(), 1);
        assert_eq!(res[0][0].0.name.as_str(), "a");
        assert!(res[1].is_empty());
    }

    /// Castle with an `sh_test` depending on it via a dep edge (the `$(location)` pattern).
    fn castle_with_sh_test_rdep() -> Targets {
        let pkg = Package::new("xplat//ci/lint_extra");
        Targets::new(vec![
            TargetsEntry::Target(BuckTarget {
                ci_srcs: Box::new([Glob::new("xplat/ci/lint_extra/**")]),
                labels: Labels::new(&["ci:terminal-for-ci-srcs"]),
                ..BuckTarget::testing(
                    "castleA",
                    pkg.as_str(),
                    "fbsource//tools/target_determinator/macros/ci_sandcastle.bzl:ci_sandcastle",
                )
            }),
            TargetsEntry::Target(BuckTarget {
                deps: Box::new([pkg.join(&TargetName::new("castleA"))]),
                ..BuckTarget::testing("sh_testA", pkg.as_str(), "prelude//rules.bzl:sh_test")
            }),
        ])
    }

    fn recursive_names_from_castle(reason: ImpactTraceData) -> Vec<String> {
        let diff = castle_with_sh_test_rdep();
        let castle = diff
            .targets()
            .find(|t| t.name.as_str() == "castleA")
            .unwrap();
        let impact = GraphImpact::from_recursive(vec![(castle, reason)]);
        recursive_target_changes(&diff, &basic_changes(), &impact, Some(1), |_| true, true)
            .iter()
            .flatten()
            .map(|(t, _)| t.name.as_str().to_owned())
            .collect()
    }

    #[test]
    fn test_castle_hash_impact_triggers_sh_test_rdep() {
        // Hash impact on a castle still fans out to its sh_test rdep (snapshot drift).
        let castle = BuckTarget::testing(
            "castleA",
            "xplat//ci/lint_extra",
            "fbsource//tools/target_determinator/macros/ci_sandcastle.bzl:ci_sandcastle",
        );
        let names =
            recursive_names_from_castle(ImpactTraceData::new(&castle, RootImpactKind::Hash));
        assert!(
            names.contains(&"castleA".to_owned()),
            "castle itself should be reported, got {names:?}"
        );
        assert!(
            names.contains(&"sh_testA".to_owned()),
            "Hash impact on a castle must propagate to its sh_test rdep, got {names:?}"
        );
    }

    #[test]
    fn test_castle_ci_srcs_impact_does_not_trigger_sh_test_rdep() {
        // A `ci_srcs` match on a castle must NOT fan out to its sh_test rdep.
        let castle = BuckTarget::testing(
            "castleA",
            "xplat//ci/lint_extra",
            "fbsource//tools/target_determinator/macros/ci_sandcastle.bzl:ci_sandcastle",
        );
        let names =
            recursive_names_from_castle(ImpactTraceData::new(&castle, RootImpactKind::CiSrcs));
        assert!(
            names.contains(&"castleA".to_owned()),
            "castle itself should still be reported, got {names:?}"
        );
        assert!(
            !names.contains(&"sh_testA".to_owned()),
            "CiSrcs impact on a castle must NOT propagate to its sh_test rdep, got {names:?}"
        );
    }

    #[test]
    fn test_castle_via_hints_impact_does_not_trigger_sh_test_rdep() {
        // A hint-reached castle (`via_hints`) must not fan out to its rdeps, even with a Hash reason.
        let castle = BuckTarget::testing(
            "castleA",
            "xplat//ci/lint_extra",
            "fbsource//tools/target_determinator/macros/ci_sandcastle.bzl:ci_sandcastle",
        );
        let reason = ImpactTraceData {
            via_hints: true,
            ..ImpactTraceData::new(&castle, RootImpactKind::Hash)
        };
        let names = recursive_names_from_castle(reason);
        assert!(
            !names.contains(&"sh_testA".to_owned()),
            "hint-reached castle must NOT propagate to its sh_test rdep, got {names:?}"
        );
    }

    #[test]
    fn test_castle_without_label_ci_srcs_still_triggers_sh_test_rdep() {
        // The barrier is opt-in via label: a castle rule type WITHOUT `ci:terminal-for-ci-srcs`
        // must still fan CiSrcs impact out to its rdeps.
        let pkg = Package::new("xplat//ci/lint_extra");
        let diff = Targets::new(vec![
            TargetsEntry::Target(BuckTarget {
                ci_srcs: Box::new([Glob::new("xplat/ci/lint_extra/**")]),
                ..BuckTarget::testing(
                    "castleA",
                    pkg.as_str(),
                    "fbsource//tools/target_determinator/macros/ci_sandcastle.bzl:ci_sandcastle",
                )
            }),
            TargetsEntry::Target(BuckTarget {
                deps: Box::new([pkg.join(&TargetName::new("castleA"))]),
                ..BuckTarget::testing("sh_testA", pkg.as_str(), "prelude//rules.bzl:sh_test")
            }),
        ]);
        let castle = diff
            .targets()
            .find(|t| t.name.as_str() == "castleA")
            .unwrap();
        let impact = GraphImpact::from_recursive(vec![(
            castle,
            ImpactTraceData::new(castle, RootImpactKind::CiSrcs),
        )]);
        let names: Vec<String> =
            recursive_target_changes(&diff, &basic_changes(), &impact, Some(1), |_| true, true)
                .iter()
                .flatten()
                .map(|(t, _)| t.name.as_str().to_owned())
                .collect();
        assert!(
            names.contains(&"sh_testA".to_owned()),
            "an unlabeled castle must still propagate CiSrcs impact to its sh_test rdep, got {names:?}"
        );
    }

    #[test]
    fn test_non_castle_ci_srcs_impact_still_triggers_rdep() {
        // Barrier is opt-in via label: CiSrcs on an unlabeled non-castle still propagates to rdeps.
        let pkg = Package::new("foo//bar");
        let diff = Targets::new(vec![
            TargetsEntry::Target(BuckTarget::testing(
                "lib",
                pkg.as_str(),
                "prelude//rules.bzl:cxx_library",
            )),
            TargetsEntry::Target(BuckTarget {
                deps: Box::new([pkg.join(&TargetName::new("lib"))]),
                ..BuckTarget::testing("app", pkg.as_str(), "prelude//rules.bzl:cxx_binary")
            }),
        ]);
        let lib = diff.targets().find(|t| t.name.as_str() == "lib").unwrap();
        let impact = GraphImpact::from_recursive(vec![(
            lib,
            ImpactTraceData::new(lib, RootImpactKind::CiSrcs),
        )]);
        let names: Vec<String> =
            recursive_target_changes(&diff, &basic_changes(), &impact, Some(1), |_| true, true)
                .iter()
                .flatten()
                .map(|(t, _)| t.name.as_str().to_owned())
                .collect();
        assert!(
            names.contains(&"app".to_owned()),
            "CiSrcs on a non-CI target must still propagate to rdeps, got {names:?}"
        );
    }

    #[test]
    fn test_castle_barrier_disabled_by_gate_triggers_sh_test() {
        // Gate off: barrier bypassed, so CiSrcs impact reaches the sh_test rdep (rollback behavior).
        let diff = castle_with_sh_test_rdep();
        let castle = diff
            .targets()
            .find(|t| t.name.as_str() == "castleA")
            .unwrap();
        let impact = GraphImpact::from_recursive(vec![(
            castle,
            ImpactTraceData::new(castle, RootImpactKind::CiSrcs),
        )]);
        let names: Vec<String> =
            recursive_target_changes(&diff, &basic_changes(), &impact, Some(1), |_| true, false)
                .iter()
                .flatten()
                .map(|(t, _)| t.name.as_str().to_owned())
                .collect();
        assert!(
            names.contains(&"sh_testA".to_owned()),
            "with the barrier gate OFF, CiSrcs impact must still reach the sh_test \
             rdep, got {names:?}"
        );
    }

    #[test]
    fn test_ci_srcs_loses_to_rule_change_so_barrier_still_propagates() {
        // A castle opted into the `ci:terminal-for-ci-srcs` barrier that matches
        // `ci_srcs` AND has a rule (bzl) change must be recorded as `Rule`, not
        // `CiSrcs`: `ci_srcs` is the lowest-priority reason, so the barrier -- which
        // stops fan-out only for `CiSrcs` impact -- does not mask the rule impact
        // that still needs to propagate to rdeps.
        let targets = Targets::new(vec![
            TargetsEntry::Import(BuckImport {
                file: CellPath::new("code//my_rules.bzl"),
                imports: Box::new([]),
                package: None,
            }),
            TargetsEntry::Target(BuckTarget {
                ci_srcs: Box::new([Glob::new("test/*.txt")]),
                labels: Labels::new(&[CI_TERMINAL_FOR_CI_SRCS_LABEL]),
                ..BuckTarget::testing("castleA", "code//bar", "code//my_rules.bzl:my_rule")
            }),
        ]);
        let res = immediate_target_changes(
            &targets,
            &targets,
            &Changes::testing(&[
                Status::Modified(CellPath::new("code//my_rules.bzl")),
                Status::Modified(CellPath::new("root//test/foo.txt")),
            ]),
            ImmediateChangeOptions {
                track_prelude_changes: false,
                buckconfig_select_all: false,
            },
        );
        assert_eq!(res.recursive.len(), 1);
        assert_eq!(
            res.recursive[0].1.root_cause_reason,
            RootImpactKind::Rule,
            "a `ci_srcs` match co-occurring with a rule change must record `Rule`, not \
             `CiSrcs`, so the terminal-for-ci-srcs barrier keeps propagating it"
        );
    }
}
