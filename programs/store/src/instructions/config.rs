use std::str::FromStr;

use crate::states::{Amount, Factor};
use anchor_lang::prelude::*;

use crate::{
    constants,
    states::{AmountKey, Store},
    utils::internal,
    CoreError,
};

/// The accounts definition of instructions for updating configs.
#[derive(Accounts)]
pub struct InsertConfig<'info> {
    /// Caller.
    #[account(mut)]
    pub authority: Signer<'info>,
    /// Store.
    #[account(mut)]
    pub store: AccountLoader<'info, Store>,
}

impl<'info> internal::Authentication<'info> for InsertConfig<'info> {
    fn authority(&self) -> &Signer<'info> {
        &self.authority
    }

    fn store(&self) -> &AccountLoader<'info, Store> {
        &self.store
    }
}

/// CHECK: only CONFIG_KEEPER is allowed to invoke.
pub(crate) fn unchecked_insert_amount(
    ctx: Context<InsertConfig>,
    key: &str,
    amount: Amount,
) -> Result<()> {
    let parsed_key =
        AmountKey::from_str(key).map_err(|_| error!(CoreError::InvalidStoreConfigKey))?;
    if matches!(parsed_key, AmountKey::RequestChangeDelay) {
        require_gte!(
            constants::MAX_REQUEST_CHANGE_DELAY,
            amount,
            CoreError::InvalidArgument
        );
    }
    let mut store = ctx.accounts.store.load_mut()?;
    match parsed_key {
        AmountKey::RequestExpiration => {
            validate_request_amounts(store.request_change_delay(), amount)?;
        }
        AmountKey::RequestChangeDelay => {
            validate_request_amounts(amount, store.amount.request_expiration)?;
        }
        _ => {}
    }
    *store.get_amount_mut(key)? = amount;
    Ok(())
}

fn validate_request_amounts(delay: Amount, expiration: Amount) -> Result<()> {
    require_gte!(expiration, delay, CoreError::InvalidArgument);
    Ok(())
}

/// CHECK: only CONFIG_KEEPER is allowed to invoke, except for:
///
/// - [`OrderFeeDiscountForReferredUser`](crate::states::FactorKey::OrderFeeDiscountForReferredUser)
///   which can also be updated using
///   [`insert_order_fee_discount_for_referred_user`](crate::gmsol_store::insert_order_fee_discount_for_referred_user)
pub(crate) fn unchecked_insert_factor(
    ctx: Context<InsertConfig>,
    key: &str,
    factor: Factor,
) -> Result<()> {
    *ctx.accounts.store.load_mut()?.get_factor_mut(key)? = factor;
    Ok(())
}

/// CHECK: only CONFIG_KEEPER is allowed to invoke.
pub(crate) fn unchecked_insert_address(
    ctx: Context<InsertConfig>,
    key: &str,
    address: Pubkey,
) -> Result<()> {
    *ctx.accounts.store.load_mut()?.get_address_mut(key)? = address;
    Ok(())
}
