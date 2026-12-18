#![allow(deprecated)]

/// States.
pub mod states;

/// Instructions.
pub mod instructions;

/// Roles.
pub mod roles;

/// Constants.
pub mod constants;

use anchor_lang::prelude::*;
use gmsol_store::utils::CpiAuthenticate;
use instructions::*;

declare_id!("GTuvYD5SxkTq4FLG6JV1FQ5dkczr1AfgDcBHaFsBdtBg");

#[program]
pub mod gmsol_treasury {

    use super::*;

    /// Initialize a treasury [`Config`](crate::states::Config) account.
    pub fn initialize_config(ctx: Context<InitializeConfig>) -> Result<()> {
        instructions::initialize_config(ctx)
    }

    /// Set treasury vault config.
    ///
    /// # Warnings
    /// Each treasury vault config has its own GT Bank for a GT exchange window,
    /// and `prepare_gt_bank`, `sync_gt_bank_v2`, `confirm_gt_buyback`,
    /// `complete_gt_exchange` and `complete_gt_exchange_v2` only use the GT Bank
    /// of the active config. Note that a window can only be confirmed once, so
    /// if the config is switched before a window is confirmed, the funds held
    /// for that window by the GT Bank of another config are not included in the
    /// confirmation, and the window may be settled at zero if the GT Bank of the
    /// new config is empty. If the config is switched after a window is
    /// confirmed, the exchanges of that window cannot be completed until the
    /// config of their GT Bank is active again.
    #[access_control(CpiAuthenticate::only(&ctx, roles::TREASURY_ADMIN))]
    pub fn set_treasury_vault_config(ctx: Context<SetTreasuryVaultConfig>) -> Result<()> {
        instructions::unchecked_set_treasury_vault_config(ctx)
    }

    /// Set GT factor.
    #[access_control(CpiAuthenticate::only(&ctx, roles::TREASURY_ADMIN))]
    pub fn set_gt_factor(ctx: Context<UpdateConfig>, factor: u128) -> Result<()> {
        instructions::unchecked_set_gt_factor(ctx, factor)
    }

    /// Set buyback factor.
    #[access_control(CpiAuthenticate::only(&ctx, roles::TREASURY_ADMIN))]
    pub fn set_buyback_factor(ctx: Context<UpdateConfig>, factor: u128) -> Result<()> {
        instructions::unchecked_set_buyback_factor(ctx, factor)
    }

    /// Initialize a [`TreasuryVaultConfig`](crate::states::TreasuryVaultConfig) account.
    #[access_control(CpiAuthenticate::only(&ctx, roles::TREASURY_ADMIN))]
    pub fn initialize_treasury_vault_config(
        ctx: Context<InitializeTreasuryVaultConfig>,
        index: u16,
    ) -> Result<()> {
        instructions::unchecked_initialize_treasury_vault_config(ctx, index)
    }

    /// Insert a token to the given [`TreasuryVaultConfig`](crate::states::TreasuryVaultConfig) account.
    ///
    /// # Errors
    /// - The [`token`](InsertTokenToTreasuryVault::token) must not have been inserted.
    #[access_control(CpiAuthenticate::only(&ctx, roles::TREASURY_ADMIN))]
    pub fn insert_token_to_treasury_vault(ctx: Context<InsertTokenToTreasuryVault>) -> Result<()> {
        instructions::unchecked_insert_token_to_treasury_vault(ctx)
    }

    /// Remove a token from the given [`TreasuryVaultConfig`](crate::states::TreasuryVaultConfig) account.
    ///
    /// # Errors
    /// - The [`token`](RemoveTokenFromTreasuryVault::token) must have been inserted.
    #[access_control(CpiAuthenticate::only(&ctx, roles::TREASURY_ADMIN))]
    pub fn remove_token_from_treasury_vault(
        ctx: Context<RemoveTokenFromTreasuryVault>,
    ) -> Result<()> {
        instructions::unchecked_remove_token_from_treasury_vault(ctx)
    }

    /// Toggle a flag of the given token.
    ///
    /// # Arguments
    /// - `flag`: the flag to toggle.
    /// - `value`: the value to be changed to.
    ///
    /// # Errors.
    /// - The [`token`](ToggleTokenFlag::token) must be in the token list.
    /// - `flag` must be defined in [`TokenFlag`](crate::states::treasury::TokenFlag).
    #[access_control(CpiAuthenticate::only(&ctx, roles::TREASURY_ADMIN))]
    pub fn toggle_token_flag(
        ctx: Context<ToggleTokenFlag>,
        flag: String,
        value: bool,
    ) -> Result<()> {
        instructions::unchecked_toggle_token_flag(ctx, &flag, value)
    }

    /// Deposit to treasury vault.
    #[access_control(CpiAuthenticate::only(&ctx, roles::TREASURY_KEEPER))]
    pub fn deposit_to_treasury_vault(ctx: Context<DepositToTreasuryVault>) -> Result<()> {
        instructions::unchecked_deposit_to_treasury_vault(ctx)
    }

    /// Withdraw from treasury vault.
    #[access_control(CpiAuthenticate::only(&ctx, roles::TREASURY_WITHDRAWER))]
    pub fn withdraw_from_treasury_vault(
        ctx: Context<WithdrawFromTreasuryVault>,
        amount: u64,
        decimals: u8,
    ) -> Result<()> {
        instructions::unchecked_withdraw_from_treasury_vault(ctx, amount, decimals)
    }

    /// Confirm GT buyback.
    #[access_control(CpiAuthenticate::only(&ctx, roles::TREASURY_KEEPER))]
    pub fn confirm_gt_buyback<'info>(
        ctx: Context<'_, '_, 'info, 'info, ConfirmGtBuyback<'info>>,
    ) -> Result<()> {
        instructions::unchecked_confirm_gt_buyback(ctx)
    }

    /// Transfer the receiver permission to a new address.
    #[access_control(CpiAuthenticate::only(&ctx, roles::TREASURY_OWNER))]
    pub fn transfer_receiver(ctx: Context<TransferReceiver>) -> Result<()> {
        instructions::unchecked_transfer_receiver(ctx)
    }

    /// Set referral reward factors.
    #[access_control(CpiAuthenticate::only(&ctx, roles::TREASURY_ADMIN))]
    pub fn set_referral_reward(ctx: Context<SetReferralReward>, factors: Vec<u128>) -> Result<()> {
        instructions::unchecked_set_referral_reward(ctx, factors)
    }

    /// Claim fees.
    #[access_control(CpiAuthenticate::only(&ctx, roles::TREASURY_KEEPER))]
    pub fn claim_fees(ctx: Context<ClaimFees>, min_amount: u64) -> Result<()> {
        instructions::unchecked_claim_fees(ctx, min_amount)
    }

    /// Prepare GT Bank.
    #[access_control(CpiAuthenticate::only(&ctx, roles::TREASURY_KEEPER))]
    pub fn prepare_gt_bank(ctx: Context<PrepareGtBank>) -> Result<()> {
        instructions::unchecked_prepare_gt_bank(ctx)
    }

    /// Sync GT Bank.
    #[access_control(CpiAuthenticate::only(&ctx, roles::TREASURY_WITHDRAWER))]
    pub fn sync_gt_bank_v2(ctx: Context<SyncGtBank>) -> Result<u64> {
        SyncGtBank::invoke_unchecked(ctx)
    }

    /// Complete GT Exchange.
    pub fn complete_gt_exchange<'info>(
        ctx: Context<'_, '_, 'info, 'info, CompleteGtExchange<'info>>,
    ) -> Result<()> {
        instructions::complete_gt_exchange(ctx)
    }

    /// Complete a confirmed GT exchange for its owner, collecting rent in its receiver's collector.
    ///
    /// Close, payout and bank accounting are atomic. No separate rent receiver
    /// account is required; even an owner receiver uses its collector. The receiver
    /// may append Store's `claim_rent` to withdraw in the same transaction, or claim later.
    ///
    /// # Note
    /// For each GT Bank token, the owner receives the balance recorded in the GT Bank
    /// multiplied by the exchange's GT amount and divided by the remaining confirmed GT
    /// amount, rounded down. The remainders stay in the GT Bank for later completions, so
    /// the completion order decides which GT owners receive the rounding leftovers.
    ///
    /// # Errors
    /// - The rent collector must match the exchange's effective receiver and be system-owned.
    /// - Each associated token account of the [`owner`](CompleteGtExchangeV2::owner) that
    ///   receives a non-zero amount must be owned by the `owner`. An SPL Token associated token
    ///   account whose owner has been changed fails this check until its owner is set back.
    pub fn complete_gt_exchange_v2<'info>(
        ctx: Context<'_, '_, 'info, 'info, CompleteGtExchangeV2<'info>>,
    ) -> Result<()> {
        CompleteGtExchangeV2::invoke(ctx)
    }

    /// Create a swap.
    #[access_control(CpiAuthenticate::only(&ctx, roles::TREASURY_KEEPER))]
    pub fn create_swap_v2<'info>(
        ctx: Context<'_, '_, 'info, 'info, CreateSwapV2<'info>>,
        nonce: [u8; 32],
        swap_path_length: u8,
        swap_in_amount: u64,
        min_swap_out_amount: Option<u64>,
        callback_version: Option<u8>,
    ) -> Result<()> {
        CreateSwapV2::invoke_unchecked(
            ctx,
            nonce,
            swap_path_length,
            swap_in_amount,
            min_swap_out_amount,
            callback_version,
        )
    }

    /// Cancel a swap.
    #[access_control(CpiAuthenticate::only(&ctx, roles::TREASURY_KEEPER))]
    pub fn cancel_swap(ctx: Context<CancelSwap>) -> Result<()> {
        instructions::unchecked_cancel_swap(ctx)
    }
}

#[cfg(not(feature = "no-entrypoint"))]
gmsol_utils::security_txt!("GMX-Solana Treasury Program");
