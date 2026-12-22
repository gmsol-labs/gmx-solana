use anchor_lang::prelude::*;
use gmsol_utils::order::{OrderUpdateFlag, MAX_ORDER_UPDATE_FLAGS};

use super::{
    order::{OrderFeeDiscountRank, UpdateOrderParams},
    Seed,
};

gmsol_utils::flags!(OrderUpdateFlag, MAX_ORDER_UPDATE_FLAGS, u8);

/// An update of a pending order requested by its owner, waiting to be applied.
///
/// Its address is derived from the order's address, its market and the order's
/// id at the request, so it belongs to that order only. Created by [`request_update_order`](crate::gmsol_store::request_update_order).
/// Closed, with its rent and the rest of its deposit returned to the owner, by
/// [`apply_order_update`](crate::gmsol_store::apply_order_update), or by
/// [`close_order_update`](crate::gmsol_store::close_order_update) once the
/// order no longer waits for it.
#[account(zero_copy)]
#[cfg_attr(feature = "debug", derive(derive_more::Debug))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct OrderUpdate {
    /// Bump.
    pub(crate) bump: u8,
    /// Which of the parameters are set.
    flags: OrderUpdateFlagContainer,
    #[cfg_attr(feature = "debug", debug(skip))]
    padding_0: [u8; 6],
    /// Store.
    pub store: Pubkey,
    /// The market of the order, which is part of this account's seeds.
    pub market: Pubkey,
    /// The order to update.
    pub order: Pubkey,
    /// The owner of the order, who paid for this account and its deposit, and
    /// receives the rent and the rest of the deposit.
    pub owner: Pubkey,
    /// The id the order had when the update was requested, which is part of
    /// this account's seeds.
    pub order_id: u64,
    /// The id the order gets when the update is applied, allocated when it
    /// was requested.
    pub next_id: u64,
    /// The time the update was requested.
    pub requested_at: i64,
    /// The slot the update was requested at.
    pub requested_at_slot: u64,
    /// The time the update takes effect.
    pub effective_at: i64,
    size_delta_value: u128,
    acceptable_price: u128,
    trigger_price: u128,
    min_output: u128,
    valid_from_ts: i64,
    /// The execution lamports deposited with the request, out of which the
    /// order keeper applying the update is paid.
    pub max_execution_lamports: u64,
    pub(crate) fee_discount_rank: OrderFeeDiscountRank,
    #[cfg_attr(feature = "debug", debug(skip))]
    #[cfg_attr(feature = "serde", serde(with = "serde_bytes"))]
    reserved: [u8; 24],
}

impl Seed for OrderUpdate {
    const SEED: &'static [u8] = b"order_update";
}

impl gmsol_utils::InitSpace for OrderUpdate {
    const INIT_SPACE: usize = std::mem::size_of::<Self>();
}

pub(crate) struct OrderUpdateInit<'a> {
    pub bump: u8,
    pub store: Pubkey,
    pub market: Pubkey,
    pub order: Pubkey,
    pub owner: Pubkey,
    pub order_id: u64,
    pub next_id: u64,
    pub params: &'a UpdateOrderParams,
    pub effective_at: i64,
    pub max_execution_lamports: u64,
    pub clock: &'a Clock,
    pub fee_discount_rank: Option<u8>,
}

impl OrderUpdate {
    pub(crate) fn init(&mut self, input: OrderUpdateInit<'_>) {
        self.bump = input.bump;
        self.store = input.store;
        self.market = input.market;
        self.order = input.order;
        self.owner = input.owner;
        self.order_id = input.order_id;
        self.next_id = input.next_id;
        self.max_execution_lamports = input.max_execution_lamports;
        self.requested_at = input.clock.unix_timestamp;
        self.requested_at_slot = input.clock.slot;
        self.effective_at = input.effective_at;
        if let Some(rank) = input.fee_discount_rank {
            self.fee_discount_rank = OrderFeeDiscountRank::new(rank);
        }
        self.set_params(input.params);
    }

    fn set_params(&mut self, params: &UpdateOrderParams) {
        let UpdateOrderParams {
            size_delta_value,
            acceptable_price,
            trigger_price,
            min_output,
            valid_from_ts,
        } = *params;
        self.flags = OrderUpdateFlagContainer::default();
        if let Some(value) = size_delta_value {
            self.size_delta_value = value;
            self.flags.set_flag(OrderUpdateFlag::SizeDeltaValue, true);
        }
        if let Some(value) = acceptable_price {
            self.acceptable_price = value;
            self.flags.set_flag(OrderUpdateFlag::AcceptablePrice, true);
        }
        if let Some(value) = trigger_price {
            self.trigger_price = value;
            self.flags.set_flag(OrderUpdateFlag::TriggerPrice, true);
        }
        if let Some(value) = min_output {
            self.min_output = value;
            self.flags.set_flag(OrderUpdateFlag::MinOutput, true);
        }
        if let Some(value) = valid_from_ts {
            self.valid_from_ts = value;
            self.flags.set_flag(OrderUpdateFlag::ValidFromTs, true);
        }
    }

    /// Get the requested parameters.
    pub fn params(&self) -> UpdateOrderParams {
        let is_set = |flag| self.flags.get_flag(flag);
        UpdateOrderParams {
            size_delta_value: is_set(OrderUpdateFlag::SizeDeltaValue)
                .then_some(self.size_delta_value),
            acceptable_price: is_set(OrderUpdateFlag::AcceptablePrice)
                .then_some(self.acceptable_price),
            trigger_price: is_set(OrderUpdateFlag::TriggerPrice).then_some(self.trigger_price),
            min_output: is_set(OrderUpdateFlag::MinOutput).then_some(self.min_output),
            valid_from_ts: is_set(OrderUpdateFlag::ValidFromTs).then_some(self.valid_from_ts),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The `OrderUpdate` account's byte layout. These must never change.
    const EXPECTED_ORDER_UPDATE_SIZE: usize = 288;
    const ORDER_ID_OFFSET: usize = 136;
    const SIZE_DELTA_VALUE_OFFSET: usize = 176;
    const MAX_EXECUTION_LAMPORTS_OFFSET: usize = 248;
    const FEE_DISCOUNT_RANK_OFFSET: usize = 256;
    const RESERVED_OFFSET: usize = 264;
    const U128_ALIGNMENT: usize = 16;

    const REQUESTED_SIZE_DELTA_VALUE: u128 = 2_000;
    const REQUESTED_ACCEPTABLE_PRICE: u128 = 950;
    const REQUESTED_TRIGGER_PRICE: u128 = 900;
    const REQUESTED_MIN_OUTPUT: u128 = 1;
    const REQUESTED_VALID_FROM_TS: i64 = 300;

    #[test]
    fn order_update_account_layout() {
        assert_eq!(
            std::mem::size_of::<OrderUpdate>(),
            EXPECTED_ORDER_UPDATE_SIZE
        );
        assert_eq!(
            std::mem::offset_of!(OrderUpdate, size_delta_value),
            SIZE_DELTA_VALUE_OFFSET
        );
        assert_eq!(SIZE_DELTA_VALUE_OFFSET % U128_ALIGNMENT, 0);
        assert_eq!(std::mem::offset_of!(OrderUpdate, order_id), ORDER_ID_OFFSET);
        assert_eq!(
            std::mem::offset_of!(OrderUpdate, max_execution_lamports),
            MAX_EXECUTION_LAMPORTS_OFFSET
        );
        assert_eq!(
            std::mem::offset_of!(OrderUpdate, fee_discount_rank),
            FEE_DISCOUNT_RANK_OFFSET
        );
        assert_eq!(std::mem::offset_of!(OrderUpdate, reserved), RESERVED_OFFSET);
    }

    #[test]
    fn requested_params_keep_which_fields_are_set() {
        let params = UpdateOrderParams {
            size_delta_value: Some(0),
            acceptable_price: None,
            trigger_price: Some(REQUESTED_TRIGGER_PRICE),
            min_output: Some(REQUESTED_MIN_OUTPUT),
            valid_from_ts: Some(0),
        };
        let mut update: OrderUpdate = bytemuck::Zeroable::zeroed();
        update.set_params(&params);
        assert!(update.params() == params);
    }

    #[test]
    fn requested_params_keep_their_values() {
        let params = UpdateOrderParams {
            size_delta_value: Some(REQUESTED_SIZE_DELTA_VALUE),
            acceptable_price: Some(REQUESTED_ACCEPTABLE_PRICE),
            trigger_price: Some(REQUESTED_TRIGGER_PRICE),
            min_output: Some(REQUESTED_MIN_OUTPUT),
            valid_from_ts: Some(REQUESTED_VALID_FROM_TS),
        };
        let mut update: OrderUpdate = bytemuck::Zeroable::zeroed();
        update.set_params(&params);
        assert!(update.params() == params);
    }
}
