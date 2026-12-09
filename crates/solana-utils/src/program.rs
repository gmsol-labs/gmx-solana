use std::ops::Deref;

use solana_sdk::{pubkey::Pubkey, signer::Signer};

#[cfg(client)]
use solana_client::nonblocking::rpc_client::RpcClient;

use crate::transaction_builder::{Config, TransactionBuilder};

/// Program.
pub struct Program<C> {
    program_id: Pubkey,
    cfg: Config<C>,
}

impl<C> Program<C> {
    /// Create a new [`Program`].
    pub fn new(program_id: Pubkey, cfg: Config<C>) -> Self {
        Self { program_id, cfg }
    }

    /// Create a Solana RPC Client.
    #[cfg(client)]
    pub fn rpc(&self) -> RpcClient {
        self.cfg.rpc()
    }

    /// Get the Solana RPC Client shared with every clone of this program's config.
    /// See [`Config::shared_rpc`].
    #[cfg(client)]
    pub fn shared_rpc(&self) -> std::sync::Arc<RpcClient> {
        self.cfg.shared_rpc()
    }

    /// Get the minimum balance for rent exemption of an account with `data_len` bytes of data.
    /// See [`Config::minimum_balance_for_rent_exemption`].
    #[cfg(client)]
    pub async fn minimum_balance_for_rent_exemption(&self, data_len: usize) -> crate::Result<u64> {
        self.cfg.minimum_balance_for_rent_exemption(data_len).await
    }

    /// Get the program id.
    pub fn id(&self) -> &Pubkey {
        &self.program_id
    }
}

impl<C: Deref<Target = impl Signer> + Clone> Program<C> {
    /// Create a [`TransactionBuilder`].
    pub fn transaction<'a>(&self) -> TransactionBuilder<'a, C> {
        TransactionBuilder::new(self.program_id, &self.cfg)
    }
}

impl<C: Deref<Target = impl Signer>> Program<C> {
    /// Get the pubkey of the payer.
    pub fn payer(&self) -> Pubkey {
        self.cfg.payer()
    }
}
