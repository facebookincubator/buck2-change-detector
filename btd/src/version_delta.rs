/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Where a version-delta traversal reached a target.

use std::fmt;

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde::de;

/// Where the version-delta traversal reached a target or verifiable.
///
/// Serialized as the depth, or as `"unreached"`. Ordered from the closest reach
/// to none, so the minimum of two values for one target is its closest reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VersionDeltaDepth {
    /// Reached at this reverse-dependency depth from a delta root.
    Reached(u64),
    /// The run computed provenance, and the delta did not reach it.
    Unreached,
}

const UNREACHED: &str = "unreached";

impl Serialize for VersionDeltaDepth {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Reached(depth) => serializer.serialize_u64(*depth),
            Self::Unreached => serializer.serialize_str(UNREACHED),
        }
    }
}

impl<'de> Deserialize<'de> for VersionDeltaDepth {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DepthVisitor;

        impl de::Visitor<'_> for DepthVisitor {
            type Value = VersionDeltaDepth;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(formatter, "a non-negative depth or \"{UNREACHED}\"")
            }

            fn visit_u64<E: de::Error>(self, depth: u64) -> Result<Self::Value, E> {
                Ok(VersionDeltaDepth::Reached(depth))
            }

            fn visit_i64<E: de::Error>(self, depth: i64) -> Result<Self::Value, E> {
                u64::try_from(depth)
                    .map(VersionDeltaDepth::Reached)
                    .map_err(|_| E::invalid_value(de::Unexpected::Signed(depth), &self))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                if value == UNREACHED {
                    Ok(VersionDeltaDepth::Unreached)
                } else {
                    Err(E::invalid_value(de::Unexpected::Str(value), &self))
                }
            }
        }

        deserializer.deserialize_any(DepthVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case::reached(VersionDeltaDepth::Reached(3), serde_json::json!(3))]
    #[case::unreached(VersionDeltaDepth::Unreached, serde_json::json!("unreached"))]
    fn version_delta_depth_serializes_as_depth_or_unreached(
        #[case] depth: VersionDeltaDepth,
        #[case] json: serde_json::Value,
    ) {
        assert_eq!(serde_json::to_value(depth).expect("serialize"), json);
        assert_eq!(
            serde_json::from_value::<VersionDeltaDepth>(json).expect("deserialize"),
            depth
        );
    }

    #[rstest::rstest]
    #[case::other_string(serde_json::json!("reached"))]
    #[case::negative(serde_json::json!(-1))]
    #[case::null(serde_json::json!(null))]
    fn version_delta_depth_rejects_other_values(#[case] json: serde_json::Value) {
        assert!(serde_json::from_value::<VersionDeltaDepth>(json).is_err());
    }

    #[test]
    fn closest_version_delta_reach_is_the_minimum() {
        assert_eq!(
            VersionDeltaDepth::Reached(4).min(VersionDeltaDepth::Reached(1)),
            VersionDeltaDepth::Reached(1)
        );
        assert_eq!(
            VersionDeltaDepth::Unreached.min(VersionDeltaDepth::Reached(9)),
            VersionDeltaDepth::Reached(9),
            "any reach is closer than none"
        );
    }
}
