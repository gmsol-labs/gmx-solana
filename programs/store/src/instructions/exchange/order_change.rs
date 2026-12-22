use anchor_lang::{prelude::*, Discriminator};
use gmsol_callback::{
    interface::{ActionKind, CallbackInterface},
    CALLBACK_AUTHORITY_SEED,
};
use gmsol_utils::{action::ActionCallbackKind, InitSpace};

use crate::{
    events::{
        EventEmitter, OrderCancelRequested, OrderUpdateClosed, OrderUpdateRequested, OrderUpdated,
    },
    ops::execution_fee::{PayExecutionFeeOperation, TransferExecutionFeeOperation},
    states::{
        callback::CallbackAuthority,
        common::action::{On, PendingChange},
        feature::ActionDisabledFlag,
        order_update::OrderUpdateInit,
        Market, Order, OrderUpdate, RoleKey, Seed, Store, UpdateOrderParams, UserHeader,
    },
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

/// The accounts definition for [`request_update_order`](crate::gmsol_store::request_update_order).
#[event_cpi]
#[derive(Accounts)]
pub struct RequestUpdateOrder<'info> {
    /// The owner of the order, paying for the update account and its
    /// execution lamports.
    #[account(mut)]
    pub owner: Signer<'info>,
    /// Store.
    pub store: AccountLoader<'info, Store>,
    /// Market, which allocates the order id the update gives the order.
    #[account(mut, has_one = store)]
    pub market: AccountLoader<'info, Market>,
    /// The limit-type order to update.
    #[account(
        mut,
        constraint = order.load()?.header.store == store.key() @ CoreError::StoreMismatched,
        constraint = order.load()?.header.market == market.key() @ CoreError::MarketMismatched,
        constraint = order.load()?.header.owner == owner.key() @ CoreError::OwnerMismatched,
    )]
    pub order: AccountLoader<'info, Order>,
    /// The User Account of the order's owner.
    #[account(
        constraint = user.load()?.is_initialized() @ CoreError::InvalidUserAccount,
        has_one = store,
        has_one = owner,
        seeds = [UserHeader::SEED, store.key().as_ref(), owner.key().as_ref()],
        bump = user.load()?.bump,
    )]
    pub user: AccountLoader<'info, UserHeader>,
    /// The account holding the requested update.
    #[account(
        init,
        payer = owner,
        space = 8 + OrderUpdate::INIT_SPACE,
        seeds = [
            OrderUpdate::SEED,
            order.key().as_ref(),
            market.key().as_ref(),
            &order.load()?.header.id.to_le_bytes(),
        ],
        bump,
    )]
    pub order_update: AccountLoader<'info, OrderUpdate>,
    /// The system program.
    pub system_program: Program<'info, System>,
}

impl RequestUpdateOrder<'_> {
    pub(crate) fn invoke(ctx: Context<Self>, params: &UpdateOrderParams) -> Result<()> {
        let accounts = &ctx.accounts;
        let clock = Clock::get()?;
        let (delay, order_id, max_execution_lamports, market_token, fee_discount_rank) = {
            let store = accounts.store.load()?;
            let order = accounts.order.load()?;
            validate_order_change(&store, &order, ActionDisabledFlag::Update)?;
            order.validate_update(params)?;
            (
                store.request_change_delay(),
                order.header.id,
                order.header.max_execution_lamports,
                *order.market_token(),
                if order.params().kind()?.is_user_initiated_position() {
                    Some(accounts.user.load()?.gt.rank())
                } else {
                    None
                },
            )
        };
        let next_id = accounts.market.load_mut()?.indexer_mut().next_order_id()?;
        let effective_at = accounts.order.load_mut()?.header.request_change(
            PendingChange::Update,
            delay,
            &clock,
        )?;
        accounts.order_update.load_init()?.init(OrderUpdateInit {
            bump: ctx.bumps.order_update,
            store: accounts.store.key(),
            market: accounts.market.key(),
            order: accounts.order.key(),
            owner: accounts.owner.key(),
            order_id,
            next_id,
            params,
            effective_at,
            max_execution_lamports,
            clock: &clock,
            fee_discount_rank,
        });
        // The keeper applying the update is paid out of this deposit, so the
        // order keeps its own execution lamports.
        TransferExecutionFeeOperation::builder()
            .payment(accounts.order_update.to_account_info())
            .payer(accounts.owner.to_account_info())
            .execution_lamports(max_execution_lamports)
            .system_program(accounts.system_program.to_account_info())
            .build()
            .execute()?;
        EventEmitter::new(&accounts.event_authority, ctx.bumps.event_authority).emit_cpi(
            &OrderUpdateRequested {
                store: accounts.store.key(),
                order: accounts.order.key(),
                id: order_id,
                market_token,
                owner: accounts.owner.key(),
                order_update: accounts.order_update.key(),
                next_id,
                params: *params,
                requested_at: clock.unix_timestamp,
                effective_at,
            },
        )?;
        Ok(())
    }
}

/// The accounts definition for [`apply_order_update`](crate::gmsol_store::apply_order_update).
#[event_cpi]
#[derive(Accounts)]
pub struct ApplyOrderUpdate<'info> {
    /// The executor, paid the execution fee when it is an ORDER_KEEPER.
    #[account(mut)]
    pub authority: Signer<'info>,
    /// Store.
    pub store: AccountLoader<'info, Store>,
    /// The owner of the order, receiving the rest of the update account.
    /// CHECK: checked against the order and the update account.
    #[account(mut)]
    pub owner: UncheckedAccount<'info>,
    /// The order to update.
    #[account(
        mut,
        constraint = order.load()?.header.store == store.key() @ CoreError::StoreMismatched,
        constraint = order.load()?.header.owner == owner.key() @ CoreError::OwnerMismatched,
    )]
    pub order: AccountLoader<'info, Order>,
    /// The requested update.
    #[account(
        mut,
        close = owner,
        has_one = store,
        has_one = order,
        has_one = owner,
        seeds = [
            OrderUpdate::SEED,
            order.key().as_ref(),
            order.load()?.header.market.as_ref(),
            &order.load()?.header.id.to_le_bytes(),
        ],
        bump = order_update.load()?.bump,
    )]
    pub order_update: AccountLoader<'info, OrderUpdate>,
    /// Callback authority.
    #[account(
        seeds = [CALLBACK_AUTHORITY_SEED],
        bump = callback_authority.bump(),
    )]
    pub callback_authority: Option<Account<'info, CallbackAuthority>>,
    /// Callback program.
    pub callback_program: Option<Interface<'info, CallbackInterface>>,
    /// Config account for callback.
    /// CHECK: expected to be checked by the callback program.
    #[account(mut)]
    pub callback_shared_data_account: Option<UncheckedAccount<'info>>,
    /// Action stats account for callback.
    /// CHECK: expected to be checked by the callback program.
    #[account(mut)]
    pub callback_partitioned_data_account: Option<UncheckedAccount<'info>>,
}

impl ApplyOrderUpdate<'_> {
    pub(crate) fn invoke(ctx: Context<Self>, execution_fee: u64) -> Result<()> {
        let accounts = &ctx.accounts;
        let clock = Clock::get()?;
        let now = clock.unix_timestamp;
        let (params, next_id, effective_at, max_execution_lamports, fee_discount_rank) = {
            let update = accounts.order_update.load()?;
            (
                update.params(),
                update.next_id,
                update.effective_at,
                update.max_execution_lamports,
                update.fee_discount_rank,
            )
        };

        let store = accounts.store.load()?;
        let is_keeper = {
            let store = store.validate_not_restarted()?;
            // Any authority that is not an order keeper, including one `has_role`
            // returns an error for, may apply the update once it is open.
            let is_keeper = matches!(
                store.has_role(accounts.authority.key, RoleKey::ORDER_KEEPER),
                Ok(true)
            );
            // Executions priced before the effective time can land until
            // `OracleMaxAge` has passed since, and applying the update makes
            // them fail, so anyone but an order keeper waits until then.
            let open_at = effective_at
                .checked_add_unsigned(store.request_change_completion_delay())
                .ok_or_else(|| error!(CoreError::ValueOverflow))?;
            require!(is_keeper || now >= open_at, CoreError::PermissionDenied);
            is_keeper
        };

        {
            let mut order = accounts.order.load_mut()?;
            let taken = order.header.take_change(PendingChange::Update, now)?;
            require_eq!(taken, effective_at, CoreError::Internal);
            order.apply_requested_update(next_id, &params, &clock)?;
            order.apply_requested_fee_discount_rank(fee_discount_rank, store.gt());
        }
        drop(store);

        {
            let order = accounts.order.load()?;
            EventEmitter::new(&accounts.event_authority, ctx.bumps.event_authority)
                .emit_cpi(&OrderUpdated::new(false, &accounts.order.key(), &order)?)?;
        }
        accounts.handle_updated()?;

        if is_keeper {
            PayExecutionFeeOperation::builder()
                .payer(accounts.order_update.to_account_info())
                .receiver(accounts.authority.to_account_info())
                .execution_lamports(execution_fee.min(max_execution_lamports))
                .build()
                .execute()?;
        }
        Ok(())
    }

    #[inline(never)]
    fn handle_updated(&self) -> Result<()> {
        let order = self.order.load()?;
        match order.header.callback_kind()? {
            ActionCallbackKind::Disabled => {}
            ActionCallbackKind::General => {
                let (Some(authority), Some(program), Some(shared_data), Some(partitioned_data)) = (
                    self.callback_authority.as_ref(),
                    self.callback_program.as_ref(),
                    self.callback_shared_data_account.as_ref(),
                    self.callback_partitioned_data_account.as_ref(),
                ) else {
                    msg!("[Callback] callback is specified, but required accounts are missing");
                    return err!(CoreError::InvalidArgument);
                };
                order.header.invoke_general_callback(
                    On::Updated(ActionKind::Order),
                    authority,
                    program,
                    shared_data,
                    partitioned_data,
                    &self.owner,
                    self.order.as_ref(),
                    &[],
                )?;
            }
            kind => {
                msg!("[Callback] unsupported callback kind: {}", kind);
            }
        }
        Ok(())
    }
}

/// The accounts definition for [`close_order_update`](crate::gmsol_store::close_order_update).
#[event_cpi]
#[derive(Accounts)]
pub struct CloseOrderUpdate<'info> {
    /// The owner of the order, receiving the rent and the deposit of the
    /// update account.
    /// CHECK: checked against the update account.
    #[account(mut)]
    pub owner: UncheckedAccount<'info>,
    /// The order the update was requested for. It may have been closed.
    /// CHECK: checked against the update account, and read only while it is
    /// an order.
    pub order: UncheckedAccount<'info>,
    /// The update to close.
    #[account(
        mut,
        close = owner,
        has_one = order,
        has_one = owner,
        seeds = [
            OrderUpdate::SEED,
            order.key().as_ref(),
            order_update.load()?.market.as_ref(),
            &order_update.load()?.order_id.to_le_bytes(),
        ],
        bump = order_update.load()?.bump,
    )]
    pub order_update: AccountLoader<'info, OrderUpdate>,
}

impl CloseOrderUpdate<'_> {
    pub(crate) fn invoke(ctx: Context<Self>) -> Result<()> {
        let (store, order_id, market) = {
            let update = ctx.accounts.order_update.load()?;
            (update.store, update.order_id, update.market)
        };
        // The order the update was requested for keeps it while the update is
        // pending.
        let order = ctx.accounts.order.to_account_info();
        if *order.owner == crate::ID {
            let data = order.try_borrow_data()?;
            if data.get(..Order::DISCRIMINATOR.len()) == Some(Order::DISCRIMINATOR) {
                let start = Order::DISCRIMINATOR.len();
                let bytes = data
                    .get(start..start + std::mem::size_of::<Order>())
                    .ok_or_else(|| error!(CoreError::Internal))?;
                let order: &Order =
                    bytemuck::try_from_bytes(bytes).map_err(|_| error!(CoreError::Internal))?;
                let is_waiting = order.header.id == order_id
                    && order.header.market == market
                    && order
                        .header
                        .pending_effective_at(PendingChange::Update)?
                        .is_some();
                require!(!is_waiting, CoreError::RequestChangePending);
            }
        }
        EventEmitter::new(&ctx.accounts.event_authority, ctx.bumps.event_authority).emit_cpi(
            &OrderUpdateClosed {
                store,
                order: ctx.accounts.order.key(),
                owner: ctx.accounts.owner.key(),
                order_update: ctx.accounts.order_update.key(),
            },
        )?;
        Ok(())
    }
}
