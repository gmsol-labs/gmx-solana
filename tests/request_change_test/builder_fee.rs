//! While the request change delay is set, a builder fee checkpoint is
//! accepted only in the slot its order was created or last updated in.

use gmsol_programs::gmsol_store::types::UpdateOrderParams;
use gmsol_sdk::{
    client::ops::{BuilderFeeOps, ExchangeOps},
    constants::MARKET_USD_UNIT,
};
use gmsol_store::CoreError;

use super::{
    assert_core_error, request_change_deployment, wait_for_clock, COLLATERAL_AMOUNT,
    COLLATERAL_TOKEN, EXECUTION_FEE_LAMPORTS, SIZE_USD, TEST_ORACLE_MAX_AGE,
};

/// The trigger price of a short limit increase that does not execute during
/// the test, in USD.
const UNREACHED_TRIGGER_PRICE_USD: u128 = 400_000;
/// How far the clock must move past the order's creation before the
/// checkpoint, so that the checkpoint lands in a later slot.
const CLOCK_ADVANCE_SECS: i64 = 1;

#[tokio::test]
async fn builder_fee_revocation_in_a_later_slot_is_refused() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("builder_fee_revocation_in_a_later_slot_is_refused");
    let _enter = span.enter();

    let store = &deployment.store;
    let (owner, market_token) = deployment.funded_owner().await?;
    let owner_user = owner.find_user_address(store, &owner.payer());
    deployment
        .mint_or_transfer_to(COLLATERAL_TOKEN, &owner_user, 0)
        .await?;

    let decimals = deployment
        .token(COLLATERAL_TOKEN)
        .expect("must exist")
        .config
        .decimals;
    let trigger_price =
        UNREACHED_TRIGGER_PRICE_USD * MARKET_USD_UNIT / 10u128.pow(u32::from(decimals));
    let (rpc, order) = owner
        .limit_increase(
            store,
            &market_token,
            false,
            SIZE_USD * MARKET_USD_UNIT,
            trigger_price,
            true,
            COLLATERAL_AMOUNT,
        )
        .prepare_final_output_token_escrow(true)
        .build_with_address()
        .await?;
    rpc.send().await?;
    let created = owner.order(&order).await?.header;
    wait_for_clock(&owner, created.updated_at + CLOCK_ADVANCE_SECS).await?;

    let err = owner
        .set_builder_fee(store, &order, &owner_user, 0, None)
        .await?
        .send()
        .await
        .expect_err("a revocation in a later slot must be refused");
    assert_core_error(err, CoreError::PreconditionsAreNotMet);

    Ok(())
}

#[tokio::test]
async fn builder_fee_checkpoint_while_applying_an_update_is_accepted() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("builder_fee_checkpoint_while_applying_an_update_is_accepted");
    let _enter = span.enter();

    let store = &deployment.store;
    let (owner, market_token) = deployment.funded_owner().await?;
    let owner_user = owner.find_user_address(store, &owner.payer());
    deployment
        .mint_or_transfer_to(COLLATERAL_TOKEN, &owner_user, 0)
        .await?;

    let order = deployment
        .create_limit_increase(&owner, &market_token, false)
        .await?;
    let trigger_price = owner.order(&order).await?.params.trigger_price;
    deployment
        .request_update_order(
            &owner,
            &market_token,
            &order,
            UpdateOrderParams {
                trigger_price: Some(trigger_price),
                ..Default::default()
            },
        )
        .await?
        .send()
        .await?;
    let requested = deployment.last_update_requested(&owner, &order).await?;
    // The owner applies the update itself, which it may do once
    // `OracleMaxAge` has passed since the update took effect.
    wait_for_clock(
        &owner,
        requested
            .effective_at
            .saturating_add_unsigned(TEST_ORACLE_MAX_AGE),
    )
    .await?;

    let checkpoint = owner
        .set_builder_fee(store, &order, &owner_user, 0, None)
        .await?;
    deployment
        .apply_order_update(&owner, &order, EXECUTION_FEE_LAMPORTS)
        .await?
        .merge(checkpoint)
        .send()
        .await?;
    assert_eq!(owner.order(&order).await?.builder, owner_user);

    Ok(())
}
