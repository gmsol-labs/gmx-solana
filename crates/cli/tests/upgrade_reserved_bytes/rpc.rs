use std::{
    collections::BTreeMap,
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
    programs::anchor_lang::prelude::Pubkey, solana_utils::solana_sdk::hash::Hash,
    utils::base64::encode_base64,
};
use serde_json::{json, Value};

pub(super) const SLOT: u64 = 80;
pub(super) const STORE: Pubkey = Pubkey::new_from_array([21; 32]);
pub(super) const PROGRAM: Pubkey = Pubkey::new_from_array([22; 32]);
const OTHER_STORE: Pubkey = Pubkey::new_from_array([23; 32]);
pub(super) const GENESIS: Hash = Hash::new_from_array([55; 32]);
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(5);
const LISTENER_POLL_INTERVAL: Duration = Duration::from_millis(5);

// These offsets and sizes describe the pre-delay Store IDL.
const DISCRIMINATOR_LEN: usize = 8;
pub(super) const DELAY: usize = 4992 + 72;
pub(super) const ACTION_STATE: usize = 1;
pub(super) const PENDING_CHANGE: usize = 360;
pub(super) const EFFECTIVE_AT: usize = 368;
pub(super) const POSITION_STATE: usize = 144;
pub(super) const TRADE_BEFORE: usize = 256;
pub(super) const TRADE_AFTER: usize = 528;
pub(super) const INVALIDATED_INCREASE_ORDER_ID_OFFSET: usize = 144;
pub(super) const INVALIDATED_DECREASE_ORDER_ID_OFFSET: usize = 152;
pub(super) const FLAGS: usize = 160;

pub(super) struct Layout {
    pub kind: &'static str,
    discriminator: [u8; 8],
    pub size: usize,
    store_offset: Option<usize>,
    pub key: u8,
}

pub(super) const STORE_LAYOUT: Layout = Layout {
    kind: "Store",
    discriminator: [130, 48, 247, 244, 182, 191, 30, 26],
    size: 10224,
    store_offset: None,
    key: 21,
};
pub(super) const POSITION: Layout = Layout {
    kind: "Position",
    discriminator: [170, 188, 143, 228, 122, 64, 247, 208],
    size: 672,
    store_offset: Some(2),
    key: 37,
};
pub(super) const TRADE: Layout = Layout {
    kind: "TradeData",
    discriminator: [226, 22, 163, 52, 243, 223, 187, 74],
    size: 1232,
    store_offset: Some(48),
    key: 38,
};
pub(super) const ACTIONS: [Layout; 7] = [
    action_layout(30, "Order", [134, 173, 223, 185, 77, 86, 28, 51], 2464),
    action_layout(31, "Deposit", [148, 146, 121, 66, 207, 173, 21, 227], 2216),
    action_layout(32, "Withdrawal", [10, 45, 211, 182, 129, 235, 90, 82], 2216),
    action_layout(33, "Shift", [16, 43, 39, 90, 253, 173, 56, 13], 1048),
    action_layout(
        34,
        "GlvDeposit",
        [254, 77, 169, 195, 125, 218, 207, 221],
        2360,
    ),
    action_layout(
        35,
        "GlvWithdrawal",
        [253, 149, 26, 103, 16, 11, 232, 200],
        2280,
    ),
    action_layout(
        36,
        "GlvShift",
        [247, 113, 121, 71, 227, 143, 116, 143],
        1176,
    ),
];

const fn action_layout(key: u8, kind: &'static str, discriminator: [u8; 8], size: usize) -> Layout {
    Layout {
        kind,
        discriminator,
        size,
        store_offset: Some(16),
        key,
    }
}

pub(super) fn program_layouts() -> impl Iterator<Item = &'static Layout> {
    ACTIONS.iter().chain([&POSITION, &TRADE])
}

pub(super) fn address(key: u8) -> String {
    Pubkey::new_from_array([key; 32]).to_string()
}

pub(super) fn write_field(data: &mut [u8], offset: usize, value: &[u8]) {
    let start = DISCRIMINATOR_LEN + offset;
    data[start..start + value.len()].copy_from_slice(value);
}

impl Layout {
    pub(super) fn bytes(&self, store: Pubkey) -> Vec<u8> {
        let mut bytes = vec![0; DISCRIMINATOR_LEN + self.size];
        bytes[..DISCRIMINATOR_LEN].copy_from_slice(&self.discriminator);
        if let Some(offset) = self.store_offset {
            write_field(&mut bytes, offset, store.as_ref());
        }
        bytes
    }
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

fn keyed(key: u8, owner: Pubkey, bytes: &[u8]) -> Value {
    json!({ "pubkey": address(key), "account": ui_account(owner, bytes) })
}

#[derive(Clone, Copy)]
pub(super) enum Scenario {
    Clean,
    Fields(&'static str, [Option<(usize, usize, i128)>; 2]),
    MissingStore,
    MalformedStore,
    BrokenCoverage,
    MalformedOrder,
    FailedGenesis,
    EmptyWithdrawal,
    DuplicateOrder,
    OrderAt(u8),
    Slots(&'static [i8]),
}

impl Scenario {
    fn apply_fields(self, kind: &str, bytes: &mut [u8]) {
        if let Self::Fields(target, fields) = self {
            if target == kind {
                for (offset, width, value) in fields.into_iter().flatten() {
                    write_field(bytes, offset, &value.to_le_bytes()[..width]);
                }
            }
        }
    }
}

fn program_rows(layout: &Layout, scenario: Scenario, trade_slot: u64) -> Vec<Value> {
    let mut primary = layout.bytes(STORE);
    scenario.apply_fields(layout.kind, &mut primary);
    let mut rows = Vec::new();
    let mut key = layout.key;
    match (scenario, layout.kind) {
        (Scenario::Clean, "Order") => {
            let mut foreign = layout.bytes(OTHER_STORE);
            write_field(&mut foreign, PENDING_CHANGE, &[2]);
            rows.push(keyed(3, PROGRAM, &foreign));
            let mut terminal = primary.clone();
            write_field(&mut terminal, ACTION_STATE, &[1]);
            write_field(&mut terminal, EFFECTIVE_AT + 8, &[255]);
            rows.push(keyed(2, PROGRAM, &terminal));
            write_field(&mut terminal, ACTION_STATE, &[2]);
            rows.push(keyed(4, PROGRAM, &terminal));
        }
        (Scenario::Clean, "Position" | "TradeData") => {
            let state = if layout.kind == "Position" {
                POSITION_STATE
            } else {
                TRADE_BEFORE
            };
            let mut foreign = layout.bytes(OTHER_STORE);
            write_field(&mut foreign, state + FLAGS, &[128]);
            rows.push(keyed(layout.key + 50, PROGRAM, &foreign));
            if layout.kind == "Position" {
                write_field(&mut primary, POSITION_STATE + 32, &1_u128.to_le_bytes());
                write_field(&mut primary, POSITION_STATE + FLAGS + 1, &[255]);
            }
        }
        (Scenario::MalformedOrder, "Order") => {
            let mut oversized = primary.clone();
            oversized.push(0);
            rows.extend([keyed(29, PROGRAM, &oversized), keyed(28, PROGRAM, &primary)]);
        }
        (Scenario::BrokenCoverage, "Order") => {
            let mut oversized = primary.clone();
            oversized.push(0);
            let mut wrong_discriminator = primary.clone();
            wrong_discriminator[0] ^= 1;
            let mut malformed_rpc_data = keyed(8, PROGRAM, &primary);
            malformed_rpc_data["account"]["data"][0] = json!("*");
            let mut invalid_key = keyed(9, PROGRAM, &primary);
            invalid_key["pubkey"] = json!("invalid-key");
            rows.extend([
                keyed(5, PROGRAM, &wrong_discriminator),
                keyed(4, OTHER_STORE, &primary),
                keyed(3, PROGRAM, &oversized),
                keyed(2, PROGRAM, &primary[..primary.len() - 1]),
                keyed(6, PROGRAM, &primary[..DISCRIMINATOR_LEN]),
                keyed(7, PROGRAM, &primary),
                malformed_rpc_data,
                invalid_key,
            ]);
        }
        (Scenario::BrokenCoverage | Scenario::EmptyWithdrawal, "Withdrawal") => return rows,
        (Scenario::DuplicateOrder, "Order") => rows.push(keyed(key, PROGRAM, &primary)),
        (Scenario::OrderAt(address), "Order") => key = address,
        (Scenario::Slots(_), "TradeData") if trade_slot != SLOT => {
            write_field(&mut primary, TRADE_BEFORE + FLAGS, &[1]);
        }
        _ => {}
    }
    rows.push(keyed(key, PROGRAM, &primary));
    rows
}

fn response(
    request: &Value,
    scenario: Scenario,
    reads: &mut BTreeMap<&'static str, usize>,
) -> Value {
    let params = &request["params"];
    let result = match request["method"].as_str().unwrap() {
        "getGenesisHash" => {
            *reads.entry("Genesis").or_default() += 1;
            if matches!(scenario, Scenario::FailedGenesis) {
                return query_error(request);
            }
            json!(GENESIS.to_string())
        }
        "getAccountInfo" => {
            *reads.entry("Store").or_default() += 1;
            assert_eq!(params[0], STORE.to_string());
            assert_eq!(params[1]["commitment"], "finalized");
            assert_eq!(params[1]["encoding"], "base64");
            let mut store = STORE_LAYOUT.bytes(STORE);
            scenario.apply_fields("Store", &mut store);
            let value = match scenario {
                Scenario::MissingStore | Scenario::BrokenCoverage => Value::Null,
                Scenario::MalformedStore => ui_account(PROGRAM, &store[1..]),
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
            let layout = program_layouts()
                .find(|layout| bs58::encode(layout.discriminator).into_string() == bytes)
                .unwrap();
            let reads = reads.entry(layout.kind).or_default();
            *reads += 1;
            if matches!(scenario, Scenario::BrokenCoverage) && layout.kind == "Deposit" {
                return query_error(request);
            }
            let slot = match scenario {
                Scenario::Slots(offsets) if layout.kind == "TradeData" => SLOT
                    .checked_add_signed(i64::from(offsets[*reads - 1]))
                    .unwrap(),
                _ => SLOT,
            };
            json!({ "context": { "slot": slot }, "value": program_rows(layout, scenario, slot) })
        }
        method => panic!("unexpected RPC method {method}"),
    };
    json!({ "jsonrpc": "2.0", "id": request["id"], "result": result })
}

fn query_error(request: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "error": { "code": -32000, "message": "fixture query failed" }
    })
}

fn handle(mut stream: TcpStream, scenario: Scenario, reads: &mut BTreeMap<&'static str, usize>) {
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(REQUEST_READ_TIMEOUT)).unwrap();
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
    let data = response(&request, scenario, reads).to_string();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
        data.len()
    ).unwrap();
}

pub(super) fn run(scenario: Scenario) -> (bool, Value) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_server = stop.clone();
    let server = thread::spawn(move || {
        let mut reads = BTreeMap::new();
        while !stop_server.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => handle(stream, scenario, &mut reads),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(LISTENER_POLL_INTERVAL);
                }
                Err(err) => panic!("{err}"),
            }
        }
        reads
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
    let reads = server.join().unwrap();
    let output = output.unwrap();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "invalid JSON report: {err}; stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    let attempts = report["attempt_slots"].as_array().unwrap().len();
    assert_eq!(reads["Genesis"], 1);
    for layout in program_layouts().chain([&STORE_LAYOUT]) {
        assert_eq!(reads[layout.kind], attempts, "{}", layout.kind);
    }
    (output.status.success(), report)
}
