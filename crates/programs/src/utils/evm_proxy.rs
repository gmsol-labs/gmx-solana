use anchor_lang::prelude::Pubkey;
use gmsol_utils::{impl_fixed_map, pubkey::optional_address};

use crate::gmsol_evm_proxy::{
    accounts::Config,
    constants::MAX_ALLOWED_CHAINS,
    types::{AllowedChains, AllowedChainsEntry},
};

fn chain_id_key(chain_id: &[u8; 32]) -> [u8; 32] {
    *chain_id
}

impl_fixed_map!(
    AllowedChains,
    [u8; 32],
    chain_id_key,
    u8,
    MAX_ALLOWED_CHAINS as usize
);

impl Config {
    /// Nominated next admin, if any.
    pub fn next_admin(&self) -> Option<&Pubkey> {
        optional_address(&self.next_admin)
    }

    /// Whether every intent is disabled.
    pub fn is_paused(&self) -> bool {
        self.paused != 0
    }

    /// GT Verifier, if set.
    pub fn gt_verifier(&self) -> Option<&Pubkey> {
        optional_address(&self.gt_verifier)
    }

    /// SR Verifier, if set.
    pub fn sr_verifier(&self) -> Option<&Pubkey> {
        optional_address(&self.sr_verifier)
    }

    /// GT owner of the GMX GT Vault, if set.
    pub fn vault(&self) -> Option<&Pubkey> {
        optional_address(&self.vault)
    }
}
