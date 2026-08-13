use std::{collections::HashSet, path::PathBuf};

use serde::Deserialize;

#[derive(Deserialize)]
struct Scenario {
    name: String,
    expected: String,
    enforced_by: String,
}

#[test]
fn safety_fixture_covers_required_cases() {
    let fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/scenarios/safety_cases.json");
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
        "unknown_swap_hook",
        "transfer_tax_token",
        "sell_restricted_token",
        "price_moves_before_execution",
        "direct_canonical_pool",
        "malicious_seed_price",
        "insufficient_locked_quote",
        "graduation_state_changes",
        "verified_pons_v2_graduation",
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
