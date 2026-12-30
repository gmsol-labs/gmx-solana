//! An owner's update of a pending limit-type order takes effect at a time
//! fixed when it is requested, and an order keeper, or anyone later, applies it.

use gmsol_programs::{
    anchor_lang::{error::ErrorCode, event::EVENT_IX_TAG_LE, Discriminator},
    gmsol_store::{events::OrderUpdateRequested, types::UpdateOrderParams},
};
use gmsol_sdk::{
    builders::order::MIN_EXECUTION_LAMPORTS_FOR_ORDER,
    client::ops::ExchangeOps,
    constants::MARKET_USD_UNIT,
    decode::{
        decoder::{
            solana_decoder::solana_transaction_status::UiInstruction,
            solana_decoder::solana_transaction_status::UiTransactionEncoding, TransactionDecoder,
        },
        gmsol::programs::GMSOLCPIEvent,
        Decode,
    },
};
use gmsol_store::CoreError;
use gmsol_utils::{action::ActionState, config::ActionDisabledFlag};
use solana_client::rpc_config::RpcTransactionConfig;
use solana_sdk::{bs58, commitment_config::CommitmentConfig, system_instruction};

use super::{
    assert_core_error, assert_execution_error, request_change_deployment, setup::Deployment,
    transaction_fee, wait_for_clock, COLLATERAL_AMOUNT, COLLATERAL_TOKEN, EXECUTION_FEE_LAMPORTS,
    LIMIT_INCREASE_TRIGGER_PRICE_USD, PRICE_AFTER_CREATION_SECS, SIZE_USD, TEST_ORACLE_MAX_AGE,
    TEST_REQUEST_CHANGE_DELAY,
};

/// How far past a change's effective time an execution meant to land after it
/// is sent.
const LANDING_MARGIN_SECS: i64 = 1;
/// Separate creation and the update request so their slots cannot coincide.
const REQUEST_AFTER_CREATION_SECS: i64 = 1;
/// How long past an update's effective time the keeper applies it, so that the
/// bounds the update sets are later than the effective time.
const APPLY_MARGIN_SECS: i64 = 1;
/// The trigger price an update sets on a limit increase, in USD. A long limit
/// increase still executes at the current price with it.
const UPDATED_LIMIT_TRIGGER_PRICE_USD: u128 = 500_000;
/// The trigger price an update sets on a stop loss, in USD. The stop loss still
/// does not execute.
const UPDATED_STOP_LOSS_TRIGGER_PRICE_USD: u128 = 2;

fn trigger_update(trigger_price: u128) -> UpdateOrderParams {
    UpdateOrderParams {
        trigger_price: Some(trigger_price),
        ..Default::default()
    }
}

#[tokio::test]
async fn requesting_an_update_keeps_the_order_as_it_was() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("requesting_an_update_keeps_the_order_as_it_was");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    // Use a non-default fee so a hard-coded cap cannot satisfy the assertions.
    let nondefault_deposit = 450_000;
    let (builder, order) = owner
        .limit_increase(
            &deployment.store,
            &market_token,
            false,
            SIZE_USD * MARKET_USD_UNIT,
            deployment.collateral_unit_price(LIMIT_INCREASE_TRIGGER_PRICE_USD),
            true,
            COLLATERAL_AMOUNT,
        )
        .execution_fee(nondefault_deposit)
        .prepare_final_output_token_escrow(true)
        .build_with_address()
        .await?;
    builder.send().await?;
    let before = owner.order(&order).await?;
    let order_lamports = owner.rpc().get_balance(&order).await?;
    let new_trigger_price = deployment.collateral_unit_price(UPDATED_LIMIT_TRIGGER_PRICE_USD);

    wait_for_clock(
        &owner,
        before.header.updated_at + REQUEST_AFTER_CREATION_SECS,
    )
    .await?;
    let signature = deployment
        .request_update_order(
            &owner,
            &market_token,
            &order,
            trigger_update(new_trigger_price),
        )
        .await?
        .send()
        .await?;

    // Keep the raw trace to compare the deposit transfer with the Store event.
    let transaction = owner
        .rpc()
        .get_transaction_with_config(
            &signature,
            RpcTransactionConfig {
                encoding: Some(UiTransactionEncoding::Base64),
                commitment: Some(CommitmentConfig::confirmed()),
                max_supported_transaction_version: Some(0),
            },
        )
        .await?;
    let status = transaction
        .transaction
        .meta
        .as_ref()
        .expect("the request transaction must have a status");
    assert!(status.err.is_none());
    let mut decoder =
        TransactionDecoder::new(transaction.slot, signature, &transaction.transaction);
    let events = decoder
        .add_cpi_event_authority_and_program_id(
            owner.store_event_authority(),
            *owner.store_program_id(),
        )?
        .extract_cpi_events()?;
    let [event] = events.events.as_slice() else {
        panic!("the request must emit exactly one Store event");
    };
    let GMSOLCPIEvent::OrderUpdateRequested(requested) = GMSOLCPIEvent::decode(event)? else {
        panic!("the request must emit OrderUpdateRequested");
    };
    assert_eq!(requested.order, order);
    assert_eq!(requested.id, before.header.id);
    assert_eq!(requested.market_token, market_token);
    assert_eq!(requested.params.trigger_price, Some(new_trigger_price));
    assert_eq!(
        requested.effective_at,
        requested
            .requested_at
            .saturating_add_unsigned(TEST_REQUEST_CHANGE_DELAY)
    );
    let update_address =
        deployment.order_update_address(&order, &before.header.market, before.header.id);
    assert_eq!(requested.order_update, update_address);

    let deposit_transfer =
        system_instruction::transfer(&owner.payer(), &update_address, nondefault_deposit);
    let signed_transaction = transaction
        .transaction
        .transaction
        .decode()
        .expect("the request transaction must decode");
    // This request does not use address lookup tables.
    let keys = signed_transaction.message.static_account_keys();
    let mut trace = Option::<&Vec<_>>::from(status.inner_instructions.as_ref())
        .expect("the request must have inner instructions")
        .iter()
        .flat_map(|group| &group.instructions)
        .filter_map(|instruction| match instruction {
            UiInstruction::Compiled(instruction) => Some(instruction),
            UiInstruction::Parsed(_) => None,
        });
    let deposit_data = bs58::encode(&deposit_transfer.data).into_string();
    let mut event_discriminator = EVENT_IX_TAG_LE.to_vec();
    event_discriminator.extend_from_slice(OrderUpdateRequested::DISCRIMINATOR);
    let deposit_index = trace
        .clone()
        .position(|instruction| {
            keys[usize::from(instruction.program_id_index)] == deposit_transfer.program_id
                && instruction.data == deposit_data
                && instruction
                    .accounts
                    .iter()
                    .map(|index| keys[usize::from(*index)])
                    .eq(deposit_transfer
                        .accounts
                        .iter()
                        .map(|account| account.pubkey))
        })
        .expect("the owner must deposit the execution cap in the update account");
    let event_index = trace
        .position(|instruction| {
            keys[usize::from(instruction.program_id_index)] == *owner.store_program_id()
                && bs58::decode(&instruction.data)
                    .into_vec()
                    .expect("the inner instruction must be base58")
                    .starts_with(&event_discriminator)
        })
        .expect("the request must emit a Store event");
    assert!(
        deposit_index < event_index,
        "the deposit must precede the event"
    );

    let update = deployment
        .order_update(&owner, &update_address)
        .await?
        .expect("the update must be recorded");
    assert_eq!(update.order, order);
    assert_eq!(update.market, before.header.market);
    assert_eq!(update.order_id, before.header.id);
    assert_eq!(update.next_id, requested.next_id);
    assert_eq!(update.effective_at, requested.effective_at);
    assert!(transaction.slot > before.header.updated_at_slot);
    assert_eq!(requested.requested_at_slot, transaction.slot);
    assert_eq!(requested.requested_at_slot, update.requested_at_slot);
    assert_eq!(
        requested.max_execution_lamports,
        update.max_execution_lamports
    );
    assert_eq!(requested.max_execution_lamports, nondefault_deposit);
    assert_eq!(
        requested.max_execution_lamports,
        before.header.max_execution_lamports
    );
    let rpc = owner.rpc();
    let update_account = rpc.get_account(&update_address).await?;
    let update_rent = rpc
        .get_minimum_balance_for_rent_exemption(update_account.data.len())
        .await?;
    assert_eq!(
        update_account.lamports,
        update_rent + requested.max_execution_lamports
    );
    assert_eq!(rpc.get_balance(&order).await?, order_lamports);

    let after = owner.order(&order).await?;
    assert_eq!(after.header.id, before.header.id);
    assert_eq!(after.header.updated_at, before.header.updated_at);
    assert_eq!(after.header.updated_at_slot, before.header.updated_at_slot);
    assert_eq!(after.params.trigger_price, before.params.trigger_price);
    assert_eq!(after.header.pending_effective_at, requested.effective_at);

    Ok(())
}

#[tokio::test]
async fn an_unapplied_update_blocks_prices_from_its_effective_time() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("an_unapplied_update_blocks_prices_from_its_effective_time");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let new_trigger_price = deployment.collateral_unit_price(UPDATED_LIMIT_TRIGGER_PRICE_USD);

    // Prices from the effective time on need the update applied first, and the
    // refusal does not cancel the order.
    let blocked = deployment
        .create_limit_increase(&owner, &market_token, true)
        .await?;
    deployment
        .request_update_order(
            &owner,
            &market_token,
            &blocked,
            trigger_update(new_trigger_price),
        )
        .await?
        .send()
        .await?;
    let effective_at = owner.order(&blocked).await?.header.pending_effective_at;
    wait_for_clock(&owner, effective_at).await?;
    let err = deployment
        .execute_order(&blocked, true, Some(effective_at), None, false)
        .await
        .expect_err("prices from the effective time on must wait for the update");
    assert_execution_error(err, CoreError::OrderUpdateNotApplied);
    assert!(matches!(
        owner.order(&blocked).await?.header.action_state()?,
        ActionState::Pending
    ));

    // Prices from before the effective time still execute the order as it was.
    let (other_owner, _) = deployment.funded_owner().await?;
    let executed = deployment
        .create_limit_increase(&other_owner, &market_token, true)
        .await?;
    let created = other_owner.order(&executed).await?;
    wait_for_clock(
        &other_owner,
        created.header.updated_at + PRICE_AFTER_CREATION_SECS,
    )
    .await?;
    deployment
        .request_update_order(
            &other_owner,
            &market_token,
            &executed,
            trigger_update(new_trigger_price),
        )
        .await?
        .send()
        .await?;
    let effective_at = other_owner
        .order(&executed)
        .await?
        .header
        .pending_effective_at;
    deployment
        .execute_order(
            &executed,
            false,
            None,
            Some(effective_at + LANDING_MARGIN_SECS),
            false,
        )
        .await?;
    let completed = other_owner.order(&executed).await?;
    assert!(matches!(
        completed.header.action_state()?,
        ActionState::Completed
    ));
    assert_eq!(completed.params.trigger_price, created.params.trigger_price);

    Ok(())
}

#[tokio::test]
async fn keeper_applies_from_the_effective_time_and_others_after_the_completion_delay(
) -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!(
        "keeper_applies_from_the_effective_time_and_others_after_the_completion_delay"
    );
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let anyone = deployment.funded_client().await?;
    let (owner, market_token) = deployment.funded_owner().await?;
    let new_trigger_price = deployment.collateral_unit_price(UPDATED_LIMIT_TRIGGER_PRICE_USD);

    let order = deployment
        .create_limit_increase(&owner, &market_token, false)
        .await?;
    let order_header = owner.order(&order).await?.header;
    deployment
        .request_update_order(
            &owner,
            &market_token,
            &order,
            trigger_update(new_trigger_price),
        )
        .await?
        .send()
        .await?;
    let requested = deployment.last_update_requested(&owner, &order).await?;

    let err = deployment
        .apply_order_update(&keeper, &order, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await
        .expect_err("the update must not apply before it takes effect");
    assert_core_error(err, CoreError::RequestChangePending);
    let err = deployment
        .apply_order_update(&anyone, &order, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await
        .expect_err("anyone but a keeper must wait past the completion delay");
    assert_core_error(err, CoreError::PermissionDenied);

    wait_for_clock(&keeper, requested.effective_at + APPLY_MARGIN_SECS).await?;
    deployment
        .apply_order_update(&keeper, &order, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await?;
    let applied = owner.order(&order).await?;
    assert_eq!(applied.params.trigger_price, new_trigger_price);
    assert_eq!(applied.header.id, requested.next_id);
    assert!(applied.header.updated_at >= requested.effective_at + APPLY_MARGIN_SECS);
    assert_eq!(applied.header.pending_change, 0);
    assert!(deployment
        .order_update(
            &owner,
            &deployment.order_update_address(&order, &order_header.market, order_header.id),
        )
        .await?
        .is_none());

    let (other_owner, _) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&other_owner, &market_token, false)
        .await?;
    deployment
        .request_update_order(
            &other_owner,
            &market_token,
            &order,
            trigger_update(new_trigger_price),
        )
        .await?
        .send()
        .await?;
    let requested = deployment
        .last_update_requested(&other_owner, &order)
        .await?;
    wait_for_clock(&other_owner, requested.effective_at).await?;
    let err = deployment
        .apply_order_update(&other_owner, &order, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await
        .expect_err("the owner must wait past the completion delay");
    assert_core_error(err, CoreError::PermissionDenied);

    wait_for_clock(
        &other_owner,
        requested
            .effective_at
            .saturating_add_unsigned(TEST_ORACLE_MAX_AGE),
    )
    .await?;
    deployment
        .apply_order_update(&other_owner, &order, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await?;
    assert_eq!(
        other_owner.order(&order).await?.params.trigger_price,
        new_trigger_price
    );

    Ok(())
}

#[tokio::test]
async fn an_applied_update_executes_with_prices_from_after_it() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("an_applied_update_executes_with_prices_from_after_it");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let (owner, market_token) = deployment.funded_owner().await?;
    let new_trigger_price = deployment.collateral_unit_price(UPDATED_LIMIT_TRIGGER_PRICE_USD);

    let order = deployment
        .create_limit_increase(&owner, &market_token, true)
        .await?;
    deployment
        .request_update_order(
            &owner,
            &market_token,
            &order,
            trigger_update(new_trigger_price),
        )
        .await?
        .send()
        .await?;
    let effective_at = owner.order(&order).await?.header.pending_effective_at;
    wait_for_clock(&keeper, effective_at).await?;
    deployment
        .apply_order_update(&keeper, &order, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await?;
    let applied_at = owner.order(&order).await?.header.updated_at;

    deployment
        .execute_order(&order, false, Some(applied_at), None, false)
        .await?;
    let executed = owner.order(&order).await?;
    assert!(matches!(
        executed.header.action_state()?,
        ActionState::Completed
    ));
    assert_eq!(executed.params.trigger_price, new_trigger_price);

    Ok(())
}

#[tokio::test]
async fn market_orders_cannot_request_an_update() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("market_orders_cannot_request_an_update");
    let _enter = span.enter();

    let (owner, market_token) = deployment.funded_owner().await?;
    let (rpc, order) = owner
        .market_increase(
            &deployment.store,
            &market_token,
            true,
            COLLATERAL_AMOUNT,
            true,
            SIZE_USD * MARKET_USD_UNIT,
        )
        .build_with_address()
        .await?;
    rpc.send().await?;

    let err = deployment
        .request_update_order(
            &owner,
            &market_token,
            &order,
            trigger_update(deployment.collateral_unit_price(UPDATED_LIMIT_TRIGGER_PRICE_USD)),
        )
        .await?
        .send()
        .await
        .expect_err("a market order must not take an update request");
    assert_core_error(err, CoreError::OrderKindNotAllowed);

    Ok(())
}

#[tokio::test]
async fn disabled_update_flag_blocks_the_request_not_the_apply() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("disabled_update_flag_blocks_the_request_not_the_apply");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let new_trigger_price = deployment.collateral_unit_price(UPDATED_STOP_LOSS_TRIGGER_PRICE_USD);

    let (owner, market_token) = deployment.funded_owner().await?;
    let requested = deployment.create_stop_loss(&owner, &market_token).await?;
    {
        let _flags = deployment.lock_stop_loss_decrease_flags().await;
        deployment
            .request_update_order(
                &owner,
                &market_token,
                &requested,
                trigger_update(new_trigger_price),
            )
            .await?
            .send()
            .await?;
    }
    let effective_at = owner.order(&requested).await?.header.pending_effective_at;

    let (other_owner, _) = deployment.funded_owner().await?;
    let refused = deployment
        .create_stop_loss(&other_owner, &market_token)
        .await?;

    deployment
        .with_stop_loss_decrease_flag_disabled(ActionDisabledFlag::Update, async {
            let err = deployment
                .request_update_order(
                    &other_owner,
                    &market_token,
                    &refused,
                    trigger_update(new_trigger_price),
                )
                .await?
                .send()
                .await
                .expect_err("a disabled Update flag must block the request");
            assert_core_error(err, CoreError::FeatureDisabled);

            wait_for_clock(&keeper, effective_at).await?;
            deployment
                .apply_order_update(&keeper, &requested, EXECUTION_FEE_LAMPORTS)
                .await?
                .send()
                .await?;
            Ok(())
        })
        .await?;
    assert_eq!(
        owner.order(&requested).await?.params.trigger_price,
        new_trigger_price
    );

    Ok(())
}

/// Request a trigger price update of a new short limit increase, which does
/// not execute, and return the order, its `OrderUpdate` and the request event.
async fn requested_update(
    deployment: &Deployment,
) -> eyre::Result<(
    gmsol_sdk::Client<gmsol_solana_utils::signer::SignerRef>,
    solana_sdk::pubkey::Pubkey,
    solana_sdk::pubkey::Pubkey,
    gmsol_programs::gmsol_store::events::OrderUpdateRequested,
)> {
    let (owner, market_token) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase(&owner, &market_token, false)
        .await?;
    let order_header = owner.order(&order).await?.header;
    deployment
        .request_update_order(
            &owner,
            &market_token,
            &order,
            trigger_update(deployment.collateral_unit_price(UPDATED_LIMIT_TRIGGER_PRICE_USD)),
        )
        .await?
        .send()
        .await?;
    let requested = deployment.last_update_requested(&owner, &order).await?;
    let update = deployment.order_update_address(&order, &order_header.market, order_header.id);
    Ok((owner, order, update, requested))
}

/// Apply a new update as a fresh order keeper claiming `claim`, and check that
/// the keeper is paid the claim capped at the deposit and the owner gets the
/// rest of the update account.
async fn check_keeper_apply_payment(deployment: &Deployment, claim: u64) -> eyre::Result<()> {
    let keeper = deployment.funded_order_keeper().await?;
    let (owner, order, update, requested) = requested_update(deployment).await?;
    let deposit = deployment
        .order_update(&owner, &update)
        .await?
        .expect("the update must be recorded")
        .max_execution_lamports;
    assert_eq!(
        deposit,
        owner.order(&order).await?.header.max_execution_lamports
    );
    assert_eq!(deposit, MIN_EXECUTION_LAMPORTS_FOR_ORDER);
    assert_eq!(requested.max_execution_lamports, deposit);
    let rpc = keeper.rpc();
    let update_lamports = rpc.get_balance(&update).await?;
    let owner_lamports = rpc.get_balance(&owner.payer()).await?;
    let keeper_lamports = rpc.get_balance(&keeper.payer()).await?;

    wait_for_clock(&keeper, requested.effective_at + APPLY_MARGIN_SECS).await?;
    let signature = deployment
        .apply_order_update(&keeper, &order, claim)
        .await?
        .send()
        .await?;

    let paid = claim.min(deposit);
    assert_eq!(rpc.get_balance(&update).await?, 0);
    assert_eq!(
        rpc.get_balance(&owner.payer()).await?,
        owner_lamports + update_lamports - paid
    );
    assert_eq!(
        rpc.get_balance(&keeper.payer()).await?,
        keeper_lamports + paid - transaction_fee(&keeper, &signature).await?
    );
    Ok(())
}

#[tokio::test]
async fn keeper_is_paid_its_claim_out_of_the_deposit() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("keeper_is_paid_its_claim_out_of_the_deposit");
    let _enter = span.enter();

    check_keeper_apply_payment(deployment, MIN_EXECUTION_LAMPORTS_FOR_ORDER - 1).await
}

#[tokio::test]
async fn keeper_claim_above_the_deposit_is_capped() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("keeper_claim_above_the_deposit_is_capped");
    let _enter = span.enter();

    check_keeper_apply_payment(deployment, MIN_EXECUTION_LAMPORTS_FOR_ORDER + 1).await
}

#[tokio::test]
async fn zero_keeper_claim_leaves_the_full_deposit_for_the_owner() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    check_keeper_apply_payment(deployment, 0).await
}

#[tokio::test]
async fn keeper_claim_at_the_cap_is_paid_in_full() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    check_keeper_apply_payment(deployment, MIN_EXECUTION_LAMPORTS_FOR_ORDER).await
}

#[tokio::test]
async fn others_apply_unpaid() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("others_apply_unpaid");
    let _enter = span.enter();

    let anyone = deployment.funded_client().await?;
    let (owner, order, update, requested) = requested_update(deployment).await?;
    let deposit = deployment
        .order_update(&owner, &update)
        .await?
        .expect("the update must be recorded")
        .max_execution_lamports;
    assert!(deposit > 0);
    assert_eq!(requested.max_execution_lamports, deposit);
    let update_lamports = anyone.rpc().get_balance(&update).await?;
    let owner_lamports = anyone.rpc().get_balance(&owner.payer()).await?;
    let caller_lamports = anyone.rpc().get_balance(&anyone.payer()).await?;

    wait_for_clock(
        &anyone,
        requested
            .effective_at
            .saturating_add_unsigned(TEST_ORACLE_MAX_AGE)
            .saturating_add(APPLY_MARGIN_SECS),
    )
    .await?;
    let signature = deployment
        .apply_order_update(&anyone, &order, EXECUTION_FEE_LAMPORTS)
        .await?
        .send()
        .await?;

    assert_eq!(
        anyone.rpc().get_balance(&owner.payer()).await?,
        owner_lamports + update_lamports
    );
    assert_eq!(anyone.rpc().get_balance(&update).await?, 0);
    assert_eq!(
        anyone.rpc().get_balance(&anyone.payer()).await?,
        caller_lamports - transaction_fee(&anyone, &signature).await?
    );

    Ok(())
}

#[tokio::test]
async fn close_order_update_waits_for_a_pending_update() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("close_order_update_waits_for_a_pending_update");
    let _enter = span.enter();

    let anyone = deployment.funded_client().await?;
    let (owner, order, update, _) = requested_update(deployment).await?;

    let err = deployment
        .close_order_update(&anyone, &owner.payer(), &order, &update)
        .send()
        .await
        .expect_err("the order still waits for the update");
    assert_core_error(err, CoreError::RequestChangePending);
    assert!(deployment.order_update(&owner, &update).await?.is_some());

    Ok(())
}

/// Request an update of a new long limit increase, at the address of `nonce`
/// if one is given, and execute the order with prices from before the update
/// takes effect, which leaves the update over. Returns the owner, the market
/// token, the executed order and its `OrderUpdate`.
async fn leftover_update(
    deployment: &Deployment,
    nonce: Option<[u8; 32]>,
) -> eyre::Result<(
    gmsol_sdk::Client<gmsol_solana_utils::signer::SignerRef>,
    solana_sdk::pubkey::Pubkey,
    solana_sdk::pubkey::Pubkey,
    solana_sdk::pubkey::Pubkey,
)> {
    let (owner, market_token) = deployment.funded_owner().await?;
    let order = deployment
        .create_limit_increase_at(&owner, &market_token, true, nonce)
        .await?;
    let created = owner.order(&order).await?.header;
    wait_for_clock(&owner, created.updated_at + PRICE_AFTER_CREATION_SECS).await?;
    deployment
        .request_update_order(
            &owner,
            &market_token,
            &order,
            trigger_update(deployment.collateral_unit_price(UPDATED_LIMIT_TRIGGER_PRICE_USD)),
        )
        .await?
        .send()
        .await?;
    let effective_at = owner.order(&order).await?.header.pending_effective_at;
    deployment
        .execute_order(
            &order,
            false,
            None,
            Some(effective_at + LANDING_MARGIN_SECS),
            false,
        )
        .await?;
    let executed = owner.order(&order).await?;
    assert!(matches!(
        executed.header.action_state()?,
        ActionState::Completed
    ));
    Ok((
        owner,
        market_token,
        order,
        deployment.order_update_address(&order, &created.market, created.id),
    ))
}

#[tokio::test]
async fn leftover_update_after_execution_is_closable_by_anyone() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("leftover_update_after_execution_is_closable_by_anyone");
    let _enter = span.enter();

    let anyone = deployment.funded_client().await?;
    let (owner, _, order, update) = leftover_update(deployment, None).await?;
    let update_lamports = anyone.rpc().get_balance(&update).await?;
    let owner_lamports = anyone.rpc().get_balance(&owner.payer()).await?;

    deployment
        .close_order_update(&anyone, &owner.payer(), &order, &update)
        .send()
        .await?;
    assert!(deployment.order_update(&owner, &update).await?.is_none());
    let closed = deployment.last_update_closed(&anyone, &order).await?;
    assert_eq!(closed.order, order);
    assert_eq!(closed.owner, owner.payer());
    assert_eq!(closed.order_update, update);
    assert_eq!(
        anyone.rpc().get_balance(&owner.payer()).await?,
        owner_lamports + update_lamports
    );

    Ok(())
}

#[tokio::test]
async fn leftover_update_after_the_order_is_closed_is_closable() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("leftover_update_after_the_order_is_closed_is_closable");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let (owner, _, order, update) = leftover_update(deployment, None).await?;
    keeper.close_order(&order)?.build().await?.send().await?;
    assert!(keeper
        .order_with_config(&order, Default::default())
        .await?
        .into_value()
        .is_none());

    deployment
        .close_order_update(&keeper, &owner.payer(), &order, &update)
        .send()
        .await?;
    assert!(deployment.order_update(&owner, &update).await?.is_none());
    assert_eq!(
        deployment
            .last_update_closed(&keeper, &order)
            .await?
            .order_update,
        update
    );

    Ok(())
}

/// The nonce an order is created at again in a test, after its first order is
/// closed.
const REUSED_NONCE: [u8; 32] = [1; 32];

#[tokio::test]
async fn close_order_update_refuses_another_owner_or_order() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("close_order_update_refuses_another_owner_or_order");
    let _enter = span.enter();

    let anyone = deployment.funded_client().await?;
    let (owner, market_token, order, update) = leftover_update(deployment, None).await?;

    let err = deployment
        .close_order_update(&anyone, &anyone.payer(), &order, &update)
        .send()
        .await
        .expect_err("the update must be closed to the recorded owner");
    assert_eq!(
        gmsol_sdk::Error::from(err).anchor_error_code(),
        Some(ErrorCode::ConstraintHasOne.into())
    );

    let (other_owner, _) = deployment.funded_owner().await?;
    let other_order = deployment
        .create_limit_increase(&other_owner, &market_token, false)
        .await?;
    let err = deployment
        .close_order_update(&anyone, &owner.payer(), &other_order, &update)
        .send()
        .await
        .expect_err("the update must be closed with the order it was requested for");
    assert_eq!(
        gmsol_sdk::Error::from(err).anchor_error_code(),
        Some(ErrorCode::ConstraintSeeds.into())
    );
    assert!(deployment.order_update(&owner, &update).await?.is_some());

    deployment
        .close_order_update(&anyone, &owner.payer(), &order, &update)
        .send()
        .await?;
    assert!(deployment.order_update(&owner, &update).await?.is_none());

    Ok(())
}

#[tokio::test]
async fn leftover_update_is_closable_once_its_order_address_is_reused() -> eyre::Result<()> {
    let (deployment, _guard) = request_change_deployment().await?;
    let span = tracing::info_span!("leftover_update_is_closable_once_its_order_address_is_reused");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let (owner, market_token, order, update) =
        leftover_update(deployment, Some(REUSED_NONCE)).await?;
    keeper.close_order(&order)?.build().await?.send().await?;

    // The order created again at the address has another id, and waits for an
    // update of its own. The executed order used up the owner's collateral.
    deployment
        .mint_or_transfer_to(COLLATERAL_TOKEN, &owner.payer(), COLLATERAL_AMOUNT)
        .await?;
    let reused = deployment
        .create_limit_increase_at(&owner, &market_token, false, Some(REUSED_NONCE))
        .await?;
    assert_eq!(reused, order);
    deployment
        .request_update_order(
            &owner,
            &market_token,
            &reused,
            trigger_update(deployment.collateral_unit_price(UPDATED_LIMIT_TRIGGER_PRICE_USD)),
        )
        .await?
        .send()
        .await?;
    let header = owner.order(&reused).await?.header;
    let own_update = deployment.order_update_address(&reused, &header.market, header.id);
    assert_ne!(own_update, update);

    deployment
        .close_order_update(&keeper, &owner.payer(), &order, &update)
        .send()
        .await?;
    assert!(deployment.order_update(&owner, &update).await?.is_none());
    assert!(deployment
        .order_update(&owner, &own_update)
        .await?
        .is_some());

    Ok(())
}
