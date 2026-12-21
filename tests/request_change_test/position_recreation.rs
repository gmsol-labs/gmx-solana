use eyre::OptionExt;
use gmsol_programs::gmsol_store::types::UpdateOrderParams;
use gmsol_sdk::{
    builders::{
        order::{CreateOrderHint, CreateOrderKind, CreateOrderParams, PreparePosition},
        StoreProgram,
    },
    client::ops::{ExchangeOps, SystemProgramOps},
    constants::MARKET_USD_UNIT,
    Client,
};
use gmsol_solana_utils::{
    instruction_group::{ComputeBudgetOptions, GetInstructionsOptions},
    signer::SignerRef,
    IntoAtomicGroup,
};
use gmsol_store::CoreError;
use gmsol_utils::{
    action::ActionState,
    order::{PositionFlag, PositionFlagContainer},
};
use solana_client::rpc_config::RpcTransactionConfig;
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

/// Close the original account and leave a pending order of each direction.
async fn close_with_pending_orders(
    deployment: &Deployment,
    owner: &Client<SignerRef>,
    market_token: &Pubkey,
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
        .mint_or_transfer_to(COLLATERAL_TOKEN, &owner.payer(), COLLATERAL_AMOUNT)
        .await?;
    let increase = deployment
        .create_limit_increase(owner, market_token, true)
        .await?;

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
    })
}

/// Use the standalone SDK builder, including its compute budget.
async fn recreate_position(
    deployment: &Deployment,
    owner: &Client<SignerRef>,
    market_token: &Pubkey,
    address: &Pubkey,
) -> eyre::Result<u64> {
    let market = owner
        .market_by_token(&deployment.store, market_token)
        .await?;
    let watermark = market.indexer.order_count;
    assert!(watermark > 0);
    let prepare = PreparePosition::builder()
        .program(
            StoreProgram::builder()
                .id(*owner.store_program_id())
                .store(deployment.store)
                .build(),
        )
        .payer(owner.payer())
        .kind(CreateOrderKind::MarketIncrease)
        .collateral_token(market.meta.long_token_mint)
        .params(
            CreateOrderParams::builder()
                .market_token(*market_token)
                .is_long(true)
                .size(SIZE_USD * MARKET_USD_UNIT)
                .build(),
        )
        .build();
    assert_eq!(prepare.position_address(), *address);
    let group = prepare.into_atomic_group(
        &CreateOrderHint::builder()
            .long_token(market.meta.long_token_mint)
            .short_token(market.meta.short_token_mint)
            .build(),
    )?;
    let signature = owner
        .store_transaction()
        .compute_budget(*group.compute_budget())
        .pre_instructions(
            group
                .instructions_with_options(GetInstructionsOptions {
                    compute_budget: ComputeBudgetOptions {
                        without_compute_budget: true,
                        ..Default::default()
                    },
                    ..Default::default()
                })
                .map(|instruction| instruction.into_owned())
                .collect(),
            true,
        )
        .send()
        .await?;
    let meta = owner
        .rpc()
        .get_transaction_with_config(
            &signature,
            RpcTransactionConfig {
                commitment: Some(owner.commitment()),
                max_supported_transaction_version: Some(0),
                ..Default::default()
            },
        )
        .await?
        .transaction
        .meta
        .ok_or_eyre("prepare_position transaction metadata is missing")?;
    println!(
        "prepare_position CU measurement for {signature}: {:?}",
        meta.compute_units_consumed
    );
    Ok(watermark)
}

#[tokio::test]
async fn recreated_position_rejects_older_order_revisions_under_a_delay() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    let (owner, market_token) = deployment.funded_owner().await?;
    let ClosedPosition {
        address,
        increase,
        decrease,
    } = deployment
        .with_request_change_delay(
            0,
            close_with_pending_orders(deployment, &owner, &market_token),
        )
        .await?;
    let watermark = recreate_position(deployment, &owner, &market_token, &address).await?;

    for order in [&increase, &decrease] {
        let err = execute(deployment, &owner, order)
            .await
            .expect_err("an earlier order revision must fail against the re-created position");
        assert_execution_error(err, CoreError::OrderInvalidatedByPosition);
        assert!(matches!(
            owner.order(order).await?.header.action_state()?,
            ActionState::Pending
        ));
    }
    let state = owner.position(&address).await?.state;
    assert_eq!(state.size_in_usd, 0);
    assert_eq!(state.invalidated_increase_order_id, watermark);
    assert_eq!(state.invalidated_decrease_order_id, watermark);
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

    // An amendment reserves a new market ID after the account was created.
    deployment
        .request_update_order(
            &owner,
            &market_token,
            &increase,
            UpdateOrderParams {
                trigger_price: Some(
                    deployment.collateral_unit_price(UPDATED_LIMIT_INCREASE_TRIGGER_PRICE_USD),
                ),
                ..Default::default()
            },
        )
        .await?
        .send()
        .await?;
    let effective_at = owner.order(&increase).await?.header.pending_effective_at;
    wait_for_clock(&owner, effective_at).await?;
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    deployment
        .apply_order_update(&keeper, &increase, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await?;
    assert!(owner.order(&increase).await?.header.id > watermark);
    execute(deployment, &owner, &increase).await?;
    assert!(matches!(
        owner.order(&increase).await?.header.action_state()?,
        ActionState::Completed
    ));

    let fresh_decrease = create_full_decrease(deployment, &owner, &market_token).await?;
    assert!(owner.order(&fresh_decrease).await?.header.id > watermark);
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
            } = close_with_pending_orders(deployment, &owner, &market_token).await?;
            let watermark = recreate_position(deployment, &owner, &market_token, &address).await?;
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
                assert!(owner.order(order).await?.header.id <= watermark);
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
