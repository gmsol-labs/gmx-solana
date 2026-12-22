use eyre::OptionExt;
use gmsol_programs::gmsol_store::types::{OrderFeeDiscountRank, UpdateOrderParams};
use gmsol_sdk::{
    client::ops::{ExchangeOps, GtOps},
    constants::{MARKET_DECIMALS, MARKET_USD_UNIT},
    decode::gmsol::programs::GMSOLCPIEvent,
    model::utils::apply_factor,
    Client,
};
use gmsol_solana_utils::signer::SignerRef;
use gmsol_utils::action::ActionState;
use solana_sdk::{commitment_config::CommitmentConfig, pubkey::Pubkey};

use super::{
    request_change_deployment, request_change_deployment_alone, setup::Deployment, wait_for_clock,
    COLLATERAL_AMOUNT, COLLATERAL_TOKEN, EXECUTION_FEE_LAMPORTS, SIZE_USD,
};

// Use the rank thresholds from the shared GT setup.
const FIRST_RANK_GT: u64 = 10;
const HIGHER_RANK_GT: u64 = 1_000;
const HIGHER_RANK: u8 = 4;

fn recorded_rank(input: &OrderFeeDiscountRank) -> Option<u8> {
    (input.version == 1).then_some(input.rank)
}

async fn raise_rank(
    deployment: &Deployment,
    owner: &Client<SignerRef>,
    gt: u64,
    expected_rank: u8,
) -> eyre::Result<()> {
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let store = &deployment.store;
    keeper
        .mint_gt_reward(
            store,
            &owner.payer(),
            gt * 10_u64.pow(u32::from(Deployment::GT_DECIMALS)),
        )?
        .send()
        .await?;
    let user = owner.find_user_address(store, &owner.payer());
    assert_eq!(owner.user(&user).await?.gt.rank, expected_rank);
    Ok(())
}

async fn assert_fill_with_discount(
    deployment: &Deployment,
    owner: &Client<SignerRef>,
    order: &Pubkey,
    rank: u8,
    other_rank: u8,
) -> eyre::Result<()> {
    let pending = owner.order(order).await?;
    deployment
        .execute_order(order, false, Some(pending.header.updated_at), None, true)
        .await?;
    assert_eq!(
        owner.order(order).await?.header.action_state()?,
        ActionState::Completed
    );

    let slot = owner.get_slot(None).await?;
    let trade = owner
        .last_order_events(order, slot, CommitmentConfig::confirmed())
        .await?
        .into_iter()
        .find_map(|event| match event {
            GMSOLCPIEvent::TradeEvent(trade) if trade.order == *order => Some(trade),
            _ => None,
        })
        .ok_or_eyre("the completed order must emit a trade")?;
    assert_eq!(
        trade.after.size_in_usd.abs_diff(trade.before.size_in_usd),
        pending.params.size_delta_value
    );

    let market = owner.market(&pending.header.market).await?;
    let store = owner.store(&deployment.store).await?;
    let fee_amounts = |rank: u8| {
        let discount = store.gt.order_fee_discount_factors[usize::from(rank)];
        [
            market.config.order_fee_factor_for_positive_impact,
            market.config.order_fee_factor_for_negative_impact,
        ]
        .map(|factor| {
            let fee_value = (pending.params.size_delta_value / MARKET_USD_UNIT) * factor;
            let discount_value = apply_factor::<_, MARKET_DECIMALS>(&fee_value, &discount)
                .expect("order fee discount fits in u128");
            (fee_value - discount_value) / trade.prices.long.min
        })
    };
    let actual_fee =
        trade.fees.order_fee_for_receiver_amount + trade.fees.order_fee_for_pool_amount;
    assert!(actual_fee > 0);
    assert!(fee_amounts(rank).contains(&actual_fee));
    assert!(!fee_amounts(other_rank).contains(&actual_fee));
    Ok(())
}

#[tokio::test]
async fn limit_increase_uses_the_rank_at_creation() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let (owner, market) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&owner, &market, true)
        .await?;
    assert_eq!(
        recorded_rank(&owner.order(&order).await?.fee_discount_rank),
        Some(0)
    );

    raise_rank(deployment, &owner, HIGHER_RANK_GT, HIGHER_RANK).await?;
    assert_fill_with_discount(deployment, &owner, &order, 0, HIGHER_RANK).await
}

#[tokio::test]
async fn market_decrease_uses_the_rank_at_creation() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let (owner, market) = deployment.funded_owner().await?;
    deployment.open_position(&owner, &market).await?;
    let user = owner.find_user_address(&deployment.store, &owner.payer());
    let rank = owner.user(&user).await?.gt.rank;
    let (rpc, order) = owner
        .market_decrease(
            &deployment.store,
            &market,
            true,
            0,
            true,
            SIZE_USD * MARKET_USD_UNIT,
        )
        .build_with_address()
        .await?;
    rpc.send().await?;
    assert_eq!(
        recorded_rank(&owner.order(&order).await?.fee_discount_rank),
        Some(rank)
    );

    raise_rank(deployment, &owner, HIGHER_RANK_GT, HIGHER_RANK).await?;
    assert_fill_with_discount(deployment, &owner, &order, rank, HIGHER_RANK).await
}

#[tokio::test]
async fn applied_update_uses_the_rank_at_request() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let (owner, market) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&owner, &market, true)
        .await?;
    let pending = owner.order(&order).await?;
    raise_rank(deployment, &owner, FIRST_RANK_GT, 1).await?;
    deployment
        .request_update_order(
            &owner,
            &market,
            &order,
            UpdateOrderParams {
                trigger_price: Some(pending.params.trigger_price + 1),
                ..Default::default()
            },
        )
        .await?
        .send()
        .await?;
    let address =
        deployment.order_update_address(&order, &pending.header.market, pending.header.id);
    let ticket = deployment
        .order_update(&owner, &address)
        .await?
        .ok_or_eyre("missing order update")?;
    assert_eq!(recorded_rank(&ticket.fee_discount_rank), Some(1));
    assert_eq!(
        recorded_rank(&owner.order(&order).await?.fee_discount_rank),
        Some(0)
    );

    raise_rank(deployment, &owner, HIGHER_RANK_GT, HIGHER_RANK).await?;
    wait_for_clock(&owner, ticket.effective_at).await?;
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    deployment
        .apply_order_update(&keeper, &order, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await?;
    assert!(deployment.order_update(&owner, &address).await?.is_none());
    assert_eq!(
        recorded_rank(&owner.order(&order).await?.fee_discount_rank),
        Some(1)
    );
    assert_fill_with_discount(deployment, &owner, &order, 1, HIGHER_RANK).await
}

#[tokio::test]
async fn order_uses_live_rank_when_delay_is_zero() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    let (owner, market) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&owner, &market, true)
        .await?;
    raise_rank(deployment, &owner, HIGHER_RANK_GT, HIGHER_RANK).await?;
    deployment
        .with_request_change_delay(
            0,
            assert_fill_with_discount(deployment, &owner, &order, HIGHER_RANK, 0),
        )
        .await
}

#[tokio::test]
async fn limit_swap_accepts_an_update_without_a_recorded_rank() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let (owner, market) = deployment.funded_owner().await?;
    let token = deployment
        .token(COLLATERAL_TOKEN)
        .ok_or_eyre("missing collateral token")?;
    let (rpc, order) = owner
        .limit_swap(
            &deployment.store,
            &market,
            false,
            1,
            &token.address,
            COLLATERAL_AMOUNT,
            [&market],
        )
        .build_with_address()
        .await?;
    rpc.send().await?;
    let pending = owner.order(&order).await?;
    assert_eq!(recorded_rank(&pending.fee_discount_rank), None);

    deployment
        .request_update_order(
            &owner,
            &market,
            &order,
            UpdateOrderParams {
                min_output: Some(2),
                ..Default::default()
            },
        )
        .await?
        .send()
        .await?;
    let address =
        deployment.order_update_address(&order, &pending.header.market, pending.header.id);
    let ticket = deployment
        .order_update(&owner, &address)
        .await?
        .ok_or_eyre("missing order update")?;
    assert_eq!(recorded_rank(&ticket.fee_discount_rank), None);
    wait_for_clock(&owner, ticket.effective_at).await?;
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    deployment
        .apply_order_update(&keeper, &order, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await?;

    let updated = owner.order(&order).await?;
    assert_eq!(updated.params.min_output, 2);
    assert_eq!(recorded_rank(&updated.fee_discount_rank), None);
    assert!(deployment.order_update(&owner, &address).await?.is_none());
    deployment
        .execute_order(&order, false, Some(updated.header.updated_at), None, true)
        .await?;
    assert_eq!(
        owner.order(&order).await?.header.action_state()?,
        ActionState::Completed
    );
    Ok(())
}
