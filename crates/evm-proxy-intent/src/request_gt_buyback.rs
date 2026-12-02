use anchor_lang::{prelude::Pubkey, solana_program::keccak};

use crate::{u64_word, Intent};

/// Spend the proxy account's GT quota of the Vault's GT into GT Buyback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestGtBuyback {
    /// Proxy account that spends its GT quota.
    pub proxy_account: Pubkey,
    /// Vault GT spent, in GT's smallest unit.
    pub amount: u64,
    /// Store's GT decimals, which tell the signer how to read `amount`.
    pub decimals: u8,
    /// Season id the SR Verifier attests to, hashed as given.
    pub season_id: String,
    /// Proxy nonce consumed by the intent.
    pub nonce: u64,
    /// Latest Unix timestamp at which the intent executes.
    pub deadline: u64,
}

impl Intent for RequestGtBuyback {
    /// A wallet shows a `string` member as written, so the `seasonId` helps
    /// the signer check the season the GT is spent for, and `decimals` tells
    /// the signer how to read `amount`.
    const TYPE: &'static str =
        "RequestGtBuyback(string proxyAccount,uint64 amount,uint8 decimals,string seasonId,uint64 nonce,uint64 deadline)";

    fn struct_hash(&self) -> [u8; 32] {
        keccak::hashv(&[
            keccak::hash(Self::TYPE.as_bytes()).as_ref(),
            keccak::hash(self.proxy_account.to_string().as_bytes()).as_ref(),
            &u64_word(self.amount),
            &u64_word(self.decimals),
            keccak::hash(self.season_id.as_bytes()).as_ref(),
            &u64_word(self.nonce),
            &u64_word(self.deadline),
        ])
        .to_bytes()
    }

    fn nonce(&self) -> u64 {
        self.nonce
    }

    fn deadline(&self) -> u64 {
        self.deadline
    }
}
