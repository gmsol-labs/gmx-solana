//! Tests of the request change rules, run on a store configured for them.
//!
//! This set initializes the same store as the main `anchor` set, so it runs in
//! its own `anchor test` invocation: `just test-programs-request-change`.

#[allow(dead_code)]
#[path = "../anchor_test/setup.rs"]
pub mod setup;

mod expiry;

use std::time::Duration;

use gmsol_sdk::{
    client::ops::{ConfigOps, ExchangeOps, UserOps},
    constants::MARKET_USD_UNIT,
    Client,
};
use gmsol_solana_utils::signer::SignerRef;
use gmsol_utils::{action::ActionState, config::AmountKey};
use tokio::sync::OnceCell;

use setup::{current_deployment, CurrentOrderTimestamp, Deployment, Guard};

/// Request expiration of this set's store, in seconds. Longer than
/// [`TEST_ORACLE_MAX_AGE`], so that the tests tell the two apart, and long
/// enough for [`Deployment::execute_with_pyth`], which first waits for a price
/// from after an order's creation, to land before the order expires.
pub(crate) const TEST_REQUEST_EXPIRATION: u64 = 45;

/// Oracle max age of this set's store, in seconds. A price must land within it
/// after it is fetched.
pub(crate) const TEST_ORACLE_MAX_AGE: u64 = 30;

const _: () = assert!(TEST_ORACLE_MAX_AGE < TEST_REQUEST_EXPIRATION);

/// Request change delay of this set's store, in seconds.
pub(crate) const TEST_REQUEST_CHANGE_DELAY: u64 = 5;

/// The store amounts this set runs with.
const STORE_AMOUNTS: [(AmountKey, u64); 3] = [
    (AmountKey::RequestExpiration, TEST_REQUEST_EXPIRATION),
    (AmountKey::OracleMaxAge, TEST_ORACLE_MAX_AGE),
    (AmountKey::RequestChangeDelay, TEST_REQUEST_CHANGE_DELAY),
];

const CLOCK_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Wait until the validator clock reaches `timestamp`.
pub(crate) async fn wait_for_clock(client: &Client<SignerRef>, timestamp: i64) -> eyre::Result<()> {
    while Deployment::clock_timestamp(client).await? < timestamp {
        tokio::time::sleep(CLOCK_POLL_INTERVAL).await;
    }
    Ok(())
}

/// Get the deployment of this set, with its store amounts in place, and the
/// guard that keeps its accounts in use.
///
/// Tests in this set get the deployment only through this function. The guard
/// is taken before the amounts are inserted, so that `teardown` cannot refund
/// the users in between.
pub(crate) async fn request_change_deployment() -> eyre::Result<(&'static Deployment, Guard)> {
    static CONFIGURED: OnceCell<()> = OnceCell::const_new();

    let deployment = current_deployment().await?;
    let guard = deployment.use_accounts().await?;
    CONFIGURED
        .get_or_try_init(|| deployment.insert_store_amounts(&STORE_AMOUNTS))
        .await?;
    Ok((deployment, guard))
}

impl Deployment {
    async fn insert_store_amounts(&self, amounts: &[(AmountKey, u64)]) -> eyre::Result<()> {
        let keeper = self.user_client(Self::DEFAULT_KEEPER)?;
        for (key, amount) in amounts {
            let signature = keeper
                .insert_global_amount_by_key(&self.store, *key, amount)
                .send()
                .await?;
            tracing::info!(%key, %amount, %signature, "inserted a store amount");
        }
        Ok(())
    }
}

const SMOKE_MARKET: [&str; 3] = ["fBTC", "fBTC", "USDG"];
const SMOKE_LONG_TOKEN_LIQUIDITY: u64 = 1_000_017;
const SMOKE_SHORT_TOKEN_LIQUIDITY: u64 = 6_000_000_000_017;
const SMOKE_COLLATERAL_AMOUNT: u64 = 100_000;
const SMOKE_SIZE_USD: u128 = 5_000;

#[tokio::test]
async fn store_amounts_are_set_and_a_market_order_executes() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("store_amounts_are_set_and_a_market_order_executes");
    let _enter = span.enter();

    let store = &deployment.store;
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;

    let amounts = keeper.store(store).await?.amount;
    assert_eq!(amounts.request_expiration, TEST_REQUEST_EXPIRATION);
    assert_eq!(amounts.oracle_max_age, TEST_ORACLE_MAX_AGE);
    assert_eq!(amounts.request_change_delay, TEST_REQUEST_CHANGE_DELAY);

    let client = deployment.funded_client().await?;
    client.prepare_user(store)?.send().await?;
    let market_token = deployment
        .prepare_market(
            SMOKE_MARKET,
            SMOKE_LONG_TOKEN_LIQUIDITY,
            SMOKE_SHORT_TOKEN_LIQUIDITY,
            true,
        )
        .await?;
    deployment
        .mint_or_transfer_to(SMOKE_MARKET[1], &client.payer(), SMOKE_COLLATERAL_AMOUNT)
        .await?;

    let (rpc, order) = client
        .market_increase(
            store,
            market_token,
            true,
            SMOKE_COLLATERAL_AMOUNT,
            true,
            SMOKE_SIZE_USD * MARKET_USD_UNIT,
        )
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%order, %signature, "created a market increase order");

    let mut execute = keeper.execute_order(store, &deployment.oracle(), &order, false)?;
    execute
        .close(false)
        .add_alt(deployment.common_alt().clone())
        .add_alt(deployment.market_alt().clone());
    deployment
        .execute_with_pyth(
            &mut CurrentOrderTimestamp {
                execute: &mut execute,
                clock_client: &keeper,
            },
            None,
            true,
            true,
        )
        .await?;

    let executed = keeper.order(&order).await?;
    assert!(
        matches!(executed.header.action_state()?, ActionState::Completed),
        "the market order must have executed"
    );

    let signature = keeper.close_order(&order)?.build().await?.send().await?;
    tracing::info!(%order, %signature, "closed the executed order");
    assert!(keeper
        .order_with_config(&order, Default::default())
        .await?
        .into_value()
        .is_none());

    Ok(())
}
