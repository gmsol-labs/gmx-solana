use gmsol_programs::gmsol_store::types::UpdateOrderParams;
use gmsol_sdk::{
    client::ops::{ExchangeOps, SystemProgramOps},
    constants::MARKET_USD_UNIT,
    Client,
};
use gmsol_solana_utils::signer::SignerRef;
use gmsol_store::CoreError;
use gmsol_utils::{
    action::ActionState,
    order::{PositionFlag, PositionFlagContainer},
};
use solana_sdk::pubkey::Pubkey;

use super::{
    assert_core_error, assert_execution_error, request_change_deployment_alone, setup::Deployment,
    wait_for_clock, COLLATERAL_AMOUNT, COLLATERAL_TOKEN, EXECUTION_FEE_LAMPORTS, SIZE_USD,
};

/// The long limit decrease can execute at the current price.
const LIMIT_DECREASE_TRIGGER_PRICE_USD: u128 = 1;

/// A later long limit increase trigger that still allows execution.
const UPDATED_LIMIT_INCREASE_TRIGGER_PRICE_USD: u128 = 500_000;

struct ClosedPosition {
    address: Pubkey,
    increase: Pubkey,
    decrease: Pubkey,
    second_increase: Option<Pubkey>,
}

async fn create_full_decrease(
    deployment: &Deployment,
    owner: &Client<SignerRef>,
    market_token: &Pubkey,
) -> eyre::Result<Pubkey> {
    let (transaction, order) = owner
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
    transaction.send().await?;
    Ok(order)
}

async fn execute(
    deployment: &Deployment,
    owner: &Client<SignerRef>,
    order: &Pubkey,
) -> eyre::Result<()> {
    let pending = owner.order(order).await?;
    let position = owner.position(&pending.params.position).await?;
    let after = pending.header.updated_at.max(position.state.increased_at);
    deployment
        .execute_order(order, false, Some(after), None, false)
        .await
}

/// Close the original account and leave its pending orders in place.
async fn close_with_pending_orders(
    deployment: &Deployment,
    owner: &Client<SignerRef>,
    market_token: &Pubkey,
    keep_second_increase: bool,
) -> eyre::Result<ClosedPosition> {
    deployment
        .client
        .transfer(&owner.payer(), Deployment::FUNDED_CLIENT_LAMPORTS)?
        .send()
        .await?;
    let address = deployment.open_position(owner, market_token).await?;
    let (transaction, decrease) = owner
        .limit_decrease(
            &deployment.store,
            market_token,
            true,
            SIZE_USD * MARKET_USD_UNIT,
            deployment.collateral_unit_price(LIMIT_DECREASE_TRIGGER_PRICE_USD),
            true,
            0,
        )
        .build_with_address()
        .await?;
    transaction.send().await?;
    deployment
        .mint_or_transfer_to(
            COLLATERAL_TOKEN,
            &owner.payer(),
            COLLATERAL_AMOUNT * (1 + u64::from(keep_second_increase)),
        )
        .await?;
    let increase = deployment
        .create_limit_increase(owner, market_token, true)
        .await?;

    let second_increase = if keep_second_increase {
        Some(
            deployment
                .create_limit_increase(owner, market_token, true)
                .await?,
        )
    } else {
        None
    };

    let close = create_full_decrease(deployment, owner, market_token).await?;
    execute(deployment, owner, &close).await?;
    assert!(matches!(
        owner.order(&close).await?.header.action_state()?,
        ActionState::Completed
    ));
    assert!(owner
        .rpc()
        .get_account_with_commitment(&address, owner.commitment())
        .await?
        .value
        .is_none());
    Ok(ClosedPosition {
        address,
        increase,
        decrease,
        second_increase,
    })
}

/// Prepare just the position account through the SDK client.
async fn prepare_position(
    deployment: &Deployment,
    owner: &Client<SignerRef>,
    market_token: &Pubkey,
    address: &Pubkey,
) -> eyre::Result<u64> {
    let market = owner
        .market_by_token(&deployment.store, market_token)
        .await?;
    let last_order_id = market.indexer.order_count;
    assert!(last_order_id > 0);
    let prepare = owner
        .market_increase(
            &deployment.store,
            market_token,
            true,
            COLLATERAL_AMOUNT,
            true,
            SIZE_USD * MARKET_USD_UNIT,
        )
        .build_prepare_position()
        .await?;
    assert_eq!(prepare.get_output(), address);
    prepare.send().await?;
    Ok(last_order_id)
}

#[tokio::test]
async fn recreated_position_rejects_older_orders_under_a_delay() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    let (owner, market_token) = deployment.funded_owner().await?;
    let ClosedPosition {
        address,
        increase,
        decrease,
        second_increase,
    } = deployment
        .with_request_change_delay(
            0,
            close_with_pending_orders(deployment, &owner, &market_token, true),
        )
        .await?;
    let second_increase = second_increase.expect("the fixture must retain a second increase");
    let original_id = owner.order(&second_increase).await?.header.id;
    let amendment = UpdateOrderParams {
        trigger_price: Some(
            deployment.collateral_unit_price(UPDATED_LIMIT_INCREASE_TRIGGER_PRICE_USD),
        ),
        ..Default::default()
    };
    deployment
        .request_update_order(&owner, &market_token, &second_increase, amendment.clone())
        .await?
        .send()
        .await?;
    let reserved = deployment
        .last_update_requested(&owner, &second_increase)
        .await?;
    assert!(reserved.next_id > original_id);
    assert_eq!(owner.order(&second_increase).await?.header.id, original_id);
    let last_order_id = prepare_position(deployment, &owner, &market_token, &address).await?;
    assert_eq!(reserved.next_id, last_order_id);

    for order in [&increase, &decrease] {
        let err = execute(deployment, &owner, order)
            .await
            .expect_err("an older order must fail against the re-created position");
        assert_execution_error(err, CoreError::OrderInvalidatedByPosition);
        assert!(matches!(
            owner.order(order).await?.header.action_state()?,
            ActionState::Pending
        ));
    }
    let state = owner.position(&address).await?.state;
    assert_eq!(state.size_in_usd, 0);
    assert_eq!(state.invalidated_increase_order_id, last_order_id);
    assert_eq!(state.invalidated_decrease_order_id, last_order_id);
    assert!(!PositionFlagContainer::from_value(state.flags).get_flag(PositionFlag::CutRentReleased));

    owner
        .cancel_order_if_no_position(&deployment.store, &decrease, None)
        .await?
        .send()
        .await?;
    assert!(matches!(
        owner.order(&decrease).await?.header.action_state()?,
        ActionState::Cancelled
    ));

    // Applying the earlier update keeps the order invalidated.
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    assert_ne!(keeper.payer(), owner.payer());
    wait_for_clock(&owner, reserved.effective_at).await?;
    deployment
        .apply_order_update(&keeper, &second_increase, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await?;
    assert_eq!(
        owner.order(&second_increase).await?.header.id,
        reserved.next_id
    );
    let err = execute(deployment, &owner, &second_increase)
        .await
        .expect_err("applying an earlier update must leave the order invalidated");
    assert_execution_error(err, CoreError::OrderInvalidatedByPosition);
    keeper
        .cancel_order_if_no_position(&deployment.store, &second_increase, None)
        .await?
        .send()
        .await?;
    assert!(matches!(
        owner.order(&second_increase).await?.header.action_state()?,
        ActionState::Cancelled
    ));

    // An amendment reserves a new order ID after the account was created.
    deployment
        .request_update_order(&owner, &market_token, &increase, amendment)
        .await?
        .send()
        .await?;
    let effective_at = owner.order(&increase).await?.header.pending_effective_at;
    wait_for_clock(&owner, effective_at).await?;
    deployment
        .apply_order_update(&keeper, &increase, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await?;
    assert!(owner.order(&increase).await?.header.id > last_order_id);

    // Preparing the existing account again leaves the recorded order IDs unchanged.
    prepare_position(deployment, &owner, &market_token, &address).await?;
    let state = owner.position(&address).await?.state;
    assert_eq!(state.invalidated_increase_order_id, last_order_id);
    assert_eq!(state.invalidated_decrease_order_id, last_order_id);
    execute(deployment, &owner, &increase).await?;
    assert!(matches!(
        owner.order(&increase).await?.header.action_state()?,
        ActionState::Completed
    ));

    let fresh_decrease = create_full_decrease(deployment, &owner, &market_token).await?;
    assert!(owner.order(&fresh_decrease).await?.header.id > last_order_id);
    let err = owner
        .cancel_order_if_no_position(&deployment.store, &fresh_decrease, None)
        .await?
        .send()
        .await
        .expect_err("a newly created order must remain eligible");
    assert_core_error(err, CoreError::OrderNotInvalidatedByPosition);
    execute(deployment, &owner, &fresh_decrease).await?;
    assert!(matches!(
        owner.order(&fresh_decrease).await?.header.action_state()?,
        ActionState::Completed
    ));
    Ok(())
}

#[tokio::test]
async fn recreated_position_keeps_older_orders_executable_at_zero_delay() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    let (owner, market_token) = deployment.funded_owner().await?;
    deployment
        .with_request_change_delay(0, async {
            let ClosedPosition {
                address,
                increase,
                decrease,
                ..
            } = close_with_pending_orders(deployment, &owner, &market_token, false).await?;
            let last_order_id =
                prepare_position(deployment, &owner, &market_token, &address).await?;
            let state = owner.position(&address).await?.state;
            assert_eq!(state.size_in_usd, 0);
            assert_eq!(state.invalidated_increase_order_id, 0);
            assert_eq!(state.invalidated_decrease_order_id, 0);

            // Eligibility of the old decrease can be checked on the empty account.
            let err = owner
                .cancel_order_if_no_position(&deployment.store, &decrease, None)
                .await?
                .send()
                .await
                .expect_err("an older decrease must remain eligible");
            assert_core_error(err, CoreError::OrderNotInvalidatedByPosition);
            for order in [&increase, &decrease] {
                assert!(owner.order(order).await?.header.id <= last_order_id);
                execute(deployment, &owner, order).await?;
                assert!(matches!(
                    owner.order(order).await?.header.action_state()?,
                    ActionState::Completed
                ));
            }
            Ok(())
        })
        .await
}
