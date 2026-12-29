#![cfg(feature = "bin")]

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

use gmsol_sdk::{
    decode::{value::ZeroCopyVisitor, Visitor},
    programs::{
        anchor_lang::prelude::Pubkey,
        gmsol_store::{
            accounts::{GlvShift, Position, Store, TradeData},
            events::TradeEvent,
        },
    },
    solana_utils::solana_sdk::hash::Hash,
    utils::{base64::encode_base64, events::decode_anchor_event_with_options},
};
use serde_json::{json, Value};

const SLOT: u64 = 80;
const STORE: Pubkey = Pubkey::new_from_array([21; 32]);
const PROGRAM: Pubkey = Pubkey::new_from_array([22; 32]);
const OTHER_STORE: Pubkey = Pubkey::new_from_array([23; 32]);

// Layouts from the last IDL before the Store delay, including the old reserves.
const DISCRIMINATOR_LEN: usize = 8;
const DELAY: usize = 4992 + 72;
const ACTION_STATE: usize = 1;
const PENDING_CHANGE: usize = 360;
const EFFECTIVE_AT: usize = 368;
const POSITION_STATE: usize = 144;
const TRADE_BEFORE: usize = 256;
const TRADE_AFTER: usize = 528;
const INCREASE_CUTOFF: usize = 144;
const DECREASE_CUTOFF: usize = 152;
const FLAGS: usize = 160;

struct Layout {
    kind: &'static str,
    discriminator: [u8; 8],
    size: usize,
    store_offset: usize,
}

const STORE_LAYOUT: Layout = Layout {
    kind: "Store",
    discriminator: [130, 48, 247, 244, 182, 191, 30, 26],
    size: 10224,
    store_offset: 0,
};
const POSITION: Layout = Layout {
    kind: "Position",
    discriminator: [170, 188, 143, 228, 122, 64, 247, 208],
    size: 672,
    store_offset: 2,
};
const TRADE: Layout = Layout {
    kind: "TradeData",
    discriminator: [226, 22, 163, 52, 243, 223, 187, 74],
    size: 1232,
    store_offset: 48,
};
const ACTIONS: [Layout; 7] = [
    action_layout("Order", [134, 173, 223, 185, 77, 86, 28, 51], 2464),
    action_layout("Deposit", [148, 146, 121, 66, 207, 173, 21, 227], 2216),
    action_layout("Withdrawal", [10, 45, 211, 182, 129, 235, 90, 82], 2216),
    action_layout("Shift", [16, 43, 39, 90, 253, 173, 56, 13], 1048),
    action_layout("GlvDeposit", [254, 77, 169, 195, 125, 218, 207, 221], 2360),
    action_layout("GlvWithdrawal", [253, 149, 26, 103, 16, 11, 232, 200], 2280),
    action_layout("GlvShift", [247, 113, 121, 71, 227, 143, 116, 143], 1176),
];

const fn action_layout(kind: &'static str, discriminator: [u8; 8], size: usize) -> Layout {
    Layout {
        kind,
        discriminator,
        size,
        store_offset: 16,
    }
}

fn write_field(data: &mut [u8], offset: usize, value: &[u8]) {
    let start = DISCRIMINATOR_LEN + offset;
    data[start..start + value.len()].copy_from_slice(value);
}

impl Layout {
    fn bytes(&self, store: Pubkey) -> Vec<u8> {
        let mut bytes = vec![0; DISCRIMINATOR_LEN + self.size];
        bytes[..DISCRIMINATOR_LEN].copy_from_slice(&self.discriminator);
        if self.kind != "Store" {
            write_field(&mut bytes, self.store_offset, store.as_ref());
        }
        bytes
    }
}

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

    let mut position = POSITION.bytes(STORE);
    write_field(&mut position, POSITION_STATE + 128, &384_u128.to_le_bytes());
    let position = ZeroCopyVisitor::<Position>::default()
        .visit_bytes(&position)
        .unwrap();
    assert_eq!(position.store, STORE);
    assert_eq!(
        position.state.short_token_claimable_funding_amount_per_size,
        384
    );
    assert_eq!(position.state.invalidated_increase_order_id, 0);
    assert_eq!(position.state.invalidated_decrease_order_id, 0);
    assert_eq!(position.state.flags, 0);

    let mut trade = TRADE.bytes(STORE);
    write_field(&mut trade, TRADE_BEFORE, &40_u64.to_le_bytes());
    write_field(&mut trade, TRADE_AFTER, &41_u64.to_le_bytes());
    let account = ZeroCopyVisitor::<TradeData>::default()
        .visit_bytes(&trade)
        .unwrap();
    trade[..DISCRIMINATOR_LEN].copy_from_slice(&[189, 219, 127, 211, 78, 230, 97, 238]);
    let event: TradeEvent = decode_anchor_event_with_options(&trade, false).unwrap();
    assert_eq!(account.before.trade_id, 40);
    assert_eq!(account.after.trade_id, 41);
    assert_eq!(event.before.trade_id, account.before.trade_id);
    assert_eq!(event.after.trade_id, account.after.trade_id);
    assert_eq!(event.before.flags, 0);
    assert_eq!(event.after.flags, 0);
}

fn ui_account(owner: Pubkey, bytes: &[u8]) -> Value {
    json!({
        "lamports": 1,
        "owner": owner.to_string(),
        "data": [encode_base64(bytes), "base64"],
        "executable": false,
        "rentEpoch": 0,
        "space": bytes.len()
    })
}

fn keyed(address: u8, owner: Pubkey, bytes: &[u8]) -> Value {
    json!({
        "pubkey": Pubkey::new_from_array([address; 32]).to_string(),
        "account": ui_account(owner, bytes)
    })
}

#[derive(Clone, Copy)]
enum Scenario {
    Clean,
    Nonzero(u64),
    BrokenCoverage,
    MixedSlots,
}

fn program_rows(layout: &Layout, scenario: Scenario) -> Vec<Value> {
    let mut primary = layout.bytes(STORE);
    let mut rows = Vec::new();
    match (scenario, layout.kind) {
        (Scenario::Clean, "Order") => {
            let mut reused = layout.bytes(OTHER_STORE);
            write_field(&mut reused, PENDING_CHANGE, &[2]);
            rows.push(keyed(3, PROGRAM, &reused));
            let mut terminal = primary.clone();
            write_field(&mut terminal, ACTION_STATE, &[1]);
            write_field(&mut terminal, EFFECTIVE_AT + 8, &[255]);
            rows.push(keyed(2, PROGRAM, &terminal));
        }
        (Scenario::Nonzero(_), "Position") => {
            write_field(
                &mut primary,
                POSITION_STATE + INCREASE_CUTOFF,
                &1_u64.to_le_bytes(),
            );
            write_field(
                &mut primary,
                POSITION_STATE + DECREASE_CUTOFF,
                &u64::MAX.to_le_bytes(),
            );
            write_field(&mut primary, POSITION_STATE + FLAGS, &[128]);
        }
        (Scenario::Nonzero(_), "TradeData") => {
            write_field(&mut primary, TRADE_BEFORE + FLAGS, &[1]);
            write_field(
                &mut primary,
                TRADE_AFTER + INCREASE_CUTOFF,
                &u64::MAX.to_le_bytes(),
            );
        }
        (Scenario::Nonzero(_), kind) => {
            let index = ACTIONS
                .iter()
                .position(|action| action.kind == kind)
                .unwrap();
            let marker = [1, 2, 3, 255, 0, 0, 0][index];
            write_field(&mut primary, PENDING_CHANGE, &[marker]);
            if marker == 0 {
                let timestamp: i64 = if kind == "GlvDeposit" { 1 } else { -1 };
                write_field(&mut primary, EFFECTIVE_AT, &timestamp.to_le_bytes());
            }
            if kind == "GlvWithdrawal" {
                write_field(&mut primary, ACTION_STATE, &[2]);
            }
            if kind == "GlvShift" {
                write_field(&mut primary, ACTION_STATE, &[255]);
            }
        }
        (Scenario::BrokenCoverage, "Order") => {
            let mut oversized = primary.clone();
            oversized.push(0);
            let mut wrong_discriminator = primary.clone();
            wrong_discriminator[0] ^= 1;
            let mut malformed_rpc_data = keyed(8, PROGRAM, &primary);
            malformed_rpc_data["account"]["data"][0] = json!("*");
            rows.extend([
                keyed(5, PROGRAM, &wrong_discriminator),
                keyed(4, OTHER_STORE, &primary),
                keyed(3, PROGRAM, &oversized),
                keyed(2, PROGRAM, &primary[..primary.len() - 1]),
                keyed(6, PROGRAM, &primary[..DISCRIMINATOR_LEN]),
                keyed(7, PROGRAM, &primary),
                malformed_rpc_data,
            ]);
        }
        (Scenario::BrokenCoverage, "Withdrawal") => return rows,
        _ => {}
    }
    rows.push(keyed(1, PROGRAM, &primary));
    rows
}

fn response(request: &Value, scenario: Scenario) -> Value {
    let params = &request["params"];
    let result = match request["method"].as_str().unwrap() {
        "getGenesisHash" => json!(Hash::new_from_array([55; 32]).to_string()),
        "getAccountInfo" => {
            assert_eq!(params[0], STORE.to_string());
            assert_eq!(params[1]["commitment"], "finalized");
            assert_eq!(params[1]["encoding"], "base64");
            let mut store = STORE_LAYOUT.bytes(STORE);
            if let Scenario::Nonzero(delay) = scenario {
                write_field(&mut store, DELAY, &delay.to_le_bytes());
            }
            let value = match scenario {
                Scenario::BrokenCoverage => Value::Null,
                _ => ui_account(PROGRAM, &store),
            };
            json!({ "context": { "slot": SLOT }, "value": value })
        }
        "getProgramAccounts" => {
            assert_eq!(params[0], PROGRAM.to_string());
            let config = &params[1];
            assert_eq!(config["commitment"], "finalized");
            assert_eq!(config["encoding"], "base64");
            assert_eq!(config["withContext"], true);
            let filters = config["filters"].as_array().unwrap();
            assert_eq!(filters.len(), 1);
            assert_eq!(filters[0]["memcmp"]["offset"], 0);
            let bytes = filters[0]["memcmp"]["bytes"].as_str().unwrap();
            let layout = ACTIONS
                .iter()
                .chain([&POSITION, &TRADE])
                .find(|layout| bs58::encode(layout.discriminator).into_string() == bytes)
                .unwrap();
            if matches!(scenario, Scenario::BrokenCoverage) && layout.kind == "Deposit" {
                return json!({
                    "jsonrpc": "2.0",
                    "id": request["id"],
                    "error": { "code": -32000, "message": "fixture query failed" }
                });
            }
            let slot = SLOT
                + u64::from(matches!(scenario, Scenario::MixedSlots) && layout.kind == "TradeData");
            json!({ "context": { "slot": slot }, "value": program_rows(layout, scenario) })
        }
        method => panic!("unexpected RPC method {method}"),
    };
    json!({ "jsonrpc": "2.0", "id": request["id"], "result": result })
}

fn handle(mut stream: TcpStream, scenario: Scenario) {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(&mut stream);
    let mut len = None;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            len = Some(value.trim().parse().unwrap());
        }
    }
    let mut request = vec![0; len.unwrap()];
    reader.read_exact(&mut request).unwrap();
    let request = serde_json::from_slice(&request).unwrap();
    let data = response(&request, scenario).to_string();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
        data.len()
    ).unwrap();
}

fn run(scenario: Scenario) -> (bool, Value) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_server = stop.clone();
    let server = thread::spawn(move || {
        while !stop_server.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => handle(stream, scenario),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(err) => panic!("{err}"),
            }
        }
    });
    let output = Command::new(env!("CARGO_BIN_EXE_gmsol"))
        .args([
            "--config",
            "missing-upgrade-fixture.toml",
            "--url",
            &url,
            "--wallet",
            "missing-upgrade-fixture-wallet.json",
            "--store",
            &STORE.to_string(),
            "--store-program",
            &PROGRAM.to_string(),
            "inspect",
            "upgrade-reserved-bytes",
        ])
        .output();
    stop.store(true, Ordering::Relaxed);
    server.join().unwrap();
    let output = output.unwrap();
    let report = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "invalid JSON report: {err}; stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output.status.success(), report)
}

#[test]
fn checks_every_type_without_a_wallet_and_counts_terminal_actions() {
    let (success, report) = run(Scenario::Clean);
    assert!(success, "{report:#}");
    assert_eq!(report["passed"], true);
    assert_eq!(report["snapshot_slot"], SLOT);
    assert_eq!(
        report["genesis_hash"],
        Hash::new_from_array([55; 32]).to_string()
    );
    assert_eq!(report["store"], STORE.to_string());
    assert_eq!(report["program"], PROGRAM.to_string());
    let coverage = report["coverage"].as_object().unwrap();
    assert_eq!(coverage.len(), 10);
    for layout in ACTIONS.iter().chain([&STORE_LAYOUT, &POSITION, &TRADE]) {
        let order = layout.kind == "Order";
        assert_eq!(coverage[layout.kind]["decoded"], if order { 3 } else { 1 });
        assert_eq!(coverage[layout.kind]["checked"], if order { 2 } else { 1 });
        assert_eq!(coverage[layout.kind]["failed_to_decode"], 0);
    }
    assert_eq!(coverage["Order"]["other_store"], 1);
    assert_eq!(coverage["Order"]["pending_actions"], 1);
    assert_eq!(coverage["Order"]["terminal_actions"], 1);
}

#[test]
fn rejects_nonzero_fields_in_every_layout_even_for_unknown_bits() {
    for delay in [1, u64::MAX] {
        let (success, report) = run(Scenario::Nonzero(delay));
        assert!(!success);
        assert_eq!(report["coverage_complete"], true);
        let coverage = &report["coverage"];
        assert_eq!(coverage["Store"]["findings"][0]["value"], delay.to_string());
        for layout in &ACTIONS {
            assert_eq!(
                coverage[layout.kind]["accounts_with_exceptions"], 1,
                "{}",
                layout.kind
            );
        }
        assert_eq!(coverage["GlvDeposit"]["findings"][0]["value"], "1");
        assert_eq!(coverage["GlvWithdrawal"]["terminal_actions"], 1);
        assert_eq!(
            coverage["GlvShift"]["findings"][0]["field"],
            "header.action_state"
        );
        assert_eq!(coverage["GlvShift"]["findings"][1]["value"], "-1");
        assert_eq!(
            coverage["Position"]["findings"][0]["field"],
            "state.invalidated_increase_order_id"
        );
        assert_eq!(
            coverage["Position"]["findings"][1]["value"],
            u64::MAX.to_string()
        );
        assert_eq!(coverage["Position"]["findings"][2]["value"], "128");
        assert_eq!(
            coverage["TradeData"]["findings"][0]["field"],
            "before.flags"
        );
        assert_eq!(
            coverage["TradeData"]["findings"][1]["field"],
            "after.invalidated_increase_order_id"
        );
    }
}

#[test]
fn distinguishes_missing_empty_failed_and_malformed_queries() {
    let (success, report) = run(Scenario::BrokenCoverage);
    assert!(!success);
    assert_eq!(report["coverage_complete"], false);
    let coverage = &report["coverage"];
    assert_eq!(coverage["Store"]["returned"], 0);
    assert!(coverage["Store"]["query_error"].is_string());
    assert_eq!(coverage["Withdrawal"]["returned"], 0);
    assert!(coverage["Withdrawal"]["query_error"].is_null());
    assert!(coverage["Deposit"]["returned"].is_null());
    assert!(coverage["Deposit"]["query_error"].is_string());
    assert_eq!(coverage["Order"]["returned"], 8);
    assert_eq!(coverage["Order"]["checked"], 2);
    assert_eq!(coverage["Order"]["failed_to_decode"], 6);
    let mut expected: Vec<_> = [2, 3, 4, 5, 6, 8]
        .map(|key| Pubkey::new_from_array([key; 32]).to_string())
        .into();
    expected.sort_unstable();
    let failures: Vec<_> = coverage["Order"]["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|failure| failure["address"].as_str().unwrap())
        .collect();
    assert_eq!(failures, expected);
}

#[test]
fn reports_each_slot_and_fails_when_whole_snapshot_retries_disagree() {
    let (success, report) = run(Scenario::MixedSlots);
    assert!(!success);
    assert_eq!(report["coverage_complete"], false);
    assert!(report["snapshot_slot"].is_null());
    let attempts = report["attempt_slots"].as_array().unwrap();
    assert_eq!(attempts.len(), 3);
    for attempt in attempts {
        assert_eq!(attempt["Store"], SLOT);
        assert_eq!(attempt["TradeData"], SLOT + 1);
    }
}
