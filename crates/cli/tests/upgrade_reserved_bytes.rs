#![cfg(feature = "bin")]

#[path = "upgrade_reserved_bytes/rpc.rs"]
mod rpc;

use gmsol_sdk::{
    decode::{value::ZeroCopyVisitor, Visitor},
    programs::gmsol_store::{
        accounts::{GlvShift, Position, Store},
        events::TradeEvent,
    },
    utils::{base64::decode_base64, events::decode_anchor_event_with_options},
};
use serde_json::{json, Value};

use rpc::*;

#[test]
fn legacy_fields_are_preserved_by_current_decoders() {
    let mut store = STORE_LAYOUT.bytes(STORE);
    write_field(&mut store, DELAY - 8, &557_u64.to_le_bytes());
    let store = ZeroCopyVisitor::<Store>::default()
        .visit_bytes(&store)
        .unwrap();
    assert_eq!(store.amount.market_closed_prices_max_staleness, 557);
    assert_eq!(store.amount.request_change_delay, 0);

    let mut shift = ACTIONS[6].bytes(STORE);
    write_field(&mut shift, 8, &42_u64.to_le_bytes());
    write_field(&mut shift, PENDING_CHANGE - 32, PROGRAM.as_ref());
    let shift = ZeroCopyVisitor::<GlvShift>::default()
        .visit_bytes(&shift)
        .unwrap();
    assert_eq!(shift.shift.header.store, STORE);
    assert_eq!(shift.shift.header.id, 42);
    assert_eq!(shift.shift.header.callback_partitioned_data, PROGRAM);
    assert_eq!(shift.shift.header.pending_change, 0);
    assert_eq!(shift.shift.header.pending_effective_at, 0);

    // The frozen bytes use the pre-delay Store IDL at 4c22763a. The trade
    // fixture encodes TradeEvent in Borsh field order with separate before
    // and after states. The Position fixture keeps its zero-copy allocation.
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/legacy_reserved_bytes.json")).unwrap();
    let position = decode_base64(fixture["position"].as_str().unwrap()).unwrap();
    let position = ZeroCopyVisitor::<Position>::default()
        .visit_bytes(&position)
        .unwrap();
    assert_eq!(position.store, STORE);
    assert_eq!(position.state.trade_id, 47);
    assert_eq!(position.state.size_in_tokens, 503);
    assert_eq!(
        position.state.short_token_claimable_funding_amount_per_size,
        384
    );
    assert_eq!(position.state.invalidated_increase_order_id, 0);
    assert_eq!(position.state.invalidated_decrease_order_id, 0);
    assert_eq!(position.state.flags, 0);

    let event = decode_base64(fixture["trade_event"].as_str().unwrap()).unwrap();
    let event: TradeEvent = decode_anchor_event_with_options(&event, false).unwrap();
    assert_eq!(event.store, STORE);
    assert_eq!(event.trade_id, 49);
    assert_eq!(
        (
            event.before.trade_id,
            event.before.size_in_tokens,
            event.before.collateral_amount
        ),
        (47, 503, 107)
    );
    assert_eq!(
        (
            event.after.trade_id,
            event.after.size_in_tokens,
            event.after.collateral_amount
        ),
        (48, 632, 119)
    );
    for state in [&event.before, &event.after] {
        assert_eq!(state.invalidated_increase_order_id, 0);
        assert_eq!(state.invalidated_decrease_order_id, 0);
        assert_eq!(state.flags, 0);
    }
}

#[test]
fn checks_every_type_without_a_wallet_and_counts_terminal_actions() {
    let (success, report) = run(Scenario::Clean);
    assert!(success, "{report:#}");
    assert_eq!(report["passed"], true);
    assert_eq!(report["coverage_complete"], true);
    assert_eq!(report["snapshot_slot"], SLOT);
    assert_eq!(report["genesis_hash"], GENESIS.to_string());
    assert_eq!(report["store"], STORE.to_string());
    assert_eq!(report["program"], PROGRAM.to_string());
    assert_eq!(report["commitment"], "finalized");
    assert!(report["version"].is_string());
    assert!(report["revision"].is_string());
    assert_eq!(report["duplicate_accounts"], json!([]));
    let coverage = report["coverage"].as_object().unwrap();
    assert_eq!(coverage.len(), 10);
    for layout in program_layouts().chain([&STORE_LAYOUT]) {
        let terminal = 2 * usize::from(layout.kind == "Order");
        let foreign = usize::from(matches!(layout.kind, "Order" | "Position" | "TradeData"));
        assert_eq!(coverage[layout.kind]["slot"], SLOT);
        assert_eq!(coverage[layout.kind]["decoded"], 1 + terminal + foreign);
        assert_eq!(coverage[layout.kind]["checked"], 1 + terminal);
        assert_eq!(coverage[layout.kind]["other_store"], foreign);
        assert_eq!(coverage[layout.kind]["failed_to_decode"], 0);
    }
    assert_eq!(coverage["Order"]["pending_actions"], 1);
    assert_eq!(coverage["Order"]["terminal_actions"], 2);
}

fn assert_field_rejected(layout: &Layout, offset: usize, width: usize, value: i128, field: &str) {
    let (success, report) = run(Scenario::Fields(
        layout.kind,
        [Some((offset, width, value)), None],
    ));
    assert!(!success, "{field}: {report:#}");
    assert_eq!(report["passed"], false, "{field}");
    assert_eq!(report["coverage_complete"], true, "{field}");
    let groups = report["coverage"].as_object().unwrap();
    for (kind, coverage) in groups {
        assert_eq!(
            coverage["accounts_with_exceptions"],
            u8::from(kind == layout.kind),
            "{field}"
        );
    }
    let findings = groups[layout.kind]["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1, "{field}");
    assert_eq!(findings[0]["address"], address(layout.key), "{field}");
    assert_eq!(findings[0]["field"], field);
    assert_eq!(findings[0]["value"], value.to_string(), "{field}");
}

#[test]
fn rejects_a_single_nonzero_delay_or_action_field() {
    for delay in [1, i128::from(u64::MAX)] {
        assert_field_rejected(
            &STORE_LAYOUT,
            DELAY,
            8,
            delay,
            "amount.request_change_delay",
        );
    }
    for (layout, marker) in ACTIONS.iter().zip([1, 2, 3, 255, 1, 2, 1]) {
        let field = if layout.kind == "GlvShift" {
            "shift.header.pending_change"
        } else {
            "header.pending_change"
        };
        assert_field_rejected(layout, PENDING_CHANGE, 1, marker, field);
    }
    assert_field_rejected(
        &ACTIONS[0],
        EFFECTIVE_AT,
        8,
        1,
        "header.pending_effective_at",
    );
    assert_field_rejected(
        &ACTIONS[6],
        EFFECTIVE_AT,
        8,
        -1,
        "shift.header.pending_effective_at",
    );
    assert_field_rejected(&ACTIONS[6], ACTION_STATE, 1, 3, "shift.header.action_state");
}

#[test]
fn rejects_each_nonzero_position_field_in_live_and_buffer_states() {
    for (layout, offset, prefix) in [
        (&POSITION, POSITION_STATE, "state"),
        (&TRADE, TRADE_BEFORE, "before"),
        (&TRADE, TRADE_AFTER, "after"),
    ] {
        for (field, field_offset) in [
            (
                "invalidated_increase_order_id",
                INVALIDATED_INCREASE_ORDER_ID_OFFSET,
            ),
            (
                "invalidated_decrease_order_id",
                INVALIDATED_DECREASE_ORDER_ID_OFFSET,
            ),
        ] {
            for value in [1, i128::from(u64::MAX)] {
                assert_field_rejected(
                    layout,
                    offset + field_offset,
                    8,
                    value,
                    &format!("{prefix}.{field}"),
                );
            }
        }
        for bit in [1, 128] {
            assert_field_rejected(layout, offset + FLAGS, 1, bit, &format!("{prefix}.flags"));
        }
    }
}

#[test]
fn reports_multiple_nonzero_fields_on_one_account() {
    let (success, report) = run(Scenario::Fields(
        "GlvShift",
        [Some((PENDING_CHANGE, 1, 2)), Some((EFFECTIVE_AT, 8, -1))],
    ));
    assert!(!success);
    let shift = &report["coverage"]["GlvShift"];
    assert_eq!(shift["accounts_with_exceptions"], 1);
    let findings = shift["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 2);
    assert_eq!(findings[0]["field"], "shift.header.pending_change");
    assert_eq!(findings[0]["value"], "2");
    assert_eq!(findings[1]["field"], "shift.header.pending_effective_at");
    assert_eq!(findings[1]["value"], "-1");
}

#[test]
fn a_single_malformed_account_invalidates_an_otherwise_complete_snapshot() {
    let (success, report) = run(Scenario::MalformedOrder);
    assert!(!success);
    assert_eq!(report["passed"], false);
    assert_eq!(report["coverage_complete"], false);
    assert_eq!(report["snapshot_slot"], SLOT);
    let order = &report["coverage"]["Order"];
    assert_eq!(order["returned"], 3);
    assert_eq!(order["checked"], 2);
    assert_eq!(order["failed_to_decode"], 1);
    assert_eq!(order["findings"][0]["address"], address(29));
    let size = ACTIONS[0].size + 8;
    assert_eq!(
        order["findings"][0]["reason"],
        format!("expected {size} bytes, got {}", size + 1)
    );
}

#[test]
fn reports_malformed_rows_by_address_even_when_another_query_fails() {
    let (success, report) = run(Scenario::BrokenCoverage);
    assert!(!success);
    assert_eq!(report["coverage_complete"], false);
    let coverage = &report["coverage"];
    assert_eq!(coverage["Store"]["returned"], 0);
    assert_eq!(coverage["Withdrawal"]["returned"], 0);
    assert!(coverage["Deposit"]["slot"].is_null());
    assert!(coverage["Deposit"]["returned"].is_null());
    assert!(coverage["Deposit"]["query_error"].is_string());
    let order = &coverage["Order"];
    assert_eq!(order["returned"], 9);
    assert_eq!(order["checked"], 2);
    assert_eq!(order["failed_to_decode"], 7);
    let mut expected: Vec<_> = [2, 3, 4, 5, 6, 8].into_iter().map(address).collect();
    expected.push("invalid-key".into());
    expected.sort_unstable();
    let findings = order["findings"].as_array().unwrap();
    let addresses: Vec<_> = findings
        .iter()
        .map(|failure| failure["address"].as_str().unwrap())
        .collect();
    assert_eq!(addresses, expected);
    for (key, reason) in [
        (address(5), "account discriminator mismatch"),
        (address(8), "invalid RPC account data or owner"),
        ("invalid-key".into(), "invalid RPC account address"),
    ] {
        let finding = findings
            .iter()
            .find(|entry| entry["address"] == key)
            .unwrap();
        assert_eq!(finding["reason"], reason);
    }
}

#[test]
fn missing_store_malformed_store_and_failed_genesis_independently_prevent_success() {
    for scenario in [
        Scenario::MissingStore,
        Scenario::MalformedStore,
        Scenario::FailedGenesis,
    ] {
        let (success, report) = run(scenario);
        assert!(!success);
        assert_eq!(report["passed"], false);
        assert_eq!(report["coverage_complete"], false);
        assert_eq!(report["snapshot_slot"], SLOT);
        let store = &report["coverage"]["Store"];
        match scenario {
            Scenario::MissingStore => {
                assert_eq!(store["returned"], 0);
                assert_eq!(store["query_error"], "selected Store does not exist");
            }
            Scenario::MalformedStore => {
                assert_eq!(store["returned"], 1);
                assert_eq!(store["failed_to_decode"], 1);
                assert_eq!(store["findings"][0]["address"], STORE.to_string());
            }
            Scenario::FailedGenesis => {
                assert_eq!(store["decoded"], 1);
                assert!(report["genesis_hash"].is_null());
                assert!(report["genesis_error"]
                    .as_str()
                    .unwrap()
                    .contains("fixture query failed"));
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn an_empty_successful_query_counts_as_complete_coverage() {
    let (success, report) = run(Scenario::EmptyWithdrawal);
    assert!(success, "{report:#}");
    assert_eq!(report["passed"], true);
    assert_eq!(report["coverage_complete"], true);
    assert_eq!(report["coverage"]["Withdrawal"]["returned"], 0);
    assert_eq!(report["coverage"]["Withdrawal"]["slot"], SLOT);
    assert!(report["coverage"]["Withdrawal"]["query_error"].is_null());
}

#[test]
fn repeated_keys_invalidate_coverage_within_and_across_account_types() {
    for (scenario, key, kinds) in [
        (Scenario::DuplicateOrder, ACTIONS[0].key, ["Order", "Order"]),
        (
            Scenario::OrderAt(ACTIONS[1].key),
            ACTIONS[1].key,
            ["Deposit", "Order"],
        ),
        (
            Scenario::OrderAt(STORE_LAYOUT.key),
            STORE_LAYOUT.key,
            ["Order", "Store"],
        ),
    ] {
        let (success, report) = run(scenario);
        assert!(!success, "{report:#}");
        assert_eq!(report["passed"], false);
        assert_eq!(report["coverage_complete"], false);
        assert_eq!(report["snapshot_slot"], SLOT);
        assert_eq!(
            report["duplicate_accounts"],
            json!([{
                "slot": SLOT, "address": address(key), "kinds": kinds
            }])
        );
        assert_eq!(
            report["coverage"]["Order"]["returned"],
            if kinds[0] == kinds[1] { 2 } else { 1 }
        );
    }
}

#[test]
fn retries_all_queries_until_their_slots_agree_and_uses_the_last_snapshot() {
    for offsets in [&[1, 0][..], &[-1, 1, 0][..], &[1, -1, 1][..]] {
        let (success, report) = run(Scenario::Slots(offsets));
        let agreed = offsets.last() == Some(&0);
        assert_eq!(success, agreed);
        assert_eq!(report["coverage_complete"], agreed);
        assert_eq!(report["snapshot_slot"], json!(agreed.then_some(SLOT)));
        let attempts = report["attempt_slots"].as_array().unwrap();
        assert_eq!(attempts.len(), offsets.len());
        for (attempt, offset) in attempts.iter().zip(offsets) {
            assert_eq!(attempt["Store"], SLOT);
            assert_eq!(
                attempt["TradeData"],
                SLOT.checked_add_signed(i64::from(*offset)).unwrap()
            );
        }
        assert_eq!(
            report["coverage"]["TradeData"]["accounts_with_exceptions"],
            u8::from(!agreed)
        );
    }
}
