use anchor_lang::{prelude::Pubkey, solana_program::keccak};

use crate::{referral_code_string, u64_word, Intent, REFERRAL_CODE_LEN};

/// Register a referral code for the proxy account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetReferralCode {
    /// Proxy account that registers the referral code.
    pub proxy_account: Pubkey,
    /// Referral code bytes.
    pub code: [u8; REFERRAL_CODE_LEN],
    /// Proxy nonce consumed by the intent.
    pub nonce: u64,
    /// Latest Unix timestamp at which the intent executes.
    pub deadline: u64,
}

impl Intent for SetReferralCode {
    /// A wallet shows a `string` member as written, so the canonical `code`
    /// string helps the signer check the code it registers.
    const TYPE: &'static str =
        "SetReferralCode(string proxyAccount,string code,uint64 nonce,uint64 deadline)";

    fn struct_hash(&self) -> [u8; 32] {
        keccak::hashv(&[
            keccak::hash(Self::TYPE.as_bytes()).as_ref(),
            keccak::hash(self.proxy_account.to_string().as_bytes()).as_ref(),
            keccak::hash(referral_code_string(&self.code).as_bytes()).as_ref(),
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
