use std::{collections::HashSet, path::PathBuf};

use serde::Deserialize;

#[derive(Deserialize)]
struct Scenario {
    name: String,
    expected: String,
    enforced_by: String,
}

#[test]
fn strict_integration_fixture_covers_required_cases() {
    let fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/scenarios/strict_cases.json");
    let scenarios: Vec<Scenario> =
        serde_json::from_slice(&std::fs::read(fixture).unwrap()).unwrap();
    let names: HashSet<_> = scenarios
        .iter()
        .map(|scenario| scenario.name.as_str())
        .collect();
    for required in [
        "normal_v4_pool",
        "no_liquidity",
        "thin_liquidity",
        "unknown_hook",
        "transfer_tax_token",
        "sell_restricted_token",
        "price_moves_before_execution",
    ] {
        assert!(
            names.contains(required),
            "missing scenario fixture {required}"
        );
    }
    assert!(
        scenarios
            .iter()
            .all(|scenario| !scenario.expected.is_empty())
    );
    assert!(
        scenarios
            .iter()
            .all(|scenario| !scenario.enforced_by.is_empty())
    );
}
