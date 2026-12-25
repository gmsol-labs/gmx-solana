//! Order accounts, the parameters that create and update them, and the
//! invariants the builder fee mechanism upholds.
//!
//! # Builder fee invariants
//!
//! A builder fee is a share of an order's output paid to the interface that
//! built the order. The mechanism is spread over several instructions and two
//! execution paths, so the properties it guarantees are stated here once rather
//! than left implicit at the sites that enforce them. Comments elsewhere refer
//! to these by name.
//!
//! The moving parts: a builder advertises a factor on its own User Account
//! (`set_builder_fee_factor`); the order's owner checkpoints that builder and
//! factor onto a pending order (`set_builder_fee`), which is the authorization;
//! execution charges against the checkpoint and routes the amount into the
//! order's final output token escrow; `settle_builder_fee` moves it to the
//! builder and zeroes the record.
//!
//! ## Conservation
//!
//! The amount charged, the amount recorded on the order, the tokens in the
//! escrow and the amounts on the events all agree.
//!
//! ## Coverage
//!
//! From the moment a fee is recorded until it is settled, the escrow holds at
//! least the recorded amount.
//!
//! ## Authorization
//!
//! An order is never charged a fee its owner did not authorize, and never at a
//! factor other than the one authorized.
//!
//! ## Boundedness
//!
//! A charge never exceeds what the order can pay, and no factor above the cap
//! in force at checkpoint time is ever checkpointed.
//!
//! ## Delivery
//!
//! A settled fee reaches the checkpointed builder and nobody else, and an order
//! cannot be closed while a fee is still owed.
//!
//! ## Isolation
//!
//! With no builder fee set, an order behaves as it did before the mechanism
//! existed, and market-level accounting is untouched.
//!
//! ## Liveness
//!
//! Nothing the protocol controls can block settlement or keep an order from
//! eventually being closed, and disabling the mechanism strands nothing already
//! owed.
//!
//! ### Known exception: a frozen claim vault
//!
//! Liveness does not hold against the fee token's freeze authority. Settlement
//! must transfer into the builder's claim vault, SPL Token rejects a transfer
//! into a frozen account before it reads the amount, and the close guard under
//! `Delivery` lifts only once the fee is settled. A claim vault is the
//! associated token account of one mint owned by the builder's User Account,
//! so freezing it leaves unclosable every executed-but-unclosed order that
//! owes that builder a fee in that mint, for as long as the freeze stands.
//! Orders owing the same builder in another mint are unaffected. Nothing in
//! the protocol can lift that block at any privilege level short of a program
//! upgrade; only the freeze authority itself can, by thawing the vault.
//!
//! The impact falls on the order owners whose escrows are held, not on the
//! frozen builder, and every escrow on the order is held rather than the fee
//! alone: for a decrease order that is the whole position payout, which may be
//! split between the final output token escrow and the pnl token's.
//!
//! Accepted rather than fixed for now, on the judgement that a claim vault is
//! an unlikely target, belonging to a program-derived address rather than to a
//! wallet. That is a claim about likelihood and not about capability: a freeze
//! applies to the token account whoever its authority is, and the vault's
//! address is derivable from the builder it belongs to. The intended remedy is
//! a governance waiver of a fee owed to a given builder, which restores
//! closability without letting the freeze authority decide who
//! is paid.

use anchor_lang::prelude::*;
use borsh::{BorshDeserialize, BorshSerialize};
use gmsol_model::{
    action::decrease_position::{DecreasePositionReport, DecreasePositionSwapType},
    price::Price,
};
use gmsol_utils::{
    order::{OrderFlag, MAX_ORDER_FLAGS},
    InitSpace as _,
};

use crate::{
    events::{EventEmitter, GtUpdated, OrderRemoved},
    utils::pubkey::optional_address,
    CoreError,
};

use super::{
    common::{
        action::{Action, ActionHeader, ActionSigner, Closable},
        swap::SwapActionParams,
        token::TokenAndAccount,
    },
    gt::GtState,
    user::UserHeader,
    Oracle, Seed, Store,
};

pub use gmsol_utils::order::{OrderKind, OrderSide};

gmsol_utils::flags!(OrderFlag, MAX_ORDER_FLAGS, u8);

/// Update Order Params.
///
/// CHECK: the field set is pinned, and adding a field to it is a security decision.
///
/// A reachable builder fee factor would change what an order owes after its owner
/// authorized it, and a reachable swap type would let a checkpointed order be flipped
/// to [`DecreasePositionSwapType::CollateralToPnlToken`], which empties the bucket the
/// fee is taken from. `update_order_params_field_set_is_pinned` fails the build if
/// either is added.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, InitSpace, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "debug", derive(Debug))]
pub struct UpdateOrderParams {
    /// Size delta in USD.
    pub size_delta_value: Option<u128>,
    /// Acceptable price.
    pub acceptable_price: Option<u128>,
    /// Trigger price.
    pub trigger_price: Option<u128>,
    /// Min output amount.
    pub min_output: Option<u128>,
    /// Valid from this timestamp.
    pub valid_from_ts: Option<i64>,
}

impl UpdateOrderParams {
    /// Is empty.
    pub fn is_empty(&self) -> bool {
        self.size_delta_value.is_none()
            && self.acceptable_price.is_none()
            && self.trigger_price.is_none()
            && self.min_output.is_none()
            && self.valid_from_ts.is_none()
    }
}

/// Transfer Out.
#[zero_copy]
#[cfg_attr(feature = "debug", derive(derive_more::Debug))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(BorshSerialize, BorshDeserialize, Default, InitSpace)]
pub struct TransferOut {
    /// Executed.
    executed: u8,
    #[cfg_attr(feature = "debug", debug(skip))]
    padding_0: [u8; 7],
    /// Final output token.
    pub final_output_token: u64,
    /// Secondary output token.
    pub secondary_output_token: u64,
    /// Long token.
    pub long_token: u64,
    /// Short token.
    pub short_token: u64,
    /// Long token amount for claimable account of user.
    pub long_token_for_claimable_account_of_user: u64,
    /// Short token amount for claimable account of user.
    pub short_token_for_claimable_account_of_user: u64,
    /// Long token amount for claimable account of holding.
    pub long_token_for_claimable_account_of_holding: u64,
    /// Short token amount for claimable account of holding.
    pub short_token_for_claimable_account_of_holding: u64,
}

#[cfg(test)]
impl From<crate::events::EventTransferOut> for TransferOut {
    fn from(event: crate::events::EventTransferOut) -> Self {
        let crate::events::EventTransferOut {
            executed,
            padding_0,
            final_output_token,
            secondary_output_token,
            long_token,
            short_token,
            long_token_for_claimable_account_of_user,
            short_token_for_claimable_account_of_user,
            long_token_for_claimable_account_of_holding,
            short_token_for_claimable_account_of_holding,
        } = event;

        Self {
            executed,
            padding_0,
            final_output_token,
            secondary_output_token,
            long_token,
            short_token,
            long_token_for_claimable_account_of_user,
            short_token_for_claimable_account_of_user,
            long_token_for_claimable_account_of_holding,
            short_token_for_claimable_account_of_holding,
        }
    }
}

/// Receiver Kind.
pub enum CollateralReceiver {
    Collateral,
    ClaimableForHolding,
    ClaimableForUser,
}

impl TransferOut {
    const EXECUTED: u8 = u8::MAX;
    const NOT_EXECUTED: u8 = 0;

    /// Return whether the order is executed.
    pub fn executed(&self) -> bool {
        !self.executed == Self::NOT_EXECUTED
    }

    /// Return whether the output for user is empty.
    pub fn is_user_output_empty(&self) -> bool {
        self.final_output_token == 0
            && self.secondary_output_token == 0
            && self.long_token == 0
            && self.short_token == 0
            && self.long_token_for_claimable_account_of_user == 0
            && self.short_token_for_claimable_account_of_user == 0
    }

    pub(crate) fn set_executed(&mut self, executed: bool) -> &mut Self {
        self.executed = if executed {
            Self::EXECUTED
        } else {
            Self::NOT_EXECUTED
        };
        self
    }

    pub(crate) fn new_failed() -> Self {
        Self {
            executed: Self::NOT_EXECUTED,
            ..Default::default()
        }
    }

    pub(crate) fn total_long_token_amount(&self) -> Result<u64> {
        self.long_token
            .checked_add(self.long_token_for_claimable_account_of_user)
            .and_then(|a| a.checked_add(self.long_token_for_claimable_account_of_holding))
            .ok_or_else(|| error!(CoreError::TokenAmountOverflow))
    }

    pub(crate) fn total_short_token_amount(&self) -> Result<u64> {
        self.short_token
            .checked_add(self.short_token_for_claimable_account_of_user)
            .and_then(|a| a.checked_add(self.short_token_for_claimable_account_of_holding))
            .ok_or_else(|| error!(CoreError::TokenAmountOverflow))
    }

    pub(crate) fn transfer_out(&mut self, is_secondary: bool, amount: u64) -> Result<()> {
        if amount == 0 {
            return Ok(());
        }
        if is_secondary {
            self.secondary_output_token = self
                .secondary_output_token
                .checked_add(amount)
                .ok_or_else(|| error!(CoreError::TokenAmountOverflow))?;
        } else {
            self.final_output_token = self
                .final_output_token
                .checked_add(amount)
                .ok_or_else(|| error!(CoreError::TokenAmountOverflow))?;
        }
        Ok(())
    }

    pub(crate) fn transfer_out_funding_amounts(
        &mut self,
        long_amount: &u128,
        short_amount: &u128,
    ) -> Result<()> {
        self.transfer_out_collateral(
            true,
            CollateralReceiver::Collateral,
            (*long_amount)
                .try_into()
                .map_err(|_| error!(CoreError::TokenAmountOverflow))?,
        )?;
        self.transfer_out_collateral(
            false,
            CollateralReceiver::Collateral,
            (*short_amount)
                .try_into()
                .map_err(|_| error!(CoreError::TokenAmountOverflow))?,
        )?;
        Ok(())
    }

    pub(crate) fn process_claimable_collateral_for_decrease(
        &mut self,
        report: &DecreasePositionReport<u128, i128>,
    ) -> Result<()> {
        let for_holding = report.claimable_collateral_for_holding();
        require!(
            *for_holding.output_token_amount() == 0,
            CoreError::ClaimableCollateralForHoldingCannotBeInOutputTokens,
        );

        let is_output_token_long = report.is_output_token_long();
        let is_secondary_token_long = report.is_secondary_output_token_long();

        let secondary_amount = (*for_holding.secondary_output_token_amount())
            .try_into()
            .map_err(|_| error!(CoreError::TokenAmountOverflow))?;
        self.transfer_out_collateral(
            is_secondary_token_long,
            CollateralReceiver::ClaimableForHolding,
            secondary_amount,
        )?;

        let for_user = report.claimable_collateral_for_user();
        self.transfer_out_collateral(
            is_output_token_long,
            CollateralReceiver::ClaimableForUser,
            (*for_user.output_token_amount())
                .try_into()
                .map_err(|_| error!(CoreError::TokenAmountOverflow))?,
        )?;
        self.transfer_out_collateral(
            is_secondary_token_long,
            CollateralReceiver::ClaimableForUser,
            (*for_user.secondary_output_token_amount())
                .try_into()
                .map_err(|_| error!(CoreError::TokenAmountOverflow))?,
        )?;
        Ok(())
    }

    pub(crate) fn transfer_out_collateral(
        &mut self,
        is_long: bool,
        to: CollateralReceiver,
        amount: u64,
    ) -> Result<()> {
        if amount == 0 {
            return Ok(());
        }
        match to {
            CollateralReceiver::Collateral => {
                if is_long {
                    self.long_token = self
                        .long_token
                        .checked_add(amount)
                        .ok_or_else(|| error!(CoreError::TokenAmountOverflow))?;
                } else {
                    self.short_token = self
                        .short_token
                        .checked_add(amount)
                        .ok_or_else(|| error!(CoreError::TokenAmountOverflow))?;
                }
            }
            CollateralReceiver::ClaimableForHolding => {
                if is_long {
                    self.long_token_for_claimable_account_of_holding = self
                        .long_token_for_claimable_account_of_holding
                        .checked_add(amount)
                        .ok_or_else(|| error!(CoreError::TokenAmountOverflow))?;
                } else {
                    self.short_token_for_claimable_account_of_holding = self
                        .short_token_for_claimable_account_of_holding
                        .checked_add(amount)
                        .ok_or_else(|| error!(CoreError::TokenAmountOverflow))?;
                }
            }
            CollateralReceiver::ClaimableForUser => {
                if is_long {
                    self.long_token_for_claimable_account_of_user = self
                        .long_token_for_claimable_account_of_user
                        .checked_add(amount)
                        .ok_or_else(|| error!(CoreError::TokenAmountOverflow))?;
                } else {
                    self.short_token_for_claimable_account_of_user = self
                        .short_token_for_claimable_account_of_user
                        .checked_add(amount)
                        .ok_or_else(|| error!(CoreError::TokenAmountOverflow))?;
                }
            }
        }
        Ok(())
    }
}

/// The owner's GT rank recorded for the order fee discount when an order is
/// created or its update is requested. Referral status is not recorded: a
/// referrer can only be set once, and having one can only increase the discount.
#[zero_copy]
#[cfg_attr(feature = "debug", derive(derive_more::Debug))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct OrderFeeDiscountRank {
    /// `0` if no rank is recorded, `1` if `rank` is. An order without one uses
    /// the owner's current rank.
    version: u8,
    /// The recorded GT rank.
    rank: u8,
    #[cfg_attr(feature = "debug", debug(skip))]
    padding_0: [u8; 6],
}

impl OrderFeeDiscountRank {
    const VERSION: u8 = 1;

    pub(crate) fn new(rank: u8) -> Self {
        Self {
            version: Self::VERSION,
            rank,
            padding_0: [0; 6],
        }
    }

    /// Get the recorded rank, if one is recorded.
    pub(crate) fn rank(&self) -> Option<u8> {
        (self.version == Self::VERSION).then_some(self.rank)
    }
}

/// Order.
#[account(zero_copy)]
#[cfg_attr(feature = "debug", derive(derive_more::Debug))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Order {
    /// Action header.
    pub(crate) header: ActionHeader,
    /// Market token.
    pub(crate) market_token: Pubkey,
    /// Token accounts.
    pub(crate) tokens: OrderTokenAccounts,
    /// Swap params.
    pub(crate) swap: SwapActionParams,
    #[cfg_attr(feature = "debug", debug(skip))]
    padding_0: [u8; 4],
    /// Order params.
    pub(crate) params: OrderActionParams,
    pub(crate) gt_reward: u64,
    /// The builder fee amount charged so far, pending settlement.
    pub(crate) builder_fee_amount: u64,
    /// The builder attached to this order, at order creation time. The
    /// default (zero) [`Pubkey`] means no builder is attached.
    pub(crate) builder: Pubkey,
    /// The builder's fee factor, snapshotted when the builder fee is set.
    pub(crate) builder_fee_factor: u128,
    /// The owner's GT rank recorded when the order was created or its last
    /// applied update was requested. `update_order_v2` keeps it.
    pub(crate) fee_discount_rank: OrderFeeDiscountRank,
    #[cfg_attr(feature = "debug", debug(skip))]
    #[cfg_attr(feature = "serde", serde(with = "serde_bytes"))]
    reserved: [u8; 72],
}

impl Seed for Order {
    /// Seed.
    const SEED: &'static [u8] = b"order";
}

impl gmsol_utils::InitSpace for Order {
    const INIT_SPACE: usize = std::mem::size_of::<Self>();
}

impl Action for Order {
    const MIN_EXECUTION_LAMPORTS: u64 = 300_000;

    fn header(&self) -> &ActionHeader {
        &self.header
    }
}

impl Closable for Order {
    type ClosedEvent = OrderRemoved;

    fn to_closed_event(&self, address: &Pubkey, reason: &str) -> Result<Self::ClosedEvent> {
        OrderRemoved::new(
            self.header.id,
            self.header.store,
            *address,
            self.params.kind()?,
            self.market_token,
            self.header.owner,
            self.header.action_state()?,
            reason,
        )
    }
}

impl Order {
    /// Install the GT rank recorded with an applied update, if it has one.
    pub(crate) fn apply_requested_fee_discount_rank(
        &mut self,
        fee_discount_rank: OrderFeeDiscountRank,
    ) {
        if fee_discount_rank.rank().is_some() {
            self.fee_discount_rank = fee_discount_rank;
        }
    }

    /// Get the GT rank for the order fee discount: the recorded rank of an
    /// owner's increase or decrease order while the delay is not zero, if it is
    /// one of the configured ranks, and the owner's current rank otherwise.
    pub(crate) fn order_fee_discount_rank(
        &self,
        request_change_delay: u64,
        gt: &GtState,
        current_rank: u8,
    ) -> Result<u8> {
        if request_change_delay != 0 && self.params.kind()?.is_user_initiated_position() {
            if let Some(rank) = self
                .fee_discount_rank
                .rank()
                .filter(|rank| gt.is_valid_rank(*rank))
            {
                return Ok(rank);
            }
        }
        Ok(current_rank)
    }

    /// Get rent for position cut.
    pub(crate) fn position_cut_rent(is_pure: bool, include_execution_fee: bool) -> Result<u64> {
        use anchor_spl::token::TokenAccount;

        let rent = Rent::get()?;
        let amount = rent.minimum_balance(Self::INIT_SPACE + 8)
            + rent.minimum_balance(TokenAccount::LEN) * if is_pure { 1 } else { 2 }
            + if include_execution_fee {
                Self::MIN_EXECUTION_LAMPORTS
            } else {
                0
            };

        Ok(amount)
    }

    /// Get signer.
    pub fn signer(&self) -> ActionSigner {
        self.header.signer(Self::SEED)
    }

    /// Validate that current timestamp >= `valid_from_ts`.
    pub fn validate_valid_from_ts(&self) -> Result<()> {
        if self.params.kind()?.is_market() {
            return Ok(());
        }
        require_gte!(Clock::get()?.unix_timestamp, self.params.valid_from_ts);
        Ok(())
    }

    /// Validate trigger price.
    pub fn validate_trigger_price(&self, index_price: &Price<u128>) -> Result<()> {
        let params = &self.params;
        let kind = params.kind()?;
        let is_long = params.side()?.is_long();
        let trigger_price = &params.trigger_price;
        match kind {
            OrderKind::LimitIncrease => {
                if is_long {
                    require_gte!(
                        trigger_price,
                        index_price.pick_price(true),
                        CoreError::InvalidTriggerPrice
                    );
                } else {
                    require_gte!(
                        index_price.pick_price(false),
                        trigger_price,
                        CoreError::InvalidTriggerPrice
                    );
                }
            }
            OrderKind::LimitDecrease => {
                if is_long {
                    require_gte!(
                        index_price.pick_price(false),
                        trigger_price,
                        CoreError::InvalidTriggerPrice
                    );
                } else {
                    require_gte!(
                        trigger_price,
                        index_price.pick_price(true),
                        CoreError::InvalidTriggerPrice
                    );
                }
            }
            OrderKind::StopLossDecrease => {
                if is_long {
                    require_gte!(
                        trigger_price,
                        index_price.pick_price(false),
                        CoreError::InvalidTriggerPrice
                    );
                } else {
                    require_gte!(
                        index_price.pick_price(true),
                        trigger_price,
                        CoreError::InvalidTriggerPrice
                    );
                }
            }
            OrderKind::LimitSwap => {
                // NOTE: For limit swap orders, the trigger price can be substituted by the min output amount,
                // so validation is not required. In fact, we should prohibit the creation of limit swap orders
                // with a trigger price.
            }
            OrderKind::MarketSwap
            | OrderKind::MarketIncrease
            | OrderKind::MarketDecrease
            | OrderKind::Liquidation
            | OrderKind::AutoDeleveraging => {}
            _ => return err!(CoreError::UnknownOrderKind),
        }

        Ok(())
    }

    /// Validate output amount.
    pub fn validate_output_amount(&self, output_amount: u128) -> Result<()> {
        require_gte!(
            output_amount,
            self.params.min_output,
            CoreError::InsufficientOutputAmount
        );
        Ok(())
    }

    #[inline(never)]
    pub(crate) fn validate_decrease_output_amounts(
        &self,
        oracle: &Oracle,
        output_token: &Pubkey,
        output_amount: u64,
        secondary_output_token: &Pubkey,
        secondary_output_amount: u64,
    ) -> Result<()> {
        let mut total = 0u128;
        {
            let price = oracle.get_primary_price(output_token, false)?.min;
            let output_value = u128::from(output_amount).saturating_mul(price);
            total = total.saturating_add(output_value);
        }
        {
            let price = oracle.get_primary_price(secondary_output_token, false)?.min;
            let output_value = u128::from(secondary_output_amount).saturating_mul(price);
            total = total.saturating_add(output_value);
        }

        // We use the `min_output_amount` as min output value.
        self.validate_output_amount(total)?;
        Ok(())
    }

    /// Get secondary output token (pnl token).
    pub fn secondary_output_token(&self) -> Result<Pubkey> {
        if self.params.side()?.is_long() {
            self.tokens.long_token.token()
        } else {
            self.tokens.short_token.token()
        }
        .ok_or_else(|| error!(CoreError::MissingPoolTokens))
    }

    /// Get order params.
    pub fn params(&self) -> &OrderActionParams {
        &self.params
    }

    /// Get order params mutably.
    pub(crate) fn params_mut(&mut self) -> &mut OrderActionParams {
        &mut self.params
    }

    /// Get swap params.
    pub fn swap(&self) -> &SwapActionParams {
        &self.swap
    }

    /// Get market token.
    pub fn market_token(&self) -> &Pubkey {
        &self.market_token
    }

    /// Get token accounts.
    pub fn tokens(&self) -> &OrderTokenAccounts {
        &self.tokens
    }

    /// Get the builder attached to this order, if any.
    pub fn builder(&self) -> Option<&Pubkey> {
        optional_address(&self.builder)
    }

    /// Get the builder's fee factor, snapshotted when the builder fee is set.
    pub fn builder_fee_factor(&self) -> u128 {
        self.builder_fee_factor
    }

    /// Get the builder fee amount charged so far, pending settlement.
    pub fn builder_fee_amount(&self) -> u64 {
        self.builder_fee_amount
    }

    /// The amount pending settlement after charging `amount` on top of it.
    ///
    /// Accumulates rather than overwrites: the field is the total charged
    /// so far, and `settle_builder_fee` is what zeroes it once the amount
    /// has been paid out to the builder.
    ///
    /// Split from the write so the overflow check can run while the
    /// execution is still discardable, leaving [`Self::set_builder_fee_amount`]
    /// infallible.
    pub(crate) fn builder_fee_amount_after(&self, amount: u64) -> Result<u64> {
        self.builder_fee_amount
            .checked_add(amount)
            .ok_or_else(|| error!(CoreError::TokenAmountOverflow))
    }

    /// Record a builder fee amount charged during execution.
    ///
    /// CHECK: `amount` must come from [`Self::builder_fee_amount_after`], which
    /// is where the overflow check lives, and the caller must have routed the
    /// charged amount into the order's final output token escrow, since
    /// settlement pays the recorded amount out of that escrow. This account is
    /// not revertible, so the write must come after everything that can still
    /// fail; it is infallible so that it can be that last step.
    pub(crate) fn set_builder_fee_amount(&mut self, amount: u64) {
        self.builder_fee_amount = amount;
    }

    /// Checkpoint a builder and its fee factor onto this order.
    ///
    /// The only writer of either field. Every validation the checkpoint depends
    /// on (owner, order state and kind, the factor against both the builder's
    /// advertised rate and the store cap, the fee output token) belongs to the
    /// caller: this records an already authorized decision and trusts it.
    ///
    /// Overwriting is intentional, and is the whole of the re-checkpointing
    /// behavior: no other code path touches these fields, so between two calls
    /// the checkpoint cannot change.
    ///
    /// The checkpoint moves the order's price bounds to `clock`. A market order,
    /// or any order while `delayed` (the store's request change delay is not
    /// zero), accepts it only in the slot it was created or last updated in.
    pub(crate) fn set_builder_fee(
        &mut self,
        builder: Pubkey,
        factor: u128,
        clock: &Clock,
        delayed: bool,
    ) -> Result<()> {
        // For market orders, or while a request change delay is set, nobody
        // should be able to change an order's execution conditions through
        // `set_builder_fee`. Refusing a checkpoint outside `updated_at_slot`
        // mitigates two immediate changes to them:
        // - moving `updated_at` and `updated_at_slot`, which postpones when
        //   the order can execute and shifts the prices it may use;
        // - changing the builder fee, which changes the position's collateral
        //   or the output checked against the order's `min_output`.
        //
        // The `updated_at_slot` of a non-market order can change, and in that
        // slot a checkpoint still passes this check and can change the
        // execution conditions again. This is usually acceptable: two changes
        // in the same slot leave little room for abuse, and where there is
        // some, allowing only the creation slot would not remove it entirely.
        if self.params.kind()?.is_market() || delayed {
            require_eq!(
                self.header.updated_at_slot,
                clock.slot,
                CoreError::PreconditionsAreNotMet
            );
        }

        self.builder = builder;
        self.builder_fee_factor = factor;
        self.header.updated_at = clock.unix_timestamp;
        self.header.updated_at_slot = clock.slot;
        Ok(())
    }

    /// Process GT.
    /// CHECK: the order must have been successfully executed.
    #[inline(never)]
    pub(crate) fn unchecked_process_gt(
        &mut self,
        store: &mut Store,
        user: &mut UserHeader,
        paid_fee_value: u128,
        event_emitter: &EventEmitter,
    ) -> Result<()> {
        if paid_fee_value == 0 {
            msg!("[GT] GT is not minted unless an order fee is paid");
            return Ok(());
        }

        // Ignore the overflowed value.
        let next_paid_fee_value = user.gt.paid_fee_value().saturating_add(paid_fee_value);
        let minted_fee_value = user.gt.minted_fee_value();

        require_gte!(
            next_paid_fee_value,
            minted_fee_value,
            CoreError::InvalidUserAccount
        );

        let value_to_mint_for = next_paid_fee_value.saturating_sub(minted_fee_value);

        let (minted, delta_minted_value, minting_cost) =
            store.gt().get_mint_amount(value_to_mint_for)?;

        let next_minted_value = minted_fee_value
            .checked_add(delta_minted_value)
            .ok_or_else(|| error!(CoreError::ValueOverflow))?;

        store.gt_mut().mint_to(user, minted)?;

        self.gt_reward = minted;
        user.gt.paid_fee_value = next_paid_fee_value;
        user.gt.minted_fee_value = next_minted_value;

        event_emitter
            .emit_cpi(&GtUpdated::minted(
                minting_cost,
                minted,
                store.gt(),
                Some(user),
            ))
            .expect("failed to emit GT minted event");

        Ok(())
    }

    pub(crate) fn update(&mut self, id: u64, params: &UpdateOrderParams) -> Result<()> {
        self.validate_update(params)?;

        self.header.id = id;
        self.apply_update(params);
        self.header.updated()?;

        Ok(())
    }

    /// Validate an update of the order with `params`.
    pub(crate) fn validate_update(&self, params: &UpdateOrderParams) -> Result<()> {
        let current = &self.params;
        require!(current.is_updatable()?, CoreError::InvalidArgument);
        require!(!params.is_empty(), CoreError::InvalidArgument);
        if let Some(min_output) = params.min_output {
            if matches!(current.kind()?, OrderKind::LimitSwap) {
                require_neq!(min_output, 0, CoreError::InvalidArgument);
            }
        }
        Ok(())
    }

    /// CHECK: `params` must have passed [`Self::validate_update`].
    fn apply_update(&mut self, params: &UpdateOrderParams) {
        let current = &mut self.params;

        if let Some(size_delta_value) = params.size_delta_value {
            current.size_delta_value = size_delta_value;
        }

        if let Some(acceptable_price) = params.acceptable_price {
            current.acceptable_price = acceptable_price;
        }

        if let Some(trigger_price) = params.trigger_price {
            current.trigger_price = trigger_price;
        }

        if let Some(min_output) = params.min_output {
            current.min_output = min_output;
        }

        if let Some(ts) = params.valid_from_ts {
            current.valid_from_ts = ts;
        }
    }

    /// Apply an update the owner requested.
    ///
    /// The price bounds move to `clock`, the time the update is applied, so that
    /// no price known before it can execute the order with the new parameters.
    pub(crate) fn apply_requested_update(
        &mut self,
        id: u64,
        params: &UpdateOrderParams,
        clock: &Clock,
    ) -> Result<()> {
        self.validate_update(params)?;

        self.header.id = id;
        self.apply_update(params);
        self.header.updated_at = clock.unix_timestamp;
        self.header.updated_at_slot = clock.slot;

        Ok(())
    }
}

/// Token accounts for Order.
#[zero_copy]
#[cfg_attr(feature = "debug", derive(derive_more::Debug))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct OrderTokenAccounts {
    /// Initial collateral.
    pub(crate) initial_collateral: TokenAndAccount,
    /// Final output token.
    pub(crate) final_output_token: TokenAndAccount,
    /// Long token.
    pub(crate) long_token: TokenAndAccount,
    /// Short token.
    pub(crate) short_token: TokenAndAccount,
    #[cfg_attr(feature = "debug", debug(skip))]
    #[cfg_attr(feature = "serde", serde(with = "serde_bytes"))]
    reserved: [u8; 128],
}

impl OrderTokenAccounts {
    /// Get initial collateral token info.
    ///
    /// Only available for increase and swap orders.
    pub fn initial_collateral(&self) -> &TokenAndAccount {
        &self.initial_collateral
    }

    /// Get final output token info.
    ///
    /// Always initialized for decrease and swap orders. For increase orders it
    /// is initialized only when the creation request provided the final output
    /// token escrow, so read [`TokenAndAccount::token`] rather than infer
    /// availability from the order's kind.
    pub fn final_output_token(&self) -> &TokenAndAccount {
        &self.final_output_token
    }

    /// Get long token info.
    ///
    /// Only available for increase and decrease orders.
    pub fn long_token(&self) -> &TokenAndAccount {
        &self.long_token
    }

    /// Get short token info.
    ///
    //// Only available for increase and decrease orders.
    pub fn short_token(&self) -> &TokenAndAccount {
        &self.short_token
    }
}

/// Order params.
#[zero_copy]
#[cfg_attr(feature = "debug", derive(derive_more::Debug))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct OrderActionParams {
    /// Kind.
    kind: u8,
    /// Order side.
    side: u8,
    /// Decrease position swap type.
    decrease_position_swap_type: u8,
    /// Order flags.
    flags: OrderFlagContainer,
    #[cfg_attr(feature = "debug", debug(skip))]
    padding_1: [u8; 4],
    /// Collateral/Output token.
    pub(crate) collateral_token: Pubkey,
    /// Position address.
    position: Pubkey,
    /// Initial collateral delta amount.
    pub(crate) initial_collateral_delta_amount: u64,
    /// Size delta value.
    pub(crate) size_delta_value: u128,
    /// Min output amount or value.
    /// - Used as amount for swap orders.
    /// - Used as value for decrease position orders.
    min_output: u128,
    /// Trigger price (in unit price).
    pub(crate) trigger_price: u128,
    /// Acceptable price (in unit price).
    pub(crate) acceptable_price: u128,
    pub(crate) valid_from_ts: i64,
    #[cfg_attr(feature = "debug", debug(skip))]
    padding_2: [u8; 8],
    #[cfg_attr(feature = "debug", debug(skip))]
    #[cfg_attr(feature = "serde", serde(with = "serde_bytes"))]
    reserved: [u8; 64],
}

impl OrderActionParams {
    const DEFAULT_VALID_FROM_TS: i64 = 0;

    pub(crate) fn init_swap(
        &mut self,
        kind: OrderKind,
        collateral_token: Pubkey,
        swap_in_amount: u64,
        min_output: Option<u128>,
        valid_from_ts: Option<i64>,
    ) -> Result<()> {
        self.kind = kind.into();
        self.collateral_token = collateral_token;
        self.initial_collateral_delta_amount = swap_in_amount;
        match kind {
            OrderKind::MarketSwap => {
                self.min_output = min_output.unwrap_or(0);
                self.valid_from_ts = Self::DEFAULT_VALID_FROM_TS;
            }
            OrderKind::LimitSwap => {
                let Some(min_output) = min_output else {
                    return err!(CoreError::InvalidMinOutputAmount);
                };
                require!(min_output != 0, CoreError::Internal);
                self.min_output = min_output;

                self.valid_from_ts = valid_from_ts.unwrap_or(Self::DEFAULT_VALID_FROM_TS);
            }
            _ => {
                return err!(CoreError::Internal);
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn init_increase(
        &mut self,
        is_long: bool,
        kind: OrderKind,
        position: Pubkey,
        collateral_token: Pubkey,
        initial_collateral_delta_amount: u64,
        size_delta_value: u128,
        trigger_price: Option<u128>,
        acceptable_price: Option<u128>,
        min_output: Option<u128>,
        valid_from_ts: Option<i64>,
    ) -> Result<()> {
        self.kind = kind.into();
        self.side = if is_long {
            OrderSide::Long
        } else {
            OrderSide::Short
        }
        .into();
        self.collateral_token = collateral_token;
        self.initial_collateral_delta_amount = initial_collateral_delta_amount;
        self.size_delta_value = size_delta_value;
        self.position = position;
        self.min_output = min_output.unwrap_or(0);
        match acceptable_price {
            Some(price) => {
                self.acceptable_price = price;
            }
            None => {
                if is_long {
                    self.acceptable_price = u128::MAX;
                } else {
                    self.acceptable_price = u128::MIN;
                }
            }
        }
        match kind {
            OrderKind::MarketIncrease => {
                require!(trigger_price.is_none(), CoreError::InvalidTriggerPrice);
                self.valid_from_ts = Self::DEFAULT_VALID_FROM_TS;
            }
            OrderKind::LimitIncrease => {
                let Some(price) = trigger_price else {
                    return err!(CoreError::InvalidTriggerPrice);
                };
                self.trigger_price = price;
                self.valid_from_ts = valid_from_ts.unwrap_or(Self::DEFAULT_VALID_FROM_TS);
            }
            _ => {
                return err!(CoreError::Internal);
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn init_decrease(
        &mut self,
        is_long: bool,
        kind: OrderKind,
        position: Pubkey,
        collateral_token: Pubkey,
        initial_collateral_delta_amount: u64,
        size_delta_value: u128,
        trigger_price: Option<u128>,
        acceptable_price: Option<u128>,
        min_output: Option<u128>,
        swap_type: DecreasePositionSwapType,
        valid_from_ts: Option<i64>,
    ) -> Result<()> {
        self.kind = kind.into();
        self.side = if is_long {
            OrderSide::Long
        } else {
            OrderSide::Short
        }
        .into();
        self.decrease_position_swap_type = swap_type.into();
        self.position = position;
        self.collateral_token = collateral_token;
        self.initial_collateral_delta_amount = initial_collateral_delta_amount;
        self.size_delta_value = size_delta_value;
        self.min_output = min_output.unwrap_or(0);
        match acceptable_price {
            Some(price) => {
                self.acceptable_price = price;
            }
            None => {
                if is_long {
                    self.acceptable_price = u128::MIN;
                } else {
                    self.acceptable_price = u128::MAX;
                }
            }
        }
        match kind {
            OrderKind::MarketDecrease | OrderKind::Liquidation | OrderKind::AutoDeleveraging => {
                require!(trigger_price.is_none(), CoreError::InvalidTriggerPrice);
                self.valid_from_ts = Self::DEFAULT_VALID_FROM_TS;
            }
            OrderKind::LimitDecrease | OrderKind::StopLossDecrease => {
                let Some(price) = trigger_price else {
                    return err!(CoreError::InvalidTriggerPrice);
                };
                self.trigger_price = price;
                self.valid_from_ts = valid_from_ts.unwrap_or(Self::DEFAULT_VALID_FROM_TS);
            }
            _ => {
                return err!(CoreError::Internal);
            }
        }
        Ok(())
    }

    /// Get order kind.
    pub fn kind(&self) -> Result<OrderKind> {
        self.kind
            .try_into()
            .map_err(|_| error!(CoreError::UnknownOrderKind))
    }

    /// Get decrease position swap type.
    pub fn decrease_position_swap_type(&self) -> Result<DecreasePositionSwapType> {
        let ty = self
            .decrease_position_swap_type
            .try_into()
            .map_err(|_| CoreError::UnknownDecreasePositionSwapType)?;
        Ok(ty)
    }

    /// Return whether the order is updatable.
    pub fn is_updatable(&self) -> Result<bool> {
        let kind = self.kind()?;
        Ok(matches!(
            kind,
            OrderKind::LimitSwap
                | OrderKind::LimitIncrease
                | OrderKind::LimitDecrease
                | OrderKind::StopLossDecrease
        ))
    }

    /// Get order side.
    pub fn side(&self) -> Result<OrderSide> {
        self.side
            .try_into()
            .map_err(|_| error!(CoreError::UnknownOrderSide))
    }

    /// Get position address.
    pub fn position(&self) -> Option<&Pubkey> {
        optional_address(&self.position)
    }

    /// Get initial collateral delta amount.
    pub fn amount(&self) -> u64 {
        self.initial_collateral_delta_amount
    }

    /// Get size delta in value.
    pub fn size(&self) -> u128 {
        self.size_delta_value
    }

    /// Get acceptable price (unit price).
    pub fn acceptable_price(&self) -> u128 {
        self.acceptable_price
    }

    /// Get trigger price (unit price).
    pub fn trigger_price(&self) -> u128 {
        self.trigger_price
    }

    /// Get min output.
    pub fn min_output(&self) -> u128 {
        self.min_output
    }

    /// Get valid from ts.
    pub fn valid_from_ts(&self) -> i64 {
        self.valid_from_ts
    }

    /// Returns whether the empty position account should be kept.
    pub(crate) fn should_keep_position_account(&self) -> bool {
        self.flags.get_flag(OrderFlag::ShouldKeepPositionAccount)
    }

    /// Set whether the position account should be kept.
    ///
    /// Returns the previous value.
    pub(crate) fn set_should_keep_position_account(&mut self, keep: bool) -> bool {
        self.flags
            .set_flag(OrderFlag::ShouldKeepPositionAccount, keep)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CREATION_TIMESTAMP: i64 = 100;
    const CREATION_SLOT: u64 = 10;

    fn test_order(kind: OrderKind) -> Order {
        let mut order: Order = bytemuck::Zeroable::zeroed();
        order.params.kind = kind.into();
        order.header.updated_at = CREATION_TIMESTAMP;
        order.header.updated_at_slot = CREATION_SLOT;
        order
    }

    #[test]
    fn builder_fee_checkpoints_refresh_limit_order_oracle_bounds() {
        let mut order = test_order(OrderKind::LimitDecrease);
        let builder = Pubkey::new_unique();

        for (slot, timestamp, factor) in [(11, 101, 1), (12, 102, 1), (13, 103, 0)] {
            let clock = Clock {
                slot,
                unix_timestamp: timestamp,
                ..Clock::default()
            };
            order
                .set_builder_fee(builder, factor, &clock, false)
                .unwrap();
            assert_eq!(order.header.updated_at, timestamp);
            assert_eq!(order.header.updated_at_slot, slot);
            assert_eq!(order.builder(), Some(&builder));
            assert_eq!(order.builder_fee_factor(), factor);
        }
    }

    #[test]
    fn builder_fee_checkpoints_in_a_later_slot_are_refused_under_a_request_change_delay() {
        let builder = Pubkey::new_unique();
        let creation_clock = Clock {
            slot: CREATION_SLOT,
            unix_timestamp: CREATION_TIMESTAMP,
            ..Clock::default()
        };
        let later_clock = Clock {
            slot: CREATION_SLOT + 1,
            unix_timestamp: CREATION_TIMESTAMP + 1,
            ..Clock::default()
        };
        for kind in [
            OrderKind::LimitIncrease,
            OrderKind::LimitDecrease,
            OrderKind::StopLossDecrease,
        ] {
            let mut order = test_order(kind);
            order
                .set_builder_fee(builder, 1, &creation_clock, true)
                .unwrap();
            for factor in [0, 1, 2] {
                assert_eq!(
                    order
                        .set_builder_fee(Pubkey::new_unique(), factor, &later_clock, true)
                        .unwrap_err(),
                    error!(CoreError::PreconditionsAreNotMet)
                );
            }
            assert_eq!(order.builder(), Some(&builder));
            assert_eq!(order.builder_fee_factor(), 1);
            assert_eq!(order.header.updated_at, CREATION_TIMESTAMP);
            assert_eq!(order.header.updated_at_slot, CREATION_SLOT);
        }
    }

    #[test]
    fn builder_fee_checkpoint_rejects_market_orders_after_creation_slot() {
        let builder = Pubkey::new_unique();
        let other_builder = Pubkey::new_unique();
        for kind in [OrderKind::MarketIncrease, OrderKind::MarketDecrease] {
            let mut order = test_order(kind);
            let creation_clock = Clock {
                slot: CREATION_SLOT,
                unix_timestamp: CREATION_TIMESTAMP,
                ..Clock::default()
            };
            order
                .set_builder_fee(builder, 1, &creation_clock, false)
                .unwrap();
            assert_eq!(order.header.updated_at, CREATION_TIMESTAMP);
            assert_eq!(order.header.updated_at_slot, CREATION_SLOT);

            let later_clock = Clock {
                slot: CREATION_SLOT + 1,
                unix_timestamp: CREATION_TIMESTAMP + 1,
                ..Clock::default()
            };
            assert_eq!(
                order
                    .set_builder_fee(other_builder, 0, &later_clock, false)
                    .unwrap_err(),
                error!(CoreError::PreconditionsAreNotMet)
            );
            assert_eq!(order.header.updated_at, CREATION_TIMESTAMP);
            assert_eq!(order.header.updated_at_slot, CREATION_SLOT);
            assert_eq!(order.builder(), Some(&builder));
            assert_eq!(order.builder_fee_factor(), 1);
        }
    }

    // The `Order` account's byte layout. These must never change.
    const EXPECTED_ORDER_ACCOUNT_SIZE: usize = 2464;
    const GT_REWARD_OFFSET: usize = 2320;
    const BUILDER_FEE_AMOUNT_OFFSET: usize = 2328;
    const BUILDER_OFFSET: usize = 2336;
    const BUILDER_FEE_FACTOR_OFFSET: usize = 2368;
    const FEE_DISCOUNT_RANK_OFFSET: usize = 2384;
    const RESERVED_OFFSET: usize = 2392;

    #[test]
    fn order_account_layout() {
        assert_eq!(std::mem::size_of::<Order>(), EXPECTED_ORDER_ACCOUNT_SIZE);
        assert_eq!(std::mem::offset_of!(Order, gt_reward), GT_REWARD_OFFSET);
        assert_eq!(
            std::mem::offset_of!(Order, builder_fee_amount),
            BUILDER_FEE_AMOUNT_OFFSET
        );
        assert_eq!(std::mem::offset_of!(Order, builder), BUILDER_OFFSET);
        assert_eq!(
            std::mem::offset_of!(Order, builder_fee_factor),
            BUILDER_FEE_FACTOR_OFFSET
        );
        // u128 requires 16-byte alignment.
        assert_eq!(BUILDER_FEE_FACTOR_OFFSET % 16, 0);
        assert_eq!(
            std::mem::offset_of!(Order, fee_discount_rank),
            FEE_DISCOUNT_RANK_OFFSET
        );
        assert_eq!(std::mem::offset_of!(Order, reserved), RESERVED_OFFSET);
    }

    // GT ranks of the test GT state.
    const MAX_RANK: u8 = 9;
    // The highest rank the GT state has room for, and the next one.
    const LAST_STORABLE_RANK: u8 = 15;
    const FIRST_UNSTORABLE_RANK: u8 = 16;
    const UNKNOWN_VERSION: u8 = 2;
    const DELAY: u64 = 1;
    const NO_DELAY: u64 = 0;
    const CURRENT_RANK: u8 = 2;
    const RECORDED_RANK: u8 = 0;
    const PREVIOUS_RANK: u8 = 3;

    fn test_gt() -> GtState {
        GtState::with_max_rank(u64::from(MAX_RANK))
    }

    #[test]
    fn fee_discount_rank_selection_respects_order_kind_and_delay() {
        let gt = test_gt();
        for kind in [
            OrderKind::MarketIncrease,
            OrderKind::LimitIncrease,
            OrderKind::MarketDecrease,
            OrderKind::LimitDecrease,
            OrderKind::StopLossDecrease,
        ] {
            let mut order = test_order(kind);
            assert_eq!(
                order
                    .order_fee_discount_rank(DELAY, &gt, CURRENT_RANK)
                    .unwrap(),
                CURRENT_RANK
            );

            order.fee_discount_rank = OrderFeeDiscountRank::new(RECORDED_RANK);
            assert_eq!(
                order
                    .order_fee_discount_rank(DELAY, &gt, CURRENT_RANK)
                    .unwrap(),
                RECORDED_RANK
            );
            assert_eq!(
                order
                    .order_fee_discount_rank(NO_DELAY, &gt, CURRENT_RANK)
                    .unwrap(),
                CURRENT_RANK
            );
        }

        let mut swap = test_order(OrderKind::LimitSwap);
        swap.fee_discount_rank = OrderFeeDiscountRank::new(RECORDED_RANK);
        assert_eq!(
            swap.order_fee_discount_rank(DELAY, &gt, CURRENT_RANK)
                .unwrap(),
            CURRENT_RANK
        );
    }

    #[test]
    fn execution_uses_the_current_rank_for_an_unusable_record() {
        let gt = test_gt();
        let mut order = test_order(OrderKind::LimitIncrease);
        order.fee_discount_rank = OrderFeeDiscountRank::new(MAX_RANK);
        assert_eq!(
            order
                .order_fee_discount_rank(DELAY, &gt, CURRENT_RANK)
                .unwrap(),
            MAX_RANK
        );

        for rank in [MAX_RANK + 1, LAST_STORABLE_RANK, FIRST_UNSTORABLE_RANK] {
            order.fee_discount_rank = OrderFeeDiscountRank::new(rank);
            assert_eq!(
                order
                    .order_fee_discount_rank(DELAY, &gt, CURRENT_RANK)
                    .unwrap(),
                CURRENT_RANK
            );
        }

        order.fee_discount_rank = bytemuck::Zeroable::zeroed();
        assert_eq!(
            order
                .order_fee_discount_rank(DELAY, &gt, CURRENT_RANK)
                .unwrap(),
            CURRENT_RANK
        );

        order.fee_discount_rank = OrderFeeDiscountRank::new(RECORDED_RANK);
        order.fee_discount_rank.version = UNKNOWN_VERSION;
        assert_eq!(
            order
                .order_fee_discount_rank(DELAY, &gt, CURRENT_RANK)
                .unwrap(),
            CURRENT_RANK
        );
    }

    #[test]
    fn applying_an_update_without_a_recorded_rank_keeps_the_order_rank() {
        let gt = test_gt();
        let mut order = test_order(OrderKind::LimitIncrease);
        order.fee_discount_rank = OrderFeeDiscountRank::new(PREVIOUS_RANK);

        order.apply_requested_fee_discount_rank(bytemuck::Zeroable::zeroed());
        assert_eq!(order.fee_discount_rank.rank(), Some(PREVIOUS_RANK));

        let mut unknown = OrderFeeDiscountRank::new(RECORDED_RANK);
        unknown.version = UNKNOWN_VERSION;
        order.apply_requested_fee_discount_rank(unknown);
        assert_eq!(order.fee_discount_rank.rank(), Some(PREVIOUS_RANK));
        assert_eq!(
            order
                .order_fee_discount_rank(DELAY, &gt, CURRENT_RANK)
                .unwrap(),
            PREVIOUS_RANK
        );
    }

    #[test]
    fn applying_an_update_with_recorded_zero_replaces_the_order_rank() {
        let mut order = test_order(OrderKind::LimitIncrease);
        order.fee_discount_rank = OrderFeeDiscountRank::new(PREVIOUS_RANK);

        order.apply_requested_fee_discount_rank(OrderFeeDiscountRank::new(RECORDED_RANK));
        assert_eq!(order.fee_discount_rank.rank(), Some(RECORDED_RANK));
    }

    #[test]
    fn update_order_params_field_set_is_pinned() {
        // Pins what an update may reach. The destructuring is exhaustive and
        // takes no `..` rest pattern, so a new field on `UpdateOrderParams`
        // fails to compile here instead of silently widening the update path.
        //
        // What that protects is on the struct's own doc comment: a builder fee
        // is charged at the factor checkpointed on the order, and taken from a
        // bucket the decrease position swap type can empty, so neither value
        // may become updatable without revisiting what a checkpoint means. The
        // runtime half, that an update leaves an existing checkpoint alone, is
        // covered end to end by `set_builder_fee` in `tests/anchor_test`.
        let UpdateOrderParams {
            size_delta_value: _,
            acceptable_price: _,
            trigger_price: _,
            min_output: _,
            valid_from_ts: _,
        } = UpdateOrderParams {
            size_delta_value: None,
            acceptable_price: None,
            trigger_price: None,
            min_output: None,
            valid_from_ts: None,
        };
    }

    #[test]
    fn validate_update_rejects_empty_updates_and_zero_swap_output() {
        let order = test_order(OrderKind::LimitSwap);
        let empty = UpdateOrderParams {
            size_delta_value: None,
            acceptable_price: None,
            trigger_price: None,
            min_output: None,
            valid_from_ts: None,
        };
        assert_eq!(
            order.validate_update(&empty).unwrap_err(),
            error!(CoreError::InvalidArgument)
        );

        let zero_output = UpdateOrderParams {
            min_output: Some(0),
            ..empty
        };
        assert_eq!(
            order.validate_update(&zero_output).unwrap_err(),
            error!(CoreError::InvalidArgument)
        );
    }

    #[test]
    fn validate_update_accepts_zero_output_for_non_swap_orders() {
        let order = test_order(OrderKind::LimitDecrease);
        let zero_output = UpdateOrderParams {
            size_delta_value: None,
            acceptable_price: None,
            trigger_price: None,
            min_output: Some(0),
            valid_from_ts: None,
        };
        order.validate_update(&zero_output).unwrap();
    }

    #[test]
    fn apply_update_writes_each_set_field() {
        let mut order = test_order(OrderKind::LimitDecrease);
        let params = UpdateOrderParams {
            size_delta_value: Some(1),
            acceptable_price: Some(2),
            trigger_price: Some(3),
            min_output: Some(4),
            valid_from_ts: Some(5),
        };
        order.apply_update(&params);
        assert_eq!(Some(order.params.size_delta_value), params.size_delta_value);
        assert_eq!(Some(order.params.acceptable_price), params.acceptable_price);
        assert_eq!(Some(order.params.trigger_price), params.trigger_price);
        assert_eq!(Some(order.params.min_output), params.min_output);
        assert_eq!(Some(order.params.valid_from_ts), params.valid_from_ts);
    }

    const APPLY_TIMESTAMP: i64 = 230;
    const APPLY_SLOT: u64 = 20;

    fn apply_clock() -> Clock {
        Clock {
            slot: APPLY_SLOT,
            unix_timestamp: APPLY_TIMESTAMP,
            ..Clock::default()
        }
    }
    const NEXT_ID: u64 = 9;
    const OLD_TRIGGER_PRICE: u128 = 1_000;
    const NEW_TRIGGER_PRICE: u128 = 900;

    fn trigger_update() -> UpdateOrderParams {
        UpdateOrderParams {
            size_delta_value: None,
            acceptable_price: None,
            trigger_price: Some(NEW_TRIGGER_PRICE),
            min_output: None,
            valid_from_ts: None,
        }
    }

    #[test]
    fn a_requested_update_moves_the_bounds_to_the_time_it_is_applied() {
        let mut order = test_order(OrderKind::LimitDecrease);
        order.params.trigger_price = OLD_TRIGGER_PRICE;

        order
            .apply_requested_update(NEXT_ID, &trigger_update(), &apply_clock())
            .unwrap();
        assert_eq!(order.params.trigger_price, NEW_TRIGGER_PRICE);
        assert_eq!(order.header.updated_at, APPLY_TIMESTAMP);
        assert_eq!(order.header.updated_at_slot, APPLY_SLOT);
        assert_eq!(order.header.id, NEXT_ID);
        assert!(order.header.action_state().unwrap().is_pending());
    }

    #[test]
    fn requested_updates_cannot_apply_to_market_orders() {
        let mut order = test_order(OrderKind::MarketIncrease);
        assert_eq!(
            order
                .apply_requested_update(NEXT_ID, &trigger_update(), &apply_clock())
                .unwrap_err(),
            error!(CoreError::InvalidArgument)
        );
        assert_eq!(order.header.updated_at, CREATION_TIMESTAMP);
    }

    #[test]
    fn existing_zeroed_accounts_read_as_no_builder_fee() {
        // Every existing on-chain `Order` account has zero bytes
        // throughout what used to be its `reserved` region, so
        // reinterpreting one under the new layout must read the new
        // fields as "no builder fee attached", not fail to deserialize.
        let order: Order = bytemuck::Zeroable::zeroed();
        assert_eq!(order.builder(), None);
        assert_eq!(order.builder_fee_factor(), 0);
        assert_eq!(order.builder_fee_amount(), 0);
    }

    #[test]
    fn recorded_builder_fee_amounts_accumulate() {
        let mut order: Order = bytemuck::Zeroable::zeroed();
        order.set_builder_fee_amount(order.builder_fee_amount_after(25).unwrap());
        order.set_builder_fee_amount(order.builder_fee_amount_after(17).unwrap());
        // The field is the total charged so far, so a second charge adds
        // to the first rather than replacing it.
        assert_eq!(order.builder_fee_amount(), 42);
    }

    #[test]
    fn zero_paid_fee_value_mints_no_gt() {
        // The model reports a zero paid fee value when an insolvent close never
        // reached the fee step. This early return is what turns that into no GT,
        // so removing it would restore minting without fee backing.
        let mut order: Order = bytemuck::Zeroable::zeroed();
        let mut store: Box<Store> = Box::new(bytemuck::Zeroable::zeroed());
        let mut user: Box<UserHeader> = Box::new(bytemuck::Zeroable::zeroed());

        // A placeholder account is enough, since nothing is emitted.
        let key = Pubkey::new_unique();
        let owner = crate::ID;
        let mut lamports = 0u64;
        let mut data: [u8; 0] = [];
        let event_authority = AccountInfo::new(
            &key,
            false,
            false,
            &mut lamports,
            &mut data,
            &owner,
            false,
            0,
        );
        let event_emitter = EventEmitter::new(&event_authority, 0);

        order
            .unchecked_process_gt(&mut store, &mut user, 0, &event_emitter)
            .unwrap();

        assert_eq!(order.gt_reward, 0);
        assert_eq!(user.gt.amount(), 0);
        assert_eq!(user.gt.paid_fee_value(), 0);
        assert_eq!(user.gt.minted_fee_value(), 0);
    }

    #[test]
    fn recording_a_builder_fee_rejects_overflow() {
        let mut order: Order = bytemuck::Zeroable::zeroed();
        order.set_builder_fee_amount(order.builder_fee_amount_after(u64::MAX).unwrap());
        let err = order.builder_fee_amount_after(1).unwrap_err();
        assert_eq!(err, error!(CoreError::TokenAmountOverflow));
        // The overflow is caught before anything is written, so the recorded
        // amount is untouched.
        assert_eq!(order.builder_fee_amount(), u64::MAX);
    }
}
