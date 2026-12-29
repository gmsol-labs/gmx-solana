//! Tests of the request change rules, run on a store configured for them.
//!
//! This set initializes the same store as the main `anchor` set, so it runs in
//! its own `anchor test` invocation: `just test-programs-request-change`.

#[allow(dead_code)]
#[path = "../anchor_test/setup.rs"]
pub mod setup;

mod builder_fee;
mod cancel;
mod direct_paths;
mod expiry;
mod position;
mod update;

use std::{
    future::Future,
    panic::{resume_unwind, AssertUnwindSafe},
    time::Duration,
};

use eyre::OptionExt;
use futures_util::FutureExt;
use gmsol_programs::gmsol_store::{
    accounts::OrderUpdate,
    client::{accounts, args},
    events::{OrderCancelRequested, OrderUpdateClosed, OrderUpdateRequested},
    types::UpdateOrderParams,
};
use gmsol_sdk::{
    client::ops::{ConfigOps, ExchangeOps, RoleOps, UserOps},
    constants::MARKET_USD_UNIT,
    decode::gmsol::programs::GMSOLCPIEvent,
    utils::zero_copy::ZeroCopy,
    Client,
};
use gmsol_solana_utils::{
    make_bundle_builder::SetExecutionFee, signer::SignerRef,
    transaction_builder::TransactionBuilder,
};
use gmsol_store::CoreError;
use gmsol_utils::{
    action::ActionState,
    config::{ActionDisabledFlag, AmountKey, DomainDisabledFlag},
    role::RoleKey,
};
use solana_client::rpc_config::RpcTransactionConfig;
use solana_sdk::{
    commitment_config::CommitmentConfig, pubkey::Pubkey, signature::Signature, system_program,
};
use tokio::sync::{Mutex, OnceCell, RwLock, RwLockReadGuard, RwLockWriteGuard};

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

/// Request change delay of this set's store, in seconds. Long enough for a
/// test to fetch a price after a request and land it before the request takes
/// effect.
pub(crate) const TEST_REQUEST_CHANGE_DELAY: u64 = 15;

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
/// The liquidity added once to [`MARKET`], enough reserve for every position
/// the set opens.
const LONG_TOKEN_LIQUIDITY: u64 = 10_000_019;
const SHORT_TOKEN_LIQUIDITY: u64 = 60_000_000_000_019;

/// The trigger price, in USD, of the tests' limit increases: a long one
/// executes at the current price, and a short one does not.
const LIMIT_INCREASE_TRIGGER_PRICE_USD: u128 = 400_000;
/// The trigger price, in USD, of the tests' stop losses, which do not execute.
const STOP_LOSS_TRIGGER_PRICE_USD: u128 = 1;
/// How long after an order's creation the validator clock must be before a
/// price fetched then is from the order's creation on. The same margin as
/// [`Deployment::execute_with_pyth`] waits.
pub(crate) const PRICE_AFTER_CREATION_SECS: i64 = 5;

/// The execution fee the keeper claims in [`Deployment::execute_order`], in
/// lamports. Within what every order deposits at creation.
pub(crate) const EXECUTION_FEE_LAMPORTS: u64 = 5_000;

/// Serializes the tests that toggle a StopLossDecrease feature flag.
static STOP_LOSS_DECREASE_FLAG_LOCK: Mutex<()> = Mutex::const_new(());

/// Held shared by every test of the set for its whole run, and exclusively by
/// a test that changes the store amounts.
static STORE_AMOUNTS_LOCK: RwLock<()> = RwLock::const_new(());

/// Assert that a transaction failed with `expected`.
pub(crate) fn assert_core_error(err: gmsol_solana_utils::Error, expected: CoreError) {
    assert_eq!(
        gmsol_sdk::Error::from(err).anchor_error_code(),
        Some(expected.into())
    );
}

/// Assert that an execution from [`Deployment::execute_order`] failed with
/// `expected`.
pub(crate) fn assert_execution_error(err: eyre::Report, expected: CoreError) {
    assert_eq!(
        err.downcast_ref::<gmsol_sdk::Error>()
            .and_then(gmsol_sdk::Error::anchor_error_code),
        Some(expected.into()),
        "unexpected error: {err:?}"
    );
}

/// The seed of the `OrderUpdate` account.
const ORDER_UPDATE_SEED: &[u8] = b"order_update";

/// Wait until the validator clock reaches `timestamp`.
pub(crate) async fn wait_for_clock(client: &Client<SignerRef>, timestamp: i64) -> eyre::Result<()> {
    while Deployment::clock_timestamp(client).await? < timestamp {
        tokio::time::sleep(CLOCK_POLL_INTERVAL).await;
    }
    Ok(())
}

/// The fee the payer paid for the confirmed transaction `signature`.
pub(crate) async fn transaction_fee(
    client: &Client<SignerRef>,
    signature: &Signature,
) -> eyre::Result<u64> {
    let transaction = client
        .rpc()
        .get_transaction_with_config(
            signature,
            RpcTransactionConfig {
                encoding: None,
                commitment: Some(CommitmentConfig::confirmed()),
                max_supported_transaction_version: Some(0),
            },
        )
        .await?;
    Ok(transaction
        .transaction
        .meta
        .ok_or_eyre("the transaction must have a status")?
        .fee)
}

/// Keeps a test's accounts in use, and holds `L`, a guard of
/// [`STORE_AMOUNTS_LOCK`].
pub(crate) struct SetGuard<L> {
    _accounts: Guard,
    _amounts: L,
}

/// Get the deployment of this set, with its store amounts in place, and the
/// guard that keeps its accounts in use and its store amounts unchanged.
///
/// Tests in this set get the deployment only through this function or
/// [`request_change_deployment_alone`]. The accounts are taken in use before
/// the lock and the amounts, so that `teardown` cannot refund the users while
/// a test waits for the lock or the amounts are inserted.
pub(crate) async fn request_change_deployment(
) -> eyre::Result<(&'static Deployment, SetGuard<RwLockReadGuard<'static, ()>>)> {
    configured_deployment(STORE_AMOUNTS_LOCK.read()).await
}

/// Get the deployment like [`request_change_deployment`], with no other test of
/// the set running until the guard drops. For tests that change the store
/// amounts.
pub(crate) async fn request_change_deployment_alone(
) -> eyre::Result<(&'static Deployment, SetGuard<RwLockWriteGuard<'static, ()>>)> {
    configured_deployment(STORE_AMOUNTS_LOCK.write()).await
}

async fn configured_deployment<L>(
    lock: impl Future<Output = L>,
) -> eyre::Result<(&'static Deployment, SetGuard<L>)> {
    static CONFIGURED: OnceCell<()> = OnceCell::const_new();

    let deployment = current_deployment().await?;
    let accounts = deployment.use_accounts().await?;
    let amounts = lock.await;
    CONFIGURED
        .get_or_try_init(|| deployment.insert_store_amounts(&STORE_AMOUNTS))
        .await?;
    Ok((
        deployment,
        SetGuard {
            _accounts: accounts,
            _amounts: amounts,
        },
    ))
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

    /// A fresh funded client with the ORDER_KEEPER role, so that its balance
    /// changes only with what a test does.
    pub(crate) async fn funded_order_keeper(&self) -> eyre::Result<Client<SignerRef>> {
        let keeper = self.funded_client().await?;
        self.client
            .grant_role(&self.store, &keeper.payer(), RoleKey::ORDER_KEEPER)
            .send()
            .await?;
        Ok(keeper)
    }

    /// The collateral token balance of `owner`.
    pub(crate) async fn collateral_balance(&self, owner: &Pubkey) -> eyre::Result<u64> {
        let token = self.token(COLLATERAL_TOKEN).expect("must exist").address;
        Ok(self.get_ata_amount(&token, owner).await?.unwrap_or(0))
    }

    pub(crate) fn collateral_unit_price(&self, price_usd: u128) -> u128 {
        let decimals = self
            .token(COLLATERAL_TOKEN)
            .expect("must exist")
            .config
            .decimals;
        price_usd * MARKET_USD_UNIT / 10u128.pow(u32::from(decimals))
    }

    /// Create a LimitIncrease of [`COLLATERAL_AMOUNT`] for `owner`. A long one
    /// executes at the current price, and a short one does not.
    pub(crate) async fn create_limit_increase(
        &self,
        owner: &Client<SignerRef>,
        market_token: &Pubkey,
        is_long: bool,
    ) -> eyre::Result<Pubkey> {
        self.create_limit_increase_at(owner, market_token, is_long, None)
            .await
    }

    /// Create a LimitIncrease like [`Self::create_limit_increase`], at the
    /// address of `nonce` if one is given.
    pub(crate) async fn create_limit_increase_at(
        &self,
        owner: &Client<SignerRef>,
        market_token: &Pubkey,
        is_long: bool,
        nonce: Option<[u8; 32]>,
    ) -> eyre::Result<Pubkey> {
        let mut builder = owner.limit_increase(
            &self.store,
            market_token,
            is_long,
            SIZE_USD * MARKET_USD_UNIT,
            self.collateral_unit_price(LIMIT_INCREASE_TRIGGER_PRICE_USD),
            true,
            COLLATERAL_AMOUNT,
        );
        builder.prepare_final_output_token_escrow(true);
        if let Some(nonce) = nonce {
            builder.nonce(nonce);
        }
        let (rpc, order) = builder.build_with_address().await?;
        rpc.send().await?;
        Ok(order)
    }

    /// Open a long position of `owner` with [`COLLATERAL_AMOUNT`]. Returns the
    /// position.
    pub(crate) async fn open_position(
        &self,
        owner: &Client<SignerRef>,
        market_token: &Pubkey,
    ) -> eyre::Result<Pubkey> {
        let (rpc, increase) = owner
            .market_increase(
                &self.store,
                market_token,
                true,
                COLLATERAL_AMOUNT,
                true,
                SIZE_USD * MARKET_USD_UNIT,
            )
            .build_with_address()
            .await?;
        rpc.send().await?;
        let created_at = owner.order(&increase).await?.header.updated_at;
        let position = owner.order(&increase).await?.params.position;
        self.execute_order(&increase, false, Some(created_at), None, true)
            .await?;
        Ok(position)
    }

    /// Open a long position of `owner` with [`COLLATERAL_AMOUNT`], and create a
    /// StopLossDecrease on it that does not execute.
    pub(crate) async fn create_stop_loss(
        &self,
        owner: &Client<SignerRef>,
        market_token: &Pubkey,
    ) -> eyre::Result<Pubkey> {
        self.open_position(owner, market_token).await?;

        let (rpc, order) = owner
            .stop_loss(
                &self.store,
                market_token,
                true,
                SIZE_USD * MARKET_USD_UNIT,
                self.collateral_unit_price(STOP_LOSS_TRIGGER_PRICE_USD),
                true,
                0,
            )
            .build_with_address()
            .await?;
        rpc.send().await?;
        Ok(order)
    }

    /// Execute `order` as the keeper with the latest Pyth prices, claiming
    /// [`EXECUTION_FEE_LAMPORTS`], without closing it.
    ///
    /// With `after`, the prices must be published at or after it. With
    /// `land_at`, the prices are fetched now and the execution is sent once the
    /// validator clock reaches it.
    pub(crate) async fn execute_order(
        &self,
        order: &Pubkey,
        cancel_on_execution_error: bool,
        after: Option<i64>,
        land_at: Option<i64>,
        skip_preflight: bool,
    ) -> eyre::Result<()> {
        let keeper = self.user_client(Self::DEFAULT_KEEPER)?;
        let mut execute = keeper.execute_order(
            &self.store,
            &self.oracle(),
            order,
            cancel_on_execution_error,
        )?;
        execute
            .close(false)
            .add_alt(self.common_alt().clone())
            .add_alt(self.market_alt().clone())
            .set_execution_fee(EXECUTION_FEE_LAMPORTS);
        let after = after
            .map(time::OffsetDateTime::from_unix_timestamp)
            .transpose()?;
        self.execute_with_latest_pyth(
            &mut CurrentOrderTimestamp {
                execute: &mut execute,
                clock_client: &keeper,
            },
            after,
            land_at,
            None,
            skip_preflight,
            true,
        )
        .await?;
        Ok(())
    }

    /// Build `request_cancel_order` for `order`, signed by `owner`.
    pub(crate) fn request_cancel_order<'a>(
        &self,
        owner: &'a Client<SignerRef>,
        order: &Pubkey,
    ) -> TransactionBuilder<'a, SignerRef> {
        owner
            .store_transaction()
            .anchor_args(args::RequestCancelOrder {})
            .anchor_accounts(accounts::RequestCancelOrder {
                owner: owner.payer(),
                store: self.store,
                order: *order,
                event_authority: owner.store_event_authority(),
                program: *owner.store_program_id(),
            })
    }

    /// Read the [`OrderCancelRequested`] event of `order`'s last transaction.
    pub(crate) async fn last_cancel_requested(
        &self,
        client: &Client<SignerRef>,
        order: &Pubkey,
    ) -> eyre::Result<OrderCancelRequested> {
        let slot = client.get_slot(None).await?;
        client
            .last_order_events(order, slot, CommitmentConfig::confirmed())
            .await?
            .into_iter()
            .find_map(|event| match event {
                GMSOLCPIEvent::OrderCancelRequested(event) => Some(event),
                _ => None,
            })
            .ok_or_eyre("no `OrderCancelRequested` event was emitted")
    }

    /// The address of the `OrderUpdate` requested for `order` on `market` while
    /// it had `order_id`.
    pub(crate) fn order_update_address(
        &self,
        order: &Pubkey,
        market: &Pubkey,
        order_id: u64,
    ) -> Pubkey {
        Pubkey::find_program_address(
            &[
                ORDER_UPDATE_SEED,
                order.as_ref(),
                market.as_ref(),
                &order_id.to_le_bytes(),
            ],
            &gmsol_store::ID,
        )
        .0
    }

    /// Read the `OrderUpdate` at `address`, if it exists.
    pub(crate) async fn order_update(
        &self,
        client: &Client<SignerRef>,
        address: &Pubkey,
    ) -> eyre::Result<Option<OrderUpdate>> {
        Ok(client
            .account::<ZeroCopy<OrderUpdate>>(address)
            .await?
            .map(|update| update.0))
    }

    /// Build `request_update_order` for `order` with `params`, signed by `owner`.
    pub(crate) async fn request_update_order<'a>(
        &self,
        owner: &'a Client<SignerRef>,
        market_token: &Pubkey,
        order: &Pubkey,
        params: UpdateOrderParams,
    ) -> eyre::Result<TransactionBuilder<'a, SignerRef>> {
        let order_id = owner.order(order).await?.header.id;
        let market = owner.find_market_address(&self.store, market_token);
        Ok(owner
            .store_transaction()
            .anchor_args(args::RequestUpdateOrder { params })
            .anchor_accounts(accounts::RequestUpdateOrder {
                owner: owner.payer(),
                store: self.store,
                market,
                order: *order,
                order_update: self.order_update_address(order, &market, order_id),
                system_program: system_program::ID,
                event_authority: owner.store_event_authority(),
                program: *owner.store_program_id(),
            }))
    }

    /// Build `apply_order_update` for `order`, signed by `authority`, which
    /// claims `execution_fee`.
    pub(crate) async fn apply_order_update<'a>(
        &self,
        authority: &'a Client<SignerRef>,
        order: &Pubkey,
        execution_fee: u64,
    ) -> eyre::Result<TransactionBuilder<'a, SignerRef>> {
        let header = authority.order(order).await?.header;
        Ok(authority
            .store_transaction()
            .anchor_args(args::ApplyOrderUpdate { execution_fee })
            .anchor_accounts(accounts::ApplyOrderUpdate {
                authority: authority.payer(),
                store: self.store,
                owner: header.owner,
                order: *order,
                order_update: self.order_update_address(order, &header.market, header.id),
                callback_authority: None,
                callback_program: None,
                callback_shared_data_account: None,
                callback_partitioned_data_account: None,
                event_authority: authority.store_event_authority(),
                program: *authority.store_program_id(),
            }))
    }

    /// Build `close_order_update` for the `OrderUpdate` at `order_update`,
    /// requested by `owner` for `order`, signed by `authority`.
    pub(crate) fn close_order_update<'a>(
        &self,
        authority: &'a Client<SignerRef>,
        owner: &Pubkey,
        order: &Pubkey,
        order_update: &Pubkey,
    ) -> TransactionBuilder<'a, SignerRef> {
        authority
            .store_transaction()
            .anchor_args(args::CloseOrderUpdate {})
            .anchor_accounts(accounts::CloseOrderUpdate {
                owner: *owner,
                order: *order,
                order_update: *order_update,
                event_authority: authority.store_event_authority(),
                program: *authority.store_program_id(),
            })
    }

    /// Read the [`OrderUpdateRequested`] event of `order`'s last transaction.
    pub(crate) async fn last_update_requested(
        &self,
        client: &Client<SignerRef>,
        order: &Pubkey,
    ) -> eyre::Result<OrderUpdateRequested> {
        let slot = client.get_slot(None).await?;
        client
            .last_order_events(order, slot, CommitmentConfig::confirmed())
            .await?
            .into_iter()
            .find_map(|event| match event {
                GMSOLCPIEvent::OrderUpdateRequested(event) => Some(event),
                _ => None,
            })
            .ok_or_eyre("no `OrderUpdateRequested` event was emitted")
    }

    /// The `OrderUpdateClosed` event of the last transaction on `order`.
    pub(crate) async fn last_update_closed(
        &self,
        client: &Client<SignerRef>,
        order: &Pubkey,
    ) -> eyre::Result<OrderUpdateClosed> {
        let slot = client.get_slot(None).await?;
        client
            .last_order_events(order, slot, CommitmentConfig::confirmed())
            .await?
            .into_iter()
            .find_map(|event| match event {
                GMSOLCPIEvent::OrderUpdateClosed(event) => Some(event),
                _ => None,
            })
            .ok_or_eyre("no `OrderUpdateClosed` event was emitted")
    }

    /// Hold the lock of the StopLossDecrease feature flags, so that a request
    /// on a StopLossDecrease does not meet another test's disabled flag.
    pub(crate) async fn lock_stop_loss_decrease_flags(
        &self,
    ) -> tokio::sync::MutexGuard<'static, ()> {
        STOP_LOSS_DECREASE_FLAG_LOCK.lock().await
    }

    /// Run `fut` with `action` disabled for StopLossDecrease orders, and
    /// enable it again however `fut` ends.
    pub(crate) async fn with_stop_loss_decrease_flag_disabled<Fut, T>(
        &self,
        action: ActionDisabledFlag,
        fut: Fut,
    ) -> eyre::Result<T>
    where
        Fut: Future<Output = eyre::Result<T>>,
    {
        let _lock = self.lock_stop_loss_decrease_flags().await;
        let keeper = self.user_client(Self::DEFAULT_KEEPER)?;
        keeper
            .toggle_feature(
                &self.store,
                DomainDisabledFlag::StopLossDecrease,
                action,
                false,
            )
            .send_without_preflight()
            .await?;

        let result = AssertUnwindSafe(fut).catch_unwind().await;

        let restored = keeper
            .toggle_feature(
                &self.store,
                DomainDisabledFlag::StopLossDecrease,
                action,
                true,
            )
            .send_without_preflight()
            .await;

        let value = match result {
            Ok(result) => result?,
            Err(panic) => resume_unwind(panic),
        };
        restored?;
        Ok(value)
    }

    /// Run `fut` with the store's request change delay set to `delay`, and set
    /// it back however `fut` ends. The caller holds the guard of
    /// [`request_change_deployment_alone`].
    pub(crate) async fn with_request_change_delay<Fut, T>(
        &self,
        delay: u64,
        fut: Fut,
    ) -> eyre::Result<T>
    where
        Fut: Future<Output = eyre::Result<T>>,
    {
        self.with_request_amounts_restored(false, async {
            self.insert_store_amounts(&[(AmountKey::RequestChangeDelay, delay)])
                .await?;
            fut.await
        })
        .await
    }

    /// Restore the request amounts and, if requested, the recent time window
    /// before the caller releases the guard from [`request_change_deployment_alone`].
    pub(crate) async fn with_request_amounts_restored<Fut, T>(
        &self,
        restore_recent_time_window: bool,
        fut: Fut,
    ) -> eyre::Result<T>
    where
        Fut: Future<Output = eyre::Result<T>>,
    {
        let keeper = self.user_client(Self::DEFAULT_KEEPER)?;
        let starting_amounts = keeper.store(&self.store).await?.amount;

        let result = AssertUnwindSafe(fut).catch_unwind().await;

        let disable_delay =
            keeper.insert_global_amount_by_key(&self.store, AmountKey::RequestChangeDelay, &0);
        let restore_expiration = keeper.insert_global_amount_by_key(
            &self.store,
            AmountKey::RequestExpiration,
            &starting_amounts.request_expiration,
        );
        let restore_delay = keeper.insert_global_amount_by_key(
            &self.store,
            AmountKey::RequestChangeDelay,
            &starting_amounts.request_change_delay,
        );
        let mut restore = disable_delay.merge(restore_expiration).merge(restore_delay);
        if restore_recent_time_window {
            restore = restore.merge(keeper.insert_global_amount_by_key(
                &self.store,
                AmountKey::RecentTimeWindow,
                &starting_amounts.recent_time_window,
            ));
        }
        let cleanup: eyre::Result<()> = async {
            restore.send().await?;
            let restored = keeper.store(&self.store).await?.amount;
            let actual = (
                restored.request_change_delay,
                restored.request_expiration,
                restore_recent_time_window.then_some(restored.recent_time_window),
            );
            let expected = (
                starting_amounts.request_change_delay,
                starting_amounts.request_expiration,
                restore_recent_time_window.then_some(starting_amounts.recent_time_window),
            );
            eyre::ensure!(
                actual == expected,
                "restored (delay, expiration, recent time window) {actual:?}, expected {expected:?}"
            );
            Ok(())
        }
        .await;

        if let Err(error) = cleanup {
            if matches!(&result, Ok(Ok(_))) {
                return Err(error.wrap_err("failed to restore Store amounts"));
            }
            eprintln!("Failed to restore Store amounts after the test failed: {error:#}");
        }

        match result {
            Ok(result) => result,
            Err(panic) => resume_unwind(panic),
        }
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
