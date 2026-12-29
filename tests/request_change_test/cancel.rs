//! An owner's cancel of a pending limit-type order takes effect at a time
//! fixed when it is requested.

use gmsol_programs::gmsol_store::types::UpdateOrderParams;
use gmsol_sdk::{client::ops::ExchangeOps, constants::MARKET_USD_UNIT};
use gmsol_store::CoreError;
use gmsol_utils::{
    action::{ActionState, PendingChange},
    config::ActionDisabledFlag,
};

use super::{
    assert_core_error, assert_execution_error, request_change_deployment,
    request_change_deployment_alone, setup::Deployment, wait_for_clock, COLLATERAL_AMOUNT,
    EXECUTION_FEE_LAMPORTS, PRICE_AFTER_CREATION_SECS, SIZE_USD, TEST_REQUEST_CHANGE_DELAY,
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
        .request_cancel_order(&owner, &order, &before.header.market, before.header.id)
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
    assert_eq!(after.header.pending_change, PendingChange::Cancel as u8);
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
    let approved = owner.order(&order).await?.header;
    deployment
        .request_cancel_order(&owner, &order, &approved.market, approved.id)
        .send()
        .await?;
    let before = owner.rpc().get_account(&order).await?;

    let err = deployment
        .request_cancel_order(&owner, &order, &approved.market, approved.id)
        .send()
        .await
        .expect_err("a second cancel must be refused");
    assert_core_error(err, CoreError::RequestChangePending);
    assert_eq!(owner.rpc().get_account(&order).await?, before);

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

    assert_eq!(owner.rpc().get_account(&order).await?, before);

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
    let approved = owner.order(&order).await?.header;
    let before = owner.rpc().get_account(&order).await?;

    let err = deployment
        .request_cancel_order(&other, &order, &approved.market, approved.id)
        .send()
        .await
        .expect_err("only the order's owner may request a cancel");
    assert_core_error(err, CoreError::OwnerMismatched);
    assert_eq!(owner.rpc().get_account(&order).await?, before);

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
    let approved = owner.order(&order).await?.header;
    wait_for_clock(&owner, approved.updated_at + PRICE_AFTER_CREATION_SECS).await?;

    deployment
        .request_cancel_order(&owner, &order, &approved.market, approved.id)
        .send()
        .await?;
    let requested = owner.order(&order).await?.header;
    assert_eq!(requested.pending_change, PendingChange::Cancel as u8);
    let effective_at = requested.pending_effective_at;
    assert!(effective_at > 0);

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

    let approved = owner.order(&order).await?.header;
    deployment
        .request_cancel_order(&owner, &order, &approved.market, approved.id)
        .send()
        .await?;
    let effective_at = owner.order(&order).await?.header.pending_effective_at;
    wait_for_clock(&owner, effective_at).await?;

    let before = owner.rpc().get_account(&order).await?;
    let err = deployment
        .execute_order(&order, false, Some(effective_at), None, false)
        .await
        .expect_err("a price from the cancel's effective time on must not execute the order");
    assert_execution_error(err, CoreError::OracleTimestampsAreLargerThanRequired);
    assert_eq!(owner.rpc().get_account(&order).await?, before);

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

    owner.close_order(&order)?.build().await?.send().await?;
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

    let approved = owner.order(&order).await?.header;
    let before = owner.rpc().get_account(&order).await?;
    let err = deployment
        .request_cancel_order(&owner, &order, &approved.market, approved.id)
        .send()
        .await
        .expect_err("a market order must not take a cancel request");
    assert_core_error(err, CoreError::OrderKindNotAllowed);
    assert_eq!(owner.rpc().get_account(&order).await?, before);

    Ok(())
}

#[tokio::test]
async fn disabled_cancel_flag_blocks_the_request() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("disabled_cancel_flag_blocks_the_request");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let order = deployment.create_stop_loss(&owner, &market_token).await?;
    let approved = owner.order(&order).await?.header;
    let before = owner.rpc().get_account(&order).await?;

    deployment
        .with_stop_loss_decrease_flag_disabled(ActionDisabledFlag::Cancel, async {
            let err = deployment
                .request_cancel_order(&owner, &order, &approved.market, approved.id)
                .send()
                .await
                .expect_err("a disabled Cancel flag must block the request");
            assert_core_error(err, CoreError::FeatureDisabled);
            assert_eq!(owner.rpc().get_account(&order).await?, before);
            Ok(())
        })
        .await?;

    Ok(())
}

#[tokio::test]
async fn a_cancel_for_a_different_market_leaves_the_order_unchanged() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("a_cancel_for_a_different_market_leaves_the_order_unchanged");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&owner, &market_token, false)
        .await?;
    let approved = owner.order(&order).await?.header;
    let other_market_token = deployment
        .market_token("SOL", "WSOL", "USDG")
        .expect("the second market must be initialized");
    let other_market = owner.find_market_address(&deployment.store, other_market_token);
    assert_ne!(other_market, approved.market);
    let before = owner.rpc().get_account(&order).await?;

    let err = deployment
        .request_cancel_order(&owner, &order, &other_market, approved.id)
        .send()
        .await
        .expect_err("the market must match the order");
    assert_core_error(err, CoreError::MarketMismatched);
    assert_eq!(owner.rpc().get_account(&order).await?, before);

    Ok(())
}

#[tokio::test]
async fn a_cancel_for_the_previous_id_cannot_cancel_an_updated_order() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("a_cancel_for_the_previous_id_cannot_cancel_an_updated_order");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let keeper = deployment.funded_order_keeper().await?;
    let order = deployment
        .create_limit_increase(&owner, &market_token, false)
        .await?;
    let approved = owner.order(&order).await?.header;
    let cancel = deployment.request_cancel_order(&owner, &order, &approved.market, approved.id);

    deployment
        .request_update_order(
            &owner,
            &market_token,
            &order,
            UpdateOrderParams {
                trigger_price: Some(UPDATED_TRIGGER_PRICE),
                ..Default::default()
            },
        )
        .await?
        .send()
        .await?;
    let effective_at = owner.order(&order).await?.header.pending_effective_at;
    wait_for_clock(&keeper, effective_at + LANDING_MARGIN_SECS).await?;
    deployment
        .apply_order_update(&keeper, &order, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await?;

    let updated = owner.order(&order).await?;
    assert_ne!(updated.header.id, approved.id);
    assert_eq!(updated.header.market, approved.market);
    assert_eq!(updated.params.trigger_price, UPDATED_TRIGGER_PRICE);
    assert!(updated.header.action_state()?.is_pending());
    assert_eq!(updated.header.pending_change, PendingChange::None as u8);
    let before = owner.rpc().get_account(&order).await?;

    let err = cancel
        .send()
        .await
        .expect_err("the previous id must fail after the update was applied");
    assert_core_error(err, CoreError::OrderIdMismatched);
    assert_eq!(owner.rpc().get_account(&order).await?, before);

    let larger_id = updated
        .header
        .id
        .checked_add(1u64 << 32)
        .expect("the fixture id must leave room for another high word");
    let err = deployment
        .request_cancel_order(&owner, &order, &updated.header.market, larger_id)
        .send()
        .await
        .expect_err("a larger id with the same low 32 bits must fail");
    assert_core_error(err, CoreError::OrderIdMismatched);
    assert_eq!(owner.rpc().get_account(&order).await?, before);

    deployment
        .request_cancel_order(&owner, &order, &updated.header.market, updated.header.id)
        .send()
        .await?;
    assert_eq!(
        owner.order(&order).await?.header.pending_change,
        PendingChange::Cancel as u8
    );

    Ok(())
}

#[tokio::test]
async fn a_cancel_for_a_closed_order_cannot_cancel_its_replacement() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    let span = tracing::info_span!("a_cancel_for_a_closed_order_cannot_cancel_its_replacement");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let nonce = [2; 32];
    let order = deployment
        .create_limit_increase_at(&owner, &market_token, false, Some(nonce))
        .await?;
    let approved = owner.order(&order).await?.header;
    let cancel = deployment.request_cancel_order(&owner, &order, &approved.market, approved.id);

    deployment
        .with_request_change_delay(0, async {
            owner.close_order(&order)?.build().await?.send().await?;
            Ok(())
        })
        .await?;
    assert!(owner
        .order_with_config(&order, Default::default())
        .await?
        .into_value()
        .is_none());

    let replacement = deployment
        .create_limit_increase_at(&owner, &market_token, false, Some(nonce))
        .await?;
    assert_eq!(replacement, order);
    let replacement = owner.order(&order).await?.header;
    assert_ne!(replacement.id, approved.id);
    assert_eq!(replacement.market, approved.market);
    assert!(replacement.action_state()?.is_pending());
    assert_eq!(replacement.pending_change, PendingChange::None as u8);
    let before = owner.rpc().get_account(&order).await?;

    let err = cancel
        .send()
        .await
        .expect_err("the id of the closed order must fail for its replacement");
    assert_core_error(err, CoreError::OrderIdMismatched);
    assert_eq!(owner.rpc().get_account(&order).await?, before);

    Ok(())
}

#[tokio::test]
async fn a_cancel_with_a_mismatched_id_preserves_a_pending_cancel() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("a_cancel_with_a_mismatched_id_preserves_a_pending_cancel");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&owner, &market_token, false)
        .await?;
    let approved = owner.order(&order).await?.header;
    deployment
        .request_cancel_order(&owner, &order, &approved.market, approved.id)
        .send()
        .await?;
    assert_eq!(
        owner.order(&order).await?.header.pending_change,
        PendingChange::Cancel as u8
    );
    let before = owner.rpc().get_account(&order).await?;

    let err = deployment
        .request_cancel_order(&owner, &order, &approved.market, 0)
        .send()
        .await
        .expect_err("an id mismatch must fail before the pending change check");
    assert_core_error(err, CoreError::OrderIdMismatched);
    assert_eq!(owner.rpc().get_account(&order).await?, before);

    Ok(())
}
