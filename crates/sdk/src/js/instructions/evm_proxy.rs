use super::{TransactionGroup, TransactionGroupOptions};
use crate::{
    builders::{
        evm_proxy::{Cancel, SetReferralCode, Withdraw},
        StoreProgram,
    },
    js::evm_proxy::{
        parse_hex, EvmProxyIntentArgs, EvmProxySetReferralCodeArgs, EvmProxyWithdrawArgs,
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
}
