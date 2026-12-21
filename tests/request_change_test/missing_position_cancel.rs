use std::{
    future::Future,
    panic::{resume_unwind, AssertUnwindSafe},
};

use futures_util::FutureExt;
use gmsol_sdk::{
    client::ops::{ConfigOps, ExchangeOps, RoleOps, SystemProgramOps},
    constants::MARKET_USD_UNIT,
    Client,
};
use gmsol_solana_utils::signer::SignerRef;
use gmsol_store::CoreError;
use gmsol_utils::{
    action::ActionState,
    config::{ActionDisabledFlag, DomainDisabledFlag},
    role::RoleKey,
};
use solana_sdk::pubkey::Pubkey;

use super::{
    assert_core_error, request_change_deployment, request_change_deployment_alone,
    setup::Deployment, wait_for_clock, COLLATERAL_AMOUNT, SIZE_USD, TEST_ORACLE_MAX_AGE,
};

/// The caller holds the exclusive deployment guard.
async fn with_limit_increase_cancel_disabled<Fut>(
    deployment: &Deployment,
    test: Fut,
) -> eyre::Result<()>
where
    Fut: Future<Output = eyre::Result<()>>,
{
    let admin = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let toggle = |enable| {
        admin.toggle_feature(
            &deployment.store,
            DomainDisabledFlag::LimitIncrease,
            ActionDisabledFlag::Cancel,
            enable,
        )
    };
    toggle(false).send_without_preflight().await?;
    let result = AssertUnwindSafe(test).catch_unwind().await;
    let restored = toggle(true).send_without_preflight().await;
    match result {
        Ok(result) => result?,
        Err(panic) => resume_unwind(panic),
    }
    restored?;
    Ok(())
}

/// Use the production close path to orphan a funded LimitIncrease.
/// The caller holds the exclusive deployment guard and has set the delay to zero.
async fn orphan_limit_increase(
    deployment: &Deployment,
) -> eyre::Result<(Client<SignerRef>, Pubkey)> {
    let (owner, market_token) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&owner, &market_token, false)
        .await?;
    let position = owner.order(&order).await?.params.position;
    owner
        .close_empty_position(&deployment.store, &position)?
        .send()
        .await?;
    assert!(owner
        .rpc()
        .get_account_with_commitment(&position, owner.commitment())
        .await?
        .value
        .is_none());
    Ok((owner, order))
}

async fn assert_refunded(
    deployment: &Deployment,
    owner: &Client<SignerRef>,
    order: &Pubkey,
) -> eyre::Result<()> {
    assert!(owner
        .order_with_config(order, Default::default())
        .await?
        .into_value()
        .is_none());
    assert_eq!(
        deployment.collateral_balance(&owner.payer()).await?,
        COLLATERAL_AMOUNT
    );
    Ok(())
}

#[tokio::test]
async fn owner_cancel_of_an_order_with_a_missing_position_requires_an_enabled_flag(
) -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    deployment
        .with_request_change_delay(0, async {
            let store = &deployment.store;
            let (owner, order) = orphan_limit_increase(deployment).await?;
            let escrow = owner.order(&order).await?.tokens.initial_collateral.account;
            assert_eq!(
                deployment.get_token_account_amount(&escrow).await?,
                Some(COLLATERAL_AMOUNT)
            );

            with_limit_increase_cancel_disabled(deployment, async {
                let err = owner
                    .close_order(&order)?
                    .build()
                    .await?
                    .send()
                    .await
                    .expect_err(
                        "a disabled Cancel flag must block directly closing a pending order",
                    );
                assert_core_error(err, CoreError::FeatureDisabled);

                let err = owner
                    .cancel_order_if_no_position(store, &order, None)
                    .await?
                    .send()
                    .await
                    .expect_err(
                        "a disabled Cancel flag must block the owner when the position is missing",
                    );
                assert_core_error(err, CoreError::FeatureDisabled);

                let cancel = owner
                    .cancel_order_if_no_position(store, &order, None)
                    .await?;
                deployment
                    .client
                    .grant_role(store, &owner.payer(), RoleKey::ORDER_KEEPER)
                    .send()
                    .await?;
                let result = cancel.send().await;
                deployment
                    .client
                    .revoke_role(store, &owner.payer(), RoleKey::ORDER_KEEPER)
                    .send()
                    .await?;
                assert_core_error(
                    result.expect_err(
                        "the owner must follow the owner rule even with the keeper role",
                    ),
                    CoreError::FeatureDisabled,
                );
                assert!(owner
                    .order(&order)
                    .await?
                    .header
                    .action_state()?
                    .is_pending());
                assert_eq!(
                    deployment.get_token_account_amount(&escrow).await?,
                    Some(COLLATERAL_AMOUNT)
                );
                Ok(())
            })
            .await?;

            owner
                .cancel_order_if_no_position(store, &order, None)
                .await?
                .send()
                .await?;
            assert!(owner
                .order(&order)
                .await?
                .header
                .action_state()?
                .is_cancelled());
            owner.close_order(&order)?.build().await?.send().await?;
            assert_refunded(deployment, &owner, &order).await
        })
        .await
}

#[tokio::test]
async fn distinct_order_keeper_can_cancel_and_refund_an_order_while_paused() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    let store = &deployment.store;
    let (owner, order) = deployment
        .with_request_change_delay(0, orphan_limit_increase(deployment))
        .await?;
    let keeper = deployment.funded_client().await?;
    assert_ne!(keeper.payer(), owner.payer());
    assert_eq!(deployment.collateral_balance(&owner.payer()).await?, 0);

    with_limit_increase_cancel_disabled(deployment, async {
        let err = keeper
            .cancel_order_if_no_position(store, &order, None)
            .await?
            .send()
            .await
            .expect_err("a signer other than the owner must be an ORDER_KEEPER");
        assert_core_error(err, CoreError::PermissionDenied);
        assert!(owner
            .order(&order)
            .await?
            .header
            .action_state()?
            .is_pending());

        deployment
            .client
            .grant_role(store, &keeper.payer(), RoleKey::ORDER_KEEPER)
            .send()
            .await?;
        keeper
            .cancel_order_if_no_position(store, &order, None)
            .await?
            .send()
            .await?;
        assert!(owner
            .order(&order)
            .await?
            .header
            .action_state()?
            .is_cancelled());

        let err = owner
            .cancel_order_if_no_position(store, &order, None)
            .await?
            .send()
            .await
            .expect_err("a cancelled order must fail the pending-state check");
        assert_core_error(err, CoreError::PreconditionsAreNotMet);
        assert!(keeper
            .order(&order)
            .await?
            .header
            .action_state()?
            .is_cancelled());
        keeper.close_order(&order)?.build().await?.send().await?;
        assert_refunded(deployment, &owner, &order).await
    })
    .await
}

/// Leave a pending decrease on the position when a keeper executes a full close.
async fn full_close_with_pending_stop_loss(
    deployment: &Deployment,
) -> eyre::Result<(Client<SignerRef>, Pubkey, Pubkey)> {
    let (owner, market_token) = deployment.funded_owner().await?;
    deployment
        .client
        .transfer(&owner.payer(), Deployment::FUNDED_CLIENT_LAMPORTS)?
        .send()
        .await?;
    let stop_loss = deployment.create_stop_loss(&owner, &market_token).await?;
    let position = owner.order(&stop_loss).await?.params.position;
    let (rpc, decrease) = owner
        .market_decrease(
            &deployment.store,
            &market_token,
            true,
            0,
            true,
            SIZE_USD * MARKET_USD_UNIT,
        )
        .build_with_address()
        .await?;
    rpc.send().await?;
    let created_at = owner.order(&decrease).await?.header.updated_at;
    deployment
        .execute_order(&decrease, false, Some(created_at), None, true)
        .await?;
    assert!(matches!(
        owner.order(&decrease).await?.header.action_state()?,
        ActionState::Completed
    ));
    Ok((owner, stop_loss, position))
}

#[tokio::test]
async fn owner_cancel_is_blocked_after_a_zero_delay_full_close() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    deployment
        .with_request_change_delay(0, async {
            let (owner, order, position) = full_close_with_pending_stop_loss(deployment).await?;
            assert!(owner
                .rpc()
                .get_account_with_commitment(&position, owner.commitment())
                .await?
                .value
                .is_none());

            deployment
                .with_stop_loss_decrease_flag_disabled(ActionDisabledFlag::Cancel, async {
                    let err = owner
                        .cancel_order_if_no_position(&deployment.store, &order, None)
                        .await?
                        .send()
                        .await
                        .expect_err("the position deleted by a full close is missing");
                    assert_core_error(err, CoreError::FeatureDisabled);
                    assert!(owner
                        .order(&order)
                        .await?
                        .header
                        .action_state()?
                        .is_pending());
                    Ok(())
                })
                .await
        })
        .await
}

#[tokio::test]
async fn owner_can_cancel_an_order_invalidated_by_a_retained_position_while_paused(
) -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let (owner, order, position) = full_close_with_pending_stop_loss(deployment).await?;
    let order_id = owner.order(&order).await?.header.id;
    assert!(
        owner
            .position(&position)
            .await?
            .state
            .invalidated_decrease_order_id
            >= order_id
    );

    deployment
        .with_stop_loss_decrease_flag_disabled(ActionDisabledFlag::Cancel, async {
            owner
                .cancel_order_if_no_position(&deployment.store, &order, None)
                .await?
                .send()
                .await?;
            assert!(owner
                .order(&order)
                .await?
                .header
                .action_state()?
                .is_cancelled());
            Ok(())
        })
        .await
}

#[tokio::test]
async fn owner_completes_a_recorded_cancel_of_an_order_with_a_missing_position_while_paused(
) -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    let (owner, order) = deployment
        .with_request_change_delay(0, orphan_limit_increase(deployment))
        .await?;
    deployment
        .request_cancel_order(&owner, &order)
        .send()
        .await?;
    let effective_at = owner.order(&order).await?.header.pending_effective_at;

    with_limit_increase_cancel_disabled(deployment, async {
        let err = owner
            .cancel_order_if_no_position(&deployment.store, &order, None)
            .await?
            .send()
            .await
            .expect_err("a recorded request still follows the owner rule for a missing position");
        assert_core_error(err, CoreError::FeatureDisabled);
        let err = owner
            .close_order(&order)?
            .build()
            .await?
            .send()
            .await
            .expect_err("closing a recorded cancel still requires the completion delay");
        assert_core_error(err, CoreError::RequestChangePending);

        wait_for_clock(&owner, effective_at + TEST_ORACLE_MAX_AGE as i64).await?;
        owner.close_order(&order)?.build().await?.send().await?;
        assert_refunded(deployment, &owner, &order).await
    })
    .await
}
