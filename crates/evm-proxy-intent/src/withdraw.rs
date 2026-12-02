use anchor_lang::{prelude::Pubkey, solana_program::keccak};

use crate::{u64_word, Intent};

/// Withdraw tokens from the proxy's token account to a recipient.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Withdraw {
    /// Proxy account whose tokens are withdrawn.
    pub proxy_account: Pubkey,
    /// Mint of the withdrawn token.
    pub mint: Pubkey,
    /// Amount withdrawn, in the token's smallest unit.
    pub amount: u64,
    /// Decimals of the mint.
    pub decimals: u8,
    /// Owner of the token account that receives the tokens.
    pub recipient: Pubkey,
    /// Proxy nonce consumed by the intent.
    pub nonce: u64,
    /// Latest Unix timestamp at which the intent executes.
    pub deadline: u64,
}

impl Intent for Withdraw {
    /// A wallet shows a `string` member as written, so base58 `mint` and
    /// `recipient` strings help the signer check the token withdrawn and the
    /// wallet that receives it.
    const TYPE: &'static str = "Withdraw(string proxyAccount,string mint,uint64 amount,uint8 decimals,string recipient,uint64 nonce,uint64 deadline)";

    fn struct_hash(&self) -> [u8; 32] {
        keccak::hashv(&[
            keccak::hash(Self::TYPE.as_bytes()).as_ref(),
            keccak::hash(self.proxy_account.to_string().as_bytes()).as_ref(),
            keccak::hash(self.mint.to_string().as_bytes()).as_ref(),
            &u64_word(self.amount),
            &u64_word(self.decimals),
            keccak::hash(self.recipient.to_string().as_bytes()).as_ref(),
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
