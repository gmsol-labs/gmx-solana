use crate::{constants, CoreError};
use anchor_lang::prelude::*;
use borsh::{BorshDeserialize, BorshSerialize};
use num_enum::TryFromPrimitive;

use super::{Market, Seed};

pub use gmsol_utils::order::PositionKind;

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
    /// The time a close the owner requested takes effect, `0` if none was
    /// requested. From then on the position accepts no increase priced from
    /// that time, and the account can be closed while it is empty.
    closing_effective_at: i64,
    /// Reserved.
    #[cfg_attr(feature = "debug", debug(skip))]
    #[cfg_attr(feature = "serde", serde(with = "serde_bytes"))]
    reserved: [u8; 248],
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

    /// Get the time a close the owner requested takes effect, if one was requested.
    pub fn closing_effective_at(&self) -> Option<i64> {
        (self.closing_effective_at != 0).then_some(self.closing_effective_at)
    }

    /// Record a close of the empty position requested by the owner, taking
    /// effect `delay` seconds from now. The owner cannot withdraw or replace
    /// the request; an increase executed with prices from before the effective
    /// time drops it. Returns the effective time.
    pub(crate) fn request_close(&mut self, delay: u64, clock: &Clock) -> Result<i64> {
        use gmsol_model::PositionStateExt;

        require!(
            self.closing_effective_at().is_none(),
            CoreError::RequestChangePending
        );
        require!(self.state.is_empty(), CoreError::PreconditionsAreNotMet);
        let effective_at = clock
            .unix_timestamp
            .checked_add_unsigned(delay)
            .ok_or_else(|| error!(CoreError::ValueOverflow))?;
        require_gt!(effective_at, 0, CoreError::InvalidArgument);
        self.closing_effective_at = effective_at;
        Ok(effective_at)
    }

    /// Drop the close the owner requested, as the position is increased.
    pub(crate) fn clear_close_request(&mut self) {
        self.closing_effective_at = 0;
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
    /// Reserved.
    #[cfg_attr(feature = "debug", debug(skip))]
    #[cfg_attr(feature = "serde", serde(with = "serde_bytes"))]
    reserved: [u8; 128],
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
    const CLOSING_EFFECTIVE_AT_OFFSET: usize = 416;

    const REQUEST_TIMESTAMP: i64 = 300;
    const DELAY: u64 = 30;

    #[test]
    fn position_account_layout() {
        assert_eq!(
            std::mem::size_of::<Position>(),
            EXPECTED_POSITION_ACCOUNT_SIZE
        );
        assert_eq!(std::mem::offset_of!(Position, state), STATE_OFFSET);
        assert_eq!(
            std::mem::offset_of!(Position, closing_effective_at),
            CLOSING_EFFECTIVE_AT_OFFSET
        );
    }

    #[test]
    fn a_requested_close_keeps_its_fixed_time_until_dropped() {
        let mut position = Position::default();
        assert_eq!(position.closing_effective_at(), None);

        let clock = Clock {
            unix_timestamp: REQUEST_TIMESTAMP,
            ..Clock::default()
        };
        let effective_at = position.request_close(DELAY, &clock).unwrap();
        assert_eq!(effective_at, REQUEST_TIMESTAMP + DELAY as i64);
        assert_eq!(position.closing_effective_at(), Some(effective_at));
        assert_eq!(
            position.request_close(0, &clock).unwrap_err(),
            error!(CoreError::RequestChangePending)
        );

        position.clear_close_request();
        assert_eq!(position.closing_effective_at(), None);
    }
}
