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
use gmsol_utils::{action::ActionState, gt::get_time_window_index};
use solana_sdk::{commitment_config::CommitmentConfig, pubkey::Pubkey};

use super::{
    request_change_deployment, request_change_deployment_alone, setup::Deployment, wait_for_clock,
    COLLATERAL_AMOUNT, COLLATERAL_TOKEN, EXECUTION_FEE_LAMPORTS, SIZE_USD,
};

/// The version of a recorded rank.
const RECORDED_VERSION: u8 = 1;
/// The rank of an owner without GT.
const NO_RANK: u8 = 0;
/// A rank whose order fee discount is far enough from those of [`NO_RANK`]
/// and [`HIGH_RANK`] to give different fee amounts.
const LOW_RANK: u8 = 2;
/// The highest rank these tests reach. The GT minting cost grows once per step
/// of minted GT, so one `mint_gt_reward` for a higher rank of the shared GT
/// setup runs out of compute units.
const HIGH_RANK: u8 = 4;
/// Time left in the current GT exchange window, in seconds, that a GT exchange
/// needs to land in it.
const MIN_SECS_LEFT_IN_EXCHANGE_WINDOW: i64 = 15;

fn recorded_rank(recorded: &OrderFeeDiscountRank) -> Option<u8> {
    (recorded.version == RECORDED_VERSION).then_some(recorded.rank)
}

/// Mint the owner the GT that `rank` requires, reading its threshold from
/// the store.
async fn raise_rank_to(
    deployment: &Deployment,
    owner: &Client<SignerRef>,
    rank: u8,
) -> eyre::Result<()> {
    let store = &deployment.store;
    let threshold = owner.store(store).await?.gt.ranks[usize::from(rank) - 1];
    let user = owner.find_user_address(store, &owner.payer());
    let amount = owner.user(&user).await?.gt.amount;
    eyre::ensure!(amount < threshold, "the owner must be below rank {rank}");
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    keeper
        .mint_gt_reward(store, &owner.payer(), threshold - amount)?
        .send()
        .await?;
    assert_eq!(owner.user(&user).await?.gt.rank, rank);
    Ok(())
}

/// Lower the owner's rank to [`NO_RANK`] by exchanging all of their GT.
async fn exchange_gt(deployment: &Deployment, owner: &Client<SignerRef>) -> eyre::Result<()> {
    let store = &deployment.store;
    let window = owner.store(store).await?.gt.exchange_time_window;
    let window_secs = i64::from(window);
    let now = Deployment::clock_timestamp(owner).await?;
    let next_window = (get_time_window_index(now, window_secs) + 1) * window_secs;
    if next_window - now < MIN_SECS_LEFT_IN_EXCHANGE_WINDOW {
        wait_for_clock(owner, next_window).await?;
    }
    let index = get_time_window_index(Deployment::clock_timestamp(owner).await?, window_secs);
    let user = owner.find_user_address(store, &owner.payer());
    let amount = owner.user(&user).await?.gt.amount;
    owner
        .prepare_gt_exchange_vault_with_time_window_index(store, index, window)
        .swap_output(())
        .0
        .merge(owner.request_gt_exchange_with_time_window_index(store, index, window, amount))
        .send()
        .await?;
    assert_eq!(owner.user(&user).await?.gt.rank, NO_RANK);
    Ok(())
}

/// Execute `order` and check that its order fee has the discount of `rank`
/// and none of `other_ranks`.
async fn assert_fill_with_discount(
    deployment: &Deployment,
    owner: &Client<SignerRef>,
    order: &Pubkey,
    rank: u8,
    other_ranks: &[u8],
) -> eyre::Result<()> {
    let pending = owner.order(order).await?;
    deployment
        .execute_order(order, true, Some(pending.header.updated_at), None, true)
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
    let size_delta_value = pending.params.size_delta_value;
    assert_eq!(
        trade.after.size_in_usd.abs_diff(trade.before.size_in_usd),
        size_delta_value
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
            let fee_value = apply_factor::<_, MARKET_DECIMALS>(&size_delta_value, &factor)
                .expect("order fee fits in u128");
            let discount_value = apply_factor::<_, MARKET_DECIMALS>(&fee_value, &discount)
                .expect("order fee discount fits in u128");
            (fee_value - discount_value) / trade.prices.long.min
        })
    };
    let actual_fee =
        trade.fees.order_fee_for_receiver_amount + trade.fees.order_fee_for_pool_amount;
    assert!(actual_fee > 0);
    let expected_fees = fee_amounts(rank);
    assert!(
        expected_fees.contains(&actual_fee),
        "fee {actual_fee}, expected {expected_fees:?}"
    );
    for other_rank in other_ranks {
        let other_fees = fee_amounts(*other_rank);
        assert!(
            expected_fees.iter().all(|fee| !other_fees.contains(fee)),
            "rank {rank} and rank {other_rank} must have different fees"
        );
    }
    Ok(())
}

#[tokio::test]
async fn limit_increase_uses_the_rank_at_creation() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("limit_increase_uses_the_rank_at_creation");
    let _enter = span.enter();
    let (owner, market) = deployment.funded_owner().await?;
    raise_rank_to(deployment, &owner, HIGH_RANK).await?;
    let order = deployment
        .create_limit_increase(&owner, &market, true)
        .await?;
    assert_eq!(
        recorded_rank(&owner.order(&order).await?.fee_discount_rank),
        Some(HIGH_RANK)
    );

    exchange_gt(deployment, &owner).await?;
    assert_fill_with_discount(deployment, &owner, &order, HIGH_RANK, &[NO_RANK]).await
}

#[tokio::test]
async fn market_decrease_uses_the_rank_at_creation() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("market_decrease_uses_the_rank_at_creation");
    let _enter = span.enter();
    let (owner, market) = deployment.funded_owner().await?;
    deployment.open_position(&owner, &market).await?;
    raise_rank_to(deployment, &owner, HIGH_RANK).await?;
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
        Some(HIGH_RANK)
    );

    exchange_gt(deployment, &owner).await?;
    assert_fill_with_discount(deployment, &owner, &order, HIGH_RANK, &[NO_RANK]).await
}

#[tokio::test]
async fn applied_update_uses_the_rank_at_request() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("applied_update_uses_the_rank_at_request");
    let _enter = span.enter();
    let (owner, market) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&owner, &market, true)
        .await?;
    let pending = owner.order(&order).await?;
    assert_eq!(recorded_rank(&pending.fee_discount_rank), Some(NO_RANK));
    raise_rank_to(deployment, &owner, LOW_RANK).await?;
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
    let update = deployment
        .order_update(&owner, &address)
        .await?
        .ok_or_eyre("missing order update")?;
    assert_eq!(recorded_rank(&update.fee_discount_rank), Some(LOW_RANK));
    assert_eq!(
        recorded_rank(&owner.order(&order).await?.fee_discount_rank),
        Some(NO_RANK)
    );

    raise_rank_to(deployment, &owner, HIGH_RANK).await?;
    wait_for_clock(&owner, update.effective_at).await?;
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    deployment
        .apply_order_update(&keeper, &order, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await?;
    assert!(deployment.order_update(&owner, &address).await?.is_none());
    assert_eq!(
        recorded_rank(&owner.order(&order).await?.fee_discount_rank),
        Some(LOW_RANK)
    );
    assert_fill_with_discount(deployment, &owner, &order, LOW_RANK, &[NO_RANK, HIGH_RANK]).await
}

#[tokio::test]
async fn order_uses_current_rank_when_delay_is_zero() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    let span = tracing::info_span!("order_uses_current_rank_when_delay_is_zero");
    let _enter = span.enter();
    let (owner, kept_order) = deployment
        .with_request_change_delay(0, async {
            let (owner, market) = deployment.funded_owner().await?;
            raise_rank_to(deployment, &owner, LOW_RANK).await?;
            let zero_delay_order = deployment
                .create_limit_increase(&owner, &market, true)
                .await?;
            deployment
                .mint_or_transfer_to(COLLATERAL_TOKEN, &owner.payer(), COLLATERAL_AMOUNT)
                .await?;
            let kept_order = deployment
                .create_limit_increase(&owner, &market, true)
                .await?;

            raise_rank_to(deployment, &owner, HIGH_RANK).await?;
            for order in [&zero_delay_order, &kept_order] {
                let trigger_price = owner.order(order).await?.params.trigger_price + 1;
                owner
                    .update_order(
                        &deployment.store,
                        &market,
                        order,
                        UpdateOrderParams {
                            trigger_price: Some(trigger_price),
                            ..Default::default()
                        },
                        None,
                    )
                    .await?
                    .send()
                    .await?;
                let updated = owner.order(order).await?;
                assert_eq!(updated.params.trigger_price, trigger_price);
                assert_eq!(recorded_rank(&updated.fee_discount_rank), Some(LOW_RANK));
            }

            // At zero delay the current rank applies.
            assert_fill_with_discount(
                deployment,
                &owner,
                &zero_delay_order,
                HIGH_RANK,
                &[LOW_RANK],
            )
            .await?;
            eyre::Ok((owner, kept_order))
        })
        .await?;

    // With the delay restored, the rank recorded at creation applies.
    assert_fill_with_discount(deployment, &owner, &kept_order, LOW_RANK, &[HIGH_RANK]).await
}
