//! Intent encoding compared with alloy's EIP-712 implementation.

use std::str::FromStr;

use alloy_primitives::{keccak256, U256};
use alloy_sol_types::{Eip712Domain, SolStruct};
use anchor_lang::{prelude::Pubkey, solana_program::keccak};
use gmsol_evm_proxy_intent::{
    digest, referral_code_string, u64_word, Cancel, Domain, Intent, RequestGtBuyback,
    SetReferralCode, Withdraw, DOMAIN_TYPE, REFERRAL_CODE_LEN,
};
use serde_json::Value;

mod reference {
    alloy_sol_types::sol! {
        struct Cancel {
            string proxyAccount;
            uint64 nonce;
            uint64 deadline;
        }

        struct Withdraw {
            string proxyAccount;
            string mint;
            uint64 amount;
            uint8 decimals;
            string recipient;
            uint64 nonce;
            uint64 deadline;
        }

        struct SetReferralCode {
            string proxyAccount;
            string code;
            uint64 nonce;
            uint64 deadline;
        }

        struct RequestGtBuyback {
            string proxyAccount;
            uint64 amount;
            uint8 decimals;
            string seasonId;
            uint64 nonce;
            uint64 deadline;
        }
    }
}

const RANDOM_CASES: usize = 16;
const LEADING_ZERO_CODE: [u8; REFERRAL_CODE_LEN] = [0, 0, 1, 2, 3, 4, 5, 6];

fn reference_domain(domain: &Domain) -> Eip712Domain {
    let salt = keccak256(
        [
            domain.program.as_ref(),
            domain.store.as_ref(),
            &domain.genesis_hash,
        ]
        .concat(),
    );
    Eip712Domain::new(
        Some("GMX Solana EVM Proxy".into()),
        Some("1".into()),
        Some(U256::from_be_bytes(domain.chain_id)),
        None,
        Some(salt),
    )
}

fn reference_cancel(cancel: &Cancel) -> reference::Cancel {
    reference::Cancel {
        proxyAccount: cancel.proxy_account.to_string(),
        nonce: cancel.nonce,
        deadline: cancel.deadline,
    }
}

fn reference_withdraw(withdraw: &Withdraw) -> reference::Withdraw {
    reference::Withdraw {
        proxyAccount: withdraw.proxy_account.to_string(),
        mint: withdraw.mint.to_string(),
        amount: withdraw.amount,
        decimals: withdraw.decimals,
        recipient: withdraw.recipient.to_string(),
        nonce: withdraw.nonce,
        deadline: withdraw.deadline,
    }
}

fn reference_set_referral_code(intent: &SetReferralCode) -> reference::SetReferralCode {
    reference::SetReferralCode {
        proxyAccount: intent.proxy_account.to_string(),
        code: referral_code_string(&intent.code),
        nonce: intent.nonce,
        deadline: intent.deadline,
    }
}

fn reference_request_gt_buyback(intent: &RequestGtBuyback) -> reference::RequestGtBuyback {
    reference::RequestGtBuyback {
        proxyAccount: intent.proxy_account.to_string(),
        amount: intent.amount,
        decimals: intent.decimals,
        seasonId: intent.season_id.clone(),
        nonce: intent.nonce,
        deadline: intent.deadline,
    }
}

type Case = (Domain, Cancel, Withdraw, SetReferralCode, RequestGtBuyback);

fn case(bytes: impl Fn(&str) -> [u8; 32], number: impl Fn(&str) -> u64, season_id: String) -> Case {
    let domain = Domain {
        program: Pubkey::new_from_array(bytes("program")),
        store: Pubkey::new_from_array(bytes("store")),
        genesis_hash: bytes("genesis_hash"),
        chain_id: bytes("chain_id"),
    };
    let cancel = Cancel {
        proxy_account: Pubkey::new_from_array(bytes("proxy_account")),
        nonce: number("nonce"),
        deadline: number("deadline"),
    };
    let withdraw = Withdraw {
        proxy_account: cancel.proxy_account,
        mint: Pubkey::new_from_array(bytes("mint")),
        amount: number("amount"),
        decimals: bytes("decimals")[0],
        recipient: Pubkey::new_from_array(bytes("recipient")),
        nonce: cancel.nonce,
        deadline: cancel.deadline,
    };
    let set_referral_code = SetReferralCode {
        proxy_account: cancel.proxy_account,
        code: bytes("code")[..REFERRAL_CODE_LEN].try_into().unwrap(),
        nonce: cancel.nonce,
        deadline: cancel.deadline,
    };
    let request_gt_buyback = RequestGtBuyback {
        proxy_account: cancel.proxy_account,
        amount: number("amount"),
        decimals: bytes("decimals")[0],
        season_id,
        nonce: cancel.nonce,
        deadline: cancel.deadline,
    };
    (
        domain,
        cancel,
        withdraw,
        set_referral_code,
        request_gt_buyback,
    )
}

fn cases() -> Vec<Case> {
    let boundaries = [
        (0, 0, String::new()),
        (u8::MAX, u64::MAX, "é".repeat(u8::MAX as usize)),
    ]
    .map(|(byte, number, season_id)| case(|_| [byte; 32], |_| number, season_id));
    let random = (0..RANDOM_CASES).map(|index| {
        let bytes = move |field: &str| keccak::hash(format!("{field}/{index}").as_bytes()).0;
        case(
            bytes,
            move |field| u64::from_be_bytes(bytes(field)[..8].try_into().unwrap()),
            hex::encode(bytes("season_id")),
        )
    });
    let leading_zero = {
        let mut case = case(|_| [1; 32], |_| 1, String::new());
        case.3.code = LEADING_ZERO_CODE;
        case
    };
    boundaries
        .into_iter()
        .chain([leading_zero])
        .chain(random)
        .collect()
}

#[test]
fn type_strings_match_alloy() {
    let (domain, ..) = case(|_| [0; 32], |_| 0, String::new());
    assert_eq!(DOMAIN_TYPE, reference_domain(&domain).encode_type());
    assert_eq!(Cancel::TYPE, reference::Cancel::eip712_encode_type());
    assert_eq!(Withdraw::TYPE, reference::Withdraw::eip712_encode_type());
    assert_eq!(
        SetReferralCode::TYPE,
        reference::SetReferralCode::eip712_encode_type()
    );
    assert_eq!(
        RequestGtBuyback::TYPE,
        reference::RequestGtBuyback::eip712_encode_type()
    );
}

#[test]
fn cancel_encoding_matches_alloy() {
    for (domain, cancel, ..) in cases() {
        let reference_domain = reference_domain(&domain);
        let reference_cancel = reference_cancel(&cancel);
        assert_eq!(domain.separator(), reference_domain.separator().0);
        assert_eq!(
            cancel.struct_hash(),
            reference_cancel.eip712_hash_struct().0
        );
        assert_eq!(
            digest(&domain, &cancel),
            reference_cancel.eip712_signing_hash(&reference_domain).0
        );
    }
}

#[test]
fn withdraw_encoding_matches_alloy() {
    for (domain, _, withdraw, ..) in cases() {
        let reference_withdraw = reference_withdraw(&withdraw);
        assert_eq!(
            withdraw.struct_hash(),
            reference_withdraw.eip712_hash_struct().0
        );
        assert_eq!(
            digest(&domain, &withdraw),
            reference_withdraw
                .eip712_signing_hash(&reference_domain(&domain))
                .0
        );
    }
}

#[test]
fn set_referral_code_encoding_matches_alloy() {
    for (domain, _, _, set_referral_code, _) in cases() {
        let reference_set_referral_code = reference_set_referral_code(&set_referral_code);
        assert_eq!(
            set_referral_code.struct_hash(),
            reference_set_referral_code.eip712_hash_struct().0
        );
        assert_eq!(
            digest(&domain, &set_referral_code),
            reference_set_referral_code
                .eip712_signing_hash(&reference_domain(&domain))
                .0
        );
    }
}

#[test]
fn request_gt_buyback_encoding_matches_alloy() {
    for (domain, .., request_gt_buyback) in cases() {
        let reference_request_gt_buyback = reference_request_gt_buyback(&request_gt_buyback);
        assert_eq!(
            request_gt_buyback.struct_hash(),
            reference_request_gt_buyback.eip712_hash_struct().0
        );
        assert_eq!(
            digest(&domain, &request_gt_buyback),
            reference_request_gt_buyback
                .eip712_signing_hash(&reference_domain(&domain))
                .0
        );
    }
}

#[test]
fn referral_code_string_trims_leading_ones() {
    assert_eq!(referral_code_string(&[0; REFERRAL_CODE_LEN]), "");
    assert_eq!(
        referral_code_string(&LEADING_ZERO_CODE),
        bs58::encode(&LEADING_ZERO_CODE[2..]).into_string()
    );
}

#[test]
fn shared_cancel_vector_matches_the_crate_and_alloy() {
    let vector: Value = serde_json::from_str(include_str!("../fixtures/cancel.json")).unwrap();
    let pubkey = |key: &str| Pubkey::from_str(vector[key].as_str().unwrap()).unwrap();
    let number = |key: &str| vector[key].as_str().unwrap().parse::<u64>().unwrap();
    let bytes = |key: &str| -> [u8; 32] {
        hex::decode(vector[key].as_str().unwrap().strip_prefix("0x").unwrap())
            .unwrap()
            .try_into()
            .unwrap()
    };
    let domain = Domain {
        program: pubkey("program"),
        store: pubkey("store"),
        genesis_hash: bytes("genesisHash"),
        chain_id: u64_word(number("chainId")),
    };
    let cancel = Cancel {
        proxy_account: pubkey("proxyAccount"),
        nonce: number("nonce"),
        deadline: number("deadline"),
    };
    let expected = bytes("digest");
    assert_eq!(digest(&domain, &cancel), expected);
    assert_eq!(
        reference_cancel(&cancel)
            .eip712_signing_hash(&reference_domain(&domain))
            .0,
        expected
    );
}

#[test]
fn shared_withdraw_vector_matches_the_crate_and_alloy() {
    let vector: Value = serde_json::from_str(include_str!("../fixtures/withdraw.json")).unwrap();
    let pubkey = |key: &str| Pubkey::from_str(vector[key].as_str().unwrap()).unwrap();
    let number = |key: &str| vector[key].as_str().unwrap().parse::<u64>().unwrap();
    let bytes = |key: &str| -> [u8; 32] {
        hex::decode(vector[key].as_str().unwrap().strip_prefix("0x").unwrap())
            .unwrap()
            .try_into()
            .unwrap()
    };
    let domain = Domain {
        program: pubkey("program"),
        store: pubkey("store"),
        genesis_hash: bytes("genesisHash"),
        chain_id: u64_word(number("chainId")),
    };
    let withdraw = Withdraw {
        proxy_account: pubkey("proxyAccount"),
        mint: pubkey("mint"),
        amount: number("amount"),
        decimals: u8::try_from(vector["decimals"].as_u64().unwrap()).unwrap(),
        recipient: pubkey("recipient"),
        nonce: number("nonce"),
        deadline: number("deadline"),
    };
    let expected = bytes("digest");
    assert_eq!(digest(&domain, &withdraw), expected);
    assert_eq!(
        reference_withdraw(&withdraw)
            .eip712_signing_hash(&reference_domain(&domain))
            .0,
        expected
    );
}

#[test]
fn shared_set_referral_code_vector_matches_the_crate_and_alloy() {
    let vector: Value =
        serde_json::from_str(include_str!("../fixtures/set_referral_code.json")).unwrap();
    let pubkey = |key: &str| Pubkey::from_str(vector[key].as_str().unwrap()).unwrap();
    let number = |key: &str| vector[key].as_str().unwrap().parse::<u64>().unwrap();
    let hex_bytes =
        |key: &str| hex::decode(vector[key].as_str().unwrap().strip_prefix("0x").unwrap()).unwrap();
    let domain = Domain {
        program: pubkey("program"),
        store: pubkey("store"),
        genesis_hash: hex_bytes("genesisHash").try_into().unwrap(),
        chain_id: u64_word(number("chainId")),
    };
    let set_referral_code = SetReferralCode {
        proxy_account: pubkey("proxyAccount"),
        code: hex_bytes("code").try_into().unwrap(),
        nonce: number("nonce"),
        deadline: number("deadline"),
    };
    assert_eq!(
        referral_code_string(&set_referral_code.code),
        vector["codeString"].as_str().unwrap()
    );
    let expected: [u8; 32] = hex_bytes("digest").try_into().unwrap();
    assert_eq!(digest(&domain, &set_referral_code), expected);
    assert_eq!(
        reference_set_referral_code(&set_referral_code)
            .eip712_signing_hash(&reference_domain(&domain))
            .0,
        expected
    );
}

#[test]
fn shared_request_gt_buyback_vector_matches_the_crate_and_alloy() {
    let vector: Value =
        serde_json::from_str(include_str!("../fixtures/request_gt_buyback.json")).unwrap();
    let pubkey = |key: &str| Pubkey::from_str(vector[key].as_str().unwrap()).unwrap();
    let number = |key: &str| vector[key].as_str().unwrap().parse::<u64>().unwrap();
    let bytes = |key: &str| -> [u8; 32] {
        hex::decode(vector[key].as_str().unwrap().strip_prefix("0x").unwrap())
            .unwrap()
            .try_into()
            .unwrap()
    };
    let domain = Domain {
        program: pubkey("program"),
        store: pubkey("store"),
        genesis_hash: bytes("genesisHash"),
        chain_id: u64_word(number("chainId")),
    };
    let request_gt_buyback = RequestGtBuyback {
        proxy_account: pubkey("proxyAccount"),
        amount: number("amount"),
        decimals: u8::try_from(vector["decimals"].as_u64().unwrap()).unwrap(),
        season_id: vector["seasonId"].as_str().unwrap().to_string(),
        nonce: number("nonce"),
        deadline: number("deadline"),
    };
    let expected = bytes("digest");
    assert_eq!(digest(&domain, &request_gt_buyback), expected);
    assert_eq!(
        reference_request_gt_buyback(&request_gt_buyback)
            .eip712_signing_hash(&reference_domain(&domain))
            .0,
        expected
    );
}
