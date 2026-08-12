use std::{collections::HashSet, path::PathBuf};

use alloy_primitives::Address;
use open_sniper::{detector::Detector, feed::replay};

#[test]
fn replays_standard_position_manager_launch() {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/feed/standard_position_manager_launch.json");
    let blocks = replay(&fixture, 4663, &HashSet::new()).unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].transactions.len(), 1);

    let position_manager = "0x0000000000000000000000000000000000000010"
        .parse::<Address>()
        .unwrap();
    let mut detector = Detector::for_replay(
        position_manager,
        Address::with_last_byte(9),
        vec![Address::ZERO],
    );
    let candidate = detector
        .inspect(&blocks[0].transactions[0])
        .unwrap()
        .unwrap();
    assert_eq!(candidate.positions, 1);
    assert_eq!(candidate.pool.tick, 0);
    assert_eq!(candidate.pool.liquidity, 1_000_000_000_000_000_000);
    assert!(candidate.direction.zero_for_one);
}

#[test]
fn replays_real_yard_launch_and_rejects_inactive_liquidity() {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/feed/yard_native_pool_launch.json");
    let blocks = replay(&fixture, 4663, &HashSet::new()).unwrap();
    assert_eq!(
        blocks[0].transactions[0].hash.to_string(),
        "0x8d4339a1e89b11afeddc0f41b78cd49ae334f83c5faab6669975cae270817df3"
    );

    let position_manager = "0x58daec3116aae6d93017baaea7749052e8a04fa7"
        .parse::<Address>()
        .unwrap();
    let mut detector = Detector::for_replay(
        position_manager,
        "0x8366a39cc670b4001a1121b8f6a443a643e40951"
            .parse::<Address>()
            .unwrap(),
        vec![Address::ZERO],
    );
    let error = detector.inspect(&blocks[0].transactions[0]).unwrap_err();
    assert_eq!(
        error.to_string(),
        "launch liquidity is not active at the initialized price"
    );
}
