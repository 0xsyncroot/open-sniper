use std::str::FromStr;

use alloy_primitives::{Address, B256, U256};
use open_sniper::{
    decoder::DecodedTx,
    mint::{OPENSEA_FEE_RECIPIENT, detect_public_drop_update},
};
use serde::Deserialize;

#[derive(Deserialize)]
struct Fixture {
    transaction_hash: String,
    to: String,
    input: String,
}

#[test]
fn replays_real_robinhood_multiconfigure_activation() {
    let fixture: Fixture = serde_json::from_str(include_str!(
        "../fixtures/mint/robinhood_multiconfigure_activation.json"
    ))
    .unwrap();
    let collection = Address::from_str(&fixture.to).unwrap();
    let transaction = DecodedTx {
        tx_type: 0,
        hash: B256::from_str(&fixture.transaction_hash).unwrap(),
        to: Some(collection),
        nonce: 30,
        gas_limit: 447_649,
        value: U256::ZERO,
        data: hex::decode(fixture.input.trim_start_matches("0x")).unwrap(),
        raw: Vec::new(),
    };
    let detected = detect_public_drop_update(&transaction, collection, None, &[])
        .unwrap()
        .unwrap();
    assert_eq!(detected.drop.mint_price, U256::from(25_000_000_000_000_u64));
    assert_eq!(detected.drop.start_time, 1_786_671_462);
    assert_eq!(detected.drop.end_time, 1_786_757_862);
    assert_eq!(detected.drop.max_total_mintable_by_wallet, 10);
    assert!(detected.drop.restrict_fee_recipients);
    assert_eq!(detected.fee_recipient, OPENSEA_FEE_RECIPIENT);
}
