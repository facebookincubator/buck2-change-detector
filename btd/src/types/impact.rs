/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::sync::Arc;

use td_util_buck::targets::BuckTarget;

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

    #[doc(hidden)]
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
