/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Whether a target graph describes a revision that Buck could evaluate.
//!
//! A revision that breaks a file that every package loads gives a graph
//! without targets in which nearly every package has an error. Such a graph
//! must not be stored for other runs to reuse, and a selection on it finds
//! no affected targets.

use serde::Serialize;

use crate::target_graph::TargetGraph;

/// The default limit on the share of active packages that may have errors.
pub const DEFAULT_MAX_ERRORED_PACKAGE_PERCENT: u8 = 10;

/// Below this many active packages, a selection accepts any share of
/// errored packages: in a small graph one errored package is a large share.
const MIN_PACKAGES_FOR_SELECTION_ERROR_RATIO: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct GraphHealth {
    pub target_count: usize,
    pub package_count: usize,
    pub errored_package_count: usize,
}

impl GraphHealth {
    pub fn from_graph(graph: &TargetGraph) -> Self {
        // An errored package still carries graph-health signal even when it
        // has no targets, while stale interned package names carry none.
        let mut accounted_packages = graph.error_package_ids();
        accounted_packages.extend(
            graph
                .iter_packages_with_targets()
                .map(|(package_id, _)| package_id),
        );
        Self {
            target_count: graph.len(),
            package_count: accounted_packages.len(),
            errored_package_count: graph.errors_len(),
        }
    }

    /// Whether the graph may be stored for other runs to reuse: it has
    /// targets and active packages, and at most `max_errored_package_percent`
    /// of its packages have errors.
    pub fn validate(self, max_errored_package_percent: u8) -> anyhow::Result<()> {
        if self.target_count == 0 {
            anyhow::bail!("graph has no targets");
        }
        if self.package_count == 0 {
            anyhow::bail!("graph has no active packages");
        }
        self.validate_error_ratio(max_errored_package_percent)
    }

    /// Whether a selection may trust the graph. A graph without errors
    /// passes, also an empty one. A graph with errors fails when it has no
    /// targets, or when it has at least
    /// `MIN_PACKAGES_FOR_SELECTION_ERROR_RATIO` active packages and more than
    /// `max_errored_package_percent` of them have errors.
    pub fn validate_for_selection(self, max_errored_package_percent: u8) -> anyhow::Result<()> {
        if self.errored_package_count == 0 {
            return Ok(());
        }
        if self.target_count == 0 {
            anyhow::bail!(
                "graph has no targets and {} errored packages",
                self.errored_package_count
            );
        }
        if self.package_count < MIN_PACKAGES_FOR_SELECTION_ERROR_RATIO {
            return Ok(());
        }
        self.validate_error_ratio(max_errored_package_percent)
    }

    fn validate_error_ratio(self, max_errored_package_percent: u8) -> anyhow::Result<()> {
        if (self.errored_package_count as u128) * 100
            > (self.package_count as u128) * (max_errored_package_percent as u128)
        {
            anyhow::bail!(
                "graph has {} errored packages out of {}; limit is {}%",
                self.errored_package_count,
                self.package_count,
                max_errored_package_percent,
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::target_graph::MinimizedBuckTarget;
    use crate::types::TargetHash;

    fn health(target_count: usize, package_count: usize, errored: usize) -> GraphHealth {
        GraphHealth {
            target_count,
            package_count,
            errored_package_count: errored,
        }
    }

    #[rstest]
    #[case::at_the_ratio_boundary(health(1, 100, 10), 10, None)]
    #[case::no_targets(health(0, 100, 0), 10, Some("graph has no targets"))]
    #[case::no_active_packages(health(1, 0, 0), 10, Some("graph has no active packages"))]
    #[case::above_the_ratio(
        health(1, 100, 11),
        10,
        Some("graph has 11 errored packages out of 100; limit is 10%")
    )]
    #[case::the_configured_ratio_replaces_the_default(
        health(1, 100, 8),
        7,
        Some("graph has 8 errored packages out of 100; limit is 7%")
    )]
    #[case::no_overflow(health(1, usize::MAX, usize::MAX), 100, None)]
    fn validate_rejects_empty_and_error_filled_graphs(
        #[case] health: GraphHealth,
        #[case] max_errored_package_percent: u8,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(
            health
                .validate(max_errored_package_percent)
                .err()
                .map(|error| error.to_string())
                .as_deref(),
            expected
        );
    }

    #[rstest]
    #[case::an_empty_graph_without_errors(health(0, 0, 0), None)]
    #[case::a_clean_graph(health(5, 3, 0), None)]
    #[case::no_targets_with_errors(
        health(0, 986_118, 986_118),
        Some("graph has no targets and 986118 errored packages")
    )]
    #[case::one_errored_package_without_targets(
        health(0, 1, 1),
        Some("graph has no targets and 1 errored packages")
    )]
    #[case::a_small_graph_with_a_large_share_of_errors(health(3, 3, 1), None)]
    #[case::just_below_the_ratio_minimum(health(50, 99, 99), None)]
    #[case::at_the_ratio_minimum(
        health(50, 100, 11),
        Some("graph has 11 errored packages out of 100; limit is 10%")
    )]
    #[case::at_the_ratio_boundary(health(50, 100, 10), None)]
    fn validate_for_selection_rejects_only_graphs_that_a_broken_revision_gives(
        #[case] health: GraphHealth,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(
            health
                .validate_for_selection(DEFAULT_MAX_ERRORED_PACKAGE_PERCENT)
                .err()
                .map(|error| error.to_string())
                .as_deref(),
            expected
        );
    }

    #[test]
    fn from_graph_excludes_interned_packages_without_targets_or_errors() {
        let graph = TargetGraph::new();
        let active_package = graph.store_package("fbcode//active");
        let active_target = graph.store_target("fbcode//active:target");
        graph.add_target_to_package(active_package, active_target);
        let rule_type = graph.store_rule_type("rust_library");
        graph.store_minimized_target(
            active_target,
            MinimizedBuckTarget {
                rule_type,
                oncall: None,
                labels: Vec::new(),
                target_hash: TargetHash::new("active"),
            },
        );

        // Incremental deletion removes the package-to-target entry but retains
        // its interned path. Construct that resulting state directly; removal
        // behavior is covered by TargetGraph's own tests.
        let _removed_package = graph.store_package("fbcode//removed");

        let errored_package = graph.store_package("fbcode//broken");
        graph.add_error(errored_package, "package error".to_owned());

        assert_eq!(graph.packages_len(), 3);
        assert_eq!(GraphHealth::from_graph(&graph), health(1, 2, 1));
    }
}
