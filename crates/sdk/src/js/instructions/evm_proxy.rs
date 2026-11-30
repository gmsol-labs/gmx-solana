use super::{TransactionGroup, TransactionGroupOptions};
use crate::{
    builders::{
        evm_proxy::{Cancel, RequestGtBuyback, RequestGtBuybackHint, SetReferralCode, Withdraw},
        StoreProgram,
    },
    js::evm_proxy::{
        parse_hex, EvmProxyIntentArgs, EvmProxyRequestGtBuybackArgs, EvmProxySetReferralCodeArgs,
        EvmProxyWithdrawArgs,
    },
    serde::StringPubkey,
};
use gmsol_evm_proxy_intent::u64_word;
use gmsol_solana_utils::IntoAtomicGroup;
use serde::{Deserialize, Serialize};
use tsify_next::Tsify;
use wasm_bindgen::prelude::*;

/// EVM signatures encode recovery IDs 0 and 1 as `v` 27 and 28.
const EVM_RECOVERY_ID_OFFSET: u8 = 27;

/// Split a 65-byte `r || s || v` hex signature into `r || s` and the recovery ID.
fn split_evm_signature(hex: &str) -> crate::Result<([u8; 64], u8)> {
    let [signature @ .., v] = parse_hex::<65>(hex, "signature")?;
    Ok((
        signature,
        v.checked_sub(EVM_RECOVERY_ID_OFFSET).unwrap_or(v),
    ))
}

/// Arguments for a signed Cancel transaction.
#[derive(Serialize, Deserialize, Tsify)]
#[tsify(from_wasm_abi)]
pub struct BuildEvmProxyCancelTransactionArgs {
    /// Signed Cancel fields.
    #[serde(flatten)]
    intent: EvmProxyIntentArgs,
    /// 65-byte `r || s || v` signature in hex, as viem `signTypedData` returns it.
    signature: String,
    /// Transaction fee payer and submitter.
    payer: StringPubkey,
    recent_blockhash: String,
    #[serde(default)]
    compute_unit_price_micro_lamports: Option<u64>,
    #[serde(default)]
    compute_unit_min_priority_lamports: Option<u64>,
    #[serde(default)]
    transaction_group: TransactionGroupOptions,
}

/// Build transactions for a signed Cancel.
#[wasm_bindgen]
pub fn build_evm_proxy_cancel_transaction(
    args: BuildEvmProxyCancelTransactionArgs,
) -> crate::Result<TransactionGroup> {
    let program = args.intent.program();
    let intent = args.intent.cancel(&program)?;
    let (signature, recovery_id) = split_evm_signature(&args.signature)?;
    let cancel = Cancel::builder()
        .program(program)
        .payer(args.payer)
        .chain_id(u64_word(args.intent.chain_id))
        .intent(intent)
        .signature(signature)
        .recovery_id(recovery_id)
        .build()
        .into_atomic_group(&())?;
    let mut group = args.transaction_group.build();
    TransactionGroup::new(
        group.add(cancel)?.optimize(false),
        &args.recent_blockhash,
        args.compute_unit_price_micro_lamports,
        args.compute_unit_min_priority_lamports,
    )
}

/// Arguments for a signed Withdraw transaction.
#[derive(Serialize, Deserialize, Tsify)]
#[tsify(from_wasm_abi)]
pub struct BuildEvmProxyWithdrawTransactionArgs {
    /// Signed Withdraw fields.
    #[serde(flatten)]
    intent: EvmProxyWithdrawArgs,
    /// 65-byte `r || s || v` signature in hex, as viem `signTypedData` returns it.
    signature: String,
    /// Transaction fee payer and submitter.
    payer: StringPubkey,
    recent_blockhash: String,
    #[serde(default)]
    compute_unit_price_micro_lamports: Option<u64>,
    #[serde(default)]
    compute_unit_min_priority_lamports: Option<u64>,
    #[serde(default)]
    transaction_group: TransactionGroupOptions,
}

/// Build transactions for a signed Withdraw.
#[wasm_bindgen]
pub fn build_evm_proxy_withdraw_transaction(
    args: BuildEvmProxyWithdrawTransactionArgs,
) -> crate::Result<TransactionGroup> {
    let program = args.intent.common.program();
    let intent = args.intent.withdraw(&program)?;
    let (signature, recovery_id) = split_evm_signature(&args.signature)?;
    let withdraw = Withdraw::builder()
        .program(program)
        .payer(args.payer)
        .chain_id(u64_word(args.intent.common.chain_id))
        .intent(intent)
        .signature(signature)
        .recovery_id(recovery_id)
        .build()
        .into_atomic_group(&())?;
    let mut group = args.transaction_group.build();
    TransactionGroup::new(
        group.add(withdraw)?.optimize(false),
        &args.recent_blockhash,
        args.compute_unit_price_micro_lamports,
        args.compute_unit_min_priority_lamports,
    )
}

/// Arguments for a signed SetReferralCode transaction.
#[derive(Serialize, Deserialize, Tsify)]
#[tsify(from_wasm_abi)]
pub struct BuildEvmProxySetReferralCodeTransactionArgs {
    /// Signed SetReferralCode fields.
    #[serde(flatten)]
    intent: EvmProxySetReferralCodeArgs,
    /// Store program and Store the code is registered in; defaults to the declared deployment.
    #[serde(default)]
    store_program: Option<StoreProgram>,
    /// 65-byte `r || s || v` signature in hex, as viem `signTypedData` returns it.
    signature: String,
    /// Transaction fee payer and submitter.
    payer: StringPubkey,
    recent_blockhash: String,
    #[serde(default)]
    compute_unit_price_micro_lamports: Option<u64>,
    #[serde(default)]
    compute_unit_min_priority_lamports: Option<u64>,
    #[serde(default)]
    transaction_group: TransactionGroupOptions,
}

/// Build transactions for a signed SetReferralCode.
#[wasm_bindgen]
pub fn build_evm_proxy_set_referral_code_transaction(
    args: BuildEvmProxySetReferralCodeTransactionArgs,
) -> crate::Result<TransactionGroup> {
    let program = args.intent.common.program();
    let intent = args.intent.set_referral_code(&program)?;
    let (signature, recovery_id) = split_evm_signature(&args.signature)?;
    let set_referral_code = SetReferralCode::builder()
        .program(program)
        .store_program(args.store_program.unwrap_or_default())
        .payer(args.payer)
        .chain_id(u64_word(args.intent.common.chain_id))
        .intent(intent)
        .signature(signature)
        .recovery_id(recovery_id)
        .build()
        .into_atomic_group(&())?;
    let mut group = args.transaction_group.build();
    TransactionGroup::new(
        group.add(set_referral_code)?.optimize(false),
        &args.recent_blockhash,
        args.compute_unit_price_micro_lamports,
        args.compute_unit_min_priority_lamports,
    )
}

/// Arguments for a Verifier-signed RequestGtBuyback transaction.
#[derive(Serialize, Deserialize, Tsify)]
#[tsify(from_wasm_abi)]
pub struct BuildEvmProxyRequestGtBuybackTransactionArgs {
    /// Signed RequestGtBuyback fields.
    #[serde(flatten)]
    intent: EvmProxyRequestGtBuybackArgs,
    /// Store program and Store the GT is spent in; defaults to the declared deployment.
    #[serde(default)]
    store_program: Option<StoreProgram>,
    /// 65-byte `r || s || v` signature in hex, as viem `signTypedData` returns it.
    signature: String,
    /// Transaction fee payer and rent payer of a GtExchange the request creates.
    payer: StringPubkey,
    /// GT Verifier recorded in Config.
    gt_verifier: StringPubkey,
    /// SR Verifier recorded in Config.
    sr_verifier: StringPubkey,
    /// The Vault, the GT owner Config records.
    vault: StringPubkey,
    /// SR sequence the SR Verifier attests to.
    #[tsify(type = "bigint")]
    sr_sequence: u64,
    /// Slot the quota was computed at.
    #[tsify(type = "bigint")]
    quota_reference_slot: u64,
    /// Store's GT exchange time window, in seconds.
    gt_time_window: u32,
    /// Time that picks the current window, by the clock the caller trusts.
    #[tsify(type = "bigint")]
    unix_timestamp: i64,
    /// Prepend Store's `prepare_gt_exchange_vault` for the window.
    #[serde(default)]
    prepare_exchange_vault: bool,
    recent_blockhash: String,
    #[serde(default)]
    compute_unit_price_micro_lamports: Option<u64>,
    #[serde(default)]
    compute_unit_min_priority_lamports: Option<u64>,
    #[serde(default)]
    transaction_group: TransactionGroupOptions,
}

/// Index of the GT exchange time window `unix_timestamp` falls in, as Store computes it.
fn exchange_window_index(unix_timestamp: i64, gt_time_window: u32) -> crate::Result<i64> {
    if gt_time_window == 0 {
        return Err(crate::Error::custom("gt_time_window must not be zero"));
    }
    Ok(gmsol_utils::gt::get_time_window_index(
        unix_timestamp,
        gt_time_window.into(),
    ))
}

/// Build transactions for a Verifier-signed RequestGtBuyback.
#[wasm_bindgen]
pub fn build_evm_proxy_request_gt_buyback_transaction(
    args: BuildEvmProxyRequestGtBuybackTransactionArgs,
) -> crate::Result<TransactionGroup> {
    let program = args.intent.common.program();
    let intent = args.intent.request_gt_buyback(&program)?;
    let (signature, recovery_id) = split_evm_signature(&args.signature)?;
    let hint = RequestGtBuybackHint::builder()
        .gt_verifier(args.gt_verifier)
        .sr_verifier(args.sr_verifier)
        .vault(args.vault)
        .time_window_index(exchange_window_index(
            args.unix_timestamp,
            args.gt_time_window,
        )?)
        .time_window(args.gt_time_window)
        .build();
    let request_gt_buyback = RequestGtBuyback::builder()
        .program(program)
        .store_program(args.store_program.unwrap_or_default())
        .payer(args.payer)
        .chain_id(u64_word(args.intent.common.chain_id))
        .intent(intent)
        .signature(signature)
        .recovery_id(recovery_id)
        .sr_sequence(args.sr_sequence)
        .quota_reference_slot(args.quota_reference_slot)
        .prepare_exchange_vault(args.prepare_exchange_vault)
        .build()
        .into_atomic_group(&hint)?;
    let mut group = args.transaction_group.build();
    TransactionGroup::new(
        group.add(request_gt_buyback)?.optimize(false),
        &args.recent_blockhash,
        args.compute_unit_price_micro_lamports,
        args.compute_unit_min_priority_lamports,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_evm_signature_normalizes_v() {
        const RS: [u8; 64] = [0x13; 64];
        let signature = |v: u8| format!("0x{}{v:02x}", hex::encode(RS));
        for (v, recovery_id) in [(27, 0), (0, 0), (28, 1), (1, 1)] {
            assert_eq!(
                split_evm_signature(&signature(v)).unwrap(),
                (RS, recovery_id)
            );
        }
    }

    #[test]
    fn exchange_window_index_follows_store_and_rejects_zero() {
        const WINDOW: u32 = 604_800;
        const INDEX: i64 = 2_900;
        let window = i64::from(WINDOW);
        for (timestamp, index) in [
            (INDEX * window, INDEX),
            ((INDEX + 1) * window - 1, INDEX),
            ((INDEX + 1) * window, INDEX + 1),
        ] {
            assert_eq!(exchange_window_index(timestamp, WINDOW).unwrap(), index);
        }
        assert!(exchange_window_index(INDEX * window, 0).is_err());
    }
}
