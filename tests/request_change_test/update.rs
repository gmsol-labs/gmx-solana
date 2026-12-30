//! An owner's update of a pending limit-type order takes effect at a time
//! fixed when it is requested, and an order keeper, or anyone later, applies it.

use gmsol_programs::{anchor_lang::error::ErrorCode, gmsol_store::types::UpdateOrderParams};
use gmsol_sdk::{client::ops::ExchangeOps, constants::MARKET_USD_UNIT};
use gmsol_solana_utils::transaction_builder::default_before_sign;
use gmsol_store::CoreError;
use gmsol_utils::{
    action::{ActionState, PendingChange},
    config::ActionDisabledFlag,
};
use solana_client::rpc_config::RpcSendTransactionConfig;
use solana_sdk::{account::from_account, clock::Clock, sysvar};

use super::{
    assert_core_error, assert_execution_error, request_change_deployment,
    request_change_deployment_alone, setup::Deployment, transaction_fee, wait_for_clock,
    CLOCK_POLL_INTERVAL, COLLATERAL_AMOUNT, COLLATERAL_TOKEN, EXECUTION_FEE_LAMPORTS,
    PRICE_AFTER_CREATION_SECS, SIZE_USD, TEST_ORACLE_MAX_AGE, TEST_REQUEST_CHANGE_DELAY,
};

/// How far past a change's effective time an execution meant to land after it
/// is sent.
const LANDING_MARGIN_SECS: i64 = 1;
/// How long past an update's effective time the keeper applies it, so that the
/// bounds the update sets are later than the effective time.
const APPLY_MARGIN_SECS: i64 = 1;
/// The trigger price an update sets on a limit increase, in USD. A long limit
/// increase still executes at the current price with it.
const UPDATED_LIMIT_TRIGGER_PRICE_USD: u128 = 500_000;
/// The trigger price an update sets on a stop loss, in USD. The stop loss still
/// does not execute.
const UPDATED_STOP_LOSS_TRIGGER_PRICE_USD: u128 = 2;

fn trigger_update(trigger_price: u128) -> UpdateOrderParams {
    UpdateOrderParams {
        trigger_price: Some(trigger_price),
        ..Default::default()
    }
}

#[tokio::test]
async fn requesting_an_update_keeps_the_order_as_it_was() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("requesting_an_update_keeps_the_order_as_it_was");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&owner, &market_token, false)
        .await?;
    let before = owner.order(&order).await?;
    let new_trigger_price = deployment.collateral_unit_price(UPDATED_LIMIT_TRIGGER_PRICE_USD);

    deployment
        .request_update_order(
            &owner,
            &market_token,
            &order,
            trigger_update(new_trigger_price),
        )
        .await?
        .send()
        .await?;

    let requested = deployment.last_update_requested(&owner, &order).await?;
    assert_eq!(requested.order, order);
    assert_eq!(requested.id, before.header.id);
    assert_eq!(requested.market_token, market_token);
    assert_eq!(requested.params.trigger_price, Some(new_trigger_price));
    assert_eq!(
        requested.effective_at,
        requested
            .requested_at
            .saturating_add_unsigned(TEST_REQUEST_CHANGE_DELAY)
    );
    let update_address =
        deployment.order_update_address(&order, &before.header.market, before.header.id);
    assert_eq!(requested.order_update, update_address);
    let update = deployment
        .order_update(&owner, &update_address)
        .await?
        .expect("the update must be recorded");
    assert_eq!(update.order, order);
    assert_eq!(update.market, before.header.market);
    assert_eq!(update.order_id, before.header.id);
    assert_eq!(update.next_id, requested.next_id);
    assert_eq!(update.effective_at, requested.effective_at);

    let after = owner.order(&order).await?;
    assert_eq!(after.header.id, before.header.id);
    assert_eq!(after.header.updated_at, before.header.updated_at);
    assert_eq!(after.params.trigger_price, before.params.trigger_price);
    assert_eq!(after.header.pending_effective_at, requested.effective_at);

    Ok(())
}

#[tokio::test]
async fn an_unapplied_update_blocks_prices_from_its_effective_time() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("an_unapplied_update_blocks_prices_from_its_effective_time");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let new_trigger_price = deployment.collateral_unit_price(UPDATED_LIMIT_TRIGGER_PRICE_USD);

    // Prices from the effective time on need the update applied first, and the
    // refusal does not cancel the order.
    let blocked = deployment
        .create_limit_increase(&owner, &market_token, true)
        .await?;
    deployment
        .request_update_order(
            &owner,
            &market_token,
            &blocked,
            trigger_update(new_trigger_price),
        )
        .await?
        .send()
        .await?;
    let effective_at = owner.order(&blocked).await?.header.pending_effective_at;
    wait_for_clock(&owner, effective_at).await?;
    let err = deployment
        .execute_order(&blocked, true, Some(effective_at), None, false)
        .await
        .expect_err("prices from the effective time on must wait for the update");
    assert_execution_error(err, CoreError::OrderUpdateNotApplied);
    assert!(matches!(
        owner.order(&blocked).await?.header.action_state()?,
        ActionState::Pending
    ));

    // Prices from before the effective time still execute the order as it was.
    let (other_owner, _) = deployment.funded_owner().await?;
    let executed = deployment
        .create_limit_increase(&other_owner, &market_token, true)
        .await?;
    let created = other_owner.order(&executed).await?;
    wait_for_clock(
        &other_owner,
        created.header.updated_at + PRICE_AFTER_CREATION_SECS,
    )
    .await?;
    deployment
        .request_update_order(
            &other_owner,
            &market_token,
            &executed,
            trigger_update(new_trigger_price),
        )
        .await?
        .send()
        .await?;
    let effective_at = other_owner
        .order(&executed)
        .await?
        .header
        .pending_effective_at;
    deployment
        .execute_order(
            &executed,
            false,
            None,
            Some(effective_at + LANDING_MARGIN_SECS),
            false,
        )
        .await?;
    let completed = other_owner.order(&executed).await?;
    assert!(matches!(
        completed.header.action_state()?,
        ActionState::Completed
    ));
    assert_eq!(completed.params.trigger_price, created.params.trigger_price);

    Ok(())
}

#[tokio::test]
async fn keeper_applies_from_the_effective_time_and_others_after_the_completion_delay(
) -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!(
        "keeper_applies_from_the_effective_time_and_others_after_the_completion_delay"
    );
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let anyone = deployment.funded_client().await?;
    let (owner, market_token) = deployment.funded_owner().await?;
    let new_trigger_price = deployment.collateral_unit_price(UPDATED_LIMIT_TRIGGER_PRICE_USD);

    let order = deployment
        .create_limit_increase(&owner, &market_token, false)
        .await?;
    let order_header = owner.order(&order).await?.header;
    deployment
        .request_update_order(
            &owner,
            &market_token,
            &order,
            trigger_update(new_trigger_price),
        )
        .await?
        .send()
        .await?;
    let requested = deployment.last_update_requested(&owner, &order).await?;

    let err = deployment
        .apply_order_update(&keeper, &order, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await
        .expect_err("the update must not apply before it takes effect");
    assert_core_error(err, CoreError::RequestChangePending);
    let err = deployment
        .apply_order_update(&anyone, &order, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await
        .expect_err("anyone but a keeper must wait past the completion delay");
    assert_core_error(err, CoreError::PermissionDenied);

    wait_for_clock(&keeper, requested.effective_at + APPLY_MARGIN_SECS).await?;
    deployment
        .apply_order_update(&keeper, &order, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await?;
    let applied = owner.order(&order).await?;
    assert_eq!(applied.params.trigger_price, new_trigger_price);
    assert_eq!(applied.header.id, requested.next_id);
    assert!(applied.header.updated_at >= requested.effective_at + APPLY_MARGIN_SECS);
    assert_eq!(applied.header.pending_change, 0);
    assert!(deployment
        .order_update(
            &owner,
            &deployment.order_update_address(&order, &order_header.market, order_header.id),
        )
        .await?
        .is_none());

    let (other_owner, _) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&other_owner, &market_token, false)
        .await?;
    deployment
        .request_update_order(
            &other_owner,
            &market_token,
            &order,
            trigger_update(new_trigger_price),
        )
        .await?
        .send()
        .await?;
    let requested = deployment
        .last_update_requested(&other_owner, &order)
        .await?;
    wait_for_clock(&other_owner, requested.effective_at).await?;
    let err = deployment
        .apply_order_update(&other_owner, &order, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await
        .expect_err("the owner must wait past the completion delay");
    assert_core_error(err, CoreError::PermissionDenied);

    wait_for_clock(
        &other_owner,
        requested
            .effective_at
            .saturating_add_unsigned(TEST_ORACLE_MAX_AGE),
    )
    .await?;
    deployment
        .apply_order_update(&other_owner, &order, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await?;
    assert_eq!(
        other_owner.order(&order).await?.params.trigger_price,
        new_trigger_price
    );

    Ok(())
}

#[tokio::test]
async fn an_applied_update_executes_with_prices_from_after_it() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("an_applied_update_executes_with_prices_from_after_it");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let (owner, market_token) = deployment.funded_owner().await?;
    let new_trigger_price = deployment.collateral_unit_price(UPDATED_LIMIT_TRIGGER_PRICE_USD);

    let order = deployment
        .create_limit_increase(&owner, &market_token, true)
        .await?;
    deployment
        .request_update_order(
            &owner,
            &market_token,
            &order,
            trigger_update(new_trigger_price),
        )
        .await?
        .send()
        .await?;
    let effective_at = owner.order(&order).await?.header.pending_effective_at;
    wait_for_clock(&keeper, effective_at).await?;
    deployment
        .apply_order_update(&keeper, &order, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await?;
    let applied_at = owner.order(&order).await?.header.updated_at;

    deployment
        .execute_order(&order, false, Some(applied_at), None, false)
        .await?;
    let executed = owner.order(&order).await?;
    assert!(matches!(
        executed.header.action_state()?,
        ActionState::Completed
    ));
    assert_eq!(executed.params.trigger_price, new_trigger_price);

    Ok(())
}

#[tokio::test]
async fn market_orders_cannot_request_an_update() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("market_orders_cannot_request_an_update");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let (rpc, order) = owner
        .market_increase(
            &deployment.store,
            &market_token,
            true,
            COLLATERAL_AMOUNT,
            true,
            SIZE_USD * MARKET_USD_UNIT,
        )
        .build_with_address()
        .await?;
    rpc.send().await?;

    let err = deployment
        .request_update_order(
            &owner,
            &market_token,
            &order,
            trigger_update(deployment.collateral_unit_price(UPDATED_LIMIT_TRIGGER_PRICE_USD)),
        )
        .await?
        .send()
        .await
        .expect_err("a market order must not take an update request");
    assert_core_error(err, CoreError::OrderKindNotAllowed);

    Ok(())
}

#[tokio::test]
async fn disabled_update_flag_blocks_the_request_not_the_apply() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("disabled_update_flag_blocks_the_request_not_the_apply");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let new_trigger_price = deployment.collateral_unit_price(UPDATED_STOP_LOSS_TRIGGER_PRICE_USD);

    let (owner, market_token) = deployment.funded_owner().await?;
    let requested = deployment.create_stop_loss(&owner, &market_token).await?;
    {
        let _flags = deployment.lock_stop_loss_decrease_flags().await;
        deployment
            .request_update_order(
                &owner,
                &market_token,
                &requested,
                trigger_update(new_trigger_price),
            )
            .await?
            .send()
            .await?;
    }
    let effective_at = owner.order(&requested).await?.header.pending_effective_at;

    let (other_owner, _) = deployment.funded_owner().await?;
    let refused = deployment
        .create_stop_loss(&other_owner, &market_token)
        .await?;

    deployment
        .with_stop_loss_decrease_flag_disabled(ActionDisabledFlag::Update, async {
            let err = deployment
                .request_update_order(
                    &other_owner,
                    &market_token,
                    &refused,
                    trigger_update(new_trigger_price),
                )
                .await?
                .send()
                .await
                .expect_err("a disabled Update flag must block the request");
            assert_core_error(err, CoreError::FeatureDisabled);

            wait_for_clock(&keeper, effective_at).await?;
            deployment
                .apply_order_update(&keeper, &requested, EXECUTION_FEE_LAMPORTS)
                .await?
                .send()
                .await?;
            Ok(())
        })
        .await?;
    assert_eq!(
        owner.order(&requested).await?.params.trigger_price,
        new_trigger_price
    );

    Ok(())
}

/// Request a trigger price update of a new short limit increase, which does
/// not execute, and return the order, its `OrderUpdate` and the request event.
async fn requested_update(
    deployment: &Deployment,
) -> eyre::Result<(
    gmsol_sdk::Client<gmsol_solana_utils::signer::SignerRef>,
    solana_sdk::pubkey::Pubkey,
    solana_sdk::pubkey::Pubkey,
    gmsol_programs::gmsol_store::events::OrderUpdateRequested,
)> {
    let (owner, market_token) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&owner, &market_token, false)
        .await?;
    let order_header = owner.order(&order).await?.header;
    deployment
        .request_update_order(
            &owner,
            &market_token,
            &order,
            trigger_update(deployment.collateral_unit_price(UPDATED_LIMIT_TRIGGER_PRICE_USD)),
        )
        .await?
        .send()
        .await?;
    let requested = deployment.last_update_requested(&owner, &order).await?;
    let update = deployment.order_update_address(&order, &order_header.market, order_header.id);
    Ok((owner, order, update, requested))
}

/// Apply a new update as a fresh order keeper claiming `claim`, and check that
/// the keeper is paid the claim capped at the deposit and the owner gets the
/// rest of the update account. Returns the deposit.
async fn check_keeper_apply_payment(deployment: &Deployment, claim: u64) -> eyre::Result<u64> {
    let keeper = deployment.funded_order_keeper().await?;
    let (owner, order, update, requested) = requested_update(deployment).await?;
    let deposit = deployment
        .order_update(&owner, &update)
        .await?
        .expect("the update must be recorded")
        .max_execution_lamports;
    assert_eq!(
        deposit,
        owner.order(&order).await?.header.max_execution_lamports
    );
    let rpc = keeper.rpc();
    let update_lamports = rpc.get_balance(&update).await?;
    let owner_lamports = rpc.get_balance(&owner.payer()).await?;
    let keeper_lamports = rpc.get_balance(&keeper.payer()).await?;

    wait_for_clock(&keeper, requested.effective_at).await?;
    let signature = deployment
        .apply_order_update(&keeper, &order, claim)
        .await?
        .send()
        .await?;

    let paid = claim.min(deposit);
    assert_eq!(rpc.get_balance(&update).await?, 0);
    assert_eq!(
        rpc.get_balance(&owner.payer()).await?,
        owner_lamports + update_lamports - paid
    );
    assert_eq!(
        rpc.get_balance(&keeper.payer()).await?,
        keeper_lamports + paid - transaction_fee(&keeper, &signature).await?
    );
    Ok(deposit)
}

#[tokio::test]
async fn keeper_is_paid_its_claim_out_of_the_deposit() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("keeper_is_paid_its_claim_out_of_the_deposit");
    let _enter = span.enter();

    let deposit = check_keeper_apply_payment(deployment, EXECUTION_FEE_LAMPORTS).await?;
    assert!(
        EXECUTION_FEE_LAMPORTS < deposit,
        "the claim must be below the deposit"
    );

    Ok(())
}

#[tokio::test]
async fn keeper_claim_above_the_deposit_is_capped() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("keeper_claim_above_the_deposit_is_capped");
    let _enter = span.enter();

    check_keeper_apply_payment(deployment, u64::MAX).await?;

    Ok(())
}

#[tokio::test]
async fn others_apply_unpaid() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("others_apply_unpaid");
    let _enter = span.enter();

    let anyone = deployment.funded_client().await?;
    let (owner, order, update, requested) = requested_update(deployment).await?;
    let update_lamports = anyone.rpc().get_balance(&update).await?;
    let owner_lamports = anyone.rpc().get_balance(&owner.payer()).await?;

    wait_for_clock(
        &anyone,
        requested
            .effective_at
            .saturating_add_unsigned(TEST_ORACLE_MAX_AGE),
    )
    .await?;
    deployment
        .apply_order_update(&anyone, &order, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await?;

    assert_eq!(
        anyone.rpc().get_balance(&owner.payer()).await?,
        owner_lamports + update_lamports
    );

    Ok(())
}

#[tokio::test]
async fn owner_close_reports_a_pending_update_under_a_delay() -> eyre::Result<()> {
    const REQUEST_CHANGE_PENDING_CODE: u32 = 6139;
    assert_eq!(
        u32::from(CoreError::RequestChangePending),
        REQUEST_CHANGE_PENDING_CODE
    );

    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("owner_close_reports_a_pending_update_under_a_delay");
    let _enter = span.enter();

    let (owner, order, update, requested) = requested_update(deployment).await?;
    let before = owner.order(&order).await?;
    let (_, escrow) = before
        .tokens
        .initial_collateral
        .token_and_account()
        .expect("the collateral escrow must exist");
    assert_eq!(
        deployment.get_token_account_amount(&escrow).await?,
        Some(COLLATERAL_AMOUNT)
    );

    let err = owner
        .close_order(&order)?
        .build()
        .await?
        .send()
        .await
        .expect_err("the order still has a requested update");
    assert_core_error(err, CoreError::RequestChangePending);
    let now = Deployment::clock_timestamp(&owner).await?;
    assert!(
        now < requested.effective_at,
        "the first close must run before the update takes effect: now={now}, effective_at={}",
        requested.effective_at
    );

    let after_completion = requested
        .effective_at
        .saturating_add_unsigned(TEST_ORACLE_MAX_AGE)
        .saturating_add(LANDING_MARGIN_SECS);
    // Use the same bank commitment for the clock read and close preflight.
    let commitment = owner.commitment();
    let rpc = owner.rpc();
    let min_context_slot = loop {
        let response = rpc
            .get_account_with_commitment(&sysvar::clock::id(), commitment)
            .await?;
        let clock: Clock = response
            .value
            .as_ref()
            .and_then(from_account)
            .ok_or_else(|| eyre::eyre!("validator clock account missing or invalid"))?;
        if clock.unix_timestamp >= after_completion {
            break response.context.slot;
        }
        tokio::time::sleep(CLOCK_POLL_INTERVAL).await;
    };
    let err = owner
        .close_order(&order)?
        .build()
        .await?
        .send_with_options(
            false,
            None,
            None,
            RpcSendTransactionConfig {
                preflight_commitment: Some(commitment.commitment),
                min_context_slot: Some(min_context_slot),
                ..Default::default()
            },
            default_before_sign,
        )
        .await
        .expect_err("the effective update is still unapplied");
    assert_core_error(err, CoreError::RequestChangePending);

    let after = owner.order(&order).await?;
    assert_eq!(after.header.pending_change, u8::from(PendingChange::Update));
    assert_eq!(after.header.pending_effective_at, requested.effective_at);
    assert!(deployment.order_update(&owner, &update).await?.is_some());
    assert_eq!(
        deployment.get_token_account_amount(&escrow).await?,
        Some(COLLATERAL_AMOUNT)
    );

    Ok(())
}

#[tokio::test]
async fn a_cleared_delay_lets_the_owner_close_after_a_requested_update() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    let span = tracing::info_span!("a_cleared_delay_lets_the_owner_close_after_a_requested_update");
    let _enter = span.enter();

    let (owner, order, update, _) = requested_update(deployment).await?;
    deployment
        .with_request_change_delay(0, async {
            assert_eq!(
                owner.order(&order).await?.header.pending_change,
                u8::from(PendingChange::Update)
            );
            owner.close_order(&order)?.build().await?.send().await?;
            Ok(())
        })
        .await?;
    assert!(owner
        .order_with_config(&order, Default::default())
        .await?
        .into_value()
        .is_none());
    deployment
        .close_order_update(&owner, &owner.payer(), &order, &update)
        .send()
        .await?;

    Ok(())
}

#[tokio::test]
async fn close_order_update_waits_for_a_pending_update() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("close_order_update_waits_for_a_pending_update");
    let _enter = span.enter();

    let anyone = deployment.funded_client().await?;
    let (owner, order, update, _) = requested_update(deployment).await?;

    let err = deployment
        .close_order_update(&anyone, &owner.payer(), &order, &update)
        .send()
        .await
        .expect_err("the order still waits for the update");
    assert_core_error(err, CoreError::RequestChangePending);
    assert!(deployment.order_update(&owner, &update).await?.is_some());

    Ok(())
}

/// Request an update of a new long limit increase, at the address of `nonce`
/// if one is given, and execute the order with prices from before the update
/// takes effect, which leaves the update over. Returns the owner, the market
/// token, the executed order and its `OrderUpdate`.
async fn leftover_update(
    deployment: &Deployment,
    nonce: Option<[u8; 32]>,
) -> eyre::Result<(
    gmsol_sdk::Client<gmsol_solana_utils::signer::SignerRef>,
    solana_sdk::pubkey::Pubkey,
    solana_sdk::pubkey::Pubkey,
    solana_sdk::pubkey::Pubkey,
)> {
    let (owner, market_token) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase_at(&owner, &market_token, true, nonce)
        .await?;
    let created = owner.order(&order).await?.header;
    wait_for_clock(&owner, created.updated_at + PRICE_AFTER_CREATION_SECS).await?;
    deployment
        .request_update_order(
            &owner,
            &market_token,
            &order,
            trigger_update(deployment.collateral_unit_price(UPDATED_LIMIT_TRIGGER_PRICE_USD)),
        )
        .await?
        .send()
        .await?;
    let effective_at = owner.order(&order).await?.header.pending_effective_at;
    deployment
        .execute_order(
            &order,
            false,
            None,
            Some(effective_at + LANDING_MARGIN_SECS),
            false,
        )
        .await?;
    let executed = owner.order(&order).await?;
    assert!(matches!(
        executed.header.action_state()?,
        ActionState::Completed
    ));
    Ok((
        owner,
        market_token,
        order,
        deployment.order_update_address(&order, &created.market, created.id),
    ))
}

#[tokio::test]
async fn leftover_update_after_execution_is_closable_by_anyone() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("leftover_update_after_execution_is_closable_by_anyone");
    let _enter = span.enter();

    let anyone = deployment.funded_client().await?;
    let (owner, _, order, update) = leftover_update(deployment, None).await?;
    let update_lamports = anyone.rpc().get_balance(&update).await?;
    let owner_lamports = anyone.rpc().get_balance(&owner.payer()).await?;

    deployment
        .close_order_update(&anyone, &owner.payer(), &order, &update)
        .send()
        .await?;
    assert!(deployment.order_update(&owner, &update).await?.is_none());
    let closed = deployment.last_update_closed(&anyone, &order).await?;
    assert_eq!(closed.order, order);
    assert_eq!(closed.owner, owner.payer());
    assert_eq!(closed.order_update, update);
    assert_eq!(
        anyone.rpc().get_balance(&owner.payer()).await?,
        owner_lamports + update_lamports
    );

    Ok(())
}

#[tokio::test]
async fn leftover_update_after_the_order_is_closed_is_closable() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("leftover_update_after_the_order_is_closed_is_closable");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let (owner, _, order, update) = leftover_update(deployment, None).await?;
    keeper.close_order(&order)?.build().await?.send().await?;
    assert!(keeper
        .order_with_config(&order, Default::default())
        .await?
        .into_value()
        .is_none());

    deployment
        .close_order_update(&keeper, &owner.payer(), &order, &update)
        .send()
        .await?;
    assert!(deployment.order_update(&owner, &update).await?.is_none());
    assert_eq!(
        deployment
            .last_update_closed(&keeper, &order)
            .await?
            .order_update,
        update
    );

    Ok(())
}

/// The nonce an order is created at again in a test, after its first order is
/// closed.
const REUSED_NONCE: [u8; 32] = [1; 32];

#[tokio::test]
async fn close_order_update_refuses_another_owner_or_order() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("close_order_update_refuses_another_owner_or_order");
    let _enter = span.enter();

    let anyone = deployment.funded_client().await?;
    let (owner, market_token, order, update) = leftover_update(deployment, None).await?;

    let err = deployment
        .close_order_update(&anyone, &anyone.payer(), &order, &update)
        .send()
        .await
        .expect_err("the update must be closed to the recorded owner");
    assert_eq!(
        gmsol_sdk::Error::from(err).anchor_error_code(),
        Some(ErrorCode::ConstraintHasOne.into())
    );

    let (other_owner, _) = deployment.funded_owner().await?;
    let other_order = deployment
        .create_limit_increase(&other_owner, &market_token, false)
        .await?;
    let err = deployment
        .close_order_update(&anyone, &owner.payer(), &other_order, &update)
        .send()
        .await
        .expect_err("the update must be closed with the order it was requested for");
    assert_eq!(
        gmsol_sdk::Error::from(err).anchor_error_code(),
        Some(ErrorCode::ConstraintSeeds.into())
    );
    assert!(deployment.order_update(&owner, &update).await?.is_some());

    deployment
        .close_order_update(&anyone, &owner.payer(), &order, &update)
        .send()
        .await?;
    assert!(deployment.order_update(&owner, &update).await?.is_none());

    Ok(())
}

#[tokio::test]
async fn leftover_update_is_closable_once_its_order_address_is_reused() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("leftover_update_is_closable_once_its_order_address_is_reused");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let (owner, market_token, order, update) =
        leftover_update(deployment, Some(REUSED_NONCE)).await?;
    keeper.close_order(&order)?.build().await?.send().await?;

    // The order created again at the address has another id, and waits for an
    // update of its own. The executed order used up the owner's collateral.
    deployment
        .mint_or_transfer_to(COLLATERAL_TOKEN, &owner.payer(), COLLATERAL_AMOUNT)
        .await?;
    let reused = deployment
        .create_limit_increase_at(&owner, &market_token, false, Some(REUSED_NONCE))
        .await?;
    assert_eq!(reused, order);
    deployment
        .request_update_order(
            &owner,
            &market_token,
            &reused,
            trigger_update(deployment.collateral_unit_price(UPDATED_LIMIT_TRIGGER_PRICE_USD)),
        )
        .await?
        .send()
        .await?;
    let header = owner.order(&reused).await?.header;
    let own_update = deployment.order_update_address(&reused, &header.market, header.id);
    assert_ne!(own_update, update);

    deployment
        .close_order_update(&keeper, &owner.payer(), &order, &update)
        .send()
        .await?;
    assert!(deployment.order_update(&owner, &update).await?.is_none());
    assert!(deployment
        .order_update(&owner, &own_update)
        .await?
        .is_some());

    Ok(())
}
