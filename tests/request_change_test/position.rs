//! The owner's close of an empty position account takes effect at a time
//! fixed when it is requested.

use gmsol_store::CoreError;
use gmsol_utils::action::ActionState;

use super::{
    assert_core_error, request_change_deployment, wait_for_clock, PRICE_AFTER_CREATION_SECS,
    TEST_REQUEST_CHANGE_DELAY,
};

/// How far past a change's effective time an execution meant to land after it
/// is sent.
const LANDING_MARGIN_SECS: i64 = 1;

#[tokio::test]
async fn request_close_refuses_a_non_empty_position() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("request_close_refuses_a_non_empty_position");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let position = deployment.open_position(&owner, &market_token).await?;

    let err = deployment
        .request_close_empty_position(&owner, &position)
        .send()
        .await
        .expect_err("a position that is not empty must not take a close request");
    assert_core_error(err, CoreError::PreconditionsAreNotMet);
    assert_eq!(owner.position(&position).await?.closing_effective_at, 0);

    Ok(())
}

#[tokio::test]
async fn increases_priced_from_the_close_expire() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("increases_priced_from_the_close_expire");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    // Creating the increase prepares its empty position account.
    let order = deployment
        .create_limit_increase(&owner, &market_token, true)
        .await?;
    let position = owner.order(&order).await?.params.position;

    deployment
        .request_close_empty_position(&owner, &position)
        .send()
        .await?;
    let requested = deployment.last_close_requested(&owner, &position).await?;
    assert_eq!(requested.position, position);
    assert_eq!(
        requested.effective_at,
        requested
            .requested_at
            .saturating_add_unsigned(TEST_REQUEST_CHANGE_DELAY)
    );
    assert_eq!(
        owner.position(&position).await?.closing_effective_at,
        requested.effective_at
    );

    wait_for_clock(&owner, requested.effective_at).await?;
    deployment
        .execute_order(&order, true, Some(requested.effective_at), None, false)
        .await?;
    assert!(matches!(
        owner.order(&order).await?.header.action_state()?,
        ActionState::Cancelled
    ));
    assert_eq!(
        owner.position(&position).await?.closing_effective_at,
        requested.effective_at
    );

    Ok(())
}

#[tokio::test]
async fn an_increase_priced_before_the_close_drops_the_request() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("an_increase_priced_before_the_close_drops_the_request");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&owner, &market_token, true)
        .await?;
    let created = owner.order(&order).await?;
    let position = created.params.position;
    wait_for_clock(
        &owner,
        created.header.updated_at + PRICE_AFTER_CREATION_SECS,
    )
    .await?;

    deployment
        .request_close_empty_position(&owner, &position)
        .send()
        .await?;
    let effective_at = owner.position(&position).await?.closing_effective_at;
    deployment
        .execute_order(
            &order,
            false,
            None,
            Some(effective_at + LANDING_MARGIN_SECS),
            false,
        )
        .await?;

    assert!(matches!(
        owner.order(&order).await?.header.action_state()?,
        ActionState::Completed
    ));
    assert_eq!(owner.position(&position).await?.closing_effective_at, 0);

    Ok(())
}
