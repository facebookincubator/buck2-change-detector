/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![cfg(fbcode_build)]

use fbinit::FacebookInit;
use mock_transport::MockLoggerScubaTransport;

#[fbinit::test]
fn test_replay_silences_scuba_after_init(fb: FacebookInit) {
    let transport = MockLoggerScubaTransport::new(false);
    td_util::supertd_events_logger::init_with_transport_for_testing(
        fb,
        transport.as_raw_transport_ptr() as usize,
    );

    td_util::scuba!(event: VERSE_SUCCESS, data: json!({"stage": "before_replay"}));
    assert_eq!(
        transport.message_count(),
        1,
        "initialized logger should emit before the replay cache loads"
    );

    let cache = tempfile::NamedTempFile::new().expect("cache file should be created");
    std::fs::write(cache.path(), "{}").expect("empty cache should be written");
    td_util::external_calls_cache::replay_external_calls(cache.path())
        .expect("empty cache should load for replay");
    transport.clear();

    td_util::scuba!(event: VERSE_SUCCESS, data: json!({"stage": "after_replay"}));
    assert_eq!(
        transport.message_count(),
        0,
        "loading a replay cache must silence later scuba! events"
    );
}
