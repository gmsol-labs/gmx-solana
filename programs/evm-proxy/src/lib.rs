use anchor_lang::{
    prelude::*,
    system_program::{transfer, Transfer},
};
use anchor_spl::token::{transfer_checked, Mint, Token, TokenAccount, TransferChecked};
use gmsol_evm_proxy_intent::{ChainId, EvmAddress, GenesisHash, REFERRAL_CODE_LEN};
use gmsol_programs::{
    constants::{REFERRAL_CODE_SEED, USER_SEED},
    gmsol_store::{
        accounts::{ReferralCodeV2, Store, UserHeader},
        cpi::{
            accounts::{InitializeReferralCode, PrepareUser, RequestGtExchangeV2},
            initialize_referral_code, prepare_user, request_gt_exchange_v2,
        },
        program::GmsolStore,
    },
};
use gmsol_utils::{
    pubkey::{optional_address, DEFAULT_PUBKEY},
    InitSpace,
};

mod intent_verifier;

declare_id!("4774dqHDHnUqscXaHCUqDbuTFbMX7PFQL3Nsbi9ndih4");

/// Seed prefix for a permanent EVM proxy account.
#[constant]
pub const PROXY_SEED: &[u8] = b"proxy";
/// Current proxy account layout version.
#[constant]
pub const PROXY_VERSION: u8 = 1;
/// Length of an EVM address in bytes.
pub const EVM_ADDRESS_LEN: usize = 20;
/// Bytes reserved for future proxy account fields.
const PROXY_RESERVED_LEN: usize = 240;
const PROXY_PADDING_0_LEN: usize = 6;
const PROXY_PADDING_1_LEN: usize = 4;

/// Space Store allocates for a User account.
pub const STORE_USER_SPACE: usize =
    UserHeader::DISCRIMINATOR.len() + std::mem::size_of::<UserHeader>();
/// Space Store allocates for a referral code account.
pub const STORE_REFERRAL_CODE_SPACE: usize =
    ReferralCodeV2::DISCRIMINATOR.len() + std::mem::size_of::<ReferralCodeV2>();

/// Seed of the singleton PDA that spends the Vault's GT as its GT delegate.
#[constant]
pub const GT_SPENDER_SEED: &[u8] = b"gt_spender";

/// First initialization of a permanent proxy.
#[event]
pub struct ProxyCreated {
    /// Address of the newly initialized proxy.
    pub proxy: Pubkey,
    /// EVM address that owns the proxy.
    pub evm_address: [u8; EVM_ADDRESS_LEN],
}

/// Kind of a consumed intent.
#[derive(AnchorSerialize, AnchorDeserialize)]
#[non_exhaustive]
pub enum IntentKind {
    /// Cancel.
    Cancel,
    /// Withdraw.
    Withdraw,
    /// SetReferralCode.
    SetReferralCode,
    /// RequestGtBuyback.
    RequestGtBuyback,
}

/// Nonce consumption by a successful intent.
#[event]
pub struct IntentConsumed {
    /// Proxy whose nonce was consumed.
    pub proxy: Pubkey,
    /// Nonce consumed by this instruction.
    pub nonce: u64,
    /// Kind of the successful intent.
    pub kind: IntentKind,
}

/// Token withdrawal by a successful Withdraw intent.
#[event]
pub struct Withdrawn {
    /// Proxy whose token account was debited.
    pub proxy: Pubkey,
    /// Nonce consumed by this instruction.
    pub nonce: u64,
    /// SPL Token mint withdrawn.
    pub mint: Pubkey,
    /// Amount withdrawn, in base units of the mint.
    pub amount: u64,
    /// Owner of the credited token account.
    pub recipient: Pubkey,
}

/// Referral code registration by a successful SetReferralCode intent.
#[event]
pub struct ReferralCodeSet {
    /// Proxy whose Store User account holds the referral code.
    pub proxy: Pubkey,
    /// Nonce consumed by this instruction.
    pub nonce: u64,
    /// Referral code bytes registered.
    pub code: [u8; REFERRAL_CODE_LEN],
}

/// GT buyback spend by a successful RequestGtBuyback intent.
///
/// # Note
/// This event is emitted through a self-CPI in the `request_gt_buyback`
/// instruction that made the spend. The chain ID and the decimals signed by
/// the EVM owner are the `chain_id` and `decimals` arguments of that
/// instruction, and the Vault whose GT was spent is its `vault` account, which
/// is also the `owner` in Store's `GtAllowanceConsumed` event from the same
/// instruction.
///
/// Note that the Vault recorded in Config may change later, so the Vault of a
/// buyback should always be read from the `vault` account of the same
/// instruction instead of assuming it is the Vault currently in Config.
#[event]
pub struct GtBuybackRequested {
    /// Proxy whose GT quota was spent.
    pub proxy: Pubkey,
    /// EVM address that owns the proxy.
    pub evm_address: [u8; EVM_ADDRESS_LEN],
    /// Nonce consumed by this instruction.
    pub nonce: u64,
    /// Vault GT spent.
    pub amount: u64,
    /// Season id, as signed.
    pub season_id: String,
    /// SR sequence, as the Verifiers filled it in.
    pub sr_sequence: u64,
    /// Quota reference slot, as the Verifiers filled it in.
    pub quota_reference_slot: u64,
    /// GtExchangeVault of the window.
    pub exchange_vault: Pubkey,
    /// GT Verifier that signed.
    pub gt_verifier: Pubkey,
    /// SR Verifier that signed.
    pub sr_verifier: Pubkey,
}

/// Permanent account for one EVM address.
#[account(zero_copy)]
pub struct Proxy {
    /// Layout version, set when the proxy is created.
    pub version: u8,
    /// Canonical PDA bump for this EVM address.
    pub bump: u8,
    /// Explicit padding before the EVM address.
    pub padding_0: [u8; PROXY_PADDING_0_LEN],
    /// EVM address permanently associated with this proxy.
    pub evm_address: [u8; EVM_ADDRESS_LEN],
    /// Explicit padding before the nonce.
    pub padding_1: [u8; PROXY_PADDING_1_LEN],
    /// Next expected intent nonce, initially zero.
    pub next_nonce: u64,
    /// Total Vault GT spent through this proxy by RequestGtBuyback, initially zero.
    pub gt_quota_spent: u64,
    /// Future fields take bytes from this region without reallocating the account.
    pub reserved: [u8; PROXY_RESERVED_LEN],
}

impl InitSpace for Proxy {
    const INIT_SPACE: usize = std::mem::size_of::<Self>();
}

impl Proxy {
    /// Initialize a newly created proxy with the current layout version.
    pub(crate) fn init(&mut self, bump: u8, evm_address: EvmAddress) {
        self.version = PROXY_VERSION;
        self.bump = bump;
        self.evm_address = evm_address;
        self.next_nonce = 0;
        self.gt_quota_spent = 0;
    }

    /// Validate that this proxy can be used by the current program.
    /// Returns `Ok(true)` when valid; every failure is an error.
    ///
    /// # Errors
    /// Returns `InvalidProxy` for another layout version.
    pub(crate) fn validate(&self) -> Result<bool> {
        require_eq!(self.version, PROXY_VERSION, ProxyError::InvalidProxy);
        Ok(true)
    }

    /// Consume the expected nonce and store its checked successor.
    ///
    /// # Errors
    /// Returns `InvalidIntentNonce` for a mismatch or `NonceExhausted` when the
    /// matching nonce is `u64::MAX`. Failure leaves the account unchanged.
    pub fn consume_next_nonce(&mut self, nonce: u64) -> Result<()> {
        require_eq!(nonce, self.next_nonce, ProxyError::InvalidIntentNonce);
        let next = nonce
            .checked_add(1)
            .ok_or_else(|| error!(ProxyError::NonceExhausted))?;
        self.next_nonce = next;
        Ok(())
    }

    /// Add a RequestGtBuyback spend to the GT quota spent.
    ///
    /// # Errors
    /// Returns `GtQuotaSpentOverflow` when the total overflows. Failure leaves
    /// the account unchanged.
    pub(crate) fn add_gt_quota_spent(&mut self, amount: u64) -> Result<()> {
        self.gt_quota_spent = self
            .gt_quota_spent
            .checked_add(amount)
            .ok_or_else(|| error!(ProxyError::GtQuotaSpentOverflow))?;
        Ok(())
    }
}

/// Lamports an account holding `lamports` lacks to reach `minimum_balance`,
/// saturating at zero.
fn rent_shortfall(minimum_balance: u64, lamports: u64) -> u64 {
    minimum_balance.saturating_sub(lamports)
}

/// Seed prefix for the singleton policy account.
#[constant]
pub const CONFIG_SEED: &[u8] = b"config";
/// Maximum number of allowed full-width EVM chain IDs.
#[constant]
pub const MAX_ALLOWED_CHAINS: u8 = 32;
/// Current Config account layout version.
#[constant]
pub const CONFIG_VERSION: u8 = 1;
/// Bytes reserved for future Config fields.
const CONFIG_RESERVED_LEN: usize = 160;
const CONFIG_PADDING_0_LEN: usize = 5;
const ALLOWED_CHAINS_PADDING_LEN: usize = 4;
const PAUSED: u8 = u8::MAX;
const NOT_PAUSED: u8 = 0;

fn chain_id_key(chain_id: &ChainId) -> ChainId {
    *chain_id
}

gmsol_utils::fixed_map!(
    AllowedChains,
    ChainId,
    chain_id_key,
    u8,
    MAX_ALLOWED_CHAINS as usize,
    ALLOWED_CHAINS_PADDING_LEN
);

/// Address recorded in Config for the GT buyback spend.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConfigAddressKind {
    /// GT Verifier.
    GtVerifier,
    /// SR Verifier.
    SrVerifier,
    /// GT owner of the GMX GT Vault.
    Vault,
}

/// Program-wide policy, initialized once by the current upgrade authority.
#[account(zero_copy)]
pub struct Config {
    /// Layout version, set when Config is created.
    pub version: u8,
    /// Canonical PDA bump for this Config.
    pub bump: u8,
    /// Whether every intent is disabled: zero when not paused, `u8::MAX`
    /// when paused.
    pub paused: u8,
    /// Explicit padding before the Store.
    pub padding_0: [u8; CONFIG_PADDING_0_LEN],
    /// Store bound to this deployment for its lifetime.
    pub store: Pubkey,
    /// Immutable cluster genesis hash supplied at initialization.
    pub genesis_hash: [u8; 32],
    /// Current administrator of the intent policy.
    pub admin: Pubkey,
    /// Nominated address that must sign acceptance before taking control,
    /// or the zero address when none is pending.
    pub next_admin: Pubkey,
    /// Allowed EVM chain IDs, encoded as full-width big-endian bytes.
    pub allowed_chains: AllowedChains,
    /// GT Verifier that co-signs GT buyback spends, or the zero address when
    /// unset.
    pub gt_verifier: Pubkey,
    /// SR Verifier that co-signs GT buyback spends, or the zero address when
    /// unset.
    pub sr_verifier: Pubkey,
    /// GT owner of the GMX GT Vault, whose GT the GT buyback spend uses, or
    /// the zero address when unset.
    pub vault: Pubkey,
    /// A new field takes bytes from this region, reads zero as unset on a
    /// Config created before it, and keeps `version`.
    pub reserved: [u8; CONFIG_RESERVED_LEN],
}

impl InitSpace for Config {
    const INIT_SPACE: usize = std::mem::size_of::<Self>();
}

impl Config {
    /// Initialize a newly created Config with the current layout version.
    /// It starts paused, with no pending admin and no allowed chains.
    pub(crate) fn init(
        &mut self,
        bump: u8,
        store: Pubkey,
        genesis_hash: GenesisHash,
        admin: Pubkey,
    ) {
        self.version = CONFIG_VERSION;
        self.bump = bump;
        self.store = store;
        self.genesis_hash = genesis_hash;
        self.admin = admin;
        self.set_next_admin(None);
        self.set_is_paused(true);
    }

    /// Validate that this Config can be used by the current program.
    /// Returns `Ok(true)` when valid; every failure is an error.
    ///
    /// # Errors
    /// Returns `InvalidConfigVersion` for another layout version.
    pub(crate) fn validate(&self) -> Result<bool> {
        require_eq!(
            self.version,
            CONFIG_VERSION,
            ProxyError::InvalidConfigVersion
        );
        Ok(true)
    }

    /// Nominated next admin, if any.
    pub fn next_admin(&self) -> Option<&Pubkey> {
        optional_address(&self.next_admin)
    }

    /// Set or clear the nominated next admin.
    pub(crate) fn set_next_admin(&mut self, next_admin: Option<Pubkey>) {
        self.next_admin = next_admin.unwrap_or(DEFAULT_PUBKEY);
    }

    /// Whether every intent is disabled.
    pub fn is_paused(&self) -> bool {
        self.paused != NOT_PAUSED
    }

    /// Set whether every intent is disabled.
    pub fn set_is_paused(&mut self, paused: bool) {
        self.paused = if paused { PAUSED } else { NOT_PAUSED };
    }

    /// Whether the full-width EVM chain ID is allowed.
    pub fn is_chain_allowed(&self, chain_id: &ChainId) -> bool {
        self.allowed_chains.get(chain_id).is_some()
    }

    /// Allowed EVM chain IDs, encoded as full-width big-endian bytes.
    pub fn allowed_chain_ids(&self) -> Vec<ChainId> {
        self.allowed_chains
            .entries()
            .map(|(chain_id, _)| *chain_id)
            .collect()
    }

    /// Allow or disallow one full-width EVM chain ID.
    ///
    /// # Errors
    /// Returns `NoConfigChange` when the requested status already holds and
    /// `AllowedChainsFull` when the set cannot accept another chain. Failure
    /// leaves Config unchanged.
    pub(crate) fn set_chain_allowed(&mut self, chain_id: ChainId, allowed: bool) -> Result<()> {
        if allowed {
            require!(
                !self.is_chain_allowed(&chain_id),
                ProxyError::NoConfigChange
            );
            require!(
                self.allowed_chains.len() < usize::from(MAX_ALLOWED_CHAINS),
                ProxyError::AllowedChainsFull
            );
            self.allowed_chains.insert(&chain_id, Default::default());
        } else {
            require!(
                self.allowed_chains.remove(&chain_id).is_some(),
                ProxyError::NoConfigChange
            );
        }
        Ok(())
    }

    /// Recorded address of the given kind, if set.
    pub fn address(&self, kind: ConfigAddressKind) -> Option<&Pubkey> {
        optional_address(match kind {
            ConfigAddressKind::GtVerifier => &self.gt_verifier,
            ConfigAddressKind::SrVerifier => &self.sr_verifier,
            ConfigAddressKind::Vault => &self.vault,
        })
    }

    /// GT Verifier, if set.
    pub fn gt_verifier(&self) -> Option<&Pubkey> {
        self.address(ConfigAddressKind::GtVerifier)
    }

    /// SR Verifier, if set.
    pub fn sr_verifier(&self) -> Option<&Pubkey> {
        self.address(ConfigAddressKind::SrVerifier)
    }

    /// GT owner of the GMX GT Vault, if set.
    pub fn vault(&self) -> Option<&Pubkey> {
        self.address(ConfigAddressKind::Vault)
    }

    /// Whether the GT Verifier, the SR Verifier and the Vault are all set.
    pub fn is_gt_buyback_configured(&self) -> bool {
        self.gt_verifier().is_some() && self.sr_verifier().is_some() && self.vault().is_some()
    }

    /// Set or clear the address of the given kind and return its previous
    /// value.
    ///
    /// # Errors
    /// Returns `InvalidConfigAddress` for the zero address, `NoConfigChange`
    /// when the address already holds, and `VerifiersNotDistinct` when the
    /// GT Verifier and the SR Verifier would be the same address. Failure
    /// leaves Config unchanged.
    pub(crate) fn set_address(
        &mut self,
        kind: ConfigAddressKind,
        address: Option<Pubkey>,
    ) -> Result<Option<Pubkey>> {
        require!(
            address != Some(DEFAULT_PUBKEY),
            ProxyError::InvalidConfigAddress
        );
        let previous = self.address(kind).copied();
        require!(previous != address, ProxyError::NoConfigChange);
        let other_verifier = match kind {
            ConfigAddressKind::GtVerifier => self.sr_verifier(),
            ConfigAddressKind::SrVerifier => self.gt_verifier(),
            ConfigAddressKind::Vault => None,
        };
        require!(
            address.is_none() || other_verifier.copied() != address,
            ProxyError::VerifiersNotDistinct
        );
        let slot = match kind {
            ConfigAddressKind::GtVerifier => &mut self.gt_verifier,
            ConfigAddressKind::SrVerifier => &mut self.sr_verifier,
            ConfigAddressKind::Vault => &mut self.vault,
        };
        *slot = address.unwrap_or(DEFAULT_PUBKEY);
        Ok(previous)
    }
}

/// Config initialization event.
#[event]
pub struct ConfigCreated {
    /// Singleton policy account.
    pub config: Pubkey,
    /// Store bound to this deployment for its lifetime.
    pub store: Pubkey,
    /// Immutable cluster genesis hash supplied at initialization.
    pub genesis_hash: [u8; 32],
    /// Current administrator of the intent policy.
    pub admin: Pubkey,
    /// Whether every intent is disabled.
    pub paused: bool,
    /// Allowed EVM chain IDs, encoded as full-width big-endian bytes.
    pub allowed_chain_ids: Vec<[u8; 32]>,
}

/// Allowlist membership-change event.
#[event]
pub struct ConfigChainAllowedChanged {
    /// Singleton policy account.
    pub config: Pubkey,
    /// Full-width big-endian EVM chain ID.
    pub chain_id: [u8; 32],
    /// Resulting allow status for this chain.
    pub allowed: bool,
}

/// Pause-state change event.
#[event]
pub struct ConfigPauseChanged {
    /// Singleton policy account.
    pub config: Pubkey,
    /// Pause state before the change.
    pub previous_paused: bool,
    /// Whether every intent is disabled.
    pub paused: bool,
}

/// Pending-admin proposal or replacement event.
#[event]
pub struct ConfigAdminProposed {
    /// Singleton policy account.
    pub config: Pubkey,
    /// Current administrator of the intent policy.
    pub admin: Pubkey,
    /// Nominee replaced by this proposal, if any.
    pub previous_next_admin: Option<Pubkey>,
    /// Nominated address, required to sign acceptance.
    pub next_admin: Pubkey,
}

/// Pending-admin withdrawal event.
#[event]
pub struct ConfigAdminProposalCancelled {
    /// Singleton policy account.
    pub config: Pubkey,
    /// Current administrator of the intent policy.
    pub admin: Pubkey,
    /// Nominee cleared by this withdrawal.
    pub previous_next_admin: Pubkey,
}

/// Admin-handover acceptance event.
#[event]
pub struct ConfigAdminAccepted {
    /// Singleton policy account.
    pub config: Pubkey,
    /// Administrator replaced by this acceptance.
    pub previous_admin: Pubkey,
    /// Current administrator of the intent policy.
    pub admin: Pubkey,
    /// Pending nomination after acceptance; always `None`.
    pub next_admin: Option<Pubkey>,
}

/// GT Verifier, SR Verifier or Vault change event.
#[event]
pub struct ConfigAddressChanged {
    /// Singleton policy account.
    pub config: Pubkey,
    /// Address that changed.
    pub kind: ConfigAddressKind,
    /// Address before the change, if set.
    pub previous_address: Option<Pubkey>,
    /// Address after the change, if set.
    pub address: Option<Pubkey>,
}

/// EVM proxy instructions.
///
/// # Notes
/// - Every intent is signed by the EVM owner with the EIP-712 domain of this
///   program, Config's Store and genesis hash, and the `chain_id` argument.
///   At execution, the program validates the signature together with
///   Config's pause flag and chain allowlist. The account that submits an
///   intent is not part of the signed data, so any signer can submit it,
///   although `request_gt_buyback` also needs the GT Verifier and the SR
///   Verifier to sign.
/// - The signature must be an ECDSA (secp256k1) signature that recovers to
///   the proxy's EVM address, so only EOAs can use a proxy, including
///   EIP-7702 accounts, which can still sign with their EOA key. Note that a
///   contract wallet cannot sign intents, so tokens sent to its proxy cannot
///   be withdrawn.
/// - GT buybacks only spend the Vault's GT. Note that GT held by a proxy,
///   e.g. the referral rewards Store mints to the proxy's Store User account,
///   cannot be spent through intents.
/// - `withdraw` only transfers SPL tokens and leaves the proxy's token
///   account open, so native SOL sent to a proxy and the rent of its token
///   accounts cannot be recovered.
#[program]
pub mod gmsol_evm_proxy {
    use super::*;

    /// Bind the singleton Config to one Store and a caller-supplied genesis hash.
    /// The current program upgrade authority must sign; the program does not
    /// independently attest the supplied hash against the cluster.
    ///
    /// # Accounts
    /// *[See the documentation for the accounts.](CreateConfig).*
    ///
    /// # Arguments
    /// - `genesis_hash`: Cluster genesis hash checked by the initializing SDK.
    ///
    /// # Errors
    /// - Returns `NotUpgradeAuthority` for a wrong upgrade authority and
    ///   `InvalidProgramData` for unrelated upgrade metadata. Anchor rejects a
    ///   missing signer, noncanonical Config or invalid Store. The System program
    ///   rejects an existing Config with `AccountAlreadyInUse`.
    ///   Returns `InvalidAdmin` for a zero first admin.
    /// - CPI event emission fails if its supplied accounts are invalid.
    pub fn create_config(ctx: Context<CreateConfig>, genesis_hash: [u8; 32]) -> Result<()> {
        let first_admin = ctx.accounts.first_admin.key();
        require_keys_neq!(first_admin, DEFAULT_PUBKEY, ProxyError::InvalidAdmin);
        let store = ctx.accounts.store.key();
        let (paused, allowed_chain_ids) = {
            let mut config = ctx.accounts.config.load_init()?;
            config.init(ctx.bumps.config, store, genesis_hash, first_admin);
            (config.is_paused(), config.allowed_chain_ids())
        };
        emit_cpi!(ConfigCreated {
            config: ctx.accounts.config.key(),
            store,
            genesis_hash,
            admin: first_admin,
            paused,
            allowed_chain_ids,
        });
        Ok(())
    }

    /// Change whether one full-width EIP-155 chain ID is allowed.
    ///
    /// # Accounts
    /// *[See the documentation for the accounts.](CurrentConfigAdmin).*
    ///
    /// # Arguments
    /// - `chain_id`: Full-width big-endian EVM chain ID.
    /// - `allowed`: Desired membership.
    ///
    /// # Note
    /// The allowlist only limits which chain IDs can be used in the signing
    /// domain of an intent, so a valid signature for an allowed chain ID does
    /// not mean that the EVM address has any activity on that chain.
    ///
    /// # Errors
    /// - Returns `NotConfigAdmin` for a signer other than the current admin.
    ///   Anchor rejects a missing signer or noncanonical Config.
    ///   Returns `InvalidConfigVersion` for another Config layout version.
    ///   Returns `NoConfigChange` if the requested status already holds and
    ///   `AllowedChainsFull` if the bounded set cannot accept another chain.
    /// - CPI event emission fails if its supplied accounts are invalid.
    pub fn set_chain_allowed(
        ctx: Context<CurrentConfigAdmin>,
        chain_id: [u8; 32],
        allowed: bool,
    ) -> Result<()> {
        ctx.accounts
            .config
            .load_mut()?
            .set_chain_allowed(chain_id, allowed)?;
        emit_cpi!(ConfigChainAllowedChanged {
            config: ctx.accounts.config.key(),
            chain_id,
            allowed,
        });
        Ok(())
    }

    /// Pause or unpause the intent policy recorded in Config.
    ///
    /// # Accounts
    /// *[See the documentation for the accounts.](CurrentConfigAdmin).*
    ///
    /// # Arguments
    /// - `paused`: Desired intent pause state.
    ///
    /// # Errors
    /// - Returns `NotConfigAdmin` for a signer other than the current admin.
    ///   Anchor rejects a missing signer or noncanonical Config.
    ///   Returns `InvalidConfigVersion` for another Config layout version.
    ///   Returns `NoConfigChange` when the requested pause state already holds.
    /// - CPI event emission fails if its supplied accounts are invalid.
    pub fn set_paused(ctx: Context<CurrentConfigAdmin>, paused: bool) -> Result<()> {
        let previous_paused = {
            let mut config = ctx.accounts.config.load_mut()?;
            let previous_paused = config.is_paused();
            require!(previous_paused != paused, ProxyError::NoConfigChange);
            config.set_is_paused(paused);
            previous_paused
        };
        emit_cpi!(ConfigPauseChanged {
            config: ctx.accounts.config.key(),
            previous_paused,
            paused,
        });
        Ok(())
    }

    /// Nominate or replace the next admin without transferring current control.
    /// Nominating the current admin withdraws the pending nomination.
    ///
    /// # Accounts
    /// *[See the documentation for the accounts.](TransferAdmin).*
    ///
    /// # Arguments
    /// None.
    ///
    /// # Errors
    /// - Returns `NotConfigAdmin` for a signer other than the current admin.
    ///   Anchor rejects a missing signer or noncanonical Config.
    ///   Returns `InvalidConfigVersion` for another Config layout version.
    ///   Returns `InvalidAdmin` for the zero address or `NoConfigChange` when
    ///   nominating the already pending admin, or the current admin with no
    ///   pending nomination.
    /// - CPI event emission fails if its supplied accounts are invalid.
    pub fn transfer_admin(ctx: Context<TransferAdmin>) -> Result<()> {
        let next_admin = ctx.accounts.next_admin.key();
        require_keys_neq!(next_admin, DEFAULT_PUBKEY, ProxyError::InvalidAdmin);
        let mut config = ctx.accounts.config.load_mut()?;
        let admin = config.admin;
        let previous_next_admin = config.next_admin().copied();
        if next_admin == admin {
            let previous_next_admin =
                previous_next_admin.ok_or_else(|| error!(ProxyError::NoConfigChange))?;
            config.set_next_admin(None);
            drop(config);
            emit_cpi!(ConfigAdminProposalCancelled {
                config: ctx.accounts.config.key(),
                admin,
                previous_next_admin,
            });
            return Ok(());
        }
        require!(
            previous_next_admin != Some(next_admin),
            ProxyError::NoConfigChange
        );
        config.set_next_admin(Some(next_admin));
        drop(config);
        emit_cpi!(ConfigAdminProposed {
            config: ctx.accounts.config.key(),
            admin,
            previous_next_admin,
            next_admin,
        });
        Ok(())
    }

    /// Complete a nominated admin handover with the nominee's signature.
    ///
    /// # Accounts
    /// *[See the documentation for the accounts.](AcceptAdmin).*
    ///
    /// # Arguments
    /// None.
    ///
    /// # Errors
    /// - Anchor rejects a missing signer or noncanonical Config. Returns
    ///   `InvalidConfigVersion` for another Config layout version and
    ///   `NotPendingAdmin` when the signer is not the nominated admin.
    /// - CPI event emission fails if its supplied accounts are invalid.
    pub fn accept_admin(ctx: Context<AcceptAdmin>) -> Result<()> {
        let next_admin = ctx.accounts.next_admin.key();
        let previous_admin = {
            let mut config = ctx.accounts.config.load_mut()?;
            require!(
                config.next_admin() == Some(&next_admin),
                ProxyError::NotPendingAdmin
            );
            let previous_admin = config.admin;
            config.admin = next_admin;
            config.set_next_admin(None);
            previous_admin
        };
        emit_cpi!(ConfigAdminAccepted {
            config: ctx.accounts.config.key(),
            previous_admin,
            admin: next_admin,
            next_admin: None,
        });
        Ok(())
    }

    /// Record or replace the GT Verifier, the SR Verifier or the Vault.
    /// The address is passed as an account so the transaction shows it;
    /// clearing goes through `clear_config_address`.
    ///
    /// # Accounts
    /// *[See the documentation for the accounts.](SetConfigAddress).*
    ///
    /// # Arguments
    /// - `kind`: Address to change.
    ///
    /// # Note
    /// `request_gt_buyback` must be signed by both the GT Verifier and the SR
    /// Verifier in the same transaction. This instruction only validates that a
    /// Verifier is non-zero and differs from the other one, so it should be
    /// ensured that both Verifiers can sign the same transaction, e.g. two
    /// multisig vaults whose executor can only sign for one vault per
    /// transaction would not work.
    ///
    /// # Errors
    /// - Returns `NotConfigAdmin` for a signer other than the current admin.
    ///   Anchor rejects a missing signer or noncanonical Config.
    ///   Returns `InvalidConfigVersion` for another Config layout version.
    ///   Returns `InvalidConfigAddress` for the zero address, `NoConfigChange`
    ///   when the address already holds, and `VerifiersNotDistinct` when the
    ///   GT Verifier and the SR Verifier would be the same address.
    /// - CPI event emission fails if its supplied accounts are invalid.
    pub fn set_config_address(
        ctx: Context<SetConfigAddress>,
        kind: ConfigAddressKind,
    ) -> Result<()> {
        let address = Some(ctx.accounts.address.key());
        let previous_address = ctx.accounts.config.load_mut()?.set_address(kind, address)?;
        emit_cpi!(ConfigAddressChanged {
            config: ctx.accounts.config.key(),
            kind,
            previous_address,
            address,
        });
        Ok(())
    }

    /// Clear the GT Verifier, the SR Verifier or the Vault back to unset.
    ///
    /// # Accounts
    /// *[See the documentation for the accounts.](CurrentConfigAdmin).*
    ///
    /// # Arguments
    /// - `kind`: Address to clear.
    ///
    /// # Errors
    /// - Returns `NotConfigAdmin` for a signer other than the current admin.
    ///   Anchor rejects a missing signer or noncanonical Config.
    ///   Returns `InvalidConfigVersion` for another Config layout version.
    ///   Returns `NoConfigChange` when the address is already unset.
    /// - CPI event emission fails if its supplied accounts are invalid.
    pub fn clear_config_address(
        ctx: Context<CurrentConfigAdmin>,
        kind: ConfigAddressKind,
    ) -> Result<()> {
        let previous_address = ctx.accounts.config.load_mut()?.set_address(kind, None)?;
        emit_cpi!(ConfigAddressChanged {
            config: ctx.accounts.config.key(),
            kind,
            previous_address,
            address: None,
        });
        Ok(())
    }

    /// Create a permanent proxy, or validate an existing proxy without changing it.
    /// The payer gains no authority over the proxy.
    ///
    /// # Accounts
    /// *[See the documentation for the accounts.](CreateProxyIdempotent).*
    ///
    /// # Arguments
    /// - `evm_address`: Raw EVM address identifying the proxy.
    ///
    /// # Note
    /// Emits [`ProxyCreated`] only when this call initializes the proxy. A call
    /// that validates an existing proxy emits nothing, but its account list still
    /// ends with `event_authority` and `program`.
    ///
    /// # Errors
    /// - [`ProxyError::InvalidProxy`] if an existing proxy has a different version,
    ///   bump, or EVM address.
    /// - Anchor seed/account validation or System account creation fails.
    /// - The event CPI fails on first initialization.
    pub fn create_proxy_idempotent(
        ctx: Context<CreateProxyIdempotent>,
        evm_address: [u8; EVM_ADDRESS_LEN],
    ) -> Result<()> {
        let created = match ctx.accounts.proxy.load_init() {
            Ok(mut proxy) => {
                proxy.init(ctx.bumps.proxy, evm_address);
                true
            }
            Err(Error::AnchorError(err))
                if err.error_code_number == ErrorCode::AccountDiscriminatorAlreadySet as u32 =>
            {
                false
            }
            Err(err) => return Err(err),
        };
        ctx.accounts.proxy.exit(&crate::ID)?;
        {
            let proxy = ctx.accounts.proxy.load()?;
            proxy.validate()?;
            require_eq!(proxy.bump, ctx.bumps.proxy, ProxyError::InvalidProxy);
            require!(proxy.evm_address == evm_address, ProxyError::InvalidProxy);
        }
        if created {
            emit_cpi!(ProxyCreated {
                proxy: ctx.accounts.proxy.key(),
                evm_address,
            });
        }
        Ok(())
    }

    /// Consume the proxy's next nonce, as the EVM owner signed it, and change
    /// nothing else.
    ///
    /// # Accounts
    /// *[See the documentation for the accounts.](Cancel).*
    ///
    /// # Arguments
    /// - `chain_id`: The full-width EVM chain ID the intent is signed for.
    /// - `nonce`: The proxy's next nonce.
    /// - `deadline`: The latest Unix timestamp at which the intent executes.
    /// - `signature`: The compact ECDSA signature over the Cancel digest.
    /// - `recovery_id`: The recovery ID of the signature, zero or one.
    ///
    /// # Note
    /// The EVM owner signs the proxy account, `nonce` and `deadline`.
    ///
    /// # Errors
    /// - Anchor account validation, account borrowing or Clock access fails.
    /// - [`ProxyError::InvalidConfigVersion`] for an unsupported Config layout version.
    /// - [`ProxyError::InvalidProxy`] for an unsupported stored layout version.
    /// - [`ProxyError::Paused`] while Config is paused.
    /// - [`ProxyError::ChainNotAllowed`] when the chain ID is not allowed.
    /// - [`ProxyError::InvalidDeadline`] for a negative Clock timestamp or a
    ///   deadline outside the inclusive window from now through now plus
    ///   [`EXECUTION_WINDOW_SECONDS`](gmsol_evm_proxy_intent::EXECUTION_WINDOW_SECONDS).
    /// - [`ProxyError::InvalidSignature`] for an invalid recovery ID, zero or
    ///   high `s`, failed recovery or a recovered address differing from the EVM owner.
    /// - [`ProxyError::InvalidIntentNonce`] when a verified intent's nonce is not next.
    /// - [`ProxyError::NonceExhausted`] when the verified matching nonce is u64::MAX.
    /// - CPI event emission fails if its supplied accounts are invalid.
    pub fn cancel(
        ctx: Context<Cancel>,
        chain_id: [u8; 32],
        nonce: u64,
        deadline: u64,
        signature: [u8; 64],
        recovery_id: u8,
    ) -> Result<()> {
        let intent = gmsol_evm_proxy_intent::Cancel {
            proxy_account: ctx.accounts.proxy.key(),
            nonce,
            deadline,
        };
        intent_verifier::consume(
            &*ctx.accounts.config.load()?,
            &ctx.accounts.proxy,
            chain_id,
            &intent,
            signature,
            recovery_id,
        )?;
        emit_cpi!(IntentConsumed {
            proxy: intent.proxy_account,
            nonce: intent.nonce,
            kind: IntentKind::Cancel,
        });
        Ok(())
    }

    /// Transfer an amount of an SPL Token mint from the proxy's associated token
    /// account to the recipient's existing associated token account, as the EVM
    /// owner signed it.
    ///
    /// # Accounts
    /// *[See the documentation for the accounts.](Withdraw).*
    ///
    /// # Arguments
    /// - `chain_id`: The full-width EVM chain ID the intent is signed for.
    /// - `amount`: The amount to transfer, in base units of the mint.
    /// - `decimals`: The decimals of the mint.
    /// - `nonce`: The proxy's next nonce.
    /// - `deadline`: The latest Unix timestamp at which the intent executes.
    /// - `signature`: The compact ECDSA signature over the Withdraw digest.
    /// - `recovery_id`: The recovery ID of the signature, zero or one.
    ///
    /// # Note
    /// The EVM owner signs the proxy account, the mint, `amount`, `decimals`,
    /// the recipient, `nonce` and `deadline`, and the source and the
    /// destination must be the associated token accounts of the proxy and the
    /// recipient for the signed mint.
    ///
    /// # Errors
    /// - Anchor account validation, account borrowing or Clock access fails.
    /// - [`ProxyError::InvalidConfigVersion`] for an unsupported Config layout version.
    /// - [`ProxyError::InvalidProxy`] for an unsupported stored layout version.
    /// - [`ProxyError::EmptyWithdrawal`] for a zero amount or a recipient equal
    ///   to the proxy.
    /// - [`ProxyError::Paused`] while Config is paused.
    /// - [`ProxyError::ChainNotAllowed`] when the chain ID is not allowed.
    /// - [`ProxyError::InvalidDeadline`] for a negative Clock timestamp or a
    ///   deadline outside the inclusive window from now through now plus
    ///   [`EXECUTION_WINDOW_SECONDS`](gmsol_evm_proxy_intent::EXECUTION_WINDOW_SECONDS).
    /// - [`ProxyError::InvalidSignature`] for an invalid recovery ID, zero or
    ///   high `s`, failed recovery or a recovered address differing from the EVM owner.
    /// - [`ProxyError::InvalidIntentNonce`] when a verified intent's nonce is not next.
    /// - [`ProxyError::NonceExhausted`] when the verified matching nonce is u64::MAX.
    /// - SPL Token rejects a decimals mismatch with `MintDecimalsMismatch`, a
    ///   balance below the amount with `InsufficientFunds` and a frozen source or
    ///   destination with `AccountFrozen`.
    /// - CPI event emission fails if its supplied accounts are invalid.
    #[allow(clippy::too_many_arguments)]
    pub fn withdraw(
        ctx: Context<Withdraw>,
        chain_id: [u8; 32],
        amount: u64,
        decimals: u8,
        nonce: u64,
        deadline: u64,
        signature: [u8; 64],
        recovery_id: u8,
    ) -> Result<()> {
        let proxy_key = ctx.accounts.proxy.key();
        let mint = ctx.accounts.mint.key();
        let recipient = ctx.accounts.recipient.key();
        require!(
            amount != 0 && recipient != proxy_key,
            ProxyError::EmptyWithdrawal
        );
        let intent = gmsol_evm_proxy_intent::Withdraw {
            proxy_account: proxy_key,
            mint,
            amount,
            decimals,
            recipient,
            nonce,
            deadline,
        };
        intent_verifier::consume(
            &*ctx.accounts.config.load()?,
            &ctx.accounts.proxy,
            chain_id,
            &intent,
            signature,
            recovery_id,
        )?;
        let (evm_address, bump) = {
            let proxy = ctx.accounts.proxy.load()?;
            (proxy.evm_address, proxy.bump)
        };
        transfer_checked(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                TransferChecked {
                    from: ctx.accounts.source.to_account_info(),
                    mint: ctx.accounts.mint.to_account_info(),
                    to: ctx.accounts.destination.to_account_info(),
                    authority: ctx.accounts.proxy.to_account_info(),
                },
                &[&[PROXY_SEED, evm_address.as_ref(), &[bump]]],
            ),
            amount,
            decimals,
        )?;
        emit_cpi!(IntentConsumed {
            proxy: proxy_key,
            nonce,
            kind: IntentKind::Withdraw,
        });
        emit_cpi!(Withdrawn {
            proxy: proxy_key,
            nonce,
            mint,
            amount,
            recipient,
        });
        Ok(())
    }

    /// Register a referral code for the proxy's Store User account, creating the
    /// account first if it is missing, as the EVM owner signed it.
    ///
    /// # Accounts
    /// *[See the documentation for the accounts.](SetReferralCode).*
    ///
    /// # Arguments
    /// - `chain_id`: The full-width EVM chain ID the intent is signed for.
    /// - `code`: The referral code to register.
    /// - `nonce`: The proxy's next nonce.
    /// - `deadline`: The latest Unix timestamp at which the intent executes.
    /// - `signature`: The compact ECDSA signature over the SetReferralCode digest.
    /// - `recovery_id`: The recovery ID of the signature, zero or one.
    ///
    /// # Note
    /// The EVM owner signs the proxy account, `code`, `nonce` and `deadline`,
    /// and the code is registered in Config's Store, with the Store User and
    /// referral code accounts derived from that Store, the proxy and the code.
    ///
    /// The submitter funds the rent shortfall of both Store accounts for the
    /// spaces Store allocates. Note that this rent is not returned, since the
    /// proxy's Store User and referral code accounts are never closed. A Store
    /// change to either space needs this program upgraded first or together.
    ///
    /// The registered code is owned by the proxy. Note that the code cannot be
    /// transferred to another owner, since Store requires the owner to sign
    /// `transfer_referral_code` and no intent supports it.
    ///
    /// # Errors
    /// - Anchor account validation, account borrowing, Clock or Rent access fails.
    /// - [`ProxyError::InvalidConfigVersion`] for an unsupported Config layout version.
    /// - [`ProxyError::InvalidProxy`] for an unsupported stored layout version.
    /// - [`ProxyError::Paused`] while Config is paused.
    /// - [`ProxyError::ChainNotAllowed`] when the chain ID is not allowed.
    /// - [`ProxyError::InvalidDeadline`] for a negative Clock timestamp or a
    ///   deadline outside the inclusive window from now through now plus
    ///   [`EXECUTION_WINDOW_SECONDS`](gmsol_evm_proxy_intent::EXECUTION_WINDOW_SECONDS).
    /// - [`ProxyError::InvalidSignature`] for an invalid recovery ID, zero or
    ///   high `s`, failed recovery or a recovered address differing from the EVM owner.
    /// - [`ProxyError::InvalidIntentNonce`] when a verified intent's nonce is not next.
    /// - [`ProxyError::NonceExhausted`] when the verified matching nonce is u64::MAX.
    /// - The System program fails the rent transfer when the submitter cannot pay.
    /// - Store rejects a zero code with `InvalidArgument` and a proxy User that
    ///   already has a code with `ReferralCodeHasBeenSet`. Its `init` of the
    ///   referral code account fails for a code already in use, with the System
    ///   program's `AccountAlreadyInUse`.
    /// - CPI event emission fails if its supplied accounts are invalid.
    pub fn set_referral_code(
        ctx: Context<SetReferralCode>,
        chain_id: [u8; 32],
        code: [u8; REFERRAL_CODE_LEN],
        nonce: u64,
        deadline: u64,
        signature: [u8; 64],
        recovery_id: u8,
    ) -> Result<()> {
        let proxy_key = ctx.accounts.proxy.key();
        let intent = gmsol_evm_proxy_intent::SetReferralCode {
            proxy_account: proxy_key,
            code,
            nonce,
            deadline,
        };
        intent_verifier::consume(
            &*ctx.accounts.config.load()?,
            &ctx.accounts.proxy,
            chain_id,
            &intent,
            signature,
            recovery_id,
        )?;
        let rent = Rent::get()?;
        for (target, space) in [
            (&ctx.accounts.user, STORE_USER_SPACE),
            (&ctx.accounts.referral_code, STORE_REFERRAL_CODE_SPACE),
        ] {
            let shortfall = rent_shortfall(rent.minimum_balance(space), target.lamports());
            if shortfall > 0 {
                transfer(
                    CpiContext::new(
                        ctx.accounts.system_program.to_account_info(),
                        Transfer {
                            from: ctx.accounts.submitter.to_account_info(),
                            to: target.to_account_info(),
                        },
                    ),
                    shortfall,
                )?;
            }
        }
        let (evm_address, bump) = {
            let proxy = ctx.accounts.proxy.load()?;
            (proxy.evm_address, proxy.bump)
        };
        let signer_seeds: &[&[&[u8]]] = &[&[PROXY_SEED, evm_address.as_ref(), &[bump]]];
        prepare_user(CpiContext::new_with_signer(
            ctx.accounts.store_program.to_account_info(),
            PrepareUser {
                owner: ctx.accounts.proxy.to_account_info(),
                store: ctx.accounts.store.to_account_info(),
                user: ctx.accounts.user.to_account_info(),
                system_program: ctx.accounts.system_program.to_account_info(),
            },
            signer_seeds,
        ))?;
        initialize_referral_code(
            CpiContext::new_with_signer(
                ctx.accounts.store_program.to_account_info(),
                InitializeReferralCode {
                    owner: ctx.accounts.proxy.to_account_info(),
                    store: ctx.accounts.store.to_account_info(),
                    referral_code: ctx.accounts.referral_code.to_account_info(),
                    user: ctx.accounts.user.to_account_info(),
                    system_program: ctx.accounts.system_program.to_account_info(),
                },
                signer_seeds,
            ),
            code,
        )?;
        emit_cpi!(IntentConsumed {
            proxy: proxy_key,
            nonce,
            kind: IntentKind::SetReferralCode,
        });
        emit_cpi!(ReferralCodeSet {
            proxy: proxy_key,
            nonce,
            code,
        });
        Ok(())
    }

    /// Spend an amount of the Vault's GT from the proxy's GT quota into GT
    /// Buyback, as the EVM owner signed it and the GT Verifier and the SR
    /// Verifier co-signed it.
    ///
    /// # Accounts
    /// *[See the documentation for the accounts.](RequestGtBuyback).*
    ///
    /// # Arguments
    /// - `chain_id`: The full-width EVM chain ID the intent is signed for.
    /// - `amount`: The Vault GT to spend, in GT's smallest unit.
    /// - `decimals`: Store's GT decimals, as the EVM owner signed them.
    /// - `season_id`: The season id the GT is spent for.
    /// - `nonce`: The proxy's next nonce.
    /// - `deadline`: The latest Unix timestamp at which the intent executes.
    /// - `signature`: The compact ECDSA signature over the RequestGtBuyback digest.
    /// - `recovery_id`: The recovery ID of the signature, zero or one.
    /// - `sr_sequence`: The proxy account's next SR sequence.
    /// - `quota_reference_slot`: The quota reference slot.
    ///
    /// # Note
    /// The EVM owner signs the proxy account, `amount`, `decimals`,
    /// `season_id`, `nonce` and `deadline`, and `decimals` is validated against
    /// Store's GT decimals at execution.
    ///
    /// The GT Verifier, the SR Verifier and the Vault are not part of the signed
    /// data, and are validated against the ones recorded in Config at execution.
    /// Note that the Config admin may change them after the EVM owner signs.
    /// `sr_sequence`, `quota_reference_slot`, the payer and the window are not
    /// signed either, and come from the Verifiers' transaction. The payer pays
    /// the rent of a GtExchange this request creates and becomes its rent
    /// receiver.
    ///
    /// Each spend is on chain as an SR (sell request) under the proxy account. A
    /// CR (claim request) is GT Buyback's payout for an SR.
    ///
    /// The program checks permissions and records each spend in the proxy
    /// account's `gt_quota_spent`, but does not guarantee that the total GT
    /// spent stays within the GT quota.
    ///
    /// The program assumes:
    ///
    /// - GT Verifier: no EVM address spends beyond its GT quota; where one
    ///   does, it is the GT Verifier's responsibility and is resolved through
    ///   governance. The GT Verifier takes GT quota from finalized GMX-EVM
    ///   indexer data, which never decreases; co-signs only an amount within
    ///   the EVM address's GT quota, less the proxy account's `gt_quota_spent`
    ///   and the amounts of its signed transactions that are neither finalized
    ///   nor past their deadline; and fills in the proxy account's next SR
    ///   sequence and a quota reference slot.
    /// - SR Verifier: every spend lands as an authoritative SR; where one does
    ///   not, it is the SR Verifier's responsibility and is resolved through
    ///   governance. The SR Verifier co-signs only after checking the season
    ///   id, the sell quota, the SR sequence and the quota reference slot
    ///   against the indexer, and keeps at most one pending SR per proxy
    ///   account and season.
    ///
    /// Either way, the Vault GT spent stays within the Vault's allowance, and a
    /// spend whose SR is non-authoritative still counts in `gt_quota_spent` and
    /// earns no CR. By setting the spender PDA as its GT delegate, the Vault
    /// accepts these risks.
    ///
    /// # Errors
    /// - Anchor account validation, account borrowing or Clock access fails.
    /// - [`ProxyError::InvalidConfigVersion`] for an unsupported Config layout version.
    /// - [`ProxyError::GtBuybackNotConfigured`] when the GT Verifier, the SR
    ///   Verifier or the Vault is unset in Config.
    /// - [`ProxyError::NotGtVerifier`] or [`ProxyError::NotSrVerifier`] for a
    ///   Verifier signer other than the one recorded in Config.
    /// - [`ProxyError::VaultMismatch`] for a Vault account other than the one
    ///   recorded in Config.
    /// - [`ProxyError::InvalidProxy`] for an unsupported stored layout version.
    /// - [`ProxyError::EmptyGtBuyback`] for a zero amount.
    /// - [`ProxyError::GtDecimalsMismatch`] when `decimals` differs from Store's GT
    ///   decimals, which are zero until Store's GT is initialized.
    /// - [`ProxyError::Paused`] while Config is paused.
    /// - [`ProxyError::ChainNotAllowed`] when the chain ID is not allowed.
    /// - [`ProxyError::InvalidDeadline`] for a negative Clock timestamp or a
    ///   deadline outside the inclusive window from now through now plus
    ///   [`EXECUTION_WINDOW_SECONDS`](gmsol_evm_proxy_intent::EXECUTION_WINDOW_SECONDS).
    /// - [`ProxyError::InvalidSignature`] for an invalid recovery ID, zero or
    ///   high `s`, failed recovery or a recovered address differing from the EVM owner.
    /// - [`ProxyError::InvalidIntentNonce`] when a verified intent's nonce is not next.
    /// - [`ProxyError::NonceExhausted`] when the verified matching nonce is u64::MAX.
    /// - [`ProxyError::GtQuotaSpentOverflow`] when the proxy's GT quota spent
    ///   would overflow.
    /// - Store rejects a cleared or replaced GT delegate with `PermissionDenied`,
    ///   an allowance below the amount or a GtExchangeVault outside the current
    ///   window with `InvalidArgument`, and a Vault balance below the amount
    ///   with `NotEnoughTokenAmount`.
    /// - Anchor's `AccountOwnedByWrongProgram`, raised through Store, when the
    ///   current window has no GtExchangeVault (Store's
    ///   `prepare_gt_exchange_vault` was not run for it).
    /// - Store's `PreconditionsAreNotMet` when the current window's
    ///   GtExchangeVault is already confirmed or Store's GT is not initialized.
    /// - CPI event emission fails if its supplied accounts are invalid.
    #[allow(clippy::too_many_arguments)]
    pub fn request_gt_buyback(
        ctx: Context<RequestGtBuyback>,
        chain_id: [u8; 32],
        amount: u64,
        decimals: u8,
        season_id: String,
        nonce: u64,
        deadline: u64,
        signature: [u8; 64],
        recovery_id: u8,
        sr_sequence: u64,
        quota_reference_slot: u64,
    ) -> Result<()> {
        require!(amount != 0, ProxyError::EmptyGtBuyback);
        require_eq!(
            decimals,
            ctx.accounts.store.load()?.gt.decimals,
            ProxyError::GtDecimalsMismatch
        );
        let proxy_key = ctx.accounts.proxy.key();
        let intent = gmsol_evm_proxy_intent::RequestGtBuyback {
            proxy_account: proxy_key,
            amount,
            decimals,
            season_id,
            nonce,
            deadline,
        };
        intent_verifier::consume(
            &*ctx.accounts.config.load()?,
            &ctx.accounts.proxy,
            chain_id,
            &intent,
            signature,
            recovery_id,
        )?;
        let evm_address = {
            let mut proxy = ctx.accounts.proxy.load_mut()?;
            proxy.add_gt_quota_spent(amount)?;
            proxy.evm_address
        };
        request_gt_exchange_v2(
            CpiContext::new_with_signer(
                ctx.accounts.store_program.to_account_info(),
                RequestGtExchangeV2 {
                    owner: ctx.accounts.vault.to_account_info(),
                    authority: ctx.accounts.gt_spender.to_account_info(),
                    payer: ctx.accounts.payer.to_account_info(),
                    store: ctx.accounts.store.to_account_info(),
                    user: ctx.accounts.vault_user.to_account_info(),
                    vault: ctx.accounts.exchange_vault.to_account_info(),
                    exchange: ctx.accounts.exchange.to_account_info(),
                    system_program: ctx.accounts.system_program.to_account_info(),
                    event_authority: ctx.accounts.store_event_authority.to_account_info(),
                    program: ctx.accounts.store_program.to_account_info(),
                },
                &[&[GT_SPENDER_SEED, &[ctx.bumps.gt_spender]]],
            ),
            amount,
        )?;
        emit_cpi!(IntentConsumed {
            proxy: proxy_key,
            nonce,
            kind: IntentKind::RequestGtBuyback,
        });
        emit_cpi!(GtBuybackRequested {
            proxy: proxy_key,
            evm_address,
            nonce,
            amount,
            season_id: intent.season_id,
            sr_sequence,
            quota_reference_slot,
            exchange_vault: ctx.accounts.exchange_vault.key(),
            gt_verifier: ctx.accounts.gt_verifier.key(),
            sr_verifier: ctx.accounts.sr_verifier.key(),
        });
        Ok(())
    }
}

/// Accounts for one-time Config initialization.
#[event_cpi]
#[derive(Accounts)]
pub struct CreateConfig<'info> {
    /// Signer paying initialization rent.
    #[account(mut)]
    pub payer: Signer<'info>,
    /// Current program upgrade authority signing initialization.
    pub upgrade_authority: Signer<'info>,
    /// Singleton policy account.
    #[account(
        init,
        payer = payer,
        space = 8 + Config::INIT_SPACE,
        seeds = [CONFIG_SEED],
        bump,
    )]
    pub config: AccountLoader<'info, Config>,
    /// This EVM proxy deployment.
    #[account(constraint = proxy_program.programdata_address()? == Some(program_data.key()) @ ProxyError::InvalidProgramData)]
    pub proxy_program: Program<'info, program::GmsolEvmProxy>,
    /// Upgradeable-loader metadata for this deployment.
    #[account(constraint = program_data.upgrade_authority_address == Some(upgrade_authority.key()) @ ProxyError::NotUpgradeAuthority)]
    pub program_data: Account<'info, ProgramData>,
    /// Store bound to this deployment for its lifetime.
    pub store: AccountLoader<'info, Store>,
    /// Initial administrator recorded by Config.
    /// CHECK: only this address is recorded as the first admin.
    pub first_admin: UncheckedAccount<'info>,
    /// System program used to create Config.
    pub system_program: Program<'info, System>,
}

/// Accounts for current-admin policy changes.
#[event_cpi]
#[derive(Accounts)]
pub struct CurrentConfigAdmin<'info> {
    /// Current administrator of the intent policy.
    pub admin: Signer<'info>,
    /// Singleton policy account.
    #[account(
        mut,
        seeds = [CONFIG_SEED],
        bump = config.load()?.bump,
        has_one = admin @ ProxyError::NotConfigAdmin,
        constraint = config.load()?.validate()?,
    )]
    pub config: AccountLoader<'info, Config>,
}

/// Accounts for accepting a nominated admin handover.
#[event_cpi]
#[derive(Accounts)]
pub struct AcceptAdmin<'info> {
    /// Nominated address, required to sign acceptance.
    pub next_admin: Signer<'info>,
    /// Singleton policy account.
    #[account(
        mut,
        seeds = [CONFIG_SEED],
        bump = config.load()?.bump,
        constraint = config.load()?.validate()?,
    )]
    pub config: AccountLoader<'info, Config>,
}

/// Accounts for proposing a two-step admin handover.
#[event_cpi]
#[derive(Accounts)]
pub struct TransferAdmin<'info> {
    /// Current admin authorizing the proposal.
    pub admin: Signer<'info>,
    /// Singleton policy account.
    #[account(
        mut,
        seeds = [CONFIG_SEED],
        bump = config.load()?.bump,
        has_one = admin @ ProxyError::NotConfigAdmin,
        constraint = config.load()?.validate()?,
    )]
    pub config: AccountLoader<'info, Config>,
    /// Nominated admin address, or the current admin to withdraw the nomination.
    /// CHECK: only the address is used; it gains authority only by accepting.
    pub next_admin: UncheckedAccount<'info>,
}

/// Accounts for recording the GT Verifier, the SR Verifier or the Vault.
#[event_cpi]
#[derive(Accounts)]
pub struct SetConfigAddress<'info> {
    /// Current administrator of the intent policy.
    pub admin: Signer<'info>,
    /// Singleton policy account.
    #[account(
        mut,
        seeds = [CONFIG_SEED],
        bump = config.load()?.bump,
        has_one = admin @ ProxyError::NotConfigAdmin,
        constraint = config.load()?.validate()?,
    )]
    pub config: AccountLoader<'info, Config>,
    /// Address to record.
    /// CHECK: only the address is recorded.
    pub address: UncheckedAccount<'info>,
}

/// Accounts for permissionless, idempotent proxy creation.
#[event_cpi]
#[derive(Accounts)]
#[instruction(evm_address: [u8; EVM_ADDRESS_LEN])]
pub struct CreateProxyIdempotent<'info> {
    /// Pays rent but has no authority over the proxy.
    #[account(mut)]
    pub payer: Signer<'info>,
    /// Permanent PDA for the supplied EVM address.
    #[account(
        init_if_needed,
        payer = payer,
        space = 8 + Proxy::INIT_SPACE,
        seeds = [PROXY_SEED, evm_address.as_ref()],
        bump,
    )]
    pub proxy: AccountLoader<'info, Proxy>,
    /// System program used to allocate a new proxy.
    pub system_program: Program<'info, System>,
}

/// Accounts for consuming a signed Cancel intent.
#[event_cpi]
#[derive(Accounts)]
pub struct Cancel<'info> {
    /// Signer submitting the intent; no EVM owner authority is required.
    pub submitter: Signer<'info>,
    /// Singleton policy and immutable domain fields.
    #[account(
        seeds = [CONFIG_SEED],
        bump = config.load()?.bump,
        constraint = config.load()?.validate()?,
    )]
    pub config: AccountLoader<'info, Config>,
    /// Permanent proxy identified by its own stored address and bump.
    #[account(
        mut,
        seeds = [PROXY_SEED, proxy.load()?.evm_address.as_ref()],
        bump = proxy.load()?.bump,
        constraint = proxy.load()?.validate()?,
    )]
    pub proxy: AccountLoader<'info, Proxy>,
}

/// Accounts for consuming a signed Withdraw intent.
#[event_cpi]
#[derive(Accounts)]
pub struct Withdraw<'info> {
    /// Signer submitting the intent; no EVM owner authority is required.
    pub submitter: Signer<'info>,
    /// Singleton policy and immutable domain fields.
    #[account(
        seeds = [CONFIG_SEED],
        bump = config.load()?.bump,
        constraint = config.load()?.validate()?,
    )]
    pub config: AccountLoader<'info, Config>,
    /// Permanent proxy identified by its own stored address and bump.
    #[account(
        mut,
        seeds = [PROXY_SEED, proxy.load()?.evm_address.as_ref()],
        bump = proxy.load()?.bump,
        constraint = proxy.load()?.validate()?,
    )]
    pub proxy: AccountLoader<'info, Proxy>,
    /// SPL Token mint withdrawn.
    pub mint: Account<'info, Mint>,
    /// Owner of the destination token account.
    /// CHECK: only the address is used, as the signed recipient and the destination's ATA authority.
    pub recipient: UncheckedAccount<'info>,
    /// Proxy's associated token account for the mint.
    #[account(
        mut,
        associated_token::mint = mint,
        associated_token::authority = proxy,
        associated_token::token_program = token_program,
    )]
    pub source: Account<'info, TokenAccount>,
    /// Recipient's existing associated token account for the mint.
    #[account(
        mut,
        associated_token::mint = mint,
        associated_token::authority = recipient,
        associated_token::token_program = token_program,
    )]
    pub destination: Account<'info, TokenAccount>,
    /// SPL Token program.
    pub token_program: Program<'info, Token>,
}

/// Accounts for consuming a signed SetReferralCode intent.
#[event_cpi]
#[derive(Accounts)]
#[instruction(chain_id: [u8; 32], code: [u8; REFERRAL_CODE_LEN])]
pub struct SetReferralCode<'info> {
    /// Signer submitting the intent and paying the rent shortfall of both Store
    /// accounts; no EVM owner authority is required.
    #[account(mut)]
    pub submitter: Signer<'info>,
    /// Singleton policy and immutable domain fields.
    #[account(
        seeds = [CONFIG_SEED],
        bump = config.load()?.bump,
        has_one = store,
        constraint = config.load()?.validate()?,
    )]
    pub config: AccountLoader<'info, Config>,
    /// Permanent proxy identified by its own stored address and bump.
    #[account(
        mut,
        seeds = [PROXY_SEED, proxy.load()?.evm_address.as_ref()],
        bump = proxy.load()?.bump,
        constraint = proxy.load()?.validate()?,
    )]
    pub proxy: AccountLoader<'info, Proxy>,
    /// Store bound to this deployment for its lifetime.
    pub store: AccountLoader<'info, Store>,
    /// Proxy's Store User account, created by Store if it is missing.
    /// CHECK: the seeds bind it to the Store and the proxy; Store initializes or validates it.
    #[account(
        mut,
        seeds = [USER_SEED, store.key().as_ref(), proxy.key().as_ref()],
        bump,
        seeds::program = store_program,
    )]
    pub user: UncheckedAccount<'info>,
    /// Store referral code account for the code.
    /// CHECK: the seeds bind it to the Store and the code; Store initializes it.
    #[account(
        mut,
        seeds = [REFERRAL_CODE_SEED, store.key().as_ref(), code.as_ref()],
        bump,
        seeds::program = store_program,
    )]
    pub referral_code: UncheckedAccount<'info>,
    /// Store program.
    pub store_program: Program<'info, GmsolStore>,
    /// System program used to fund and create the Store accounts.
    pub system_program: Program<'info, System>,
}

/// Accounts for consuming a signed RequestGtBuyback intent co-signed by the
/// GT Verifier and the SR Verifier.
#[event_cpi]
#[derive(Accounts)]
pub struct RequestGtBuyback<'info> {
    /// GT Verifier recorded in Config, co-signing the spend.
    pub gt_verifier: Signer<'info>,
    /// SR Verifier recorded in Config, co-signing the spend.
    pub sr_verifier: Signer<'info>,
    /// Pays the rent of a GtExchange this request creates and becomes its rent
    /// receiver.
    #[account(mut)]
    pub payer: Signer<'info>,
    /// Singleton policy, immutable domain fields and the GT buyback addresses.
    #[account(
        seeds = [CONFIG_SEED],
        bump = config.load()?.bump,
        has_one = store,
        constraint = config.load()?.validate()?,
        constraint = config.load()?.is_gt_buyback_configured() @ ProxyError::GtBuybackNotConfigured,
        constraint = config.load()?.gt_verifier() == Some(&gt_verifier.key()) @ ProxyError::NotGtVerifier,
        constraint = config.load()?.sr_verifier() == Some(&sr_verifier.key()) @ ProxyError::NotSrVerifier,
        constraint = config.load()?.vault() == Some(&vault.key()) @ ProxyError::VaultMismatch,
    )]
    pub config: AccountLoader<'info, Config>,
    /// Permanent proxy identified by its own stored address and bump.
    #[account(
        mut,
        seeds = [PROXY_SEED, proxy.load()?.evm_address.as_ref()],
        bump = proxy.load()?.bump,
        constraint = proxy.load()?.validate()?,
    )]
    pub proxy: AccountLoader<'info, Proxy>,
    /// Singleton PDA that spends the Vault's GT as its GT delegate.
    /// CHECK: the seeds bind it; it only signs the Store CPI and holds no data.
    #[account(seeds = [GT_SPENDER_SEED], bump)]
    pub gt_spender: UncheckedAccount<'info>,
    /// GT owner of the GMX GT Vault, whose GT is spent.
    /// CHECK: the Config constraint binds it to the Vault.
    pub vault: UncheckedAccount<'info>,
    /// Store bound to this deployment for its lifetime.
    #[account(mut)]
    pub store: AccountLoader<'info, Store>,
    /// Vault's Store User account.
    /// CHECK: the seeds bind it to the Store and the Vault; Store validates it.
    #[account(
        mut,
        seeds = [USER_SEED, store.key().as_ref(), vault.key().as_ref()],
        bump,
        seeds::program = store_program,
    )]
    pub vault_user: UncheckedAccount<'info>,
    /// GtExchangeVault of the current window.
    /// CHECK: Store validates it is the current window's.
    #[account(mut)]
    pub exchange_vault: UncheckedAccount<'info>,
    /// Vault's GtExchange in the GtExchangeVault, created by Store if it is
    /// missing.
    /// CHECK: Store's seeds bind it to `exchange_vault` and `vault`.
    #[account(mut)]
    pub exchange: UncheckedAccount<'info>,
    /// Store program.
    pub store_program: Program<'info, GmsolStore>,
    /// Store's event authority.
    /// CHECK: Store's event CPI validates it.
    pub store_event_authority: UncheckedAccount<'info>,
    /// System program used to create the GtExchange.
    pub system_program: Program<'info, System>,
}

/// EVM proxy account errors.
#[error_code]
pub enum ProxyError {
    /// Existing proxy identity or layout metadata does not match its PDA.
    #[msg("Proxy account data does not match its EVM address")]
    InvalidProxy,
    /// Admin address is zero.
    #[msg("Admin address cannot be zero")]
    InvalidAdmin,
    /// The requested policy or handover change is already in effect.
    #[msg("Config change has no effect")]
    NoConfigChange,
    /// The bounded allowed-chain set is full.
    #[msg("Allowed EVM chain set is full")]
    AllowedChainsFull,
    /// The signer is not the nominated admin.
    #[msg("Signer is not the pending admin")]
    NotPendingAdmin,
    /// ProgramData does not belong to this proxy program.
    #[msg("ProgramData does not belong to this proxy program")]
    InvalidProgramData,
    /// Signer is not the current program upgrade authority.
    #[msg("Signer is not the program upgrade authority")]
    NotUpgradeAuthority,
    /// Signer is not the current Config admin.
    #[msg("Signer is not the current Config admin")]
    NotConfigAdmin,
    /// The intent's nonce is not the proxy's next nonce.
    #[msg("Intent nonce is not the proxy's next nonce")]
    InvalidIntentNonce,
    /// Intent verification is paused by Config.
    #[msg("Intent verification is paused")]
    Paused,
    /// The intent's EVM chain is not in the allowlist.
    #[msg("EVM chain is not allowed")]
    ChainNotAllowed,
    /// Deadline lies outside the current execution window.
    #[msg("Intent deadline is outside the execution window")]
    InvalidDeadline,
    /// Signature or recovered EVM owner is invalid.
    #[msg("Invalid EVM signature")]
    InvalidSignature,
    /// The matching next nonce has no representable successor.
    #[msg("Proxy nonce is exhausted")]
    NonceExhausted,
    /// Withdrawal amount is zero or the recipient is the proxy itself.
    #[msg("Withdrawal would move no tokens")]
    EmptyWithdrawal,
    /// Config layout version is not the current one.
    #[msg("Config layout version is not supported")]
    InvalidConfigVersion,
    /// Address to record in Config is zero.
    #[msg("Config address cannot be zero")]
    InvalidConfigAddress,
    /// The GT Verifier and the SR Verifier would be the same address.
    #[msg("GT Verifier and SR Verifier must differ")]
    VerifiersNotDistinct,
    /// The GT Verifier, the SR Verifier or the Vault is unset in Config.
    #[msg("GT buyback is not configured")]
    GtBuybackNotConfigured,
    /// Signer is not the GT Verifier recorded in Config.
    #[msg("Signer is not the GT Verifier")]
    NotGtVerifier,
    /// Signer is not the SR Verifier recorded in Config.
    #[msg("Signer is not the SR Verifier")]
    NotSrVerifier,
    /// Account is not the Vault recorded in Config.
    #[msg("Account is not the Vault")]
    VaultMismatch,
    /// GT buyback amount is zero.
    #[msg("GT buyback amount is zero")]
    EmptyGtBuyback,
    /// The proxy's total GT quota spent has no representable sum.
    #[msg("GT quota spent overflows")]
    GtQuotaSpentOverflow,
    /// Signed GT decimals differ from Store's GT decimals.
    #[msg("GT decimals do not match Store")]
    GtDecimalsMismatch,
}

#[cfg(not(feature = "no-entrypoint"))]
gmsol_utils::security_txt!("GMX-Solana EVM Proxy Program");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_account_binary_layout() {
        const EXPECTED_PROXY_ACCOUNT_SIZE: usize = 288;
        const EXPECTED_EVM_ADDRESS_OFFSET: usize = 8;
        const EXPECTED_NEXT_NONCE_OFFSET: usize = 32;
        const EXPECTED_GT_QUOTA_SPENT_OFFSET: usize = 40;
        const EXPECTED_RESERVED_OFFSET: usize = 48;
        assert_eq!(std::mem::size_of::<Proxy>(), EXPECTED_PROXY_ACCOUNT_SIZE);
        assert_eq!(Proxy::INIT_SPACE, EXPECTED_PROXY_ACCOUNT_SIZE);
        assert_eq!(
            std::mem::offset_of!(Proxy, evm_address),
            EXPECTED_EVM_ADDRESS_OFFSET
        );
        assert_eq!(
            std::mem::offset_of!(Proxy, next_nonce),
            EXPECTED_NEXT_NONCE_OFFSET
        );
        assert_eq!(
            std::mem::offset_of!(Proxy, gt_quota_spent),
            EXPECTED_GT_QUOTA_SPENT_OFFSET
        );
        assert_eq!(
            std::mem::offset_of!(Proxy, reserved),
            EXPECTED_RESERVED_OFFSET
        );
    }

    #[test]
    fn config_account_binary_layout() {
        const EXPECTED_CONFIG_ACCOUNT_SIZE: usize = 1456;
        const EXPECTED_ALLOWED_CHAINS_SIZE: usize = 1064;
        const EXPECTED_STORE_OFFSET: usize = 8;
        const EXPECTED_GENESIS_HASH_OFFSET: usize = 40;
        const EXPECTED_ADMIN_OFFSET: usize = 72;
        const EXPECTED_NEXT_ADMIN_OFFSET: usize = 104;
        const EXPECTED_ALLOWED_CHAINS_OFFSET: usize = 136;
        const EXPECTED_GT_VERIFIER_OFFSET: usize = 1200;
        const EXPECTED_SR_VERIFIER_OFFSET: usize = 1232;
        const EXPECTED_VAULT_OFFSET: usize = 1264;
        const EXPECTED_RESERVED_OFFSET: usize = 1296;
        const EXPECTED_RESERVED_LEN: usize = 160;
        assert_eq!(std::mem::size_of::<Config>(), EXPECTED_CONFIG_ACCOUNT_SIZE);
        assert_eq!(Config::INIT_SPACE, EXPECTED_CONFIG_ACCOUNT_SIZE);
        assert_eq!(
            std::mem::size_of::<AllowedChains>(),
            EXPECTED_ALLOWED_CHAINS_SIZE
        );
        for (offset, expected) in [
            (std::mem::offset_of!(Config, store), EXPECTED_STORE_OFFSET),
            (
                std::mem::offset_of!(Config, genesis_hash),
                EXPECTED_GENESIS_HASH_OFFSET,
            ),
            (std::mem::offset_of!(Config, admin), EXPECTED_ADMIN_OFFSET),
            (
                std::mem::offset_of!(Config, next_admin),
                EXPECTED_NEXT_ADMIN_OFFSET,
            ),
            (
                std::mem::offset_of!(Config, allowed_chains),
                EXPECTED_ALLOWED_CHAINS_OFFSET,
            ),
            (
                std::mem::offset_of!(Config, gt_verifier),
                EXPECTED_GT_VERIFIER_OFFSET,
            ),
            (
                std::mem::offset_of!(Config, sr_verifier),
                EXPECTED_SR_VERIFIER_OFFSET,
            ),
            (std::mem::offset_of!(Config, vault), EXPECTED_VAULT_OFFSET),
            (
                std::mem::offset_of!(Config, reserved),
                EXPECTED_RESERVED_OFFSET,
            ),
        ] {
            assert_eq!(offset, expected);
        }
        assert_eq!(CONFIG_RESERVED_LEN, EXPECTED_RESERVED_LEN);
        assert_eq!(
            EXPECTED_RESERVED_OFFSET + CONFIG_RESERVED_LEN,
            EXPECTED_CONFIG_ACCOUNT_SIZE
        );
    }

    #[test]
    fn set_is_paused_stores_max_or_zero() {
        let mut config: Config = bytemuck::Zeroable::zeroed();
        for (paused, stored) in [(true, u8::MAX), (false, 0), (true, u8::MAX)] {
            config.set_is_paused(paused);
            assert_eq!(config.paused, stored);
            assert_eq!(config.is_paused(), paused);
        }
    }

    #[test]
    fn any_nonzero_paused_byte_reads_as_paused() {
        let mut config: Config = bytemuck::Zeroable::zeroed();
        config.paused = 1;
        assert!(config.is_paused());
    }

    fn error_code<T: std::fmt::Debug>(result: Result<T>) -> u32 {
        let Error::AnchorError(error) = result.unwrap_err() else {
            panic!("expected an Anchor error");
        };
        error.error_code_number
    }

    #[test]
    fn config_validate_accepts_only_the_current_version() {
        let mut config: Config = bytemuck::Zeroable::zeroed();
        for version in [0, CONFIG_VERSION + 1] {
            config.version = version;
            assert_eq!(
                error_code(config.validate()),
                u32::from(ProxyError::InvalidConfigVersion)
            );
        }
        config.version = CONFIG_VERSION;
        assert!(config.validate().unwrap());
    }

    #[test]
    fn proxy_validate_accepts_only_the_current_version() {
        let mut proxy: Proxy = bytemuck::Zeroable::zeroed();
        for version in [0, PROXY_VERSION + 1] {
            proxy.version = version;
            assert_eq!(
                error_code(proxy.validate()),
                u32::from(ProxyError::InvalidProxy)
            );
        }
        proxy.version = PROXY_VERSION;
        assert!(proxy.validate().unwrap());
    }

    #[test]
    fn config_init_records_the_current_version_and_starts_paused() {
        const BUMP: u8 = 254;
        const GENESIS_HASH: GenesisHash = [0x11; 32];
        let store = Pubkey::new_unique();
        let admin = Pubkey::new_unique();
        let mut config: Config = bytemuck::Zeroable::zeroed();
        config.init(BUMP, store, GENESIS_HASH, admin);
        assert!(config.validate().unwrap());
        assert_eq!(config.version, CONFIG_VERSION);
        assert_eq!(config.bump, BUMP);
        assert_eq!(config.store, store);
        assert_eq!(config.genesis_hash, GENESIS_HASH);
        assert_eq!(config.admin, admin);
        assert!(config.is_paused());
        assert_eq!(config.next_admin(), None);
        assert!(config.allowed_chain_ids().is_empty());
        assert_eq!(config.gt_verifier(), None);
        assert_eq!(config.sr_verifier(), None);
        assert_eq!(config.vault(), None);
        assert!(config.reserved.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn proxy_init_records_the_current_version_and_zero_nonce() {
        const BUMP: u8 = 253;
        const EVM_ADDRESS: EvmAddress = [0x42; EVM_ADDRESS_LEN];
        let mut proxy: Proxy = bytemuck::Zeroable::zeroed();
        proxy.next_nonce = u64::MAX;
        proxy.init(BUMP, EVM_ADDRESS);
        assert!(proxy.validate().unwrap());
        assert_eq!(proxy.version, PROXY_VERSION);
        assert_eq!(proxy.bump, BUMP);
        assert_eq!(proxy.evm_address, EVM_ADDRESS);
        assert_eq!(proxy.next_nonce, 0);
    }

    #[test]
    fn proxy_init_starts_with_zero_gt_quota_spent() {
        const BUMP: u8 = 253;
        const EVM_ADDRESS: EvmAddress = [0x42; EVM_ADDRESS_LEN];
        let mut proxy: Proxy = bytemuck::Zeroable::zeroed();
        proxy.gt_quota_spent = u64::MAX;
        proxy.init(BUMP, EVM_ADDRESS);
        assert_eq!(proxy.gt_quota_spent, 0);
    }

    #[test]
    fn set_next_admin_round_trips_through_next_admin() {
        let nominee = Pubkey::new_unique();
        let mut config: Config = bytemuck::Zeroable::zeroed();
        config.set_next_admin(Some(nominee));
        assert_eq!(config.next_admin(), Some(&nominee));
        config.set_next_admin(None);
        assert_eq!(config.next_admin(), None);
    }

    fn chain_id(low: u8) -> ChainId {
        let mut chain_id = [0; 32];
        chain_id[31] = low;
        chain_id
    }

    #[test]
    fn set_chain_allowed_adds_and_removes_chains() {
        let first = chain_id(1);
        let second = chain_id(2);
        let mut config: Config = bytemuck::Zeroable::zeroed();
        config.set_chain_allowed(first, true).unwrap();
        config.set_chain_allowed(second, true).unwrap();
        assert!(config.is_chain_allowed(&first));
        assert_eq!(config.allowed_chain_ids(), vec![first, second]);
        config.set_chain_allowed(first, false).unwrap();
        assert!(!config.is_chain_allowed(&first));
        assert_eq!(config.allowed_chain_ids(), vec![second]);
    }

    #[test]
    fn set_chain_allowed_rejects_noops_and_a_full_set() {
        let absent = chain_id(MAX_ALLOWED_CHAINS + 1);
        let mut config: Config = bytemuck::Zeroable::zeroed();
        for low in 1..=MAX_ALLOWED_CHAINS {
            config.set_chain_allowed(chain_id(low), true).unwrap();
        }
        let before = config;
        for (chain_id, allowed, expected) in [
            (chain_id(1), true, ProxyError::NoConfigChange),
            (absent, false, ProxyError::NoConfigChange),
            (absent, true, ProxyError::AllowedChainsFull),
        ] {
            assert_eq!(
                error_code(config.set_chain_allowed(chain_id, allowed)),
                u32::from(expected)
            );
            assert_eq!(bytemuck::bytes_of(&config), bytemuck::bytes_of(&before));
        }
    }

    const CONFIG_ADDRESS_KINDS: [ConfigAddressKind; 3] = [
        ConfigAddressKind::GtVerifier,
        ConfigAddressKind::SrVerifier,
        ConfigAddressKind::Vault,
    ];

    #[test]
    fn set_address_sets_replaces_and_clears_each_kind_alone() {
        let mut config: Config = bytemuck::Zeroable::zeroed();
        let mut replacements = Vec::new();
        for kind in CONFIG_ADDRESS_KINDS {
            let first = Pubkey::new_unique();
            let second = Pubkey::new_unique();
            assert_eq!(config.set_address(kind, Some(first)).unwrap(), None);
            assert_eq!(config.address(kind), Some(&first));
            assert_eq!(config.set_address(kind, Some(second)).unwrap(), Some(first));
            replacements.push((kind, second));
        }
        for (kind, second) in &replacements {
            assert_eq!(config.address(*kind), Some(second));
        }
        for (index, (kind, second)) in replacements.iter().enumerate() {
            assert_eq!(config.set_address(*kind, None).unwrap(), Some(*second));
            assert_eq!(config.address(*kind), None);
            for (kind, second) in &replacements[index + 1..] {
                assert_eq!(config.address(*kind), Some(second));
            }
        }
    }

    #[test]
    fn set_address_rejects_zero_noops_and_shared_verifiers() {
        let gt_verifier = Pubkey::new_unique();
        let sr_verifier = Pubkey::new_unique();
        let mut config: Config = bytemuck::Zeroable::zeroed();
        config
            .set_address(ConfigAddressKind::GtVerifier, Some(gt_verifier))
            .unwrap();
        config
            .set_address(ConfigAddressKind::SrVerifier, Some(sr_verifier))
            .unwrap();
        let before = config;
        for (kind, address, expected) in [
            (
                ConfigAddressKind::GtVerifier,
                Some(DEFAULT_PUBKEY),
                ProxyError::InvalidConfigAddress,
            ),
            (
                ConfigAddressKind::GtVerifier,
                Some(gt_verifier),
                ProxyError::NoConfigChange,
            ),
            (ConfigAddressKind::Vault, None, ProxyError::NoConfigChange),
            (
                ConfigAddressKind::SrVerifier,
                Some(gt_verifier),
                ProxyError::VerifiersNotDistinct,
            ),
            (
                ConfigAddressKind::GtVerifier,
                Some(sr_verifier),
                ProxyError::VerifiersNotDistinct,
            ),
        ] {
            assert_eq!(
                error_code(config.set_address(kind, address)),
                u32::from(expected)
            );
            assert_eq!(bytemuck::bytes_of(&config), bytemuck::bytes_of(&before));
        }
    }

    #[test]
    fn set_address_accepts_released_verifiers_and_a_vault_equal_to_one() {
        const BUMP: u8 = 254;
        const GENESIS_HASH: GenesisHash = [0x11; 32];
        let store = Pubkey::new_unique();
        let admin = Pubkey::new_unique();
        let first = Pubkey::new_unique();
        let second = Pubkey::new_unique();
        let third = Pubkey::new_unique();
        let mut config: Config = bytemuck::Zeroable::zeroed();
        config.init(BUMP, store, GENESIS_HASH, admin);
        for (kind, address) in [
            (ConfigAddressKind::GtVerifier, Some(first)),
            (ConfigAddressKind::Vault, Some(first)),
            (ConfigAddressKind::GtVerifier, None),
            (ConfigAddressKind::SrVerifier, Some(first)),
            (ConfigAddressKind::GtVerifier, Some(second)),
            (ConfigAddressKind::SrVerifier, Some(third)),
            (ConfigAddressKind::GtVerifier, Some(first)),
        ] {
            config.set_address(kind, address).unwrap();
        }
        assert_eq!(config.gt_verifier(), Some(&first));
        assert_eq!(config.sr_verifier(), Some(&third));
        assert_eq!(config.vault(), Some(&first));
        assert_eq!(
            [config.gt_verifier, config.sr_verifier, config.vault],
            [first, third, first]
        );
        assert!(config.reserved.iter().all(|byte| *byte == 0));
        assert!(config.validate().unwrap());
        assert_eq!(config.store, store);
        assert_eq!(config.genesis_hash, GENESIS_HASH);
        assert_eq!(config.admin, admin);
        assert!(config.is_paused());
        assert_eq!(config.next_admin(), None);
        assert!(config.allowed_chain_ids().is_empty());
    }

    #[test]
    fn gt_buyback_is_configured_only_with_all_three_addresses() {
        const BUMP: u8 = 254;
        const GENESIS_HASH: GenesisHash = [0x11; 32];
        let mut config: Config = bytemuck::Zeroable::zeroed();
        config.init(
            BUMP,
            Pubkey::new_unique(),
            GENESIS_HASH,
            Pubkey::new_unique(),
        );
        assert!(!config.is_gt_buyback_configured());
        for unset in CONFIG_ADDRESS_KINDS {
            let mut partial = config;
            for kind in CONFIG_ADDRESS_KINDS {
                if kind != unset {
                    partial
                        .set_address(kind, Some(Pubkey::new_unique()))
                        .unwrap();
                }
            }
            assert_eq!(partial.address(unset), None);
            assert!(!partial.is_gt_buyback_configured());
        }
        for kind in CONFIG_ADDRESS_KINDS {
            config
                .set_address(kind, Some(Pubkey::new_unique()))
                .unwrap();
        }
        assert!(config.is_gt_buyback_configured());
    }

    fn proxy_with_nonce(nonce: u64) -> Proxy {
        let mut proxy: Proxy = bytemuck::Zeroable::zeroed();
        proxy.init(0, [0x42; EVM_ADDRESS_LEN]);
        proxy.next_nonce = nonce;
        proxy.reserved.fill(0xa5);
        proxy
    }

    fn assert_rejected(proxy: &mut Proxy, nonce: u64, expected: ProxyError) {
        let before = *proxy;
        let Error::AnchorError(error) = proxy.consume_next_nonce(nonce).unwrap_err() else {
            panic!("expected nonce error");
        };
        assert_eq!(error.error_code_number, u32::from(expected));
        assert_eq!(bytemuck::bytes_of(proxy), bytemuck::bytes_of(&before));
    }

    #[test]
    fn accepts_only_the_next_nonce() {
        const NEXT_NONCE: u64 = 7;
        let mut proxy = proxy_with_nonce(NEXT_NONCE);
        for nonce in [NEXT_NONCE - 1, NEXT_NONCE + 1] {
            assert_rejected(&mut proxy, nonce, ProxyError::InvalidIntentNonce);
        }
        let mut expected = proxy;
        proxy.consume_next_nonce(NEXT_NONCE).unwrap();
        expected.next_nonce = NEXT_NONCE + 1;
        assert_eq!(bytemuck::bytes_of(&proxy), bytemuck::bytes_of(&expected));
        assert_rejected(&mut proxy, NEXT_NONCE, ProxyError::InvalidIntentNonce);
    }

    #[test]
    fn stops_at_the_maximum_nonce() {
        let mut proxy = proxy_with_nonce(u64::MAX - 1);
        proxy.consume_next_nonce(u64::MAX - 1).unwrap();
        assert_eq!(proxy.next_nonce, u64::MAX);
        assert_rejected(&mut proxy, u64::MAX, ProxyError::NonceExhausted);
    }

    #[test]
    fn add_gt_quota_spent_accumulates_and_rejects_overflow() {
        const NEXT_NONCE: u64 = 7;
        const FIRST: u64 = 1_000;
        const SECOND: u64 = 2_500;
        const HEADROOM: u64 = 1;
        let mut proxy = proxy_with_nonce(NEXT_NONCE);
        let mut expected = proxy;
        proxy.add_gt_quota_spent(FIRST).unwrap();
        proxy.add_gt_quota_spent(SECOND).unwrap();
        expected.gt_quota_spent = FIRST + SECOND;
        assert_eq!(bytemuck::bytes_of(&proxy), bytemuck::bytes_of(&expected));

        proxy.gt_quota_spent = u64::MAX - HEADROOM;
        let before = proxy;
        assert_eq!(
            error_code(proxy.add_gt_quota_spent(HEADROOM + 1)),
            u32::from(ProxyError::GtQuotaSpentOverflow)
        );
        assert_eq!(bytemuck::bytes_of(&proxy), bytemuck::bytes_of(&before));
        proxy.add_gt_quota_spent(HEADROOM).unwrap();
        assert_eq!(proxy.gt_quota_spent, u64::MAX);
    }

    #[test]
    fn rent_shortfall_is_the_missing_rent_only() {
        const MINIMUM: u64 = 1_000;
        assert_eq!(rent_shortfall(MINIMUM, 0), MINIMUM);
        assert_eq!(rent_shortfall(MINIMUM, MINIMUM), 0);
        assert_eq!(rent_shortfall(MINIMUM, MINIMUM + 1), 0);
    }
}
