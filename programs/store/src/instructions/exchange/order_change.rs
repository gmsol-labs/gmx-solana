use anchor_lang::prelude::*;

use crate::{
    events::{EventEmitter, OrderCancelRequested},
    states::{common::action::PendingChange, feature::ActionDisabledFlag, Order, Store},
    CoreError,
};

/// Validate that the owner may request a change of the order.
fn validate_order_change(store: &Store, order: &Order, action: ActionDisabledFlag) -> Result<()> {
    let params = order.params();
    // Market orders and the keeper's orders cannot be changed this way: the
    // owner closes a market order once it expires.
    require!(params.is_updatable()?, CoreError::OrderKindNotAllowed);
    store.validate_not_restarted()?.validate_feature_enabled(
        params
            .kind()?
            .try_into()
            .map_err(CoreError::from)
            .map_err(|err| error!(err))?,
        action,
    )?;
    Ok(())
}

/// The accounts definition for [`request_cancel_order`](crate::gmsol_store::request_cancel_order).
#[event_cpi]
#[derive(Accounts)]
pub struct RequestCancelOrder<'info> {
    /// The owner of the order.
    pub owner: Signer<'info>,
    /// Store.
    pub store: AccountLoader<'info, Store>,
    /// The limit-type order to cancel.
    #[account(
        mut,
        constraint = order.load()?.header.store == store.key() @ CoreError::StoreMismatched,
        constraint = order.load()?.header.owner == owner.key() @ CoreError::OwnerMismatched,
    )]
    pub order: AccountLoader<'info, Order>,
}

impl RequestCancelOrder<'_> {
    pub(crate) fn invoke(ctx: Context<Self>) -> Result<()> {
        let accounts = &ctx.accounts;
        let clock = Clock::get()?;
        let delay = {
            let store = accounts.store.load()?;
            validate_order_change(&store, &*accounts.order.load()?, ActionDisabledFlag::Cancel)?;
            store.request_change_delay()
        };
        let effective_at = accounts.order.load_mut()?.header.request_change(
            PendingChange::Cancel,
            delay,
            &clock,
        )?;
        let (id, market_token) = {
            let order = accounts.order.load()?;
            (order.header.id(), *order.market_token())
        };
        EventEmitter::new(&accounts.event_authority, ctx.bumps.event_authority).emit_cpi(
            &OrderCancelRequested {
                store: accounts.store.key(),
                order: accounts.order.key(),
                id,
                market_token,
                owner: accounts.owner.key(),
                requested_at: clock.unix_timestamp,
                effective_at,
            },
        )?;
        Ok(())
    }
}
