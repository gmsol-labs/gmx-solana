use std::{
    collections::{BTreeMap, HashMap},
    io,
    mem::size_of,
    time::Duration,
};

use eyre::{ensure, eyre};
use gmsol_sdk::{
    core::action::ActionState,
    decode::{value::ZeroCopyVisitor, Visitor},
    programs::{
        anchor_lang::{prelude::Pubkey, ZeroCopy},
        gmsol_store::{
            accounts::{
                Deposit, GlvDeposit, GlvShift, GlvWithdrawal, Order, Position, Shift, Store,
                TradeData, Withdrawal,
            },
            types::{ActionHeader, PositionState},
        },
    },
    solana_utils::{
        solana_account_decoder_client_types::{UiAccount, UiAccountEncoding},
        solana_client::{
            nonblocking::rpc_client::RpcClient,
            rpc_config::{RpcAccountInfoConfig, RpcProgramAccountsConfig},
            rpc_filter::{Memcmp, RpcFilterType},
            rpc_request::RpcRequest,
            rpc_response::{Response, RpcKeyedAccount},
        },
        solana_sdk::{account::Account, commitment_config::CommitmentConfig},
    },
};
use serde::Serialize;

use crate::config::Config;

const MAX_ATTEMPTS: usize = 3;
const SLOT_RETRY_DELAY: Duration = Duration::from_millis(200);
const ACTION_HEADER_FIELDS: [&str; 3] = [
    "header.action_state",
    "header.pending_change",
    "header.pending_effective_at",
];
const GLV_SHIFT_HEADER_FIELDS: [&str; 3] = [
    "shift.header.action_state",
    "shift.header.pending_change",
    "shift.header.pending_effective_at",
];

#[derive(Default, Serialize)]
struct Coverage {
    slot: Option<u64>,
    query_error: Option<String>,
    returned: Option<usize>,
    decoded: usize,
    other_store: usize,
    checked: usize,
    pending_actions: usize,
    terminal_actions: usize,
    failed_to_decode: usize,
    accounts_with_exceptions: usize,
    findings: Vec<Finding>,
    #[serde(skip)]
    addresses: Vec<Pubkey>,
}

#[derive(Serialize)]
struct DuplicateAccount {
    slot: u64,
    address: String,
    kinds: Vec<&'static str>,
}

#[derive(Serialize)]
struct Finding {
    address: String,
    field: Option<&'static str>,
    value: Option<String>,
    reason: String,
}

impl Coverage {
    fn decode_failed(&mut self, address: impl ToString, reason: impl ToString) {
        self.failed_to_decode += 1;
        self.findings.push(Finding {
            address: address.to_string(),
            field: None,
            value: None,
            reason: reason.to_string(),
        });
    }

    fn check(&mut self, address: Pubkey, fields: Fields) {
        self.checked += 1;
        if let Some((field, state)) = fields.action_state {
            match state {
                Ok(ActionState::Pending) => self.pending_actions += 1,
                Ok(_) => self.terminal_actions += 1,
                Err(raw) => self.findings.push(Finding {
                    address: address.to_string(),
                    field: Some(field),
                    value: Some(raw.to_string()),
                    reason: "unknown action state".into(),
                }),
            }
        }

        let mut exception = matches!(fields.action_state, Some((_, Err(_))));
        for (name, value) in fields.require_zero {
            if value != 0 {
                exception = true;
                self.findings.push(Finding {
                    address: address.to_string(),
                    field: Some(name),
                    value: Some(value.to_string()),
                    reason: "expected zero before upgrade".into(),
                });
            }
        }
        self.accounts_with_exceptions += usize::from(exception);
    }
}

#[derive(Default)]
struct Fields {
    action_state: Option<(&'static str, Result<ActionState, u8>)>,
    require_zero: Vec<(&'static str, i128)>,
}

fn action_fields(header: &ActionHeader, names: [&'static str; 3]) -> Fields {
    Fields {
        action_state: Some((
            names[0],
            header.action_state().map_err(|_| header.action_state),
        )),
        require_zero: vec![
            (names[1], header.pending_change.into()),
            (names[2], header.pending_effective_at.into()),
        ],
    }
}

fn position_fields(state: &PositionState, names: [&'static str; 3]) -> [(&'static str, i128); 3] {
    [
        (names[0], state.invalidated_increase_order_id.into()),
        (names[1], state.invalidated_decrease_order_id.into()),
        (names[2], state.flags.into()),
    ]
}

#[derive(Serialize)]
struct Report {
    version: &'static str,
    revision: &'static str,
    genesis_hash: Option<String>,
    genesis_error: Option<String>,
    commitment: &'static str,
    program: String,
    store: String,
    snapshot_slot: Option<u64>,
    attempt_slots: Vec<BTreeMap<&'static str, Option<u64>>>,
    coverage_complete: bool,
    passed: bool,
    coverage: BTreeMap<&'static str, Coverage>,
    duplicate_accounts: Vec<DuplicateAccount>,
    coverage_scope: &'static str,
}

pub(super) async fn execute(config: &Config, store: Pubkey) -> eyre::Result<()> {
    let rpc = config.cluster().rpc(CommitmentConfig::finalized());
    let report = scan(&rpc, *config.store_program_id(), store).await;
    {
        use io::Write;
        let mut stdout = io::stdout().lock();
        serde_json::to_writer_pretty(&mut stdout, &report)?;
        writeln!(stdout)?;
        stdout.flush()?;
    }
    ensure!(
        report.passed,
        "pre-upgrade check failed; see the JSON report"
    );
    Ok(())
}

async fn scan(rpc: &RpcClient, program: Pubkey, store: Pubkey) -> Report {
    let genesis = rpc.get_genesis_hash().await;
    let (genesis_hash, genesis_error) = match genesis {
        Ok(hash) => (Some(hash.to_string()), None),
        Err(err) => (None, Some(rpc_error(rpc, err))),
    };
    let mut attempt_slots = Vec::with_capacity(MAX_ATTEMPTS);
    let coverage = loop {
        let coverage = read_snapshot(rpc, &program, &store).await;
        let slots: BTreeMap<_, _> = coverage
            .iter()
            .map(|(&kind, row)| (kind, row.slot))
            .collect();
        let mut observed = slots.values().copied().flatten();
        let mixed_slots = observed
            .next()
            .is_some_and(|first| observed.any(|slot| slot != first));
        attempt_slots.push(slots);
        if !mixed_slots || attempt_slots.len() == MAX_ATTEMPTS {
            break coverage;
        }
        tokio::time::sleep(SLOT_RETRY_DELAY).await;
    };

    let first = coverage["Store"].slot;
    let snapshot_slot = first.filter(|&slot| coverage.values().all(|row| row.slot == Some(slot)));
    let duplicate_accounts = duplicate_accounts(&coverage);
    let coverage_complete = snapshot_slot.is_some()
        && genesis_hash.is_some()
        && duplicate_accounts.is_empty()
        && coverage
            .values()
            .all(|row| row.query_error.is_none() && row.failed_to_decode == 0);
    let passed = coverage_complete
        && coverage
            .values()
            .all(|row| row.accounts_with_exceptions == 0);
    Report {
        version: env!("CARGO_PKG_VERSION"),
        revision: env!("VERGEN_GIT_SHA"),
        genesis_hash,
        genesis_error,
        commitment: "finalized",
        program: program.to_string(),
        store: store.to_string(),
        snapshot_slot,
        attempt_slots,
        coverage_complete,
        passed,
        coverage,
        duplicate_accounts,
        coverage_scope: "Known account discriminators and extant TradeData buffers only. External archives and historical events are outside coverage.",
    }
}

fn duplicate_accounts(coverage: &BTreeMap<&'static str, Coverage>) -> Vec<DuplicateAccount> {
    let mut first_kind = HashMap::new();
    let mut duplicates = BTreeMap::new();
    for (&kind, row) in coverage {
        let Some(slot) = row.slot else { continue };
        for &address in &row.addresses {
            let key = (slot, address);
            if let Some(previous_kind) = first_kind.insert(key, kind) {
                duplicates
                    .entry(key)
                    .or_insert_with(|| vec![previous_kind])
                    .push(kind);
            }
        }
    }
    duplicates
        .into_iter()
        .map(|((slot, address), kinds)| DuplicateAccount {
            slot,
            address: address.to_string(),
            kinds,
        })
        .collect()
}

async fn read_snapshot(
    rpc: &RpcClient,
    program: &Pubkey,
    store: &Pubkey,
) -> BTreeMap<&'static str, Coverage> {
    let (
        store_result,
        order,
        deposit,
        withdrawal,
        shift,
        glv_deposit,
        glv_withdrawal,
        glv_shift,
        position,
        trade_data,
    ) = tokio::join!(
        read_store(rpc, program, *store),
        read_actions(rpc, program, store, |a: &Order| &a.header),
        read_actions(rpc, program, store, |a: &Deposit| &a.header),
        read_actions(rpc, program, store, |a: &Withdrawal| &a.header),
        read_actions(rpc, program, store, |a: &Shift| &a.header),
        read_actions(rpc, program, store, |a: &GlvDeposit| &a.header),
        read_actions(rpc, program, store, |a: &GlvWithdrawal| &a.header),
        read_program_accounts(
            rpc,
            program,
            store,
            |a: &GlvShift| &a.shift.header.store,
            |a| action_fields(&a.shift.header, GLV_SHIFT_HEADER_FIELDS)
        ),
        read_program_accounts(
            rpc,
            program,
            store,
            |p: &Position| &p.store,
            |p| Fields {
                require_zero: position_fields(
                    &p.state,
                    [
                        "state.invalidated_increase_order_id",
                        "state.invalidated_decrease_order_id",
                        "state.flags"
                    ],
                )
                .into(),
                ..Fields::default()
            }
        ),
        read_program_accounts(
            rpc,
            program,
            store,
            |t: &TradeData| &t.store,
            |t| Fields {
                require_zero: position_fields(
                    &t.before,
                    [
                        "before.invalidated_increase_order_id",
                        "before.invalidated_decrease_order_id",
                        "before.flags"
                    ],
                )
                .into_iter()
                .chain(position_fields(
                    &t.after,
                    [
                        "after.invalidated_increase_order_id",
                        "after.invalidated_decrease_order_id",
                        "after.flags"
                    ],
                ))
                .collect(),
                ..Fields::default()
            }
        ),
    );
    BTreeMap::from([
        ("Store", store_result),
        ("Order", order),
        ("Deposit", deposit),
        ("Withdrawal", withdrawal),
        ("Shift", shift),
        ("GlvDeposit", glv_deposit),
        ("GlvWithdrawal", glv_withdrawal),
        ("GlvShift", glv_shift),
        ("Position", position),
        ("TradeData", trade_data),
    ])
}

fn account_config() -> RpcAccountInfoConfig {
    RpcAccountInfoConfig {
        encoding: Some(UiAccountEncoding::Base64),
        commitment: Some(CommitmentConfig::finalized()),
        ..Default::default()
    }
}

fn rpc_error(rpc: &RpcClient, error: impl ToString) -> String {
    error.to_string().replace(&rpc.url(), "[RPC endpoint]")
}

async fn read_store(rpc: &RpcClient, program: &Pubkey, address: Pubkey) -> Coverage {
    // Keep a missing Store distinct from an RPC account whose data cannot be decoded.
    let response = rpc
        .send::<Response<Option<UiAccount>>>(
            RpcRequest::GetAccountInfo,
            serde_json::json!([address.to_string(), account_config()]),
        )
        .await;
    let mut coverage = Coverage::default();
    match response {
        Ok(response) => {
            coverage.slot = Some(response.context.slot);
            coverage.returned = Some(usize::from(response.value.is_some()));
            let decoded = response.value.map(|value| decode::<Store>(value, program));
            coverage.addresses.extend(decoded.as_ref().map(|_| address));
            match decoded {
                Some(Ok(store)) => {
                    coverage.decoded = 1;
                    coverage.check(
                        address,
                        Fields {
                            require_zero: vec![(
                                "amount.request_change_delay",
                                store.amount.request_change_delay.into(),
                            )],
                            ..Fields::default()
                        },
                    );
                }
                Some(Err(err)) => coverage.decode_failed(address, err),
                None => coverage.query_error = Some("selected Store does not exist".into()),
            }
        }
        Err(err) => coverage.query_error = Some(rpc_error(rpc, err)),
    }
    coverage
}

async fn read_actions<T: ZeroCopy>(
    rpc: &RpcClient,
    program: &Pubkey,
    store: &Pubkey,
    header: impl Fn(&T) -> &ActionHeader,
) -> Coverage {
    read_program_accounts(
        rpc,
        program,
        store,
        |action| &header(action).store,
        |action| action_fields(header(action), ACTION_HEADER_FIELDS),
    )
    .await
}

async fn read_program_accounts<T: ZeroCopy>(
    rpc: &RpcClient,
    program: &Pubkey,
    store: &Pubkey,
    account_store: impl Fn(&T) -> &Pubkey,
    fields: impl Fn(&T) -> Fields,
) -> Coverage {
    // Retain the raw keyed rows so an invalid RPC account payload cannot erase
    // the response slot, address, or coverage for the other rows in this type.
    let config = RpcProgramAccountsConfig {
        filters: Some(vec![RpcFilterType::Memcmp(Memcmp::new_base58_encoded(
            0,
            T::DISCRIMINATOR,
        ))]),
        account_config: account_config(),
        with_context: Some(true),
        sort_results: None,
    };
    let reply = rpc
        .send::<Response<Vec<RpcKeyedAccount>>>(
            RpcRequest::GetProgramAccounts,
            serde_json::json!([program.to_string(), config]),
        )
        .await;
    let mut coverage = Coverage::default();
    match reply {
        Ok(reply) => {
            coverage.slot = Some(reply.context.slot);
            let mut accounts = reply.value;
            coverage.returned = Some(accounts.len());
            accounts.sort_unstable_by(|a, b| a.pubkey.cmp(&b.pubkey));
            for RpcKeyedAccount { pubkey, account } in accounts {
                let Ok(address) = pubkey.parse::<Pubkey>() else {
                    coverage.decode_failed(pubkey, "invalid RPC account address");
                    continue;
                };
                coverage.addresses.push(address);
                match decode::<T>(account, program) {
                    Ok(value) => {
                        coverage.decoded += 1;
                        if account_store(&value) == store {
                            coverage.check(address, fields(&value));
                        } else {
                            coverage.other_store += 1;
                        }
                    }
                    Err(err) => coverage.decode_failed(address, err),
                }
            }
        }
        Err(err) => coverage.query_error = Some(rpc_error(rpc, err)),
    }
    coverage
}

fn decode<T: ZeroCopy>(account: UiAccount, program: &Pubkey) -> eyre::Result<T> {
    let account = account
        .decode::<Account>()
        .ok_or_else(|| eyre!("invalid RPC account data or owner"))?;
    ensure!(
        account.owner == *program,
        "unexpected owner {}",
        account.owner
    );
    let expected = T::DISCRIMINATOR.len() + size_of::<T>();
    ensure!(
        account.data.len() == expected,
        "expected {expected} bytes, got {}",
        account.data.len()
    );
    ensure!(
        account.data.starts_with(T::DISCRIMINATOR),
        "account discriminator mismatch"
    );
    Ok(ZeroCopyVisitor::<T>::default().visit_bytes(&account.data)?)
}
