//! While the request change delay is set, the owner cannot cancel a pending
//! request that expires before it does.

use gmsol_sdk::{
    client::ops::{ConfigOps, ExchangeOps, UserOps},
    constants::MARKET_USD_UNIT,
    Client,
};
use gmsol_solana_utils::signer::SignerRef;
use gmsol_store::{constants::MAX_REQUEST_CHANGE_DELAY, CoreError};
use gmsol_utils::{action::ActionState, config::AmountKey};
use solana_sdk::pubkey::Pubkey;

use super::{
    request_change_deployment,
    setup::{CurrentOrderTimestamp, Deployment},
    wait_for_clock, TEST_ORACLE_MAX_AGE, TEST_REQUEST_CHANGE_DELAY, TEST_REQUEST_EXPIRATION,
};

const MARKET: [&str; 3] = ["fBTC", "fBTC", "USDG"];
const COLLATERAL_TOKEN: &str = "fBTC";
const LONG_TOKEN_LIQUIDITY: u64 = 1_000_019;
const SHORT_TOKEN_LIQUIDITY: u64 = 6_000_000_000_019;
const COLLATERAL_AMOUNT: u64 = 100_000;
const DEPOSIT_AMOUNT: u64 = 100_000;
const SIZE_USD: u128 = 5_000;
/// A long increase never executes at this acceptable price.
const UNMET_ACCEPTABLE_PRICE: u128 = 1;

fn assert_core_error(err: gmsol_solana_utils::Error, expected: CoreError) {
    assert_eq!(
        gmsol_sdk::Error::from(err).anchor_error_code(),
        Some(expected.into())
    );
}

async fn collateral_balance(deployment: &Deployment, owner: &Pubkey) -> eyre::Result<u64> {
    let token = deployment
        .token(COLLATERAL_TOKEN)
        .expect("must exist")
        .address;
    Ok(deployment.get_ata_amount(&token, owner).await?.unwrap_or(0))
}

async fn funded_owner(deployment: &Deployment) -> eyre::Result<(Client<SignerRef>, Pubkey)> {
    let store = &deployment.store;
    let owner = deployment.funded_client().await?;
    owner.prepare_user(store)?.send().await?;
    let market_token = *deployment
        .prepare_market(MARKET, LONG_TOKEN_LIQUIDITY, SHORT_TOKEN_LIQUIDITY, true)
        .await?;
    deployment
        .mint_or_transfer_to(COLLATERAL_TOKEN, &owner.payer(), COLLATERAL_AMOUNT)
        .await?;
    Ok((owner, market_token))
}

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
    let (owner, market_token) = funded_owner(deployment).await?;
    let balance_before = collateral_balance(deployment, &owner.payer()).await?;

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
        collateral_balance(deployment, &owner.payer()).await?,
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
    let (owner, market_token) = funded_owner(deployment).await?;
    let balance_before = collateral_balance(deployment, &owner.payer()).await?;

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
        collateral_balance(deployment, &owner.payer()).await?,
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
    let (owner, market_token) = funded_owner(deployment).await?;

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
    let (owner, market_token) = funded_owner(deployment).await?;
    let balance_before = collateral_balance(deployment, &owner.payer()).await?;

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
        collateral_balance(deployment, &owner.payer()).await?,
        balance_before
    );

    Ok(())
}

#[tokio::test]
async fn insert_amount_refuses_a_delay_above_one_hour() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("insert_amount_refuses_a_delay_above_one_hour");
    let _enter = span.enter();

    let store = &deployment.store;
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;

    let err = keeper
        .insert_global_amount_by_key(
            store,
            AmountKey::RequestChangeDelay,
            &(MAX_REQUEST_CHANGE_DELAY + 1),
        )
        .send()
        .await
        .expect_err("a delay above one hour must be refused");
    assert_core_error(err, CoreError::InvalidArgument);
    assert_eq!(
        keeper.store(store).await?.amount.request_change_delay,
        TEST_REQUEST_CHANGE_DELAY
    );

    Ok(())
}
