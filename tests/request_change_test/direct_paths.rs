//! While the request change delay is set, the owner cancels or updates a
//! pending limit-type order only through a request and cannot close an empty
//! position account, and while it is zero the owner does all of these directly.

use gmsol_programs::gmsol_store::types::UpdateOrderParams;
use gmsol_sdk::client::ops::ExchangeOps;
use gmsol_store::CoreError;
use gmsol_utils::{action::PendingChange, config::ActionDisabledFlag};
use solana_sdk::pubkey::Pubkey;

use super::{
    assert_core_error, request_change_deployment, request_change_deployment_alone, transaction_fee,
    wait_for_clock, TEST_ORACLE_MAX_AGE,
};

/// The trigger price an update would set, as a unit price.
const UPDATED_TRIGGER_PRICE: u128 = 1;

fn completion_time(effective_at: i64) -> i64 {
    effective_at.saturating_add_unsigned(TEST_ORACLE_MAX_AGE)
}

#[tokio::test]
async fn owner_cannot_close_a_limit_order_without_a_requested_cancel() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("owner_cannot_close_a_limit_order_without_a_requested_cancel");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&owner, &market_token, false)
        .await?;

    let err = owner
        .close_order(&order)?
        .build()
        .await?
        .send()
        .await
        .expect_err("the owner must request the cancel first");
    assert_core_error(err, CoreError::RequestChangeDelayed);

    Ok(())
}

#[tokio::test]
async fn owner_completes_a_requested_cancel_after_the_completion_delay() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("owner_completes_a_requested_cancel_after_the_completion_delay");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let balance_before = deployment.collateral_balance(&owner.payer()).await?;
    let order = deployment
        .create_limit_increase(&owner, &market_token, false)
        .await?;
    let approved = owner.order(&order).await?.header;
    deployment
        .request_cancel_order(&owner, &order, &approved.market, approved.id)
        .send()
        .await?;
    let effective_at = owner.order(&order).await?.header.pending_effective_at;

    wait_for_clock(&owner, effective_at).await?;
    let err = owner
        .close_order(&order)?
        .build()
        .await?
        .send()
        .await
        .expect_err("the owner must wait until no execution priced before the cancel can land");
    assert_core_error(err, CoreError::RequestChangePending);

    wait_for_clock(&owner, completion_time(effective_at)).await?;
    // The close returns the balances of the order and its escrows, unused
    // execution lamports included, to the owner.
    let rpc = owner.rpc();
    let tokens = owner.order(&order).await?.tokens;
    let mut closed = vec![order];
    for token in [
        &tokens.initial_collateral,
        &tokens.final_output_token,
        &tokens.long_token,
        &tokens.short_token,
    ] {
        if token.account != Pubkey::default() && !closed.contains(&token.account) {
            closed.push(token.account);
        }
    }
    let mut closed_lamports = 0;
    for account in &closed {
        closed_lamports += rpc.get_balance(account).await?;
    }
    let owner_lamports = rpc.get_balance(&owner.payer()).await?;

    let signature = owner.close_order(&order)?.build().await?.send().await?;
    assert_eq!(
        deployment.collateral_balance(&owner.payer()).await?,
        balance_before
    );
    assert_eq!(
        rpc.get_balance(&owner.payer()).await?,
        owner_lamports + closed_lamports - transaction_fee(&owner, &signature).await?
    );

    Ok(())
}

#[tokio::test]
async fn a_cleared_delay_lets_the_owner_close_after_a_requested_cancel() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    let span = tracing::info_span!("a_cleared_delay_lets_the_owner_close_after_a_requested_cancel");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&owner, &market_token, false)
        .await?;
    let approved = owner.order(&order).await?;
    let signature = owner.request_cancel_order(&order, &approved).send().await?;
    let requested = owner.order(&order).await?.header;
    assert_eq!(requested.pending_change, PendingChange::Cancel as u8);
    assert!(requested.pending_effective_at > 0);
    let receipt = owner
        .order_change_receipt(
            &signature,
            &order,
            &approved,
            gmsol_sdk::client::order_change::OrderChangeRequest::Cancel,
        )
        .await?;
    assert_eq!(receipt.effective_at, requested.pending_effective_at);
    let mut other_market = approved;
    other_market.market_token = Pubkey::new_unique();
    assert!(matches!(
        owner
            .order_change_receipt(
                &signature,
                &order,
                &other_market,
                gmsol_sdk::client::order_change::OrderChangeRequest::Cancel,
            )
            .await,
        Err(gmsol_sdk::Error::NotFound)
    ));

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

    Ok(())
}

#[tokio::test]
async fn a_cleared_delay_lets_the_owner_update_over_a_requested_update() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    let span = tracing::info_span!("a_cleared_delay_lets_the_owner_update_over_a_requested_update");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&owner, &market_token, false)
        .await?;
    let requested_params = UpdateOrderParams {
        trigger_price: Some(UPDATED_TRIGGER_PRICE + 1),
        ..Default::default()
    };
    let before = owner.order(&order).await?;
    owner
        .request_update_order(&order, &before, requested_params)
        .send()
        .await?;
    let update = owner.find_order_update_address(&order, &before.header.market, before.header.id);
    let reserved_id = owner
        .order_update(&update)
        .await?
        .expect("requested update")
        .next_id;
    assert_eq!(
        owner.order(&order).await?.header.pending_change,
        u8::from(gmsol_utils::action::PendingChange::Update)
    );

    deployment
        .with_request_change_delay(0, async {
            let params = UpdateOrderParams {
                trigger_price: Some(UPDATED_TRIGGER_PRICE),
                ..Default::default()
            };
            owner
                .update_order(&deployment.store, &market_token, &order, params, None)
                .await?
                .send()
                .await?;
            Ok(())
        })
        .await?;
    let directly_updated = owner.order(&order).await?;
    assert_eq!(directly_updated.header.pending_change, 0);
    assert_eq!(directly_updated.params.trigger_price, UPDATED_TRIGGER_PRICE);
    assert_ne!(directly_updated.header.id, before.header.id);
    assert_ne!(directly_updated.header.id, reserved_id);

    // The requested update was dropped, so anyone may clean it up.
    let updates = owner
        .order_updates(&deployment.store, Some(&owner.payer()))
        .await?
        .into_value();
    assert!(updates[&update].closable);
    owner.close_order_update(&update).await?.send().await?;
    assert!(owner.order_update(&update).await?.is_none());

    Ok(())
}

#[tokio::test]
async fn owner_completes_a_requested_cancel_with_the_cancel_flag_disabled() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span =
        tracing::info_span!("owner_completes_a_requested_cancel_with_the_cancel_flag_disabled");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let order = deployment.create_stop_loss(&owner, &market_token).await?;
    let approved = owner.order(&order).await?.header;
    {
        let _flags = deployment.lock_stop_loss_decrease_flags().await;
        deployment
            .request_cancel_order(&owner, &order, &approved.market, approved.id)
            .send()
            .await?;
    }
    let effective_at = owner.order(&order).await?.header.pending_effective_at;
    wait_for_clock(&owner, completion_time(effective_at)).await?;

    deployment
        .with_stop_loss_decrease_flag_disabled(ActionDisabledFlag::Cancel, async {
            owner.close_order(&order)?.build().await?.send().await?;
            Ok(())
        })
        .await?;
    assert!(owner
        .order_with_config(&order, Default::default())
        .await?
        .into_value()
        .is_none());

    Ok(())
}

#[tokio::test]
async fn update_order_v2_is_refused_under_a_delay() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("update_order_v2_is_refused_under_a_delay");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&owner, &market_token, false)
        .await?;

    let err = owner
        .update_order(
            &deployment.store,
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
        .expect_err("the owner must request the update instead");
    assert_core_error(err, CoreError::RequestChangeDelayed);

    Ok(())
}

#[tokio::test]
async fn close_empty_position_is_refused_under_a_delay() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("close_empty_position_is_refused_under_a_delay");
    let _enter = span.enter();

    let store = &deployment.store;
    let (owner, market_token) = deployment.funded_owner().await?;
    // Creating the increase prepares its empty position account.
    let order = deployment
        .create_limit_increase(&owner, &market_token, false)
        .await?;
    let position = owner.order(&order).await?.params.position;

    let err = owner
        .close_empty_position(store, &position)?
        .send()
        .await
        .expect_err("closing the account would cancel the orders on it at once");
    assert_core_error(err, CoreError::RequestChangeDelayed);
    owner.position(&position).await?;

    Ok(())
}

#[tokio::test]
async fn requests_are_refused_without_a_delay() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    let span = tracing::info_span!("requests_are_refused_without_a_delay");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    // Creating the increase prepares its empty position account.
    let order = deployment
        .create_limit_increase(&owner, &market_token, false)
        .await?;
    let approved = owner.order(&order).await?.header;

    deployment
        .with_request_change_delay(0, async {
            let err = deployment
                .request_cancel_order(&owner, &order, &approved.market, approved.id)
                .send()
                .await
                .expect_err("without a delay the owner cancels directly");
            assert_core_error(err, CoreError::RequestChangeNotDelayed);

            let err = deployment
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
                .await
                .expect_err("without a delay the owner updates directly");
            assert_core_error(err, CoreError::RequestChangeNotDelayed);
            Ok(())
        })
        .await?;
    assert_eq!(owner.order(&order).await?.header.pending_change, 0);

    Ok(())
}
