//! While the request change delay is set, a liquidation or auto-deleveraging
//! that empties a position pays the position cut rent to the keeper and
//! credits nothing to the owner's wallet: an owner whose wallet holds 0
//! lamports cannot make the keeper's transaction fail. What the account holds
//! once the keeper is paid stays in it.
//!
//! Every test takes the set's exclusive guard: they change the liquidation
//! market config, the synthetic SOL feed and the request change delay.

use gmsol_programs::gmsol_store::accounts::Order;
use gmsol_sdk::{
    client::ops::{ExchangeOps, MarketOps, SystemProgramOps, TokenConfigOps, UserOps},
    constants::MARKET_USD_UNIT,
    ops::token_config::UpdateFeedConfig,
    Client,
};
use gmsol_solana_utils::signer::{shared_signer, SignerRef};
use gmsol_utils::{market::MarketConfigKey, oracle::PriceProviderKind};
use solana_sdk::{pubkey::Pubkey, signature::Keypair, system_instruction};
use std::collections::BTreeMap;
use tokio::sync::OnceCell;

use super::{
    order_and_escrow_lamports,
    position::{
        execute, liquidate, liquidation_market, rent_exempt_balance, LIQUIDATION_COLLATERAL_AMOUNT,
        LIQUIDATION_COLLATERAL_TOKEN, LIQUIDATION_POSITION_SIZE_USD,
    },
    request_change_deployment_alone,
    setup::Deployment,
    TEST_REQUEST_CHANGE_DELAY,
};

/// Lamports the owner sends straight to the position account.
const SENT_TO_POSITION: u64 = 1;
/// `Order::MIN_EXECUTION_LAMPORTS` of the store program. An auto-deleveraging
/// does not pay this part of the position cut rent to the keeper.
const MIN_EXECUTION_LAMPORTS: u64 = 300_000;

/// A pure WSOL market indexed by the synthetic SOL token. No other test of
/// the set uses it.
const WSOL_MARKET: [&str; 3] = ["SOL", "WSOL", "WSOL"];
const WSOL_MARKET_LIQUIDITY: u64 = 5_000_000_000;
/// WSOL collateral of the positions on [`WSOL_MARKET`].
const WSOL_COLLATERAL: u64 = 50_000_000;
const WSOL_POSITION_SIZE_USD: u128 = 5;
/// The max deviation factor `setup.rs` gives every token.
const SETUP_MAX_DEVIATION_FACTOR: u128 = MARKET_USD_UNIT / 100_000;
/// The max deviation factor of the index token while it uses the USDC feed.
const SWITCHED_MAX_DEVIATION_FACTOR: u128 = MARKET_USD_UNIT / 100;

/// A fresh owner whose signer the test keeps, so that its wallet can be
/// emptied with another fee payer.
async fn owner_with_signer(
    deployment: &Deployment,
) -> eyre::Result<(Client<SignerRef>, SignerRef)> {
    let signer = shared_signer(Keypair::new());
    let owner = deployment.client.try_clone_with_payer(signer.clone())?;
    deployment
        .client
        .transfer(&owner.payer(), 3 * Deployment::FUNDED_CLIENT_LAMPORTS)?
        .send()
        .await?;
    owner.prepare_user(&deployment.store)?.send().await?;
    Ok((owner, signer))
}

/// Move every lamport of `owner` out, with the deployment payer paying the fee.
async fn drain(
    deployment: &Deployment,
    owner: &Client<SignerRef>,
    signer: &SignerRef,
) -> eyre::Result<()> {
    let rpc = owner.rpc();
    let lamports = rpc.get_balance(&owner.payer()).await?;
    let ix = system_instruction::transfer(&owner.payer(), &deployment.client.payer(), lamports);
    let signature = deployment
        .client
        .store_transaction()
        .signer(&**signer)
        .pre_instruction(ix, true)
        .send()
        .await?;
    let after = rpc.get_balance(&owner.payer()).await?;
    tracing::info!(owner = %owner.payer(), drained = lamports, %signature, after, "drained the owner wallet");
    assert_eq!(after, 0, "the owner wallet must be empty");
    Ok(())
}

/// Open a short position on the liquidation market for a fresh owner.
async fn liquidatable_position(
    deployment: &Deployment,
) -> eyre::Result<(Client<SignerRef>, SignerRef, Pubkey, Pubkey)> {
    let market_token = liquidation_market(deployment).await?;
    let (owner, signer) = owner_with_signer(deployment).await?;
    deployment
        .mint_or_transfer_to(
            LIQUIDATION_COLLATERAL_TOKEN,
            &owner.payer(),
            LIQUIDATION_COLLATERAL_AMOUNT,
        )
        .await?;
    let (rpc, open) = owner
        .market_increase(
            &deployment.store,
            &market_token,
            true,
            LIQUIDATION_COLLATERAL_AMOUNT,
            false,
            LIQUIDATION_POSITION_SIZE_USD * MARKET_USD_UNIT,
        )
        .build_with_address()
        .await?;
    rpc.send().await?;
    execute(deployment, &owner, &open, false).await?;
    let position = owner.order(&open).await?.params.position;
    Ok((owner, signer, market_token, position))
}

async fn wsol_market(deployment: &Deployment) -> eyre::Result<Pubkey> {
    static MARKET_TOKEN: OnceCell<Pubkey> = OnceCell::const_new();
    Ok(*MARKET_TOKEN
        .get_or_try_init(|| async {
            let market_token = *deployment
                .prepare_market(
                    WSOL_MARKET,
                    WSOL_MARKET_LIQUIDITY,
                    WSOL_MARKET_LIQUIDITY,
                    true,
                )
                .await?;
            let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
            for (key, value) in [
                (MarketConfigKey::MaxPnlFactorForShortAdl, 0),
                (MarketConfigKey::MinPnlFactorAfterShortAdl, 0),
            ] {
                keeper
                    .update_market_config_by_key(&deployment.store, &market_token, key, &value)?
                    .send_without_preflight()
                    .await?;
            }
            eyre::Ok(market_token)
        })
        .await?)
}

/// Open a short position with WSOL collateral on [`WSOL_MARKET`] for a fresh
/// owner.
async fn short_wsol_position(
    deployment: &Deployment,
    market_token: &Pubkey,
) -> eyre::Result<(Client<SignerRef>, SignerRef, Pubkey)> {
    let (owner, signer) = owner_with_signer(deployment).await?;
    deployment
        .mint_or_transfer_to("WSOL", &owner.payer(), WSOL_COLLATERAL)
        .await?;
    let (rpc, open) = owner
        .market_increase(
            &deployment.store,
            market_token,
            true,
            WSOL_COLLATERAL,
            false,
            WSOL_POSITION_SIZE_USD * MARKET_USD_UNIT,
        )
        .build_with_address()
        .await?;
    rpc.send().await?;
    execute(deployment, &owner, &open, false).await?;
    let position = owner.order(&open).await?.params.position;
    Ok((owner, signer, position))
}

/// Point the synthetic index token of `market_token` at `feed`.
async fn set_index_feed(
    deployment: &Deployment,
    market_token: &Pubkey,
    feed: Pubkey,
    max_deviation_factor: u128,
    price_adjustment: bool,
) -> eyre::Result<()> {
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let market = keeper
        .market(&keeper.find_market_address(&deployment.store, market_token))
        .await?;
    let index_token = market.meta.index_token_mint;
    let signature = keeper
        .update_feed_config(
            &deployment.store,
            &deployment.token_map(),
            &index_token,
            PriceProviderKind::Pyth,
            UpdateFeedConfig::builder()
                .feed_id(Some(feed.into()))
                .max_deviation_factor(Some(max_deviation_factor.into()))
                .build(),
        )?
        .merge(keeper.toggle_token_price_adjustment(
            &deployment.store,
            &deployment.token_map(),
            &index_token,
            price_adjustment,
        ))
        .send()
        .await?;
    tracing::info!(%index_token, %feed, price_adjustment, %signature, "set the index token feed");
    Ok(())
}

/// Run `fut` with the index token of [`WSOL_MARKET`] priced by the USDC feed,
/// so that every short on the market is in profit and the short side needs
/// ADL, and restore the SOL feed however it ends.
///
/// Price adjustment is off and the max deviation factor wider meanwhile: with
/// the setup's factor and the token's precision, adjustment turns a USDC price
/// into one whose max is below its min (`price_map.rs`, `InvalidArgument`).
async fn with_short_adl_required<Fut, T>(
    deployment: &Deployment,
    market_token: &Pubkey,
    fut: Fut,
) -> eyre::Result<T>
where
    Fut: std::future::Future<Output = eyre::Result<T>>,
{
    use futures_util::FutureExt;
    use std::panic::{resume_unwind, AssertUnwindSafe};

    let usdc_feed = deployment.token("USDG").expect("must exist").config.feed_id;
    let sol_feed = deployment.token("WSOL").expect("must exist").config.feed_id;
    set_index_feed(
        deployment,
        market_token,
        usdc_feed,
        SWITCHED_MAX_DEVIATION_FACTOR,
        false,
    )
    .await?;

    let result = AssertUnwindSafe(async {
        let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
        let mut update = keeper.update_adl(
            &deployment.store,
            &deployment.oracle(),
            market_token,
            false,
            true,
        )?;
        deployment
            .execute_with_pyth(&mut update, None, true, true)
            .await?;
        tracing::info!("updated the ADL state for shorts");
        fut.await
    })
    .catch_unwind()
    .await;

    let restored = set_index_feed(
        deployment,
        market_token,
        sol_feed,
        SETUP_MAX_DEVIATION_FACTOR,
        true,
    )
    .await;
    let value = match result {
        Ok(result) => result?,
        Err(panic) => resume_unwind(panic),
    };
    restored?;
    Ok(value)
}

/// ADL `size` of `position` with prices from now on. The order the ADL
/// creates stays open.
async fn auto_deleverage(
    deployment: &Deployment,
    position: &Pubkey,
    size: u128,
) -> eyre::Result<()> {
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let now = Deployment::clock_timestamp(&keeper).await?;
    let mut builder = keeper.auto_deleverage(&deployment.oracle(), position, size)?;
    builder
        .close(false)
        .add_alt(deployment.common_alt().clone())
        .add_alt(deployment.market_alt().clone());
    deployment
        .execute_with_latest_pyth(
            &mut builder,
            Some(time::OffsetDateTime::from_unix_timestamp(now)?),
            None,
            None,
            true,
            true,
        )
        .await?;
    Ok(())
}

async fn position_size(owner: &Client<SignerRef>, position: &Pubkey) -> eyre::Result<u128> {
    Ok(owner.position(position).await?.state.size_in_usd)
}

async fn orders_of(
    deployment: &Deployment,
    owner: &Pubkey,
) -> eyre::Result<BTreeMap<Pubkey, Order>> {
    Ok(deployment
        .client
        .orders(&deployment.store, Some(owner), None)
        .await?)
}

/// The one order of `owner` that is not in `before`.
async fn new_order(
    deployment: &Deployment,
    owner: &Pubkey,
    before: &BTreeMap<Pubkey, Order>,
) -> eyre::Result<Pubkey> {
    orders_of(deployment, owner)
        .await?
        .into_keys()
        .find(|address| !before.contains_key(address))
        .ok_or_else(|| eyre::eyre!("the position cut must leave its order open"))
}

/// Close the order a position cut left open as the keeper, and check that the
/// owner gets exactly what the order and its escrow accounts hold.
async fn close_as_keeper(
    deployment: &Deployment,
    owner: &Client<SignerRef>,
    order: &Pubkey,
) -> eyre::Result<()> {
    let rpc = owner.rpc();
    // The order holds its rent-exempt minimum and the `MIN_EXECUTION_LAMPORTS`
    // the keeper funded it with: none of the position cut rent went to it.
    assert_eq!(
        rpc.get_balance(order).await?,
        rent_exempt_balance(owner, order).await? + MIN_EXECUTION_LAMPORTS
    );
    let closed_lamports = order_and_escrow_lamports(owner, order).await?;
    let owner_lamports = rpc.get_balance(&owner.payer()).await?;

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    keeper.close_order(order)?.build().await?.send().await?;

    assert_eq!(rpc.get_balance(order).await?, 0);
    assert_eq!(
        rpc.get_balance(&owner.payer()).await?,
        owner_lamports + closed_lamports
    );
    Ok(())
}

#[tokio::test]
async fn a_liquidation_credits_nothing_to_an_empty_owner() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    let span = tracing::info_span!("a_liquidation_credits_nothing_to_an_empty_owner");
    let _enter = span.enter();

    let store = deployment.client.store(&deployment.store).await?;
    assert_eq!(store.amount.request_change_delay, TEST_REQUEST_CHANGE_DELAY);

    let (owner, signer, market_token, position) = liquidatable_position(deployment).await?;
    let rpc = owner.rpc();
    owner.transfer(&position, SENT_TO_POSITION)?.send().await?;
    drain(deployment, &owner, &signer).await?;
    let rent_exempt = rent_exempt_balance(&owner, &position).await?;
    let before = orders_of(deployment, &owner.payer()).await?;

    // The order stays open, so that only the liquidation pays out.
    liquidate(deployment, &market_token, &position).await?;

    assert_eq!(rpc.get_balance(&owner.payer()).await?, 0);
    // The keeper is paid the whole position cut rent; what was sent to the
    // account stays in it.
    assert_eq!(
        rpc.get_balance(&position).await?,
        rent_exempt + SENT_TO_POSITION
    );

    let order = new_order(deployment, &owner.payer(), &before).await?;
    close_as_keeper(deployment, &owner, &order).await?;

    Ok(())
}

#[tokio::test]
async fn a_liquidation_credits_nothing_to_a_funded_owner() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    let span = tracing::info_span!("a_liquidation_credits_nothing_to_a_funded_owner");
    let _enter = span.enter();

    let (owner, _signer, market_token, position) = liquidatable_position(deployment).await?;
    let rpc = owner.rpc();
    owner.transfer(&position, SENT_TO_POSITION)?.send().await?;
    let rent_exempt = rent_exempt_balance(&owner, &position).await?;
    let owner_lamports = rpc.get_balance(&owner.payer()).await?;

    liquidate(deployment, &market_token, &position).await?;

    // A payment to the funded wallet could not fail, and none is made.
    assert_eq!(rpc.get_balance(&owner.payer()).await?, owner_lamports);
    assert_eq!(
        rpc.get_balance(&position).await?,
        rent_exempt + SENT_TO_POSITION
    );

    Ok(())
}

#[tokio::test]
async fn a_liquidation_with_zero_delay_closes_the_position_and_pays_the_owner() -> eyre::Result<()>
{
    let (deployment, _guard) = request_change_deployment_alone().await?;
    let span = tracing::info_span!("a_liquidation_with_zero_delay_closes_the_position");
    let _enter = span.enter();

    deployment
        .with_request_change_delay(0, async {
            let (owner, signer, market_token, position) = liquidatable_position(deployment).await?;
            let rpc = owner.rpc();
            owner.transfer(&position, SENT_TO_POSITION)?.send().await?;
            drain(deployment, &owner, &signer).await?;
            let rent_exempt = rent_exempt_balance(&owner, &position).await?;

            liquidate(deployment, &market_token, &position).await?;

            assert_eq!(rpc.get_balance(&position).await?, 0);
            assert_eq!(
                rpc.get_balance(&owner.payer()).await?,
                rent_exempt + SENT_TO_POSITION
            );
            eyre::Ok(())
        })
        .await
}

#[tokio::test]
async fn a_full_adl_credits_nothing_to_an_empty_owner() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    let span = tracing::info_span!("a_full_adl_credits_nothing_to_an_empty_owner");
    let _enter = span.enter();

    let market_token = wsol_market(deployment).await?;
    let (owner, signer, position) = short_wsol_position(deployment, &market_token).await?;
    let rpc = owner.rpc();
    let funded_lamports = rpc.get_balance(&position).await?;
    let rent_exempt = rent_exempt_balance(&owner, &position).await?;

    with_short_adl_required(deployment, &market_token, async {
        drain(deployment, &owner, &signer).await?;
        let before = orders_of(deployment, &owner.payer()).await?;
        let size = position_size(&owner, &position).await?;

        auto_deleverage(deployment, &position, size).await?;

        assert_eq!(rpc.get_balance(&owner.payer()).await?, 0);
        // The part of the position cut rent an auto-deleveraging does not pay
        // to the keeper stays in the account.
        assert_eq!(
            rpc.get_balance(&position).await?,
            rent_exempt + MIN_EXECUTION_LAMPORTS
        );

        let order = new_order(deployment, &owner.payer(), &before).await?;
        close_as_keeper(deployment, &owner, &order).await?;
        eyre::Ok(())
    })
    .await?;

    // Restoring the position cut rent charges the owner only what the account
    // lacks.
    deployment
        .client
        .transfer(&owner.payer(), Deployment::FUNDED_CLIENT_LAMPORTS)?
        .send()
        .await?;
    deployment
        .mint_or_transfer_to("WSOL", &owner.payer(), WSOL_COLLATERAL)
        .await?;
    let (rpc_tx, _) = owner
        .market_increase(
            &deployment.store,
            &market_token,
            true,
            WSOL_COLLATERAL,
            false,
            WSOL_POSITION_SIZE_USD * MARKET_USD_UNIT,
        )
        .build_with_address()
        .await?;
    rpc_tx.send().await?;
    assert_eq!(rpc.get_balance(&position).await?, funded_lamports);

    Ok(())
}

#[tokio::test]
async fn a_full_adl_with_zero_delay_closes_the_position_and_pays_the_owner() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    let span = tracing::info_span!("a_full_adl_with_zero_delay_closes_the_position");
    let _enter = span.enter();

    deployment
        .with_request_change_delay(0, async {
            let market_token = wsol_market(deployment).await?;
            let (owner, signer, position) = short_wsol_position(deployment, &market_token).await?;
            let rpc = owner.rpc();
            let rent_exempt = rent_exempt_balance(&owner, &position).await?;
            with_short_adl_required(deployment, &market_token, async {
                drain(deployment, &owner, &signer).await?;
                let size = position_size(&owner, &position).await?;

                auto_deleverage(deployment, &position, size).await?;

                assert_eq!(rpc.get_balance(&position).await?, 0);
                assert_eq!(
                    rpc.get_balance(&owner.payer()).await?,
                    rent_exempt + MIN_EXECUTION_LAMPORTS
                );
                eyre::Ok(())
            })
            .await
        })
        .await
}
