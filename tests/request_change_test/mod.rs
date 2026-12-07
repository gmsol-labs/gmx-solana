//! Tests of the request change rules, run on a store configured for them.
//!
//! This set initializes the same store as the main `anchor` set, so it runs in
//! its own `anchor test` invocation: `just test-programs-request-change`.

#[allow(dead_code)]
#[path = "../anchor_test/setup.rs"]
pub mod setup;

mod builder_fee;
mod expiry;

use std::time::Duration;

use gmsol_sdk::{
    client::ops::{ConfigOps, ExchangeOps, UserOps},
    constants::MARKET_USD_UNIT,
    Client,
};
use gmsol_solana_utils::signer::SignerRef;
use gmsol_store::CoreError;
use gmsol_utils::{action::ActionState, config::AmountKey};
use solana_sdk::pubkey::Pubkey;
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

/// The market the tests of this set trade on.
pub(crate) const MARKET: [&str; 3] = ["fBTC", "fBTC", "USDG"];
/// The collateral token of the tests' orders.
pub(crate) const COLLATERAL_TOKEN: &str = "fBTC";
/// The collateral each owner from [`Deployment::funded_owner`] holds.
pub(crate) const COLLATERAL_AMOUNT: u64 = 100_000;
/// The position size of the tests' orders, in USD.
pub(crate) const SIZE_USD: u128 = 5_000;
const LONG_TOKEN_LIQUIDITY: u64 = 1_000_019;
const SHORT_TOKEN_LIQUIDITY: u64 = 6_000_000_000_019;

/// Assert that a transaction failed with `expected`.
pub(crate) fn assert_core_error(err: gmsol_solana_utils::Error, expected: CoreError) {
    assert_eq!(
        gmsol_sdk::Error::from(err).anchor_error_code(),
        Some(expected.into())
    );
}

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
    /// A fresh owner with a User Account and [`COLLATERAL_AMOUNT`] of the
    /// collateral token, and the market token of [`MARKET`].
    ///
    /// The set adds liquidity to [`MARKET`] once. This saves time, and
    /// concurrent `prepare_market` calls have failed its deposit with SPL
    /// `InsufficientFunds`, probably when two calls drew the same random amount
    /// and sent identical mint transactions.
    pub(crate) async fn funded_owner(&self) -> eyre::Result<(Client<SignerRef>, Pubkey)> {
        static MARKET_TOKEN: OnceCell<Pubkey> = OnceCell::const_new();

        let owner = self.funded_client().await?;
        owner.prepare_user(&self.store)?.send().await?;
        let market_token = *MARKET_TOKEN
            .get_or_try_init(|| async {
                let market_token = self
                    .prepare_market(MARKET, LONG_TOKEN_LIQUIDITY, SHORT_TOKEN_LIQUIDITY, true)
                    .await?;
                eyre::Ok(*market_token)
            })
            .await?;
        self.mint_or_transfer_to(COLLATERAL_TOKEN, &owner.payer(), COLLATERAL_AMOUNT)
            .await?;
        Ok((owner, market_token))
    }

    /// The collateral token balance of `owner`.
    pub(crate) async fn collateral_balance(&self, owner: &Pubkey) -> eyre::Result<u64> {
        let token = self.token(COLLATERAL_TOKEN).expect("must exist").address;
        Ok(self.get_ata_amount(&token, owner).await?.unwrap_or(0))
    }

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

    let (client, market_token) = deployment.funded_owner().await?;

    let (rpc, order) = client
        .market_increase(
            store,
            &market_token,
            true,
            COLLATERAL_AMOUNT,
            true,
            SIZE_USD * MARKET_USD_UNIT,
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
