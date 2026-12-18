use std::collections::BTreeMap;

use crate::{builders::evm_proxy::EvmProxyProgram, pda::EvmAddressBytes, serde::StringPubkey};
use gmsol_evm_proxy_intent::{
    referral_code_string, u64_word, Cancel, Domain, Intent, RequestGtBuyback, SetReferralCode,
    Withdraw, DOMAIN_NAME, DOMAIN_TYPE, DOMAIN_VERSION,
};
use gmsol_programs::gmsol_store::accounts::ReferralCodeV2;
use serde::{Deserialize, Serialize};
use solana_sdk::pubkey::Pubkey;
use tsify_next::Tsify;
use wasm_bindgen::prelude::*;

const EVM_ADDRESS_LEN: usize = std::mem::size_of::<EvmAddressBytes>();
const EVM_ADDRESS_HEX_LEN: usize = EVM_ADDRESS_LEN * 2;

/// An EVM proxy program PDA and its canonical bump.
#[derive(Serialize, Deserialize, Tsify)]
#[tsify(into_wasm_abi)]
pub struct ProxyAddress {
    /// Base58 derived account address.
    pub address: String,
    /// Canonical bump used to derive the account.
    pub bump: u8,
}

/// Arguments for deriving a proxy account address.
#[derive(Serialize, Deserialize, Tsify)]
#[tsify(from_wasm_abi)]
pub struct FindProxyAddressArgs {
    /// Exactly 20 address bytes in hex, optionally prefixed by 0x or 0X.
    pub evm_address: String,
    /// Proxy program deployment; defaults to the declared program ID.
    #[serde(default)]
    pub program_id: Option<StringPubkey>,
}

fn parse_evm_address(input: &str) -> crate::Result<EvmAddressBytes> {
    let hex_address = input
        .strip_prefix("0x")
        .or_else(|| input.strip_prefix("0X"))
        .unwrap_or(input);
    if hex_address.len() != EVM_ADDRESS_HEX_LEN
        || !hex_address.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(crate::Error::custom(
            "expected a 20-byte EVM address in hex",
        ));
    }
    let mut address = EvmAddressBytes::default();
    hex::decode_to_slice(hex_address, &mut address).map_err(crate::Error::custom)?;
    Ok(address)
}

/// Derive a proxy PDA from raw EVM address bytes encoded in hex.
///
/// # Note
/// A proxy only accepts intents signed with an ECDSA signature by its EVM
/// address, so only EOAs can use a proxy, including EIP-7702 accounts, which
/// can still sign with their EOA key. Note that a contract wallet cannot sign
/// intents, so its proxy should not be funded, since tokens sent to it cannot
/// be withdrawn.
#[wasm_bindgen]
pub fn find_proxy_address(args: FindProxyAddressArgs) -> crate::Result<ProxyAddress> {
    let address_bytes = parse_evm_address(&args.evm_address)?;
    let program_id = args
        .program_id
        .map(Into::into)
        .unwrap_or(gmsol_programs::gmsol_evm_proxy::ID);
    let (address, bump) = crate::pda::find_proxy_address(&address_bytes, &program_id);
    Ok(ProxyAddress {
        address: address.to_string(),
        bump,
    })
}

/// Arguments for deriving the singleton Config PDA.
#[derive(Debug, Serialize, Deserialize, Tsify)]
#[tsify(into_wasm_abi, from_wasm_abi)]
pub struct FindProxyConfigAddressArgs {
    /// Deployment program ID; omitted for the declared deployment.
    #[serde(default)]
    pub program_id: Option<StringPubkey>,
}

/// Derive the selected deployment's singleton Config PDA.
#[wasm_bindgen]
pub fn find_proxy_config_address(args: FindProxyConfigAddressArgs) -> crate::Result<ProxyAddress> {
    let program_id = args
        .program_id
        .map(|id| id.0)
        .unwrap_or(gmsol_programs::gmsol_evm_proxy::ID);
    let (address, bump) = crate::pda::find_proxy_config_address(&program_id);
    Ok(ProxyAddress {
        address: address.to_string(),
        bump,
    })
}

pub(super) fn parse_hex<const N: usize>(input: &str, name: &str) -> crate::Result<[u8; N]> {
    let value = input
        .strip_prefix("0x")
        .or_else(|| input.strip_prefix("0X"))
        .unwrap_or(input);
    let mut bytes = [0; N];
    hex::decode_to_slice(value, &mut bytes)
        .map_err(|error| crate::Error::custom(format!("{name}: {error}")))?;
    Ok(bytes)
}

/// Name and `(name, type)` members of an EIP-712 type such as [`DOMAIN_TYPE`].
fn type_members(encoded: &str) -> Option<(&str, impl Iterator<Item = (&str, &str)>)> {
    let (name, members) = encoded.strip_suffix(')')?.split_once('(')?;
    let members = members.split(',').filter_map(|member| {
        let (ty, name) = member.split_once(' ')?;
        Some((name, ty))
    });
    Some((name, members))
}

fn hex_string(bytes: impl AsRef<[u8]>) -> String {
    format!("0x{}", hex::encode(bytes))
}

/// Signed fields shared by all intents and the proxy deployment.
#[derive(Serialize, Deserialize, Tsify)]
#[tsify(from_wasm_abi, large_number_types_as_bigints)]
pub struct EvmProxyIntentArgs {
    /// EVM owner address, 20 bytes in hex.
    evm_address: String,
    /// EVM chain the intent is signed for.
    pub(super) chain_id: u64,
    /// Proxy nonce consumed by the intent.
    nonce: u64,
    /// Latest Unix timestamp at which the intent executes.
    deadline: u64,
    /// Proxy deployment; defaults to the declared program ID.
    #[serde(default)]
    program: Option<EvmProxyProgram>,
}

impl EvmProxyIntentArgs {
    pub(super) fn program(&self) -> EvmProxyProgram {
        self.program.clone().unwrap_or_default()
    }

    fn proxy_account(&self, program: &EvmProxyProgram) -> crate::Result<Pubkey> {
        let evm_address = parse_evm_address(&self.evm_address)?;
        Ok(crate::pda::find_proxy_address(&evm_address, &program.id).0)
    }

    pub(super) fn cancel(&self, program: &EvmProxyProgram) -> crate::Result<Cancel> {
        Ok(Cancel {
            proxy_account: self.proxy_account(program)?,
            nonce: self.nonce,
            deadline: self.deadline,
        })
    }
}

/// Signed Withdraw fields and the proxy deployment.
#[derive(Serialize, Deserialize, Tsify)]
#[tsify(from_wasm_abi, large_number_types_as_bigints)]
pub struct EvmProxyWithdrawArgs {
    /// Fields shared by all intents.
    #[serde(flatten)]
    pub(super) common: EvmProxyIntentArgs,
    /// Mint of the withdrawn token.
    mint: StringPubkey,
    /// Amount withdrawn, in the token's smallest unit.
    amount: u64,
    /// Decimals of the mint.
    decimals: u8,
    /// Owner of the token account that receives the tokens.
    recipient: StringPubkey,
}

impl EvmProxyWithdrawArgs {
    pub(super) fn withdraw(&self, program: &EvmProxyProgram) -> crate::Result<Withdraw> {
        Ok(Withdraw {
            proxy_account: self.common.proxy_account(program)?,
            mint: self.mint.0,
            amount: self.amount,
            decimals: self.decimals,
            recipient: self.recipient.0,
            nonce: self.common.nonce,
            deadline: self.common.deadline,
        })
    }
}

/// Signed SetReferralCode fields and the proxy deployment.
#[derive(Serialize, Deserialize, Tsify)]
#[tsify(from_wasm_abi, large_number_types_as_bigints)]
pub struct EvmProxySetReferralCodeArgs {
    /// Fields shared by all intents.
    #[serde(flatten)]
    pub(super) common: EvmProxyIntentArgs,
    /// Referral code to register, as a base58 string.
    code: String,
}

impl EvmProxySetReferralCodeArgs {
    pub(super) fn set_referral_code(
        &self,
        program: &EvmProxyProgram,
    ) -> crate::Result<SetReferralCode> {
        Ok(SetReferralCode {
            proxy_account: self.common.proxy_account(program)?,
            code: ReferralCodeV2::decode(&self.code)?,
            nonce: self.common.nonce,
            deadline: self.common.deadline,
        })
    }
}

/// Signed RequestGtBuyback fields and the proxy deployment.
#[derive(Serialize, Deserialize, Tsify)]
#[tsify(from_wasm_abi, large_number_types_as_bigints)]
pub struct EvmProxyRequestGtBuybackArgs {
    /// Fields shared by all intents.
    #[serde(flatten)]
    pub(super) common: EvmProxyIntentArgs,
    /// GT amount requested, in GT's smallest unit.
    amount: u64,
    /// Store's GT decimals, signed with the amount.
    decimals: u8,
    /// Season the buyback belongs to, kept as given.
    season_id: String,
}

impl EvmProxyRequestGtBuybackArgs {
    pub(super) fn request_gt_buyback(
        &self,
        program: &EvmProxyProgram,
    ) -> crate::Result<RequestGtBuyback> {
        Ok(RequestGtBuyback {
            proxy_account: self.common.proxy_account(program)?,
            amount: self.amount,
            decimals: self.decimals,
            season_id: self.season_id.clone(),
            nonce: self.common.nonce,
            deadline: self.common.deadline,
        })
    }
}

/// Arguments for the Cancel typed data.
#[derive(Serialize, Deserialize, Tsify)]
#[tsify(from_wasm_abi)]
pub struct BuildEvmProxyCancelTypedDataArgs {
    /// Signed Cancel fields.
    #[serde(flatten)]
    intent: EvmProxyIntentArgs,
    /// Store bound to the deployment.
    store: StringPubkey,
    /// Genesis hash of the Solana cluster, 32 bytes in hex.
    genesis_hash: String,
}

/// EIP-712 typed data for an EVM proxy intent, in the shape viem
/// `signTypedData` and `hashTypedData` take.
#[derive(Serialize, Tsify)]
#[tsify(into_wasm_abi, hashmap_as_object, large_number_types_as_bigints)]
#[serde(rename_all = "camelCase")]
pub struct EvmProxyTypedData {
    domain: EvmProxyTypedDataDomain,
    types: BTreeMap<&'static str, Vec<TypedDataField>>,
    primary_type: &'static str,
    message: BTreeMap<&'static str, TypedDataValue>,
}

/// EIP-712 domain of the typed data.
#[derive(Serialize, Tsify)]
#[tsify(large_number_types_as_bigints)]
#[serde(rename_all = "camelCase")]
pub struct EvmProxyTypedDataDomain {
    name: &'static str,
    version: &'static str,
    chain_id: u64,
    salt: String,
}

/// One member of an EIP-712 type.
#[derive(Serialize, Tsify)]
pub struct TypedDataField {
    name: &'static str,
    #[serde(rename = "type")]
    ty: &'static str,
}

/// One EIP-712 message value.
#[derive(Serialize, Tsify)]
#[tsify(large_number_types_as_bigints)]
#[serde(untagged)]
pub enum TypedDataValue {
    /// `uint64`.
    Uint64(u64),
    /// `uint8`.
    Uint8(u8),
    /// `string`.
    String(String),
}

impl EvmProxyTypedData {
    /// `values` follow the member order of `I::TYPE`.
    fn new<I: Intent>(
        program: &Pubkey,
        store: &Pubkey,
        genesis_hash: [u8; 32],
        chain_id: u64,
        values: Vec<TypedDataValue>,
    ) -> crate::Result<Self> {
        let invalid_type = || crate::Error::custom("invalid EIP-712 type");
        let (domain_type, domain_members) = type_members(DOMAIN_TYPE).ok_or_else(invalid_type)?;
        let (primary_type, members) = type_members(I::TYPE).ok_or_else(invalid_type)?;
        let members = members.collect::<Vec<_>>();
        if values.len() != members.len() {
            return Err(crate::Error::custom(format!(
                "{primary_type} has {} members but {} values",
                members.len(),
                values.len()
            )));
        }
        let fields = |members: &[(&'static str, &'static str)]| {
            members
                .iter()
                .map(|&(name, ty)| TypedDataField { name, ty })
                .collect()
        };
        let domain = Domain {
            program: *program,
            store: *store,
            genesis_hash,
            chain_id: u64_word(chain_id),
        };
        Ok(Self {
            domain: EvmProxyTypedDataDomain {
                name: DOMAIN_NAME,
                version: DOMAIN_VERSION,
                chain_id,
                salt: hex_string(domain.salt()),
            },
            types: BTreeMap::from([
                (domain_type, fields(&domain_members.collect::<Vec<_>>())),
                (primary_type, fields(&members)),
            ]),
            primary_type,
            message: members.iter().map(|&(name, _)| name).zip(values).collect(),
        })
    }
}

/// Build the EIP-712 typed data of a Cancel for the EVM owner to sign.
#[wasm_bindgen]
pub fn build_evm_proxy_cancel_typed_data(
    args: BuildEvmProxyCancelTypedDataArgs,
) -> crate::Result<EvmProxyTypedData> {
    let program = args.intent.program();
    let intent = args.intent.cancel(&program)?;
    EvmProxyTypedData::new::<Cancel>(
        &program.id,
        &args.store,
        parse_hex(&args.genesis_hash, "genesis_hash")?,
        args.intent.chain_id,
        vec![
            TypedDataValue::String(intent.proxy_account.to_string()),
            TypedDataValue::Uint64(intent.nonce),
            TypedDataValue::Uint64(intent.deadline),
        ],
    )
}

/// Arguments for the Withdraw typed data.
#[derive(Serialize, Deserialize, Tsify)]
#[tsify(from_wasm_abi)]
pub struct BuildEvmProxyWithdrawTypedDataArgs {
    /// Signed Withdraw fields.
    #[serde(flatten)]
    intent: EvmProxyWithdrawArgs,
    /// Store bound to the deployment.
    store: StringPubkey,
    /// Genesis hash of the Solana cluster, 32 bytes in hex.
    genesis_hash: String,
}

/// Build the EIP-712 typed data of a Withdraw for the EVM owner to sign.
#[wasm_bindgen]
pub fn build_evm_proxy_withdraw_typed_data(
    args: BuildEvmProxyWithdrawTypedDataArgs,
) -> crate::Result<EvmProxyTypedData> {
    let program = args.intent.common.program();
    let intent = args.intent.withdraw(&program)?;
    EvmProxyTypedData::new::<Withdraw>(
        &program.id,
        &args.store,
        parse_hex(&args.genesis_hash, "genesis_hash")?,
        args.intent.common.chain_id,
        vec![
            TypedDataValue::String(intent.proxy_account.to_string()),
            TypedDataValue::String(intent.mint.to_string()),
            TypedDataValue::Uint64(intent.amount),
            TypedDataValue::Uint8(intent.decimals),
            TypedDataValue::String(intent.recipient.to_string()),
            TypedDataValue::Uint64(intent.nonce),
            TypedDataValue::Uint64(intent.deadline),
        ],
    )
}

/// Arguments for the SetReferralCode typed data.
#[derive(Serialize, Deserialize, Tsify)]
#[tsify(from_wasm_abi)]
pub struct BuildEvmProxySetReferralCodeTypedDataArgs {
    /// Signed SetReferralCode fields.
    #[serde(flatten)]
    intent: EvmProxySetReferralCodeArgs,
    /// Store bound to the deployment.
    store: StringPubkey,
    /// Genesis hash of the Solana cluster, 32 bytes in hex.
    genesis_hash: String,
}

/// Build the EIP-712 typed data of a SetReferralCode for the EVM owner to sign.
#[wasm_bindgen]
pub fn build_evm_proxy_set_referral_code_typed_data(
    args: BuildEvmProxySetReferralCodeTypedDataArgs,
) -> crate::Result<EvmProxyTypedData> {
    let program = args.intent.common.program();
    let intent = args.intent.set_referral_code(&program)?;
    EvmProxyTypedData::new::<SetReferralCode>(
        &program.id,
        &args.store,
        parse_hex(&args.genesis_hash, "genesis_hash")?,
        args.intent.common.chain_id,
        vec![
            TypedDataValue::String(intent.proxy_account.to_string()),
            TypedDataValue::String(referral_code_string(&intent.code)),
            TypedDataValue::Uint64(intent.nonce),
            TypedDataValue::Uint64(intent.deadline),
        ],
    )
}

/// Arguments for the RequestGtBuyback typed data.
#[derive(Serialize, Deserialize, Tsify)]
#[tsify(from_wasm_abi)]
pub struct BuildEvmProxyRequestGtBuybackTypedDataArgs {
    /// Signed RequestGtBuyback fields.
    #[serde(flatten)]
    intent: EvmProxyRequestGtBuybackArgs,
    /// Store bound to the deployment.
    store: StringPubkey,
    /// Genesis hash of the Solana cluster, 32 bytes in hex.
    genesis_hash: String,
}

/// Build the EIP-712 typed data of a RequestGtBuyback for the EVM owner to sign.
#[wasm_bindgen]
pub fn build_evm_proxy_request_gt_buyback_typed_data(
    args: BuildEvmProxyRequestGtBuybackTypedDataArgs,
) -> crate::Result<EvmProxyTypedData> {
    let program = args.intent.common.program();
    let intent = args.intent.request_gt_buyback(&program)?;
    EvmProxyTypedData::new::<RequestGtBuyback>(
        &program.id,
        &args.store,
        parse_hex(&args.genesis_hash, "genesis_hash")?,
        args.intent.common.chain_id,
        vec![
            TypedDataValue::String(intent.proxy_account.to_string()),
            TypedDataValue::Uint64(intent.amount),
            TypedDataValue::Uint8(intent.decimals),
            TypedDataValue::String(intent.season_id),
            TypedDataValue::Uint64(intent.nonce),
            TypedDataValue::Uint64(intent.deadline),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_members_split_the_type_string() {
        let (name, members) = type_members(DOMAIN_TYPE).unwrap();
        assert_eq!(name, "EIP712Domain");
        assert_eq!(
            members.collect::<Vec<_>>(),
            [
                ("name", "string"),
                ("version", "string"),
                ("chainId", "uint256"),
                ("salt", "bytes32"),
            ]
        );
    }

    #[test]
    fn config_address_uses_selected_deployment() {
        let default =
            find_proxy_config_address(FindProxyConfigAddressArgs { program_id: None }).unwrap();
        let expected = crate::pda::find_proxy_config_address(&gmsol_programs::gmsol_evm_proxy::ID);
        assert_eq!(
            (default.address, default.bump),
            (expected.0.to_string(), expected.1)
        );
        let program = Pubkey::new_unique();
        let selected = find_proxy_config_address(FindProxyConfigAddressArgs {
            program_id: Some(program.into()),
        })
        .unwrap();
        let expected = crate::pda::find_proxy_config_address(&program);
        assert_eq!(
            (selected.address, selected.bump),
            (expected.0.to_string(), expected.1)
        );
    }

    use solana_sdk::pubkey::Pubkey;

    #[test]
    fn proxy_address_hex_variants_match_rust_derivation() {
        let input = "0x0123456789abcdef0123456789abcdef01234567";
        let bytes = parse_evm_address(input).unwrap();
        let expected = crate::pda::find_proxy_address(&bytes, &gmsol_programs::gmsol_evm_proxy::ID);
        let result = find_proxy_address(FindProxyAddressArgs {
            evm_address: input.into(),
            program_id: None,
        })
        .unwrap();
        assert_eq!(result.address, expected.0.to_string());
        assert_eq!(result.bump, expected.1);
        for variant in [
            "0123456789ABCDEF0123456789ABCDEF01234567",
            "0X0123456789ABCDEF0123456789ABCDEF01234567",
        ] {
            assert_eq!(
                find_proxy_address(FindProxyAddressArgs {
                    evm_address: variant.into(),
                    program_id: None,
                })
                .unwrap()
                .address,
                result.address
            );
        }
        let alternate_program = Pubkey::new_unique();
        let alternate = find_proxy_address(FindProxyAddressArgs {
            evm_address: input.into(),
            program_id: Some(alternate_program.into()),
        })
        .unwrap();
        let alternate_expected = crate::pda::find_proxy_address(&bytes, &alternate_program);
        assert_eq!(alternate.address, alternate_expected.0.to_string());
        assert_eq!(alternate.bump, alternate_expected.1);
        assert_ne!(alternate.address, result.address);
    }

    #[test]
    fn proxy_address_rejects_malformed_hex() {
        for invalid in [
            "",
            "0x1234",
            "0xgg23456789abcdef0123456789abcdef01234567",
            " 0x0123456789abcdef0123456789abcdef01234567",
            "0x0123456789abcdef0123456789abcdef01234567 ",
            "0x0x0123456789abcdef0123456789abcdef01234567",
        ] {
            assert!(
                find_proxy_address(FindProxyAddressArgs {
                    evm_address: invalid.into(),
                    program_id: None,
                })
                .is_err(),
                "accepted {invalid:?}"
            );
        }
    }

    #[test]
    fn withdraw_args_reject_decimals_above_u8() {
        let args = |decimals: u16| {
            serde_json::from_value::<EvmProxyWithdrawArgs>(serde_json::json!({
                "evm_address": "0x0123456789abcdef0123456789abcdef01234567",
                "chain_id": 1,
                "nonce": 1,
                "deadline": 1,
                "mint": Pubkey::new_unique().to_string(),
                "amount": 1,
                "decimals": decimals,
                "recipient": Pubkey::new_unique().to_string(),
            }))
        };
        assert!(args(u16::from(u8::MAX)).is_ok());
        assert!(args(u16::from(u8::MAX) + 1).is_err());
    }

    #[test]
    fn set_referral_code_args_normalize_aliases() {
        const CANONICAL_CODE: &str = "2PXDkR2wf";
        let args = |code: &str| {
            serde_json::from_value::<EvmProxySetReferralCodeArgs>(serde_json::json!({
                "evm_address": "0x0123456789abcdef0123456789abcdef01234567",
                "chain_id": 1,
                "nonce": 1,
                "deadline": 1,
                "code": code,
            }))
            .unwrap()
            .set_referral_code(&EvmProxyProgram::default())
        };
        let canonical = args(CANONICAL_CODE).unwrap();
        assert_eq!(args(&format!("1{CANONICAL_CODE}")).unwrap(), canonical);
        assert_eq!(args(&format!("11{CANONICAL_CODE}")).unwrap(), canonical);
    }

    #[test]
    fn set_referral_code_args_reject_bad_codes() {
        const NOT_BASE58: &str = "0OIl";
        const TOO_LONG: &str = "zzzzzzzzzzzzzzzz";
        for code in [NOT_BASE58, TOO_LONG] {
            let args = serde_json::from_value::<EvmProxySetReferralCodeArgs>(serde_json::json!({
                "evm_address": "0x0123456789abcdef0123456789abcdef01234567",
                "chain_id": 1,
                "nonce": 1,
                "deadline": 1,
                "code": code,
            }))
            .unwrap();
            assert!(
                args.set_referral_code(&EvmProxyProgram::default()).is_err(),
                "accepted {code:?}"
            );
        }
    }

    #[test]
    fn request_gt_buyback_args_keep_the_season_id_as_given() {
        for season_id in ["season-3-\u{e9}", ""] {
            let intent =
                serde_json::from_value::<EvmProxyRequestGtBuybackArgs>(serde_json::json!({
                    "evm_address": "0x0123456789abcdef0123456789abcdef01234567",
                    "chain_id": 1,
                    "nonce": 1,
                    "deadline": 1,
                    "amount": 1,
                    "decimals": 7,
                    "season_id": season_id,
                }))
                .unwrap()
                .request_gt_buyback(&EvmProxyProgram::default())
                .unwrap();
            assert_eq!(intent.season_id, season_id);
        }
    }

    #[test]
    fn request_gt_buyback_args_require_decimals() {
        let args = serde_json::from_value::<EvmProxyRequestGtBuybackArgs>(serde_json::json!({
            "evm_address": "0x0123456789abcdef0123456789abcdef01234567",
            "chain_id": 1,
            "nonce": 1,
            "deadline": 1,
            "amount": 1,
            "season_id": "",
        }));
        assert!(args.is_err());
    }
}
