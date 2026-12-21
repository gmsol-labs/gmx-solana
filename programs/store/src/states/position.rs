use crate::{constants, CoreError};
use anchor_lang::prelude::*;
use borsh::{BorshDeserialize, BorshSerialize};
use num_enum::TryFromPrimitive;

use super::{Market, Seed};

pub use gmsol_utils::order::{PositionFlag, PositionKind};

use gmsol_utils::order::{OrderKind, PositionFlagContainer};

/// Position.
#[account(zero_copy)]
#[cfg_attr(feature = "debug", derive(derive_more::Debug))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Position {
    version: u8,
    /// Bump seed.
    pub bump: u8,
    /// Store.
    pub store: Pubkey,
    /// Position kind (the representation of [`PositionKind`]).
    pub kind: u8,
    /// Padding.
    #[cfg_attr(feature = "debug", debug(skip))]
    pub padding_0: [u8; 5],
    /// Created at.
    pub created_at: i64,
    /// Owner.
    pub owner: Pubkey,
    /// The market token of the position market.
    pub market_token: Pubkey,
    /// Collateral token.
    pub collateral_token: Pubkey,
    /// Position State.
    pub state: PositionState,
    /// Reserved.
    #[cfg_attr(feature = "debug", debug(skip))]
    #[cfg_attr(feature = "serde", serde(with = "serde_bytes"))]
    reserved: [u8; 256],
}

impl Default for Position {
    fn default() -> Self {
        use bytemuck::Zeroable;

        Self::zeroed()
    }
}

impl Space for Position {
    #[allow(clippy::identity_op)]
    const INIT_SPACE: usize = std::mem::size_of::<Position>();
}

impl Seed for Position {
    const SEED: &'static [u8] = b"position";
}

impl Position {
    /// Get position kind.
    ///
    /// Note that `Uninitialized` kind will also be returned without error.
    #[inline]
    pub fn kind_unchecked(&self) -> Result<PositionKind> {
        PositionKind::try_from_primitive(self.kind)
            .map_err(|_| error!(CoreError::InvalidPositionKind))
    }

    /// Get **initialized** position kind.
    pub fn kind(&self) -> Result<PositionKind> {
        match self.kind_unchecked()? {
            PositionKind::Uninitialized => Err(CoreError::InvalidPosition.into()),
            kind => Ok(kind),
        }
    }

    /// Returns whether the position side is long.
    pub fn try_is_long(&self) -> Result<bool> {
        Ok(matches!(self.kind()?, PositionKind::Long))
    }

    /// Initialize the position state.
    ///
    /// Returns error if
    /// - `kind` is `Uninitialized`.
    /// - The kind of the position is not `Uninitialized`.
    pub fn try_init(
        &mut self,
        kind: PositionKind,
        bump: u8,
        store: Pubkey,
        owner: &Pubkey,
        market_token: &Pubkey,
        collateral_token: &Pubkey,
    ) -> Result<()> {
        let PositionKind::Uninitialized = self.kind_unchecked()? else {
            return err!(CoreError::InvalidPosition);
        };
        if matches!(kind, PositionKind::Uninitialized) {
            return err!(CoreError::InvalidPosition);
        }
        let clock = Clock::get()?;
        self.kind = kind as u8;
        self.bump = bump;
        self.store = store;
        self.created_at = clock.unix_timestamp;
        self.owner = *owner;
        self.market_token = *market_token;
        self.collateral_token = *collateral_token;
        Ok(())
    }

    /// Returns whether a liquidation or auto-deleveraging released the
    /// position cut rent.
    pub fn is_cut_rent_released(&self) -> bool {
        self.state.is_cut_rent_released()
    }

    /// Returns whether the order of `kind` with `order_id` on this position
    /// cannot execute.
    pub fn invalidates(&self, kind: OrderKind, order_id: u64) -> bool {
        self.state.invalidates(kind, order_id)
    }

    /// Convert to a type that implements [`Position`](gmsol_model::Position).
    pub fn as_position<'a>(&'a self, market: &'a Market) -> Result<AsPosition<'a>> {
        AsPosition::try_new(self, market)
    }

    pub(crate) fn validate_for_market(
        &self,
        market: &Market,
        allow_closed: bool,
    ) -> gmsol_model::Result<()> {
        let meta = market
            .validated_meta_with_options(&self.store, allow_closed)
            .map_err(|_| {
                gmsol_model::Error::InvalidPosition("invalid, closed or disabled market")
            })?;

        if meta.market_token_mint != self.market_token {
            return Err(gmsol_model::Error::InvalidPosition(
                "position's market token does not match the market's",
            ));
        }

        if !meta.is_collateral_token(&self.collateral_token) {
            return Err(gmsol_model::Error::InvalidPosition(
                "invalid collateral token for market",
            ));
        }

        Ok(())
    }
}

impl AsRef<Position> for Position {
    fn as_ref(&self) -> &Position {
        self
    }
}

/// Position State.
#[zero_copy]
#[derive(BorshDeserialize, BorshSerialize, InitSpace)]
#[cfg_attr(feature = "debug", derive(derive_more::Debug))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PositionState {
    /// Trade id.
    pub trade_id: u64,
    /// The time that the position last increased at.
    pub increased_at: i64,
    /// Updated at slot.
    pub updated_at_slot: u64,
    /// The time that the position last decreased at.
    pub decreased_at: i64,
    /// Size in tokens.
    pub size_in_tokens: u128,
    /// Collateral amount.
    pub collateral_amount: u128,
    /// Size in usd.
    pub size_in_usd: u128,
    /// Borrowing factor.
    pub borrowing_factor: u128,
    /// Funding fee amount per size.
    pub funding_fee_amount_per_size: u128,
    /// Long token claimable funding amount per size.
    pub long_token_claimable_funding_amount_per_size: u128,
    /// Short token claimable funding amount per size.
    pub short_token_claimable_funding_amount_per_size: u128,
    /// Increase orders on the position with an id up to this one cannot
    /// execute, `0` if none.
    invalidated_increase_order_id: u64,
    /// Decrease orders on the position with an id up to this one cannot
    /// execute, `0` if none.
    invalidated_decrease_order_id: u64,
    /// Flags, see [`PositionFlag`].
    flags: u8,
    /// Padding.
    #[cfg_attr(feature = "debug", debug(skip))]
    padding_0: [u8; 15],
    /// Reserved.
    #[cfg_attr(feature = "debug", debug(skip))]
    #[cfg_attr(feature = "serde", serde(with = "serde_bytes"))]
    reserved: [u8; 96],
}

/// While the request change delay is not zero, a full close keeps the position
/// account. These fields record which orders on the position can no longer
/// execute and whether the position cut rent was paid out.
///
/// # Note
/// The setters write the position state, so no revertible copy of the state
/// may be alive, or its commit overwrites them.
impl PositionState {
    fn flags(&self) -> PositionFlagContainer {
        PositionFlagContainer::from_value(self.flags)
    }

    /// Get the id up to which increase orders on the position cannot execute,
    /// `0` if none.
    pub fn invalidated_increase_order_id(&self) -> u64 {
        self.invalidated_increase_order_id
    }

    /// Get the id up to which decrease orders on the position cannot execute,
    /// `0` if none.
    pub fn invalidated_decrease_order_id(&self) -> u64 {
        self.invalidated_decrease_order_id
    }

    /// Returns whether a liquidation or auto-deleveraging released the
    /// position cut rent.
    pub fn is_cut_rent_released(&self) -> bool {
        self.flags().get_flag(PositionFlag::CutRentReleased)
    }

    /// Returns whether the order of `kind` with `order_id` on the position
    /// cannot execute. No increase order can while the position cut rent is
    /// released.
    pub fn invalidates(&self, kind: OrderKind, order_id: u64) -> bool {
        if kind.is_increase_position() {
            order_id <= self.invalidated_increase_order_id || self.is_cut_rent_released()
        } else if kind.is_decrease_position() {
            order_id <= self.invalidated_decrease_order_id
        } else {
            false
        }
    }

    fn set_cut_rent_released(&mut self, released: bool) {
        let mut flags = self.flags();
        flags.set_flag(PositionFlag::CutRentReleased, released);
        self.flags = flags.into_value();
    }

    fn invalidate_increases(&mut self, last_order_id: u64) {
        self.invalidated_increase_order_id = self.invalidated_increase_order_id.max(last_order_id);
    }

    /// Invalidate decrease orders through the given market order ID.
    pub(crate) fn invalidate_decreases(&mut self, last_order_id: u64) {
        self.invalidated_decrease_order_id = self.invalidated_decrease_order_id.max(last_order_id);
    }

    /// Invalidate increase and decrease orders through the given market order ID.
    pub(crate) fn invalidate_orders(&mut self, last_order_id: u64) {
        self.invalidate_increases(last_order_id);
        self.invalidate_decreases(last_order_id);
    }

    /// Record a liquidation or auto-deleveraging that released the position
    /// cut rent, with `last_order_id` the last order id of the position's
    /// market.
    pub(crate) fn release_cut_rent(&mut self, last_order_id: u64) {
        self.invalidate_orders(last_order_id);
        self.set_cut_rent_released(true);
    }

    /// Record that the position cut rent is restored, with `last_order_id`
    /// the last order id of the position's market. Increase orders updated
    /// after the full close cannot execute either.
    pub(crate) fn restore_cut_rent(&mut self, last_order_id: u64) {
        self.invalidate_increases(last_order_id);
        self.set_cut_rent_released(false);
    }
}

#[cfg(feature = "utils")]
impl From<crate::events::EventPositionState> for PositionState {
    fn from(event: crate::events::EventPositionState) -> Self {
        let crate::events::EventPositionState {
            trade_id,
            increased_at,
            updated_at_slot,
            decreased_at,
            size_in_tokens,
            collateral_amount,
            size_in_usd,
            borrowing_factor,
            funding_fee_amount_per_size,
            long_token_claimable_funding_amount_per_size,
            short_token_claimable_funding_amount_per_size,
            invalidated_increase_order_id,
            invalidated_decrease_order_id,
            flags,
            padding_0,
            reserved,
        } = event;

        Self {
            trade_id,
            increased_at,
            updated_at_slot,
            decreased_at,
            size_in_tokens,
            collateral_amount,
            size_in_usd,
            borrowing_factor,
            funding_fee_amount_per_size,
            long_token_claimable_funding_amount_per_size,
            short_token_claimable_funding_amount_per_size,
            invalidated_increase_order_id,
            invalidated_decrease_order_id,
            flags,
            padding_0,
            reserved,
        }
    }
}

impl gmsol_model::PositionState<{ constants::MARKET_DECIMALS }> for PositionState {
    type Num = u128;

    type Signed = i128;

    fn collateral_amount(&self) -> &Self::Num {
        &self.collateral_amount
    }

    fn size_in_usd(&self) -> &Self::Num {
        &self.size_in_usd
    }

    fn size_in_tokens(&self) -> &Self::Num {
        &self.size_in_tokens
    }

    fn borrowing_factor(&self) -> &Self::Num {
        &self.borrowing_factor
    }

    fn funding_fee_amount_per_size(&self) -> &Self::Num {
        &self.funding_fee_amount_per_size
    }

    fn claimable_funding_fee_amount_per_size(&self, is_long_collateral: bool) -> &Self::Num {
        if is_long_collateral {
            &self.long_token_claimable_funding_amount_per_size
        } else {
            &self.short_token_claimable_funding_amount_per_size
        }
    }
}

impl gmsol_model::PositionStateMut<{ constants::MARKET_DECIMALS }> for PositionState {
    fn collateral_amount_mut(&mut self) -> &mut Self::Num {
        &mut self.collateral_amount
    }

    fn size_in_usd_mut(&mut self) -> &mut Self::Num {
        &mut self.size_in_usd
    }

    fn size_in_tokens_mut(&mut self) -> &mut Self::Num {
        &mut self.size_in_tokens
    }

    fn borrowing_factor_mut(&mut self) -> &mut Self::Num {
        &mut self.borrowing_factor
    }

    fn funding_fee_amount_per_size_mut(&mut self) -> &mut Self::Num {
        &mut self.funding_fee_amount_per_size
    }

    fn claimable_funding_fee_amount_per_size_mut(
        &mut self,
        is_long_collateral: bool,
    ) -> &mut Self::Num {
        if is_long_collateral {
            &mut self.long_token_claimable_funding_amount_per_size
        } else {
            &mut self.short_token_claimable_funding_amount_per_size
        }
    }
}

/// A helper type that implements the [`Position`](gmsol_model::Position) trait.
pub struct AsPosition<'a> {
    is_long: bool,
    is_collateral_long: bool,
    market: &'a Market,
    position: &'a Position,
}

impl<'a> AsPosition<'a> {
    /// Create from the position and market.
    pub fn try_new(position: &'a Position, market: &'a Market) -> Result<Self> {
        Ok(Self {
            is_long: position.try_is_long()?,
            is_collateral_long: market
                .meta()
                .to_token_side(&position.collateral_token)
                .map_err(CoreError::from)?,
            market,
            position,
        })
    }
}

impl gmsol_model::PositionState<{ constants::MARKET_DECIMALS }> for AsPosition<'_> {
    type Num = u128;

    type Signed = i128;

    fn collateral_amount(&self) -> &Self::Num {
        self.position.state.collateral_amount()
    }

    fn size_in_usd(&self) -> &Self::Num {
        self.position.state.size_in_usd()
    }

    fn size_in_tokens(&self) -> &Self::Num {
        self.position.state.size_in_tokens()
    }

    fn borrowing_factor(&self) -> &Self::Num {
        self.position.state.borrowing_factor()
    }

    fn funding_fee_amount_per_size(&self) -> &Self::Num {
        self.position.state.funding_fee_amount_per_size()
    }

    fn claimable_funding_fee_amount_per_size(&self, is_long_collateral: bool) -> &Self::Num {
        self.position
            .state
            .claimable_funding_fee_amount_per_size(is_long_collateral)
    }
}

impl gmsol_model::Position<{ constants::MARKET_DECIMALS }> for AsPosition<'_> {
    type Market = Market;

    fn market(&self) -> &Self::Market {
        self.market
    }

    fn is_long(&self) -> bool {
        self.is_long
    }

    fn is_collateral_token_long(&self) -> bool {
        self.is_collateral_long
    }

    fn are_pnl_and_collateral_tokens_the_same(&self) -> bool {
        self.is_long == self.is_collateral_long || self.market.is_pure()
    }

    fn on_validate(&self) -> gmsol_model::Result<()> {
        self.position.validate_for_market(self.market, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The `Position` account's byte layout. These must never change.
    const EXPECTED_POSITION_ACCOUNT_SIZE: usize = 672;
    const STATE_OFFSET: usize = 144;
    const EXPECTED_POSITION_STATE_SIZE: usize = 272;
    const INVALIDATED_INCREASE_ORDER_ID_OFFSET: usize = 144;
    const INVALIDATED_DECREASE_ORDER_ID_OFFSET: usize = 152;
    const FLAGS_OFFSET: usize = 160;

    const FIRST_LAST_ORDER_ID: u64 = 7;
    const SECOND_LAST_ORDER_ID: u64 = 12;
    const THIRD_LAST_ORDER_ID: u64 = 15;

    #[test]
    fn position_account_layout() {
        assert_eq!(
            std::mem::size_of::<Position>(),
            EXPECTED_POSITION_ACCOUNT_SIZE
        );
        assert_eq!(std::mem::offset_of!(Position, state), STATE_OFFSET);
        assert_eq!(
            std::mem::size_of::<PositionState>(),
            EXPECTED_POSITION_STATE_SIZE
        );
        assert_eq!(
            std::mem::offset_of!(PositionState, invalidated_increase_order_id),
            INVALIDATED_INCREASE_ORDER_ID_OFFSET
        );
        assert_eq!(
            std::mem::offset_of!(PositionState, invalidated_decrease_order_id),
            INVALIDATED_DECREASE_ORDER_ID_OFFSET
        );
        assert_eq!(std::mem::offset_of!(PositionState, flags), FLAGS_OFFSET);
    }

    #[test]
    fn invalidating_orders_sets_both_cutoffs_without_releasing_cut_rent() {
        let mut position = Position::default();
        position.state.invalidate_orders(FIRST_LAST_ORDER_ID);

        assert!(position.invalidates(OrderKind::LimitIncrease, FIRST_LAST_ORDER_ID));
        assert!(position.invalidates(OrderKind::LimitDecrease, FIRST_LAST_ORDER_ID));
        assert!(!position.invalidates(OrderKind::LimitIncrease, FIRST_LAST_ORDER_ID + 1));
        assert!(!position.invalidates(OrderKind::LimitDecrease, FIRST_LAST_ORDER_ID + 1));
        assert!(!position.invalidates(OrderKind::LimitSwap, FIRST_LAST_ORDER_ID));
        assert!(!position.is_cut_rent_released());
    }

    #[test]
    fn a_full_close_keeping_the_cut_rent_invalidates_decreases_only() {
        let mut position = Position::default();
        position.state.invalidate_decreases(FIRST_LAST_ORDER_ID);
        assert!(position.invalidates(OrderKind::StopLossDecrease, FIRST_LAST_ORDER_ID));
        assert!(!position.invalidates(OrderKind::LimitDecrease, FIRST_LAST_ORDER_ID + 1));
        assert!(!position.invalidates(OrderKind::LimitIncrease, 1));
        assert!(!position.invalidates(OrderKind::LimitSwap, 1));
        assert!(!position.is_cut_rent_released());
    }

    #[test]
    fn a_released_cut_rent_invalidates_increases_until_restored() {
        let mut position = Position::default();
        position.state.release_cut_rent(FIRST_LAST_ORDER_ID);
        assert!(position.is_cut_rent_released());
        assert!(position.invalidates(OrderKind::LimitDecrease, FIRST_LAST_ORDER_ID));
        assert!(!position.invalidates(OrderKind::LimitDecrease, FIRST_LAST_ORDER_ID + 1));
        // An increase updated after the full close has a later id, and still
        // cannot execute.
        assert!(position.invalidates(OrderKind::MarketIncrease, FIRST_LAST_ORDER_ID + 1));

        position.state.restore_cut_rent(SECOND_LAST_ORDER_ID);
        assert!(!position.is_cut_rent_released());
        assert!(position.invalidates(OrderKind::LimitIncrease, SECOND_LAST_ORDER_ID));
        assert!(!position.invalidates(OrderKind::LimitIncrease, SECOND_LAST_ORDER_ID + 1));
        assert!(!position.invalidates(OrderKind::LimitDecrease, FIRST_LAST_ORDER_ID + 1));

        position.state.invalidate_decreases(THIRD_LAST_ORDER_ID);
        assert!(position.invalidates(OrderKind::LimitDecrease, THIRD_LAST_ORDER_ID));
        assert!(!position.invalidates(OrderKind::LimitIncrease, SECOND_LAST_ORDER_ID + 1));
    }
}
