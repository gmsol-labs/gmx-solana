//! While the request change delay is set, the owner cannot cancel a pending
//! request that expires before it does.

use std::{
    future::Future,
    panic::{resume_unwind, AssertUnwindSafe},
};

use futures_util::FutureExt;
use gmsol_sdk::{
    client::ops::{ConfigOps, ExchangeOps},
    constants::MARKET_USD_UNIT,
    Client,
};
use gmsol_solana_utils::signer::SignerRef;
use gmsol_store::CoreError;
use gmsol_utils::{action::ActionState, config::AmountKey};
use solana_sdk::pubkey::Pubkey;

use super::{
    assert_core_error, request_change_deployment, request_change_deployment_alone,
    setup::{CurrentOrderTimestamp, Deployment},
    wait_for_clock, COLLATERAL_AMOUNT, SIZE_USD, TEST_ORACLE_MAX_AGE, TEST_REQUEST_CHANGE_DELAY,
    TEST_REQUEST_EXPIRATION,
};

const DEPOSIT_AMOUNT: u64 = 100_000;
/// A long increase never executes at this acceptable price.
const UNMET_ACCEPTABLE_PRICE: u128 = 1;

async fn wait_for_expiry(client: &Client<SignerRef>, updated_at: i64) -> eyre::Result<()> {
    wait_for_clock(
        client,
        updated_at.saturating_add_unsigned(TEST_REQUEST_EXPIRATION),
    )
    .await
}

/// Wait until the oracle max age has passed since `updated_at`. The request
/// has not expired yet, since [`TEST_ORACLE_MAX_AGE`] is shorter than
/// [`TEST_REQUEST_EXPIRATION`].
async fn wait_for_oracle_max_age(client: &Client<SignerRef>, updated_at: i64) -> eyre::Result<()> {
    wait_for_clock(
        client,
        updated_at.saturating_add_unsigned(TEST_ORACLE_MAX_AGE),
    )
    .await
}

#[tokio::test]
async fn owner_cannot_close_pending_market_order_before_expiry() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("owner_cannot_close_pending_market_order_before_expiry");
    let _enter = span.enter();

    let store = &deployment.store;
    let (owner, market_token) = deployment.funded_owner().await?;
    let balance_before = deployment.collateral_balance(&owner.payer()).await?;

    let (rpc, order) = owner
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
    rpc.send().await?;

    let updated_at = owner.order(&order).await?.header.updated_at;
    wait_for_oracle_max_age(&owner, updated_at).await?;
    let err = owner
        .close_order(&order)?
        .build()
        .await?
        .send()
        .await
        .expect_err("the owner must not close a pending market order before it expires");
    assert_core_error(err, CoreError::RequestNotExpired);

    wait_for_expiry(&owner, updated_at).await?;
    owner.close_order(&order)?.build().await?.send().await?;
    assert_eq!(
        deployment.collateral_balance(&owner.payer()).await?,
        balance_before
    );

    Ok(())
}

#[tokio::test]
async fn owner_cannot_close_pending_deposit_before_expiry() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("owner_cannot_close_pending_deposit_before_expiry");
    let _enter = span.enter();

    let store = &deployment.store;
    let (owner, market_token) = deployment.funded_owner().await?;
    let balance_before = deployment.collateral_balance(&owner.payer()).await?;

    let (rpc, deposit) = owner
        .create_deposit(store, &market_token)
        .long_token(DEPOSIT_AMOUNT, None, None)
        .build_with_address()
        .await?;
    rpc.send().await?;

    let updated_at = owner.deposit(&deposit).await?.header.updated_at;
    wait_for_oracle_max_age(&owner, updated_at).await?;
    let err = owner
        .close_deposit(store, &deposit)
        .build()
        .await?
        .send()
        .await
        .expect_err("the owner must not close a pending deposit before it expires");
    assert_core_error(err, CoreError::RequestNotExpired);

    wait_for_expiry(&owner, updated_at).await?;
    owner
        .close_deposit(store, &deposit)
        .build()
        .await?
        .send()
        .await?;
    assert_eq!(
        deployment.collateral_balance(&owner.payer()).await?,
        balance_before
    );

    Ok(())
}

#[tokio::test]
async fn owner_cannot_close_pending_withdrawal_before_expiry() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("owner_cannot_close_pending_withdrawal_before_expiry");
    let _enter = span.enter();

    let store = &deployment.store;
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let (owner, market_token) = deployment.funded_owner().await?;

    let (rpc, deposit) = owner
        .create_deposit(store, &market_token)
        .long_token(DEPOSIT_AMOUNT, None, None)
        .build_with_address()
        .await?;
    rpc.send().await?;
    let mut execute = keeper.execute_deposit(store, &deployment.oracle(), &deposit, false);
    deployment
        .execute_with_pyth(&mut execute, None, true, true)
        .await?;
    let market_tokens = deployment
        .get_ata_amount(&market_token, &owner.payer())
        .await?
        .expect("the executed deposit must have minted market tokens");

    let (rpc, withdrawal) = owner
        .create_withdrawal(store, &market_token, market_tokens)
        .build_with_address()
        .await?;
    rpc.send().await?;

    let updated_at = owner.withdrawal(&withdrawal).await?.header.updated_at;
    wait_for_oracle_max_age(&owner, updated_at).await?;
    let err = owner
        .close_withdrawal(store, &withdrawal)
        .build()
        .await?
        .send()
        .await
        .expect_err("the owner must not close a pending withdrawal before it expires");
    assert_core_error(err, CoreError::RequestNotExpired);

    wait_for_expiry(&owner, updated_at).await?;
    owner
        .close_withdrawal(store, &withdrawal)
        .build()
        .await?
        .send()
        .await?;
    assert_eq!(
        deployment
            .get_ata_amount(&market_token, &owner.payer())
            .await?,
        Some(market_tokens)
    );

    Ok(())
}

#[tokio::test]
async fn keeper_closes_cancelled_requests_immediately() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("keeper_closes_cancelled_requests_immediately");
    let _enter = span.enter();

    let store = &deployment.store;
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let (owner, market_token) = deployment.funded_owner().await?;
    let balance_before = deployment.collateral_balance(&owner.payer()).await?;

    let (rpc, order) = owner
        .market_increase(
            store,
            &market_token,
            true,
            COLLATERAL_AMOUNT,
            true,
            SIZE_USD * MARKET_USD_UNIT,
        )
        .acceptable_price(UNMET_ACCEPTABLE_PRICE)
        .build_with_address()
        .await?;
    rpc.send().await?;

    // `true` cancels the order when its execution fails, before it expires.
    let mut execute = keeper.execute_order(store, &deployment.oracle(), &order, true)?;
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
    let cancelled = keeper.order(&order).await?;
    assert!(matches!(
        cancelled.header.action_state()?,
        ActionState::Cancelled
    ));
    let expires_at = cancelled
        .header
        .updated_at
        .saturating_add_unsigned(TEST_REQUEST_EXPIRATION);

    keeper.close_order(&order)?.build().await?.send().await?;
    assert!(
        Deployment::clock_timestamp(&keeper).await? < expires_at,
        "the keeper must have closed the order before it would have expired"
    );
    assert_eq!(
        deployment.collateral_balance(&owner.payer()).await?,
        balance_before
    );

    Ok(())
}

#[tokio::test]
async fn insert_amount_refuses_a_delay_above_one_hour() -> eyre::Result<()> {
    const ONE_HOUR_SECONDS: u64 = 60 * 60;

    let (deployment, _guard) = request_change_deployment_alone().await?;
    let span = tracing::info_span!("insert_amount_refuses_a_delay_above_one_hour");
    let _enter = span.enter();

    let store = &deployment.store;
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;

    let expiration = ONE_HOUR_SECONDS + 1;

    with_request_amounts_restored(deployment, async {
        deployment
            .insert_store_amounts(&[(AmountKey::RequestExpiration, expiration)])
            .await?;
        assert_request_amounts(&keeper, store, (TEST_REQUEST_CHANGE_DELAY, expiration)).await?;
        deployment
            .insert_store_amounts(&[(AmountKey::RequestChangeDelay, ONE_HOUR_SECONDS)])
            .await?;
        assert_request_amounts(&keeper, store, (ONE_HOUR_SECONDS, expiration)).await?;
        refuse_amount(
            &keeper,
            store,
            AmountKey::RequestChangeDelay,
            ONE_HOUR_SECONDS + 1,
            (ONE_HOUR_SECONDS, expiration),
        )
        .await
    })
    .await
}

#[tokio::test]
async fn insert_amount_requires_expiration_to_cover_the_current_delay() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    let span = tracing::info_span!("insert_amount_requires_expiration_to_cover_the_current_delay");
    let _enter = span.enter();
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let store = &deployment.store;
    let delay = TEST_REQUEST_CHANGE_DELAY;

    with_request_amounts_restored(deployment, async {
        refuse_amount(
            &keeper,
            store,
            AmountKey::RequestExpiration,
            0,
            (delay, TEST_REQUEST_EXPIRATION),
        )
        .await?;
        refuse_amount(
            &keeper,
            store,
            AmountKey::RequestExpiration,
            delay - 1,
            (delay, TEST_REQUEST_EXPIRATION),
        )
        .await?;
        deployment
            .insert_store_amounts(&[(AmountKey::RequestExpiration, delay)])
            .await?;
        assert_request_amounts(&keeper, store, (delay, delay)).await
    })
    .await
}

#[tokio::test]
async fn enabling_or_raising_delay_requires_sufficient_expiration() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    let span = tracing::info_span!("enabling_or_raising_delay_requires_sufficient_expiration");
    let _enter = span.enter();
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let store = &deployment.store;
    let expiration = 1;

    with_request_amounts_restored(deployment, async {
        deployment
            .insert_store_amounts(&[
                (AmountKey::RequestChangeDelay, 0),
                (AmountKey::RequestExpiration, 0),
            ])
            .await?;
        refuse_amount(
            &keeper,
            store,
            AmountKey::RequestChangeDelay,
            expiration,
            (0, 0),
        )
        .await?;
        deployment
            .insert_store_amounts(&[
                (AmountKey::RequestExpiration, expiration),
                (AmountKey::RequestChangeDelay, expiration),
            ])
            .await?;
        assert_request_amounts(&keeper, store, (expiration, expiration)).await?;
        refuse_amount(
            &keeper,
            store,
            AmountKey::RequestChangeDelay,
            expiration + 1,
            (expiration, expiration),
        )
        .await
    })
    .await
}

async fn refuse_amount(
    keeper: &Client<SignerRef>,
    store: &Pubkey,
    key: AmountKey,
    amount: u64,
    expected: (u64, u64),
) -> eyre::Result<()> {
    let err = keeper
        .insert_global_amount_by_key(store, key, &amount)
        .send()
        .await
        .expect_err("the invalid request amount must be refused");
    let err = gmsol_sdk::Error::from(err);
    assert_eq!(
        err.anchor_error_code(),
        Some(CoreError::InvalidArgument.into()),
        "unexpected error: {err:?}"
    );
    assert_request_amounts(keeper, store, expected).await
}

async fn assert_request_amounts(
    keeper: &Client<SignerRef>,
    store: &Pubkey,
    (delay, expiration): (u64, u64),
) -> eyre::Result<()> {
    let stored = keeper.store(store).await?.amount;
    assert_eq!(stored.request_change_delay, delay);
    assert_eq!(stored.request_expiration, expiration);
    Ok(())
}

/// Run the test and restore the fixture after a return or panic.
/// The caller holds the guard of [`request_change_deployment_alone`].
async fn with_request_amounts_restored(
    deployment: &Deployment,
    test: impl Future<Output = eyre::Result<()>>,
) -> eyre::Result<()> {
    let result = AssertUnwindSafe(test).catch_unwind().await;
    let restored = deployment
        .insert_store_amounts(&[
            (AmountKey::RequestChangeDelay, 0),
            (AmountKey::RequestExpiration, TEST_REQUEST_EXPIRATION),
            (AmountKey::RequestChangeDelay, TEST_REQUEST_CHANGE_DELAY),
        ])
        .await;
    if let Err(error) = &restored {
        tracing::error!(%error, "failed to restore request amounts");
    }
    match result {
        Ok(result) => result.and(restored),
        Err(panic) => resume_unwind(panic),
    }
}
