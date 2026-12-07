//! An owner's cancel of a pending limit-type order takes effect at a time
//! fixed when it is requested.

use gmsol_programs::gmsol_store::types::UpdateOrderParams;
use gmsol_sdk::{client::ops::ExchangeOps, constants::MARKET_USD_UNIT};
use gmsol_store::CoreError;
use gmsol_utils::{action::ActionState, config::ActionDisabledFlag};

use super::{
    assert_core_error, assert_execution_error, request_change_deployment, setup::Deployment,
    wait_for_clock, COLLATERAL_AMOUNT, EXECUTION_FEE_LAMPORTS, PRICE_AFTER_CREATION_SECS, SIZE_USD,
    TEST_REQUEST_CHANGE_DELAY,
};

/// How far past a change's effective time an execution meant to land after it
/// is sent.
const LANDING_MARGIN_SECS: i64 = 1;
/// The trigger price an update would set, as a unit price.
const UPDATED_TRIGGER_PRICE: u128 = 1;

#[tokio::test]
async fn requesting_a_cancel_changes_nothing_but_the_header() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("requesting_a_cancel_changes_nothing_but_the_header");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&owner, &market_token, false)
        .await?;
    let before = owner.order(&order).await?;
    let (_, escrow) = before
        .tokens
        .initial_collateral
        .token_and_account()
        .expect("the collateral escrow must exist");
    let escrowed_before = deployment.get_token_account_amount(&escrow).await?;

    deployment
        .request_cancel_order(&owner, &order)
        .send()
        .await?;

    let requested = deployment.last_cancel_requested(&owner, &order).await?;
    assert_eq!(requested.order, order);
    assert_eq!(requested.id, before.header.id);
    assert_eq!(requested.market_token, market_token);
    assert_eq!(
        requested.effective_at,
        requested
            .requested_at
            .saturating_add_unsigned(TEST_REQUEST_CHANGE_DELAY)
    );

    let after = owner.order(&order).await?;
    assert_eq!(after.header.pending_effective_at, requested.effective_at);
    assert!(matches!(after.header.action_state()?, ActionState::Pending));
    assert_eq!(
        after.params.size_delta_value,
        before.params.size_delta_value
    );
    assert_eq!(after.params.trigger_price, before.params.trigger_price);
    assert_eq!(
        after.params.acceptable_price,
        before.params.acceptable_price
    );
    assert_eq!(
        after.params.initial_collateral_delta_amount,
        before.params.initial_collateral_delta_amount
    );
    assert_eq!(
        deployment.get_token_account_amount(&escrow).await?,
        escrowed_before
    );

    Ok(())
}

#[tokio::test]
async fn a_pending_cancel_cannot_be_replaced() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("a_pending_cancel_cannot_be_replaced");
    let _enter = span.enter();

    let store = &deployment.store;
    let (owner, market_token) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&owner, &market_token, false)
        .await?;
    deployment
        .request_cancel_order(&owner, &order)
        .send()
        .await?;
    let effective_at = owner.order(&order).await?.header.pending_effective_at;

    let err = deployment
        .request_cancel_order(&owner, &order)
        .send()
        .await
        .expect_err("a second cancel must be refused");
    assert_core_error(err, CoreError::RequestChangePending);

    let err = owner
        .update_order(
            store,
            &market_token,
            &order,
            UpdateOrderParams {
                trigger_price: Some(UPDATED_TRIGGER_PRICE),
                ..Default::default()
            },
            None,
        )
        .await?
        .send()
        .await
        .expect_err("an update must be refused while a cancel is pending");
    assert_core_error(err, CoreError::RequestChangePending);

    assert_eq!(
        owner.order(&order).await?.header.pending_effective_at,
        effective_at
    );

    Ok(())
}

#[tokio::test]
async fn only_the_owner_can_request_a_cancel() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("only_the_owner_can_request_a_cancel");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&owner, &market_token, true)
        .await?;
    let (other, _) = deployment.funded_owner().await?;

    let err = deployment
        .request_cancel_order(&other, &order)
        .send()
        .await
        .expect_err("only the order's owner may request a cancel");
    assert_core_error(err, CoreError::OwnerMismatched);
    assert_eq!(owner.order(&order).await?.header.pending_change, 0);

    Ok(())
}

#[tokio::test]
async fn execution_priced_before_the_cancel_still_executes() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("execution_priced_before_the_cancel_still_executes");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&owner, &market_token, true)
        .await?;
    let created_at = owner.order(&order).await?.header.updated_at;
    wait_for_clock(&owner, created_at + PRICE_AFTER_CREATION_SECS).await?;

    deployment
        .request_cancel_order(&owner, &order)
        .send()
        .await?;
    let effective_at = owner.order(&order).await?.header.pending_effective_at;

    // The prices are fetched now, before the cancel takes effect, and the
    // execution lands after it.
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
    assert_eq!(executed.header.pending_change, 0);
    assert_eq!(executed.header.pending_effective_at, 0);

    Ok(())
}

#[tokio::test]
async fn execution_priced_from_the_cancel_expires() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("execution_priced_from_the_cancel_expires");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let (owner, market_token) = deployment.funded_owner().await?;
    let balance_before = deployment.collateral_balance(&owner.payer()).await?;
    let order = deployment
        .create_limit_increase(&owner, &market_token, true)
        .await?;

    deployment
        .request_cancel_order(&owner, &order)
        .send()
        .await?;
    let effective_at = owner.order(&order).await?.header.pending_effective_at;
    wait_for_clock(&owner, effective_at).await?;

    let err = deployment
        .execute_order(&order, false, Some(effective_at), None, false)
        .await
        .expect_err("a price from the cancel's effective time on must not execute the order");
    assert_execution_error(err, CoreError::OracleTimestampsAreLargerThanRequired);

    let lamports_before = keeper.rpc().get_balance(&order).await?;
    deployment
        .execute_order(&order, true, Some(effective_at), None, false)
        .await?;

    let expired = owner.order(&order).await?;
    assert!(matches!(
        expired.header.action_state()?,
        ActionState::Cancelled
    ));
    assert_eq!(
        keeper.rpc().get_balance(&order).await?,
        lamports_before - EXECUTION_FEE_LAMPORTS,
        "the keeper must have been paid the execution fee"
    );

    keeper.close_order(&order)?.build().await?.send().await?;
    assert_eq!(
        deployment.collateral_balance(&owner.payer()).await?,
        balance_before
    );

    Ok(())
}

#[tokio::test]
async fn market_orders_cannot_request_a_cancel() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("market_orders_cannot_request_a_cancel");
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
        .request_cancel_order(&owner, &order)
        .send()
        .await
        .expect_err("a market order must not take a cancel request");
    assert_core_error(err, CoreError::OrderKindNotAllowed);
    assert_eq!(owner.order(&order).await?.header.pending_change, 0);

    Ok(())
}

#[tokio::test]
async fn disabled_cancel_flag_blocks_the_request() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("disabled_cancel_flag_blocks_the_request");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let order = deployment.create_stop_loss(&owner, &market_token).await?;

    deployment
        .with_stop_loss_decrease_flag_disabled(ActionDisabledFlag::Cancel, async {
            let err = deployment
                .request_cancel_order(&owner, &order)
                .send()
                .await
                .expect_err("a disabled Cancel flag must block the request");
            assert_core_error(err, CoreError::FeatureDisabled);
            Ok(())
        })
        .await?;
    assert_eq!(owner.order(&order).await?.header.pending_change, 0);

    Ok(())
}
