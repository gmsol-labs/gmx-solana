//! While the request change delay is set, the owner cannot cancel a pending
//! request that expires before it does.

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
async fn expiration_must_cover_the_current_delay() -> eyre::Result<()> {
    use AmountKey::{RequestChangeDelay, RequestExpiration};

    let (deployment, _guard) = request_change_deployment_alone().await?;
    let store = &deployment.store;
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;

    let delay = TEST_REQUEST_CHANGE_DELAY;
    let lower_delay = delay - 1;
    let higher_expiration = delay + 1;
    let starting_amounts = (delay, TEST_REQUEST_EXPIRATION);
    deployment
        .with_request_amounts_restored(false, async {
            assert_request_amounts(&keeper, store, starting_amounts).await?;
            refuse_amount(&keeper, store, RequestExpiration, 0, starting_amounts).await?;
            refuse_amount(
                &keeper,
                store,
                RequestExpiration,
                lower_delay,
                starting_amounts,
            )
            .await?;
            set_amount(&keeper, store, RequestExpiration, delay, (delay, delay)).await?;
            set_amount(
                &keeper,
                store,
                RequestExpiration,
                higher_expiration,
                (delay, higher_expiration),
            )
            .await?;
            set_amount(
                &keeper,
                store,
                RequestChangeDelay,
                lower_delay,
                (lower_delay, higher_expiration),
            )
            .await?;
            set_amount(
                &keeper,
                store,
                RequestExpiration,
                lower_delay,
                (lower_delay, lower_delay),
            )
            .await?;
            refuse_amount(
                &keeper,
                store,
                RequestExpiration,
                lower_delay - 1,
                (lower_delay, lower_delay),
            )
            .await
        })
        .await
}

#[tokio::test]
async fn enabling_or_raising_delay_requires_sufficient_expiration() -> eyre::Result<()> {
    use AmountKey::{RequestChangeDelay, RequestExpiration};

    let (deployment, _guard) = request_change_deployment_alone().await?;
    let store = &deployment.store;
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;

    deployment
        .with_request_amounts_restored(false, async {
            set_amount(
                &keeper,
                store,
                RequestChangeDelay,
                0,
                (0, TEST_REQUEST_EXPIRATION),
            )
            .await?;
            set_amount(&keeper, store, RequestExpiration, 0, (0, 0)).await?;
            refuse_amount(&keeper, store, RequestChangeDelay, 1, (0, 0)).await?;
            set_amount(&keeper, store, RequestExpiration, 1, (0, 1)).await?;
            set_amount(&keeper, store, RequestChangeDelay, 1, (1, 1)).await?;
            set_amount(&keeper, store, RequestChangeDelay, 0, (0, 1)).await?;
            set_amount(&keeper, store, RequestExpiration, 14, (0, 14)).await?;
            refuse_amount(&keeper, store, RequestChangeDelay, 15, (0, 14)).await?;
            set_amount(&keeper, store, RequestChangeDelay, 14, (14, 14)).await?;
            refuse_amount(&keeper, store, RequestChangeDelay, 15, (14, 14)).await?;
            set_amount(&keeper, store, RequestChangeDelay, 0, (0, 14)).await?;
            set_amount(&keeper, store, RequestExpiration, 0, (0, 0)).await
        })
        .await
}

#[tokio::test]
async fn sufficient_expiration_does_not_raise_the_one_hour_delay_cap() -> eyre::Result<()> {
    use AmountKey::{RequestChangeDelay, RequestExpiration};

    let (deployment, _guard) = request_change_deployment_alone().await?;
    let store = &deployment.store;
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;

    deployment
        .with_request_amounts_restored(false, async {
            set_amount(
                &keeper,
                store,
                RequestExpiration,
                3_601,
                (TEST_REQUEST_CHANGE_DELAY, 3_601),
            )
            .await?;
            set_amount(&keeper, store, RequestChangeDelay, 3_599, (3_599, 3_601)).await?;
            set_amount(&keeper, store, RequestChangeDelay, 3_600, (3_600, 3_601)).await?;
            refuse_amount(&keeper, store, RequestChangeDelay, 3_601, (3_600, 3_601)).await
        })
        .await
}

#[tokio::test]
async fn unrelated_amount_write_leaves_request_amounts_unchanged() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment_alone().await?;
    let store = &deployment.store;
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;

    deployment
        .with_request_amounts_restored(true, async {
            let before = keeper.store(store).await?.amount;
            let recent_time_window = 1;
            assert_ne!(before.recent_time_window, recent_time_window);
            keeper
                .insert_global_amount_by_key(
                    store,
                    AmountKey::RecentTimeWindow,
                    &recent_time_window,
                )
                .send()
                .await?;
            let after = keeper.store(store).await?.amount;
            assert_eq!(after.recent_time_window, recent_time_window);
            assert_eq!(after.request_change_delay, before.request_change_delay);
            assert_eq!(after.request_expiration, before.request_expiration);
            Ok(())
        })
        .await
}

async fn set_amount(
    keeper: &Client<SignerRef>,
    store: &Pubkey,
    key: AmountKey,
    amount: u64,
    expected: (u64, u64),
) -> eyre::Result<()> {
    keeper
        .insert_global_amount_by_key(store, key, &amount)
        .send()
        .await?;
    assert_request_amounts(keeper, store, expected).await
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
    assert_core_error(err, CoreError::InvalidArgument);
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
