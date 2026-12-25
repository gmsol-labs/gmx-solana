//! While the request change delay is set, a full close keeps the position
//! account. A full close by the owner keeps the position cut rent and
//! invalidates the decrease orders on the position. A liquidation also pays
//! the cut rent out and invalidates the increase orders until
//! `prepare_position` restores it.

use gmsol_programs::gmsol_store::{events::TradeEvent, types::PositionState};
use gmsol_programs::{
    anchor_lang::Discriminator,
    gmsol_store::{client::args, types::UpdateOrderParams},
};
use gmsol_sdk::{
    client::ops::{ExchangeOps, MarketOps, SystemProgramOps},
    constants::MARKET_USD_UNIT,
    decode::gmsol::programs::GMSOLCPIEvent,
    Client,
};
use gmsol_solana_utils::signer::SignerRef;
use gmsol_store::CoreError;
use gmsol_utils::{
    action::ActionState,
    market::MarketConfigKey,
    order::{PositionFlag, PositionFlagContainer},
};
use solana_sdk::{commitment_config::CommitmentConfig, pubkey::Pubkey};
use tokio::sync::{Mutex, OnceCell};

use super::{
    assert_core_error, request_change_deployment, setup::Deployment, wait_for_clock,
    COLLATERAL_AMOUNT, COLLATERAL_TOKEN, EXECUTION_FEE_LAMPORTS, SIZE_USD,
};

/// An acceptable price no long increase can execute at, as a unit price.
const UNREACHABLE_ACCEPTABLE_PRICE: u128 = 1;

/// The token the positions of the liquidation market are collateralized in.
const LIQUIDATION_COLLATERAL_TOKEN: &str = "USDG";
const LIQUIDATION_LONG_TOKEN_LIQUIDITY: u64 = 123_000 * 100_000_000;
const LIQUIDATION_SHORT_TOKEN_LIQUIDITY: u64 = 1_500_000;
/// Collateral of each order on the liquidation market.
const LIQUIDATION_COLLATERAL_AMOUNT: u64 = 125 * 100_000_000;
/// Size of the position opened on the liquidation market, 50 times its
/// collateral.
const LIQUIDATION_POSITION_SIZE_USD: u128 = 50 * 125;
/// Size of a pending increase on the liquidation market.
const PENDING_INCREASE_SIZE_USD: u128 = 250;
/// A short LimitIncrease with this trigger price executes at the current
/// price.
const SHORT_TRIGGER_PRICE_USD: u128 = 1;
const UPDATED_SHORT_TRIGGER_PRICE_USD: u128 = 2;
/// The min collateral factor for liquidation that makes every position of the
/// market liquidatable, and the one restored after.
const LIQUIDATABLE_MIN_COLLATERAL_FACTOR: u128 = MARKET_USD_UNIT;
const RESTORED_MIN_COLLATERAL_FACTOR: u128 = MARKET_USD_UNIT / 200;
const LIQUIDATION_FEE_FACTOR: u128 = 5 * MARKET_USD_UNIT / 10_000;

/// Serializes the tests that make the liquidation market's positions
/// liquidatable.
static LIQUIDATION_LOCK: Mutex<()> = Mutex::const_new(());

/// Give `owner` the lamports of another funded client, for the rent of the
/// orders a test keeps open.
async fn add_lamports(deployment: &Deployment, owner: &Client<SignerRef>) -> eyre::Result<()> {
    deployment
        .client
        .transfer(&owner.payer(), Deployment::FUNDED_CLIENT_LAMPORTS)?
        .send()
        .await?;
    Ok(())
}

async fn rent_exempt_balance(client: &Client<SignerRef>, account: &Pubkey) -> eyre::Result<u64> {
    let rpc = client.rpc();
    let len = rpc.get_account(account).await?.data.len();
    Ok(rpc.get_minimum_balance_for_rent_exemption(len).await?)
}

/// Create a market decrease of the whole long position of `owner`.
async fn create_full_decrease(
    deployment: &Deployment,
    owner: &Client<SignerRef>,
    market_token: &Pubkey,
) -> eyre::Result<Pubkey> {
    let (rpc, decrease) = owner
        .market_decrease(
            &deployment.store,
            market_token,
            true,
            0,
            true,
            SIZE_USD * MARKET_USD_UNIT,
        )
        .build_with_address()
        .await?;
    rpc.send().await?;
    Ok(decrease)
}

/// Execute `order` as the keeper with prices from after its last update.
async fn execute(
    deployment: &Deployment,
    owner: &Client<SignerRef>,
    order: &Pubkey,
    cancel_on_execution_error: bool,
) -> eyre::Result<()> {
    let updated_at = owner.order(order).await?.header.updated_at;
    deployment
        .execute_order(
            order,
            cancel_on_execution_error,
            Some(updated_at),
            None,
            true,
        )
        .await
}

async fn action_state(owner: &Client<SignerRef>, order: &Pubkey) -> eyre::Result<ActionState> {
    Ok(owner.order(order).await?.header.action_state()?)
}

fn is_cut_rent_released(state: &PositionState) -> bool {
    PositionFlagContainer::from_value(state.flags).get_flag(PositionFlag::CutRentReleased)
}

const POSITION_INCREASED_LOG: &str = "Program log: [Position] increased";
const POSITION_DECREASED_LOG: &str = "Program log: [Position] decreased";

/// Whether `line` is logged right before `[Position] executed with
/// trade_id=`, which follows the position commit, so after every step of the
/// execution that can still fail.
fn is_logged_at_commit(logs: &[String], line: &str) -> bool {
    logs.windows(2).any(|pair| {
        pair[0] == line && pair[1].starts_with("Program log: [Position] executed with trade_id=")
    })
}

/// Read the [`TradeEvent`] of the last transaction of `address`.
async fn last_trade(client: &Client<SignerRef>, address: &Pubkey) -> eyre::Result<TradeEvent> {
    let slot = client.get_slot(None).await?;
    client
        .last_order_events(address, slot, CommitmentConfig::confirmed())
        .await?
        .into_iter()
        .find_map(|event| match event {
            GMSOLCPIEvent::TradeEvent(event) => Some(event),
            _ => None,
        })
        .ok_or_else(|| eyre::eyre!("no `TradeEvent` was emitted"))
}

#[tokio::test]
async fn a_full_close_keeps_the_cut_rent_and_invalidates_decreases() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("a_full_close_keeps_the_cut_rent_and_invalidates_decreases");
    let _enter = span.enter();

    let store = &deployment.store;
    let (owner, market_token) = deployment.funded_owner().await?;
    add_lamports(deployment, &owner).await?;
    let stop_loss = deployment.create_stop_loss(&owner, &market_token).await?;
    // Opening the position used up the owner's collateral.
    deployment
        .mint_or_transfer_to(COLLATERAL_TOKEN, &owner.payer(), COLLATERAL_AMOUNT)
        .await?;
    let increase = deployment
        .create_limit_increase(&owner, &market_token, true)
        .await?;
    let position = owner.order(&increase).await?.params.position;
    assert_eq!(owner.order(&stop_loss).await?.params.position, position);

    let decrease = create_full_decrease(deployment, &owner, &market_token).await?;
    let rpc = owner.rpc();
    let position_lamports = rpc.get_balance(&position).await?;
    let owner_lamports = rpc.get_balance(&owner.payer()).await?;
    execute(deployment, &owner, &decrease, false).await?;

    assert_eq!(rpc.get_balance(&position).await?, position_lamports);
    assert_eq!(rpc.get_balance(&owner.payer()).await?, owner_lamports);
    let closed = owner.position(&position).await?.state;
    let stop_loss_id = owner.order(&stop_loss).await?.header.id;
    assert!(!is_cut_rent_released(&closed));
    assert_eq!(closed.invalidated_increase_order_id, 0);
    assert!(closed.invalidated_decrease_order_id >= stop_loss_id);
    // The trade event carries the recorded state.
    let trade = last_trade(&owner, &decrease).await?;
    assert_eq!(
        trade.after.invalidated_decrease_order_id,
        closed.invalidated_decrease_order_id
    );
    let logs = deployment.last_transaction_logs(&decrease).await?;
    assert!(logs.iter().any(|log| log == Deployment::POSITION_KEPT_LOG));
    assert!(!logs
        .iter()
        .any(|log| log == Deployment::POSITION_REMOVED_LOG));
    assert!(is_logged_at_commit(&logs, POSITION_DECREASED_LOG));

    let err = owner
        .cancel_order_if_no_position(store, &increase, None)
        .await?
        .send()
        .await
        .expect_err("an increase the position still accepts must not be cancelled");
    assert_core_error(err, CoreError::OrderNotInvalidatedByPosition);
    owner
        .cancel_order_if_no_position(store, &stop_loss, None)
        .await?
        .send()
        .await?;
    assert!(matches!(
        action_state(&owner, &stop_loss).await?,
        ActionState::Cancelled
    ));

    execute(deployment, &owner, &increase, false).await?;
    assert!(matches!(
        action_state(&owner, &increase).await?,
        ActionState::Completed
    ));
    let logs = deployment.last_transaction_logs(&increase).await?;
    assert!(is_logged_at_commit(&logs, POSITION_INCREASED_LOG));

    Ok(())
}

#[tokio::test]
async fn a_failed_increase_keeps_the_empty_position_open() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("a_failed_increase_keeps_the_empty_position_open");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let mut builder = owner.market_increase(
        &deployment.store,
        &market_token,
        true,
        COLLATERAL_AMOUNT,
        true,
        SIZE_USD * MARKET_USD_UNIT,
    );
    builder.acceptable_price(UNREACHABLE_ACCEPTABLE_PRICE);
    let (rpc, order) = builder.build_with_address().await?;
    rpc.send().await?;
    let position = owner.order(&order).await?.params.position;
    let position_lamports = owner.rpc().get_balance(&position).await?;

    execute(deployment, &owner, &order, true).await?;
    assert!(matches!(
        action_state(&owner, &order).await?,
        ActionState::Cancelled
    ));
    assert_eq!(owner.rpc().get_balance(&position).await?, position_lamports);
    let logs = deployment.last_transaction_logs(&order).await?;
    assert!(logs
        .iter()
        .any(|log| log.starts_with("Program log: Execute order error")));
    assert!(!logs
        .iter()
        .any(|log| log.starts_with("Program log: [Position]")));

    Ok(())
}

#[tokio::test]
async fn a_full_close_keeping_the_account_keeps_decreases_valid() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("a_full_close_keeping_the_account_keeps_decreases_valid");
    let _enter = span.enter();

    let store = &deployment.store;
    let (owner, market_token) = deployment.funded_owner().await?;
    add_lamports(deployment, &owner).await?;
    let stop_loss = deployment.create_stop_loss(&owner, &market_token).await?;
    let decrease = create_full_decrease(deployment, &owner, &market_token).await?;
    owner
        .set_should_keep_position_account(store, &decrease, true)?
        .send()
        .await?;
    let position = owner.order(&decrease).await?.params.position;
    execute(deployment, &owner, &decrease, false).await?;

    assert_eq!(
        owner
            .position(&position)
            .await?
            .state
            .invalidated_decrease_order_id,
        0
    );
    let err = owner
        .cancel_order_if_no_position(store, &stop_loss, None)
        .await?
        .send()
        .await
        .expect_err("a decrease must stay valid when the full close keeps the account");
    assert_core_error(err, CoreError::OrderNotInvalidatedByPosition);
    let logs = deployment.last_transaction_logs(&decrease).await?;
    assert!(logs.iter().any(|log| log == Deployment::POSITION_KEPT_LOG));
    assert!(!logs
        .iter()
        .any(|log| log == Deployment::POSITION_REMOVED_LOG));

    Ok(())
}

/// The market of this set whose positions the tests liquidate. No other test
/// uses it.
async fn liquidation_market(deployment: &Deployment) -> eyre::Result<Pubkey> {
    static MARKET_TOKEN: OnceCell<Pubkey> = OnceCell::const_new();

    let market_token = MARKET_TOKEN
        .get_or_try_init(|| async {
            let market_token = deployment
                .prepare_market(
                    Deployment::SELECT_LIQUIDATION_MARKET,
                    LIQUIDATION_LONG_TOKEN_LIQUIDITY,
                    LIQUIDATION_SHORT_TOKEN_LIQUIDITY,
                    true,
                )
                .await?;
            eyre::Ok(*market_token)
        })
        .await?;
    Ok(*market_token)
}

/// Create a short LimitIncrease on the liquidation market that executes at the
/// current price.
async fn create_short_increase(
    deployment: &Deployment,
    owner: &Client<SignerRef>,
    market_token: &Pubkey,
) -> eyre::Result<Pubkey> {
    let (rpc, order) = owner
        .limit_increase(
            &deployment.store,
            market_token,
            false,
            PENDING_INCREASE_SIZE_USD * MARKET_USD_UNIT,
            deployment.collateral_unit_price(SHORT_TRIGGER_PRICE_USD),
            true,
            LIQUIDATION_COLLATERAL_AMOUNT,
        )
        .build_with_address()
        .await?;
    rpc.send().await?;
    Ok(order)
}

/// A liquidated short position with one increase order created before the
/// liquidation.
struct Liquidated {
    owner: Client<SignerRef>,
    market_token: Pubkey,
    position: Pubkey,
    increase: Pubkey,
    /// The position's balance before the liquidation.
    funded_lamports: u64,
    /// The owner's balance before the liquidation.
    owner_lamports: u64,
}

async fn liquidated_position(deployment: &Deployment) -> eyre::Result<Liquidated> {
    let market_token = liquidation_market(deployment).await?;
    let (owner, _) = deployment.funded_owner().await?;
    add_lamports(deployment, &owner).await?;
    add_lamports(deployment, &owner).await?;
    deployment
        .mint_or_transfer_to(
            LIQUIDATION_COLLATERAL_TOKEN,
            &owner.payer(),
            LIQUIDATION_COLLATERAL_AMOUNT * 4,
        )
        .await?;

    let (rpc, open) = owner
        .market_increase(
            &deployment.store,
            &market_token,
            true,
            LIQUIDATION_COLLATERAL_AMOUNT,
            false,
            LIQUIDATION_POSITION_SIZE_USD * MARKET_USD_UNIT,
        )
        .build_with_address()
        .await?;
    rpc.send().await?;
    execute(deployment, &owner, &open, false).await?;
    let position = owner.order(&open).await?.params.position;
    let increase = create_short_increase(deployment, &owner, &market_token).await?;
    assert_eq!(owner.order(&increase).await?.params.position, position);

    let rpc = owner.rpc();
    let funded_lamports = rpc.get_balance(&position).await?;
    let owner_lamports = rpc.get_balance(&owner.payer()).await?;
    liquidate(deployment, &market_token, &position).await?;

    Ok(Liquidated {
        owner,
        market_token,
        position,
        increase,
        funded_lamports,
        owner_lamports,
    })
}

/// Make the positions of the liquidation market liquidatable, liquidate
/// `position` as the keeper, and restore the market config.
async fn liquidate(
    deployment: &Deployment,
    market_token: &Pubkey,
    position: &Pubkey,
) -> eyre::Result<()> {
    let store = &deployment.store;
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    keeper
        .update_market_config_by_key(
            store,
            market_token,
            MarketConfigKey::LiquidationFeeFactor,
            &LIQUIDATION_FEE_FACTOR,
        )?
        .send_without_preflight()
        .await?;
    keeper
        .update_market_config_by_key(
            store,
            market_token,
            MarketConfigKey::MinCollateralFactorForLiquidation,
            &LIQUIDATABLE_MIN_COLLATERAL_FACTOR,
        )?
        .send_without_preflight()
        .await?;
    let liquidated = async {
        let mut builder = keeper.liquidate(&deployment.oracle(), position)?;
        // Keep the order the liquidation creates, so that its rent stays out
        // of the owner's balance.
        builder.close(false);
        deployment
            .execute_with_pyth(
                builder
                    .add_alt(deployment.common_alt().clone())
                    .add_alt(deployment.market_alt().clone()),
                None,
                true,
                true,
            )
            .await?;
        eyre::Ok(())
    }
    .await;
    keeper
        .update_market_config_by_key(
            store,
            market_token,
            MarketConfigKey::MinCollateralFactorForLiquidation,
            &RESTORED_MIN_COLLATERAL_FACTOR,
        )?
        .send_without_preflight()
        .await?;
    liquidated
}

/// Update `order` through a requested update, so that it gets an id from
/// after the liquidation.
async fn update_after_liquidation(
    deployment: &Deployment,
    liquidated: &Liquidated,
    order: &Pubkey,
) -> eyre::Result<()> {
    let owner = &liquidated.owner;
    deployment
        .request_update_order(
            owner,
            &liquidated.market_token,
            order,
            UpdateOrderParams {
                trigger_price: Some(
                    deployment.collateral_unit_price(UPDATED_SHORT_TRIGGER_PRICE_USD),
                ),
                ..Default::default()
            },
        )
        .await?
        .send()
        .await?;
    let effective_at = owner.order(order).await?.header.pending_effective_at;
    wait_for_clock(owner, effective_at).await?;
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    deployment
        .apply_order_update(&keeper, order, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await?;
    Ok(())
}

#[tokio::test]
async fn a_liquidation_pays_out_the_cut_rent_and_invalidates_all_orders() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let _liquidation = LIQUIDATION_LOCK.lock().await;
    let span =
        tracing::info_span!("a_liquidation_pays_out_the_cut_rent_and_invalidates_all_orders");
    let _enter = span.enter();

    let liquidated = liquidated_position(deployment).await?;
    let owner = &liquidated.owner;
    let position = &liquidated.position;
    let rpc = owner.rpc();

    // The keeper is paid the whole cut rent, and the account keeps its
    // rent-exempt balance.
    assert_eq!(
        rpc.get_balance(position).await?,
        rent_exempt_balance(owner, position).await?
    );
    assert_eq!(
        rpc.get_balance(&owner.payer()).await?,
        liquidated.owner_lamports
    );
    let state = owner.position(position).await?.state;
    let increase_id = owner.order(&liquidated.increase).await?.header.id;
    assert!(is_cut_rent_released(&state));
    assert!(state.invalidated_increase_order_id >= increase_id);
    assert!(state.invalidated_decrease_order_id >= increase_id);
    // A position rebuilt from the liquidation's trade event shows the same.
    let trade = last_trade(owner, position).await?;
    let rebuilt = PositionState::from(trade.after.clone());
    assert!(is_cut_rent_released(&rebuilt));
    assert_eq!(
        rebuilt.invalidated_increase_order_id,
        state.invalidated_increase_order_id
    );
    assert_eq!(
        rebuilt.invalidated_decrease_order_id,
        state.invalidated_decrease_order_id
    );
    let logs = deployment.last_transaction_logs(position).await?;
    assert!(logs.iter().any(|log| log == Deployment::POSITION_KEPT_LOG));
    assert!(!logs
        .iter()
        .any(|log| log == Deployment::POSITION_REMOVED_LOG));

    owner
        .cancel_order_if_no_position(&deployment.store, &liquidated.increase, None)
        .await?
        .send()
        .await?;
    assert!(matches!(
        action_state(owner, &liquidated.increase).await?,
        ActionState::Cancelled
    ));

    Ok(())
}

#[tokio::test]
async fn an_increase_updated_after_a_liquidation_waits_for_the_cut_rent() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let _liquidation = LIQUIDATION_LOCK.lock().await;
    let span =
        tracing::info_span!("an_increase_updated_after_a_liquidation_waits_for_the_cut_rent");
    let _enter = span.enter();

    let liquidated = liquidated_position(deployment).await?;
    let owner = &liquidated.owner;
    update_after_liquidation(deployment, &liquidated, &liquidated.increase).await?;
    assert!(
        owner.order(&liquidated.increase).await?.header.id
            > owner
                .position(&liquidated.position)
                .await?
                .state
                .invalidated_increase_order_id
    );

    execute(deployment, owner, &liquidated.increase, true).await?;
    assert!(matches!(
        action_state(owner, &liquidated.increase).await?,
        ActionState::Cancelled
    ));

    Ok(())
}

#[tokio::test]
async fn restoring_the_cut_rent_invalidates_increases_updated_before_it() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let _liquidation = LIQUIDATION_LOCK.lock().await;
    let span =
        tracing::info_span!("restoring_the_cut_rent_invalidates_increases_updated_before_it");
    let _enter = span.enter();

    let liquidated = liquidated_position(deployment).await?;
    let owner = &liquidated.owner;
    let position = &liquidated.position;
    update_after_liquidation(deployment, &liquidated, &liquidated.increase).await?;

    // Without `prepare_position` a new increase is refused.
    let (mut rpc, _) = owner
        .limit_increase(
            &deployment.store,
            &liquidated.market_token,
            false,
            PENDING_INCREASE_SIZE_USD * MARKET_USD_UNIT,
            deployment.collateral_unit_price(SHORT_TRIGGER_PRICE_USD),
            true,
            LIQUIDATION_COLLATERAL_AMOUNT,
        )
        .build_with_address()
        .await?;
    let instructions = rpc
        .instructions_with_options(true, None, None)
        .into_iter()
        .filter(|ix| !ix.data.starts_with(args::PreparePosition::DISCRIMINATOR))
        .collect();
    let compute_budget = *rpc.compute_budget_mut();
    let err = owner
        .store_transaction()
        .pre_instructions(instructions, true)
        .compute_budget(compute_budget)
        .send()
        .await
        .expect_err("an increase must wait for the cut rent to be restored");
    assert_core_error(err, CoreError::PositionCutRentReleased);

    let restored = create_short_increase(deployment, owner, &liquidated.market_token).await?;
    assert_eq!(
        owner.rpc().get_balance(position).await?,
        liquidated.funded_lamports
    );
    let restored_state = owner.position(position).await?.state;
    assert!(!is_cut_rent_released(&restored_state));
    let updated_id = owner.order(&liquidated.increase).await?.header.id;
    assert!(restored_state.invalidated_increase_order_id >= updated_id);

    execute(deployment, owner, &liquidated.increase, true).await?;
    assert!(matches!(
        action_state(owner, &liquidated.increase).await?,
        ActionState::Cancelled
    ));
    let err = owner
        .cancel_order_if_no_position(&deployment.store, &restored, None)
        .await?
        .send()
        .await
        .expect_err("an increase created after the restore must stay valid");
    assert_core_error(err, CoreError::OrderNotInvalidatedByPosition);

    // The increase after the restore commits its revertible copy of the state,
    // which carries what the restore recorded.
    execute(deployment, owner, &restored, false).await?;
    assert!(matches!(
        action_state(owner, &restored).await?,
        ActionState::Completed
    ));
    let increased = owner.position(position).await?.state;
    assert!(!is_cut_rent_released(&increased));
    assert_eq!(
        increased.invalidated_increase_order_id,
        restored_state.invalidated_increase_order_id
    );
    assert_eq!(
        increased.invalidated_decrease_order_id,
        restored_state.invalidated_decrease_order_id
    );

    Ok(())
}
