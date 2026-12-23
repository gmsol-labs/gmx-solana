use std::time::Duration;

use anchor_spl::{
    associated_token::{
        get_associated_token_address,
        spl_associated_token_account::instruction::create_associated_token_account_idempotent,
    },
    token::{spl_token, TokenAccount},
};
use eyre::OptionExt;
use gmsol_programs::{
    anchor_lang::{error::ErrorCode, AnchorDeserialize, Discriminator},
    gmsol_store::{
        client::{accounts, args},
        events::{BuilderFeeCharged, BuilderFeeSettled, TradeEvent},
        types::{DecreasePositionSwapType, UpdateOrderParams},
    },
};
use gmsol_sdk::{
    builders::order::SetBuilderFeeHint,
    client::{
        feeds_parser::FeedAddressMap,
        ops::{
            exchange::order::ExecuteOrderBuilder, BuilderFeeOps, ConfigOps, ExchangeOps, MarketOps,
            TokenAccountOps, UserOps,
        },
        pull_oracle::{FeedIds, PullOraclePriceConsumer},
    },
    constants::MARKET_USD_UNIT,
    decode::gmsol::programs::GMSOLCPIEvent,
    pda::find_user_token_controller_address,
    Client,
};
use gmsol_solana_utils::{
    address_lookup_table::AddressLookupTables,
    bundle_builder::{BundleBuilder, BundleOptions},
    compute_budget::ComputeBudget,
    instruction_group::{AtomicGroup, AtomicGroupOptions, ParallelGroup, ParallelGroupOptions},
    make_bundle_builder::MakeBundleBuilder,
    signer::SignerRef,
    transaction_builder::TransactionBuilder,
};
use gmsol_store::CoreError;
use gmsol_utils::{
    action::ActionState, config::FactorKey, market::MarketConfigKey, oracle::PriceProviderKind,
};
use solana_sdk::{
    commitment_config::CommitmentConfig, instruction::Instruction, program_option::COption,
    pubkey::Pubkey,
};
use tracing::Instrument;

use crate::anchor_test::setup::{current_deployment, CurrentOrderTimestamp, Deployment};

/// The account indexes of a `use_claimable_account` instruction, in the field order of
/// [`accounts::UseClaimableAccount`].
const USE_CLAIMABLE_ACCOUNT_MINT_INDEX: usize = 2;
const USE_CLAIMABLE_ACCOUNT_OWNER_INDEX: usize = 3;
const USE_CLAIMABLE_ACCOUNT_ADDRESS_INDEX: usize = 4;

/// A claimable account prepared by a `use_claimable_account` instruction.
#[derive(Debug, Clone, Copy)]
struct PreparedClaimableAccount {
    mint: Pubkey,
    owner: Pubkey,
    address: Pubkey,
    timestamp: i64,
}

impl PreparedClaimableAccount {
    /// Parse `ix` if it is a `use_claimable_account` instruction of `store_program`.
    fn parse(store_program: &Pubkey, ix: &Instruction) -> eyre::Result<Option<Self>> {
        let discriminator = args::UseClaimableAccount::DISCRIMINATOR;
        if ix.program_id != *store_program || !ix.data.starts_with(discriminator) {
            return Ok(None);
        }
        let args = args::UseClaimableAccount::deserialize(&mut &ix.data[discriminator.len()..])?;
        Ok(Some(Self {
            mint: ix.accounts[USE_CLAIMABLE_ACCOUNT_MINT_INDEX].pubkey,
            owner: ix.accounts[USE_CLAIMABLE_ACCOUNT_OWNER_INDEX].pubkey,
            address: ix.accounts[USE_CLAIMABLE_ACCOUNT_ADDRESS_INDEX].pubkey,
            timestamp: args.timestamp,
        }))
    }
}

/// The claimable accounts of `owner` among `prepared`.
fn accounts_of(
    prepared: &[PreparedClaimableAccount],
    owner: &Pubkey,
) -> Vec<PreparedClaimableAccount> {
    prepared
        .iter()
        .filter(|account| account.owner == *owner)
        .copied()
        .collect()
}

/// What to send between the preparation of the claimable accounts and the execution.
#[derive(Default)]
struct Between<'a> {
    /// Transactions sent after the preparation.
    transactions: Vec<TransactionBuilder<'a, SignerRef>>,
    /// Instructions put before the execution in its transaction, with the extra signer they need,
    /// so that a failed execution rolls them back too. The signer must pay for one of the
    /// `transactions`, which registers it with the bundle.
    in_execution: Option<(Pubkey, Vec<Instruction>)>,
}

/// Sends the preparation of the claimable accounts for `owner` in a transaction of its own, then
/// what `between` returns for the prepared accounts, then the execution. The other preparations,
/// the claimable account for the holding address that concurrent executions also prepare and
/// close, stay in the execution transaction. The closing of the claimable accounts is kept in
/// `cleanup`, so their state can be read after the execution.
struct PreparedBeforeExecution<'a, T, F> {
    keeper: &'a Client<SignerRef>,
    owner: Pubkey,
    execute: T,
    between: F,
    prepared: Vec<PreparedClaimableAccount>,
    cleanup: Option<TransactionBuilder<'a, SignerRef>>,
}

impl<'a, T, F> PreparedBeforeExecution<'a, T, F>
where
    F: FnMut(&[PreparedClaimableAccount]) -> eyre::Result<Between<'a>>,
{
    fn new(keeper: &'a Client<SignerRef>, owner: Pubkey, execute: T, between: F) -> Self {
        Self {
            keeper,
            owner,
            execute,
            between,
            prepared: Vec::new(),
            cleanup: None,
        }
    }

    /// The claimable accounts prepared for `owner`.
    fn prepared_for(&self, owner: &Pubkey) -> Vec<PreparedClaimableAccount> {
        accounts_of(&self.prepared, owner)
    }

    fn transaction(
        &self,
        instructions: Vec<Instruction>,
        compute_budget: &ComputeBudget,
        luts: &AddressLookupTables,
    ) -> TransactionBuilder<'a, SignerRef> {
        self.keeper
            .store_transaction()
            .pre_instructions(instructions, true)
            .compute_budget(*compute_budget)
            .lookup_tables(luts.clone())
    }
}

impl<T: PullOraclePriceConsumer, F> PullOraclePriceConsumer for PreparedBeforeExecution<'_, T, F> {
    async fn feed_ids(&mut self) -> gmsol_sdk::Result<FeedIds> {
        self.execute.feed_ids().await
    }

    fn process_feeds(
        &mut self,
        provider: PriceProviderKind,
        map: FeedAddressMap,
    ) -> gmsol_sdk::Result<()> {
        self.execute.process_feeds(provider, map)
    }
}

impl<'a, T, F> MakeBundleBuilder<'a, SignerRef> for PreparedBeforeExecution<'a, T, F>
where
    T: MakeBundleBuilder<'a, SignerRef>,
    F: FnMut(&[PreparedClaimableAccount]) -> eyre::Result<Between<'a>>,
{
    async fn build_with_options(
        &mut self,
        options: BundleOptions,
    ) -> gmsol_solana_utils::Result<BundleBuilder<'a, SignerRef>> {
        use gmsol_solana_utils::Error;

        let bundle = self.execute.build_with_options(options.clone()).await?;
        let luts = bundle.luts().clone();
        let groups = bundle
            .into_parallel_groups()
            .into_iter()
            .map(|group| match &group[..] {
                [atomic] => Ok(atomic.clone()),
                _ => Err(Error::custom("expected one transaction per group")),
            })
            .collect::<gmsol_solana_utils::Result<Vec<_>>>()?;
        let Ok([prepare, execute, cleanup]) = <[_; 3]>::try_from(groups) else {
            return Err(Error::custom(
                "expected the preparation, execution and cleanup groups",
            ));
        };

        let store_program = self.keeper.store_program_id();
        let parse = |ix: &Instruction| {
            PreparedClaimableAccount::parse(store_program, ix).map_err(Error::custom)
        };
        // Preparing the accounts again in the execution would restore their delegates.
        for ix in execute.iter() {
            if parse(ix)?.is_some() {
                return Err(Error::custom("the execution prepares claimable accounts"));
            }
        }
        let mut early = Vec::new();
        let mut shared = Vec::new();
        self.prepared.clear();
        for ix in prepare.iter() {
            match parse(ix)? {
                Some(account) => {
                    self.prepared.push(account);
                    if account.owner == self.owner {
                        early.push(ix.clone());
                    } else {
                        shared.push(ix.clone());
                    }
                }
                None => early.push(ix.clone()),
            }
        }
        let Between {
            transactions,
            in_execution,
        } = (self.between)(&self.prepared).map_err(Error::custom)?;

        let mut bundle = self.keeper.bundle_with_options(options);
        let early = self.transaction(early, prepare.compute_budget(), &luts);
        for txn in std::iter::once(early).chain(transactions) {
            bundle
                .try_push_with_opts(txn, true)
                .map_err(|(_, err)| err)?;
        }
        let (signer, in_execution) = in_execution.unzip();
        let mut group = AtomicGroup::with_instructions_and_options(
            execute.payer(),
            shared
                .into_iter()
                .chain(in_execution.into_iter().flatten())
                .chain(execute.iter().cloned()),
            AtomicGroupOptions {
                is_mergeable: false,
            },
        );
        if let Some(signer) = signer {
            group.add_signer(&signer);
        }
        *group.compute_budget_mut() = execute
            .compute_budget()
            .with_limit(execute.compute_budget().limit() + prepare.compute_budget().limit());
        bundle.push_parallel_group(ParallelGroup::with_options(
            [group],
            ParallelGroupOptions {
                is_mergeable: false,
            },
        ));
        self.cleanup = Some(self.transaction(cleanup.to_vec(), cleanup.compute_budget(), &luts));
        Ok(bundle)
    }
}

/// The owner's instructions that clear the delegate of each of its claimable `accounts` with a
/// zero-amount transfer. The token program removes a delegate whose allowance is used up.
fn clear_delegate_instructions(
    payer: Pubkey,
    accounts: &[PreparedClaimableAccount],
) -> eyre::Result<Vec<Instruction>> {
    let mut instructions = Vec::new();
    for account in accounts {
        eyre::ensure!(
            account.owner == payer,
            "not a claimable account of the owner"
        );
        instructions.push(create_associated_token_account_idempotent(
            &payer,
            &payer,
            &account.mint,
            &spl_token::ID,
        ));
        instructions.push(spl_token::instruction::transfer(
            &spl_token::ID,
            &account.address,
            &get_associated_token_address(&payer, &account.mint),
            &payer,
            &[],
            0,
        )?);
    }
    Ok(instructions)
}

/// The owner's transaction made of [`clear_delegate_instructions`].
fn clear_delegates<'a>(
    owner: &'a Client<SignerRef>,
    accounts: &[PreparedClaimableAccount],
) -> eyre::Result<TransactionBuilder<'a, SignerRef>> {
    let instructions = clear_delegate_instructions(owner.payer(), accounts)?;
    Ok(owner
        .store_transaction()
        .pre_instructions(instructions, true))
}

async fn token_account(client: &Client<SignerRef>, address: &Pubkey) -> eyre::Result<TokenAccount> {
    client
        .account_with_config::<TokenAccount>(address, Default::default())
        .await?
        .into_value()
        .ok_or_eyre("token account not found")
}

/// Assert that the claimable account at `address` is delegated to `owner` with `allowance`.
async fn assert_delegated(
    client: &Client<SignerRef>,
    address: &Pubkey,
    owner: &Pubkey,
    allowance: u64,
) -> eyre::Result<()> {
    let account = token_account(client, address).await?;
    assert_eq!(account.delegate, COption::Some(*owner));
    assert_eq!(account.delegated_amount, allowance);
    Ok(())
}

/// Supplies the order fields before it exists on-chain, for a creation-slot checkpoint.
fn builder_fee_hint(market: Pubkey, final_output_token: Pubkey) -> SetBuilderFeeHint {
    SetBuilderFeeHint::builder()
        .market(market)
        .final_output_token(final_output_token)
        .build()
}

/// Read the [`BuilderFeeCharged`] event emitted by the most recent transaction touching `order`.
///
/// Errors when the order's last transaction emitted none, which is what a case asserting that a fee
/// was charged wants: the absence of the event is exactly the failure being guarded against.
async fn last_builder_fee_charged(
    client: &Client<SignerRef>,
    order: &Pubkey,
) -> eyre::Result<BuilderFeeCharged> {
    let slot = client.get_slot(None).await?;
    let events = client
        .last_order_events(order, slot, CommitmentConfig::confirmed())
        .await?;

    events
        .into_iter()
        .find_map(|event| match event {
            GMSOLCPIEvent::BuilderFeeCharged(event) => Some(event),
            _ => None,
        })
        .ok_or_eyre("no `BuilderFeeCharged` event was emitted")
}

/// Read the trade event for `order` from its most recent transaction.
async fn last_trade_event(client: &Client<SignerRef>, order: &Pubkey) -> eyre::Result<TradeEvent> {
    let slot = client.get_slot(None).await?;
    let events = client
        .last_order_events(order, slot, CommitmentConfig::confirmed())
        .await?;

    events
        .into_iter()
        .find_map(|event| match event {
            GMSOLCPIEvent::TradeEvent(event) if event.order == *order => Some(event),
            _ => None,
        })
        .ok_or_eyre("no `TradeEvent` was emitted for the order")
}

/// Counts the [`BuilderFeeCharged`] events on the most recent transaction touching `order`,
/// alongside the total number of events read.
///
/// The total is the positive control, and the reason this is not just [`last_builder_fee_charged`]
/// with the result inverted: that helper's `Err` covers both "the event is absent" and "the read
/// failed", so asserting on it would let a broken reader pass as a passing test. `(0, 0)` means
/// nothing was read and proves nothing; `(0, n)` for `n > 0` is a real absence.
async fn builder_fee_charged_count(
    client: &Client<SignerRef>,
    order: &Pubkey,
) -> eyre::Result<(usize, usize)> {
    let slot = client.get_slot(None).await?;
    let events = client
        .last_order_events(order, slot, CommitmentConfig::confirmed())
        .await?;

    let total = events.len();
    let charged = events
        .iter()
        .filter(|event| matches!(event, GMSOLCPIEvent::BuilderFeeCharged(_)))
        .count();

    Ok((charged, total))
}

#[tokio::test]
async fn balanced_market_order() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("balanced_market_order");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let client = deployment.funded_client().await?;
    let store = &deployment.store;
    client.prepare_user(store)?.send().await?;
    let oracle = &deployment.oracle();
    let usdg = deployment.token("USDG").expect("must exist");

    let long_token_amount = 1_000_005;
    let short_token_amount = 6_000_000_000_003;

    let market_token = deployment
        .prepare_market(
            ["fBTC", "fBTC", "USDG"],
            long_token_amount,
            short_token_amount,
            true,
        )
        .await?;

    let long_collateral_amount = 100_000;
    let short_collateral_amount = 100 * 100_000_000;
    let times = 8;

    deployment
        .mint_or_transfer_to("fBTC", &client.payer(), long_collateral_amount * times)
        .await?;
    deployment
        .mint_or_transfer_to("USDG", &client.payer(), short_collateral_amount * times)
        .await?;

    // Increase position.
    let size = 5_000 * 100_000_000_000_000_000_000;

    for receiver in [keeper.payer(), client.payer()] {
        for side in [true, false] {
            for collateral_side in [true, false] {
                let collateral_amount = if collateral_side {
                    long_collateral_amount
                } else {
                    short_collateral_amount
                };
                // Increase position.
                let (rpc, order) = client
                    .market_increase(
                        store,
                        market_token,
                        collateral_side,
                        collateral_amount,
                        side,
                        size,
                    )
                    .build_with_address()
                    .await?;
                let signature = rpc.send().await?;
                tracing::info!(%order, %signature, %size, %receiver, "created an increase position order");

                // Cancel.
                let signature = client.close_order(&order)?.build().await?.send().await?;
                tracing::info!(%order, %signature, %size, %receiver, "increase position order cancelled");

                tokio::time::sleep(Duration::from_secs(2)).await;

                // Increase position again.
                let (rpc, order) = client
                    .market_increase(
                        store,
                        market_token,
                        collateral_side,
                        collateral_amount,
                        side,
                        size,
                    )
                    .build_with_address()
                    .await?;
                let signature = rpc.send().await?;
                tracing::info!(%order, %signature, %size, %receiver, "created an increase position order");

                let mut builder = keeper.execute_order(store, oracle, &order, false)?;
                deployment
                    .execute_with_pyth(
                        &mut CurrentOrderTimestamp {
                            execute: builder
                                .add_alt(deployment.common_alt().clone())
                                .add_alt(deployment.market_alt().clone()),
                            clock_client: &keeper,
                        },
                        None,
                        true,
                        true,
                    )
                    .await?;

                // Increase position again.
                let increment_size = size / 10;
                let (rpc, order) = client
                    .market_increase(
                        store,
                        market_token,
                        collateral_side,
                        0,
                        side,
                        increment_size,
                    )
                    .receiver(receiver)
                    .build_with_address()
                    .await?;
                let signature = rpc.send().await?;
                tracing::info!(%order, %signature, %increment_size, %receiver, "created an increase position order");

                let mut builder = keeper.execute_order(store, oracle, &order, false)?;
                deployment
                    .execute_with_pyth(
                        &mut CurrentOrderTimestamp {
                            execute: builder
                                .add_alt(deployment.common_alt().clone())
                                .add_alt(deployment.market_alt().clone()),
                            clock_client: &keeper,
                        },
                        None,
                        true,
                        true,
                    )
                    .await?;

                // Extract collateral.
                let amount = collateral_amount / 2;
                let (rpc, order) = client
                    .market_decrease(store, market_token, collateral_side, amount, side, 0)
                    .decrease_position_swap_type(Some(
                        DecreasePositionSwapType::CollateralToPnlToken,
                    ))
                    .min_output_amount(u128::MAX)
                    .receiver(receiver)
                    .build_with_address()
                    .await?;
                let signature = rpc.send().await?;
                tracing::info!(%order, %signature, %amount, %receiver, "created a extract collateral order");

                let mut builder = keeper.execute_order(store, oracle, &order, true)?;
                deployment
                    .execute_with_pyth(
                        &mut CurrentOrderTimestamp {
                            execute: builder
                                .add_alt(deployment.common_alt().clone())
                                .add_alt(deployment.market_alt().clone()),
                            clock_client: &keeper,
                        },
                        None,
                        true,
                        true,
                    )
                    .await?;

                // Decrease position.
                let (rpc, order) = client
                    .market_decrease(
                        store,
                        market_token,
                        collateral_side,
                        0,
                        side,
                        size + increment_size,
                    )
                    .decrease_position_swap_type(Some(
                        DecreasePositionSwapType::PnlTokenToCollateralToken,
                    ))
                    .receiver(receiver)
                    .build_with_address()
                    .await?;
                let signature = rpc.send().await?;
                tracing::info!(%order, %signature, %size, %receiver, "created a decrease position order");

                // Cancel.
                let signature = client.close_order(&order)?.build().await?.send().await?;
                tracing::info!(%order, %signature, %size, %receiver, "decrease position order cancelled");

                // Decrease position again.
                let (rpc, order) = client
                    .market_decrease(
                        store,
                        market_token,
                        collateral_side,
                        0,
                        side,
                        size + increment_size,
                    )
                    .decrease_position_swap_type(Some(
                        DecreasePositionSwapType::PnlTokenToCollateralToken,
                    ))
                    .receiver(receiver)
                    .build_with_address()
                    .await?;
                let signature = rpc.send().await?;
                tracing::info!(%order, %signature, %size, %receiver, "created a decrease position order");

                let mut builder = keeper.execute_order(store, oracle, &order, false)?;
                deployment
                    .execute_with_pyth(
                        &mut CurrentOrderTimestamp {
                            execute: builder
                                .add_alt(deployment.common_alt().clone())
                                .add_alt(deployment.market_alt().clone()),
                            clock_client: &keeper,
                        },
                        None,
                        true,
                        true,
                    )
                    .await?;
            }
        }
    }

    let side = false;
    let collateral_side = true;
    let collateral_amount = short_collateral_amount;

    // Increase position with swap path.
    let size = 10_000_000_000_000_000_000_000;
    let (rpc, order) = client
        .market_increase(
            store,
            market_token,
            collateral_side,
            collateral_amount,
            side,
            size,
        )
        .initial_collateral_token(&usdg.address, None)
        .swap_path(vec![*market_token])
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%order, %signature, %size, "created an increase position order");

    let mut builder = keeper.execute_order(store, oracle, &order, false)?;
    deployment
        .execute_with_pyth(
            &mut CurrentOrderTimestamp {
                execute: builder
                    .add_alt(deployment.common_alt().clone())
                    .add_alt(deployment.market_alt().clone()),
                clock_client: &keeper,
            },
            None,
            true,
            true,
        )
        .await?;

    // Extract collateral.
    let amount = 1_00;
    let (rpc, order) = client
        .market_decrease(store, market_token, true, amount, side, 0)
        .decrease_position_swap_type(Some(DecreasePositionSwapType::CollateralToPnlToken))
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%order, %signature, "created an order to extract collateral");

    let mut builder = keeper.execute_order(store, oracle, &order, false)?;
    deployment
        .execute_with_pyth(
            &mut CurrentOrderTimestamp {
                execute: builder
                    .add_alt(deployment.common_alt().clone())
                    .add_alt(deployment.market_alt().clone()),
                clock_client: &keeper,
            },
            None,
            true,
            true,
        )
        .await?;

    // Extract collateral and swap.
    let amount = 1_00;
    let (rpc, order) = client
        .market_decrease(store, market_token, true, amount, side, 0)
        .final_output_token(&usdg.address)
        .swap_path(vec![*market_token])
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%order, %signature, "created an order to extract collateral and swap");

    let mut builder = keeper.execute_order(store, oracle, &order, false)?;
    deployment
        .execute_with_pyth(
            &mut CurrentOrderTimestamp {
                execute: builder
                    .add_alt(deployment.common_alt().clone())
                    .add_alt(deployment.market_alt().clone()),
                clock_client: &keeper,
            },
            None,
            true,
            true,
        )
        .await?;

    // Fully decrease and swap.
    let (rpc, order) = client
        .market_decrease(store, market_token, true, 0, side, size)
        .decrease_position_swap_type(Some(DecreasePositionSwapType::PnlTokenToCollateralToken))
        .final_output_token(&usdg.address)
        .swap_path(vec![*market_token])
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%order, %signature, %size, "created an order to fully decrease the position and swap");

    let mut builder = keeper.execute_order(store, oracle, &order, false)?;
    deployment
        .execute_with_pyth(
            &mut CurrentOrderTimestamp {
                execute: builder
                    .add_alt(deployment.common_alt().clone())
                    .add_alt(deployment.market_alt().clone()),
                clock_client: &keeper,
            },
            None,
            true,
            true,
        )
        .await?;
    Ok(())
}

#[tokio::test]
async fn single_token_market_order() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("single_token_market_order");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let client = deployment.user_client(Deployment::DEFAULT_USER)?;
    let store = &deployment.store;
    let oracle = &deployment.oracle();
    let usdg = deployment.token("USDG").expect("must exist");

    let long_token_amount = 1_000_005;
    let short_token_amount = 6_000_000_000_003;

    let for_swap = deployment
        .prepare_market(
            ["fBTC", "fBTC", "USDG"],
            long_token_amount,
            short_token_amount,
            true,
        )
        .await?;

    let pool_token_amount = 1_000_007;
    let market_token = deployment
        .prepare_market(["SOL", "fBTC", "fBTC"], pool_token_amount, 0, true)
        .await?;

    let collateral_amount = 100_001;
    let initial_collateral_amount = 103 * 100_000_000;
    let times = 4;

    deployment
        .mint_or_transfer_to_user("fBTC", Deployment::DEFAULT_USER, collateral_amount * times)
        .await?;
    deployment
        .mint_or_transfer_to_user(
            "USDG",
            Deployment::DEFAULT_USER,
            initial_collateral_amount * times,
        )
        .await?;

    // Increase position.
    let size = 5_000 * 100_000_000_000_000_000_000;

    for side in [true, false] {
        for collateral_side in [true, false] {
            let (rpc, order) = client
                .market_increase(
                    store,
                    market_token,
                    collateral_side,
                    collateral_amount,
                    side,
                    size,
                )
                .build_with_address()
                .await?;
            let signature = rpc.send().await?;
            tracing::info!(%order, %signature, %size, "created an increase position order");

            let mut builder = keeper.execute_order(store, oracle, &order, false)?;
            deployment
                .execute_with_pyth(
                    &mut CurrentOrderTimestamp {
                        execute: builder
                            .add_alt(deployment.common_alt().clone())
                            .add_alt(deployment.market_alt().clone()),
                        clock_client: &keeper,
                    },
                    None,
                    true,
                    true,
                )
                .await?;

            // Increase position
            let increment_size = size / 10;
            let (rpc, order) = client
                .market_increase(
                    store,
                    market_token,
                    collateral_side,
                    0,
                    side,
                    increment_size,
                )
                .build_with_address()
                .await?;
            let signature = rpc.send().await?;
            tracing::info!(%order, %signature, %increment_size, "created an increase position order");

            let mut builder = keeper.execute_order(store, oracle, &order, false)?;
            deployment
                .execute_with_pyth(
                    &mut CurrentOrderTimestamp {
                        execute: builder
                            .add_alt(deployment.common_alt().clone())
                            .add_alt(deployment.market_alt().clone()),
                        clock_client: &keeper,
                    },
                    None,
                    true,
                    true,
                )
                .await?;

            // Extract collateral.
            let amount = collateral_amount / 2;
            let (rpc, order) = client
                .market_decrease(store, market_token, collateral_side, amount, side, 0)
                .decrease_position_swap_type(Some(DecreasePositionSwapType::CollateralToPnlToken))
                .min_output_amount(u128::MAX)
                .build_with_address()
                .await?;
            let signature = rpc.send().await?;
            tracing::info!(%order, %signature, %amount, "created a extract collateral order");

            let mut builder = keeper.execute_order(store, oracle, &order, true)?;
            deployment
                .execute_with_pyth(
                    &mut CurrentOrderTimestamp {
                        execute: builder
                            .add_alt(deployment.common_alt().clone())
                            .add_alt(deployment.market_alt().clone()),
                        clock_client: &keeper,
                    },
                    None,
                    true,
                    true,
                )
                .await?;

            // Decrease position.
            let (rpc, order) = client
                .market_decrease(
                    store,
                    market_token,
                    collateral_side,
                    0,
                    side,
                    size + increment_size,
                )
                .decrease_position_swap_type(Some(
                    DecreasePositionSwapType::PnlTokenToCollateralToken,
                ))
                .build_with_address()
                .await?;
            let signature = rpc.send().await?;
            tracing::info!(%order, %signature, %size, "created a decrease position order");

            let mut builder = keeper.execute_order(store, oracle, &order, false)?;
            deployment
                .execute_with_pyth(
                    &mut CurrentOrderTimestamp {
                        execute: builder
                            .add_alt(deployment.common_alt().clone())
                            .add_alt(deployment.market_alt().clone()),
                        clock_client: &keeper,
                    },
                    None,
                    true,
                    true,
                )
                .await?;
        }
    }

    let side = true;
    let collateral_side = false;
    let collateral_amount = initial_collateral_amount;

    // Increase position with swap path.
    let size = 10_000_000_000_000_000_000_000;
    let (rpc, order) = client
        .market_increase(
            store,
            market_token,
            collateral_side,
            collateral_amount,
            side,
            size,
        )
        .initial_collateral_token(&usdg.address, None)
        .swap_path(vec![*for_swap])
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%order, %signature, %size, "created an increase position order");

    let mut builder = keeper.execute_order(store, oracle, &order, false)?;
    deployment
        .execute_with_pyth(
            &mut CurrentOrderTimestamp {
                execute: builder
                    .add_alt(deployment.common_alt().clone())
                    .add_alt(deployment.market_alt().clone()),
                clock_client: &keeper,
            },
            None,
            true,
            true,
        )
        .await?;

    // Extract collateral.
    let amount = 1_00;
    let (rpc, order) = client
        .market_decrease(store, market_token, true, amount, side, 0)
        .decrease_position_swap_type(Some(DecreasePositionSwapType::CollateralToPnlToken))
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%order, %signature, "created an order to extract collateral");

    let mut builder = keeper.execute_order(store, oracle, &order, false)?;
    deployment
        .execute_with_pyth(
            &mut CurrentOrderTimestamp {
                execute: builder
                    .add_alt(deployment.common_alt().clone())
                    .add_alt(deployment.market_alt().clone()),
                clock_client: &keeper,
            },
            None,
            true,
            true,
        )
        .await?;

    // Extract collateral and swap.
    let amount = 1_00;
    let (rpc, order) = client
        .market_decrease(store, market_token, true, amount, side, 0)
        .final_output_token(&usdg.address)
        .swap_path(vec![*for_swap])
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%order, %signature, "created an order to extract collateral and swap");

    let mut builder = keeper.execute_order(store, oracle, &order, false)?;
    deployment
        .execute_with_pyth(
            &mut CurrentOrderTimestamp {
                execute: builder
                    .add_alt(deployment.common_alt().clone())
                    .add_alt(deployment.market_alt().clone()),
                clock_client: &keeper,
            },
            None,
            true,
            true,
        )
        .await?;

    // Fully decrease and swap.
    let (rpc, order) = client
        .market_decrease(store, market_token, true, 0, side, size)
        .decrease_position_swap_type(Some(DecreasePositionSwapType::PnlTokenToCollateralToken))
        .final_output_token(&usdg.address)
        .swap_path(vec![*for_swap])
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%order, %signature, %size, "created an order to fully decrease the position and swap");

    let mut builder = keeper.execute_order(store, oracle, &order, false)?;
    deployment
        .execute_with_pyth(
            &mut CurrentOrderTimestamp {
                execute: builder
                    .add_alt(deployment.common_alt().clone())
                    .add_alt(deployment.market_alt().clone()),
                clock_client: &keeper,
            },
            None,
            true,
            true,
        )
        .await?;
    Ok(())
}

/// A decrease is executed after its claimable accounts for the user are prepared in an earlier
/// transaction, the owner clears the delegate of the long token account, and the short token
/// account is approved again with a nonzero allowance.
#[tokio::test]
async fn decrease_after_claimable_account_delegate_is_cleared() -> eyre::Result<()> {
    const KEPT_ALLOWANCE: u64 = 1;

    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("decrease_after_claimable_account_delegate_is_cleared");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let owner = deployment.funded_client().await?;
    let store = &deployment.store;
    owner.prepare_user(store)?.send().await?;
    let oracle = &deployment.oracle();
    let market_token = deployment
        .prepare_market(["fBTC", "fBTC", "USDG"], 1_000_011, 6_000_000_000_007, true)
        .await?;

    let collateral_amount = 10_000;
    let size = 100 * MARKET_USD_UNIT;
    deployment
        .mint_or_transfer_to("fBTC", &owner.payer(), collateral_amount)
        .await?;
    let (rpc, increase, position) = owner
        .market_increase(store, market_token, true, collateral_amount, true, size)
        .build_with_addresses()
        .await?;
    let position = position.ok_or_eyre("expected a position address")?;
    rpc.send().await?;
    let mut execution = keeper.execute_order(store, oracle, &increase, false)?;
    deployment
        .execute_with_pyth(
            execution
                .add_alt(deployment.common_alt().clone())
                .add_alt(deployment.market_alt().clone()),
            None,
            true,
            true,
        )
        .await?;
    assert_eq!(owner.position(&position).await?.state.size_in_usd, size);

    let (rpc, decrease) = owner
        .market_decrease(store, market_token, true, 0, true, size)
        .build_with_address()
        .await?;
    rpc.send().await?;
    let mut execution = keeper.execute_order(store, oracle, &decrease, false)?;
    execution
        .add_alt(deployment.common_alt().clone())
        .add_alt(deployment.market_alt().clone());
    let [long_token_account, short_token_account, _] = execution.claimable_accounts().await?;
    let mut execution =
        PreparedBeforeExecution::new(&keeper, owner.payer(), &mut execution, |prepared| {
            let find = |address: &Pubkey| {
                prepared
                    .iter()
                    .find(|account| account.address == *address)
                    .copied()
                    .ok_or_eyre("the claimable account was not prepared")
            };
            let long = find(&long_token_account)?;
            let short = find(&short_token_account)?;
            Ok(Between {
                transactions: vec![
                    clear_delegates(&owner, &[long])?,
                    keeper.use_claimable_account(
                        store,
                        &short.mint,
                        &short.owner,
                        short.timestamp,
                        &short.address,
                        KEPT_ALLOWANCE,
                    ),
                ],
                ..Default::default()
            })
        });
    deployment
        .execute_with_pyth(&mut execution, None, true, true)
        .await?;
    assert!(owner
        .rpc()
        .get_account_with_commitment(&position, CommitmentConfig::confirmed())
        .await?
        .value
        .is_none());
    assert_delegated(&owner, &long_token_account, &owner.payer(), 0).await?;
    assert_delegated(&owner, &short_token_account, &owner.payer(), KEPT_ALLOWANCE).await?;

    execution
        .cleanup
        .take()
        .ok_or_eyre("missing the claimable account cleanup")?
        .send()
        .await?;
    Ok(())
}

#[tokio::test]
async fn liquidation() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("liquidation");
    let _enter = span.enter();

    let long_token_amount = 123000 * 100_000_000;
    let short_token_amount = 15 * 1_000_000 / 10;
    let market_token = deployment
        .prepare_market(
            Deployment::SELECT_LIQUIDATION_MARKET,
            long_token_amount,
            short_token_amount,
            true,
        )
        .await?;

    let store = &deployment.store;
    let oracle = &deployment.oracle();

    {
        let client = deployment.funded_client().await?;
        client.prepare_user(store)?.send().await?;
        let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;

        let usd = 125u64;
        let collateral_amount = usd * 100_000_000;
        let leverage = 50;
        let size = leverage * usd as u128 * MARKET_USD_UNIT;

        deployment
            .mint_or_transfer_to("USDG", &client.payer(), collateral_amount * 3)
            .await?;

        // Open position.
        let (rpc, order, position) = client
            .market_increase(store, market_token, true, collateral_amount, false, size)
            .build_with_addresses()
            .await?;
        let position = position.expect("must have position");
        let signature = rpc.send().await?;
        tracing::info!(%order, %signature, %size, "created an order to increase position");

        let mut builder = keeper.execute_order(store, oracle, &order, false)?;
        deployment
            .execute_with_pyth(&mut builder, None, true, true)
            .instrument(tracing::info_span!("execute", order=%order))
            .await?;

        let signature = keeper
            .update_market_config_by_key(
                store,
                market_token,
                MarketConfigKey::MinCollateralFactorForLiquidation,
                &MARKET_USD_UNIT,
            )?
            .send_without_preflight()
            .await?;
        tracing::info!(%signature, %market_token, "increased min collateral factor");

        let signature = keeper
            .update_market_config_by_key(
                store,
                market_token,
                MarketConfigKey::LiquidationFeeFactor,
                &(5 * MARKET_USD_UNIT / 10_000),
            )?
            .send_without_preflight()
            .await?;
        tracing::info!(%signature, %market_token, "set liquidation fee factor");

        // Liquidate after the claimable accounts for the user are prepared in an earlier
        // transaction and the owner clears their delegates. Liquidation and ADL share
        // `PositionCut` and its handler, and there is no ADL harness, so this covers ADL too.
        //
        // First the claimable account for the holding address loses its delegate as well, and
        // its unchanged check rejects the liquidation. Other tests use that account at the same
        // time, so its delegate is cleared inside the failing transaction and never lands.
        let holding = &deployment.client;
        assert_ne!(holding.payer(), client.payer());
        let mut builder = keeper.liquidate(oracle, &position)?;
        builder
            .add_alt(deployment.common_alt().clone())
            .add_alt(deployment.market_alt().clone());
        let mut execution =
            PreparedBeforeExecution::new(&keeper, client.payer(), &mut builder, |prepared| {
                let holding_accounts = accounts_of(prepared, &holding.payer());
                eyre::ensure!(
                    holding_accounts.len() == 1,
                    "expected one claimable account for the holding address"
                );
                let clear_holding =
                    clear_delegate_instructions(holding.payer(), &holding_accounts)?;
                Ok(Between {
                    transactions: vec![
                        clear_delegates(&client, &accounts_of(prepared, &client.payer()))?,
                        // Paid by the holding address, so that it can sign the execution.
                        holding
                            .store_transaction()
                            .pre_instructions(clear_holding[..1].to_vec(), true),
                    ],
                    in_execution: Some((holding.payer(), clear_holding)),
                })
            });
        let error = deployment
            .execute_with_pyth(&mut execution, None, false, true)
            .instrument(tracing::info_span!("liquidate", position=%position))
            .await
            .expect_err("the claimable account for the holding address must have its delegate");
        assert_eq!(
            error.anchor_error_code(),
            Some(CoreError::NoDelegatedAuthorityIsSet.into()),
        );
        assert_eq!(keeper.position(&position).await?.state.size_in_usd, size);
        let rejected = execution.prepared_for(&client.payer());
        assert_eq!(rejected.len(), 2, "expected long and short token accounts");
        for account in &rejected {
            assert_eq!(
                token_account(&client, &account.address).await?.delegate,
                COption::None
            );
        }
        // The failed execution did not land: the claimable account for the holding address is
        // still delegated to it, or absent when that execution was the one to create it.
        for account in execution.prepared_for(&holding.payer()) {
            let holding_account = keeper
                .account_with_config::<TokenAccount>(&account.address, Default::default())
                .await?
                .into_value();
            if let Some(holding_account) = holding_account {
                assert_eq!(holding_account.delegate, COption::Some(holding.payer()));
            }
        }
        let rejected_cleanup = execution.cleanup.take();

        let mut builder = keeper.liquidate(oracle, &position)?;
        builder
            .add_alt(deployment.common_alt().clone())
            .add_alt(deployment.market_alt().clone());
        let mut execution =
            PreparedBeforeExecution::new(&keeper, client.payer(), &mut builder, |prepared| {
                Ok(Between {
                    transactions: vec![clear_delegates(
                        &client,
                        &accounts_of(prepared, &client.payer()),
                    )?],
                    ..Default::default()
                })
            });
        deployment
            .execute_with_pyth(&mut execution, None, true, true)
            .instrument(tracing::info_span!("liquidate", position=%position))
            .await?;
        assert!(keeper
            .rpc()
            .get_account_with_commitment(&position, CommitmentConfig::confirmed())
            .await?
            .value
            .is_none());
        let cleared = execution.prepared_for(&client.payer());
        assert_eq!(cleared.len(), 2, "expected long and short token accounts");
        for account in &cleared {
            assert_delegated(&client, &account.address, &client.payer(), 0).await?;
        }
        for cleanup in [execution.cleanup.take(), rejected_cleanup]
            .into_iter()
            .flatten()
        {
            cleanup.send().await?;
        }

        let signature = keeper
            .update_market_config_by_key(
                store,
                market_token,
                MarketConfigKey::MinCollateralFactorForLiquidation,
                &(MARKET_USD_UNIT / 200),
            )?
            .send_without_preflight()
            .await?;
        tracing::info!(%signature, %market_token, "restore min collateral factor");
    }

    Ok(())
}

#[tokio::test]
async fn update_order() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("update_order");
    let _enter = span.enter();

    let client = deployment.user_client(Deployment::DEFAULT_USER)?;
    let store = &deployment.store;
    let fbtc = deployment.token("fBTC").expect("must exist");

    let long_token_amount = 1_000_011;
    let short_token_amount = 6_000_000_000_007;

    let market_token = deployment
        .prepare_market(
            ["fBTC", "fBTC", "USDG"],
            long_token_amount,
            short_token_amount,
            true,
        )
        .await?;

    let long_collateral_amount = 100_000;

    deployment
        .mint_or_transfer_to_user("fBTC", Deployment::DEFAULT_USER, long_collateral_amount)
        .await?;

    let size = 5_000 * 100_000_000_000_000_000_000;
    let price_1 = 400_000 * MARKET_USD_UNIT / 10u128.pow(fbtc.config.decimals as u32);
    let (rpc, order) = client
        .limit_increase(
            store,
            market_token,
            false,
            size,
            price_1,
            true,
            long_collateral_amount,
        )
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%order, %signature, %price_1, %size, "created a limit order");

    let price_2 = price_1 / 2;
    let signature = client
        .update_order(
            store,
            market_token,
            &order,
            UpdateOrderParams {
                trigger_price: Some(price_2),
                ..Default::default()
            },
            None,
        )
        .await?
        .send()
        .await?;

    tracing::info!(%order, %signature, %price_2, %size, "updated a limit order");

    let signature = client.close_order(&order)?.build().await?.send().await?;

    tracing::info!(%order, %signature, "cancelled a limit order");

    Ok(())
}

/// An increase order created **without** the optional final output token escrow keeps behaving as
/// it did before: the final output token stays uninitialized, while the long and short token slots
/// are filled. This is the backward-compatibility case, and the one every client that does not
/// intend to set a builder fee keeps hitting.
#[tokio::test]
async fn increase_order_without_escrow_leaves_final_output_token_uninitialized() -> eyre::Result<()>
{
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("increase_order_without_escrow");
    let _enter = span.enter();

    let store = &deployment.store;
    let fbtc = deployment.token("fBTC").expect("must exist");

    let market_token = deployment
        .prepare_market(["fBTC", "fBTC", "USDG"], 1_000_011, 6_000_000_000_007, true)
        .await?;

    // Trades as the exclusive locked user rather than `DEFAULT_USER`. Every test in this module
    // mints into and spends from that shared balance with no lock over it, so adding two more
    // consumers of it made the documented `0x1` InsufficientFunds contention fire on order
    // creation, alternating between these two tests across three runs.
    let client = deployment.locked_user_client().await?;

    let collateral_amount = 100_000;
    deployment
        .mint_or_transfer_to("fBTC", &client.payer(), collateral_amount)
        .await?;

    let size = 5_000 * MARKET_USD_UNIT;
    let price = 400_000 * MARKET_USD_UNIT / 10u128.pow(fbtc.config.decimals as u32);
    let (rpc, order) = client
        .limit_increase(
            store,
            market_token,
            false,
            size,
            price,
            true,
            collateral_amount,
        )
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%order, %signature, "created a limit increase order");

    let created = client.order(&order).await?;
    let final_output_token = created.tokens.final_output_token.token_and_account();
    let long_token = created.tokens.long_token.token_and_account();

    tracing::info!(?final_output_token, ?long_token, "order token slots");
    assert!(
        final_output_token.is_none(),
        "an increase order created without the escrow must leave the final output token uninitialized, got {final_output_token:?}"
    );
    assert!(
        long_token.is_some(),
        "the long token slot must be initialized at creation"
    );

    let signature = client.close_order(&order)?.build().await?.send().await?;
    tracing::info!(%order, %signature, "cancelled the order");

    Ok(())
}

/// An increase order created **with** the optional final output token escrow records both halves of
/// the final output token: the mint is the position's collateral token, and the account is that
/// token's escrow under the order. This is the shape a builder fee needs, since the fee is charged
/// in the final output token and paid out of that escrow.
#[tokio::test]
async fn increase_order_with_escrow_initializes_final_output_token() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("increase_order_with_escrow");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let client = deployment.user_client(Deployment::DEFAULT_USER)?;
    let store = &deployment.store;
    let oracle = &deployment.oracle();
    let fbtc = deployment.token("fBTC").expect("must exist");

    let market_token = deployment
        .prepare_market(["fBTC", "fBTC", "USDG"], 1_000_011, 6_000_000_000_007, true)
        .await?;

    // Deliberately small: this test shares the market with the other order tests and executes for
    // real, so it keeps its footprint on open interest and pool balances negligible.
    let collateral_amount = 10_000;
    deployment
        .mint_or_transfer_to_user("fBTC", Deployment::DEFAULT_USER, collateral_amount * 2)
        .await?;

    let size = 100 * MARKET_USD_UNIT;
    let (rpc, order) = client
        .market_increase(store, market_token, true, collateral_amount, true, size)
        .prepare_final_output_token_escrow(true)
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%order, %signature, "created an increase order with the escrow");

    let created = client.order(&order).await?;
    let (token, account) = created
        .tokens
        .final_output_token
        .token_and_account()
        .ok_or_eyre("final output token must be initialized when the escrow is provided")?;

    assert_eq!(
        token, fbtc.address,
        "the final output token must be the collateral token"
    );
    assert_eq!(
        account,
        get_associated_token_address(&order, &token),
        "the final output token account must be the order's escrow for that token"
    );

    // Executing it is what exercises the execution-time validation: with the slot initialized, the
    // check that the final output token is the collateral token actually runs, instead of being
    // skipped as it is for orders created without the escrow.
    let mut builder = keeper.execute_order(store, oracle, &order, false)?;
    deployment
        .execute_with_pyth(
            builder
                .add_alt(deployment.common_alt().clone())
                .add_alt(deployment.market_alt().clone()),
            None,
            true,
            true,
        )
        .await?;
    tracing::info!(%order, "executed the increase order carrying the escrow");

    Ok(())
}

/// Creating an increase order whose final output token is not the position's collateral token must
/// revert, leaving no order account behind. The SDK always passes the collateral token for increase
/// orders, so the mismatch is produced by rewriting that one account on the built instruction.
///
/// The order is deliberately built **without** the escrow, which is also the case only the
/// instruction-layer check can catch: with no escrow the operation never learns which mint was
/// requested. When the escrow is provided, Anchor's own `associated_token::mint =
/// final_output_token` constraint rejects a rewritten mint before either validation is reached.
#[tokio::test]
async fn increase_order_with_mismatched_final_output_token_should_fail() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("increase_order_with_mismatched_final_output_token");
    let _enter = span.enter();

    let client = deployment.user_client(Deployment::DEFAULT_USER)?;
    let store = &deployment.store;
    let fbtc = deployment.token("fBTC").expect("must exist");
    let usdg = deployment.token("USDG").expect("must exist");

    let market_token = deployment
        .prepare_market(["fBTC", "fBTC", "USDG"], 1_000_011, 6_000_000_000_007, true)
        .await?;

    let collateral_amount = 100_000;
    deployment
        .mint_or_transfer_to_user("fBTC", Deployment::DEFAULT_USER, collateral_amount)
        .await?;

    let size = 5_000 * MARKET_USD_UNIT;
    let price = 400_000 * MARKET_USD_UNIT / 10u128.pow(fbtc.config.decimals as u32);
    let (mut rpc, order) = client
        .limit_increase(
            store,
            market_token,
            false,
            size,
            price,
            true,
            collateral_amount,
        )
        .build_with_address()
        .await?;

    // The collateral is the long token (fBTC), so pointing the final output token at the short
    // token (USDG) is exactly the case the creation-time validation must reject. Only that one
    // account may be rewritten: fBTC is also the initial collateral token and the long token, and
    // it appears again in the escrow-preparation instructions, so a blanket search-and-replace
    // would trip a different check first.
    const FINAL_OUTPUT_TOKEN_INDEX: usize = 8;
    // Without the compute budget instructions: they are re-added when the rewritten instructions
    // are sent, and Solana rejects a transaction that carries the same one twice.
    let mut instructions = rpc.instructions_with_options(true, None, None);
    let create_order = instructions
        .iter_mut()
        .filter(|ix| ix.program_id == gmsol_store::ID)
        .max_by_key(|ix| ix.accounts.len())
        .ok_or_eyre("the create-order instruction must be present")?;
    let account = create_order
        .accounts
        .get_mut(FINAL_OUTPUT_TOKEN_INDEX)
        .ok_or_eyre("the create-order instruction must carry the final output token")?;
    assert_eq!(
        account.pubkey, fbtc.address,
        "account {FINAL_OUTPUT_TOKEN_INDEX} is expected to be the final output token; the account \
         order of `CreateOrderV2` must have changed"
    );
    account.pubkey = usdg.address;

    let err = client
        .store_transaction()
        .compute_budget(*rpc.compute_budget_mut())
        .pre_instructions(instructions, true)
        .send()
        .await
        .expect_err("the final output token must equal the collateral token");
    let err = gmsol_sdk::Error::from(err);
    assert_eq!(
        err.anchor_error_code(),
        Some(CoreError::TokenMintMismatched.into()),
        "unexpected error: {err:?}"
    );

    let err = client
        .order(&order)
        .await
        .err()
        .ok_or_eyre("no order account may exist after the creation reverted")?;
    assert!(
        matches!(err, gmsol_sdk::Error::NotFound),
        "expected the order account to be absent, got {err:?}"
    );

    Ok(())
}

/// The full checkpoint lifecycle: advertise, checkpoint, re-checkpoint, revoke.
///
/// Every case here needs the store's builder fee cap raised, so the whole body
/// runs inside [`Deployment::with_builder_fee_cap`], which also serializes it
/// against the other tests that move that cap.
#[tokio::test]
async fn set_builder_fee() -> eyre::Result<()> {
    /// One percent, in the market factor unit.
    const CAP: u128 = MARKET_USD_UNIT / 100;

    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("set_builder_fee");
    let _enter = span.enter();

    let owner = deployment.user_client(Deployment::DEFAULT_USER)?;
    let builder = deployment.user_client(Deployment::USER_1)?;
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let store = &deployment.store;
    let fbtc = deployment.token("fBTC").expect("must exist");

    let market_token = deployment
        .prepare_market(["fBTC", "fBTC", "USDG"], 1_000_011, 6_000_000_000_007, true)
        .await?;
    let market = owner.find_market_address(store, market_token);
    let wrong_market_token = *deployment
        .market_token("SOL", "fBTC", "USDG")
        .expect("the deployment must include a second market");
    let wrong_market = owner.find_market_address(store, &wrong_market_token);

    // Both sides need a User Account: the builder to advertise a factor, the
    // owner because checkpointing its own account is the revocation path.
    for client in [&owner, &builder] {
        client.prepare_user(store)?.send_without_preflight().await?;
    }
    let owner_user = owner.find_user_address(store, &owner.payer());
    let builder_user = builder.find_user_address(store, &builder.payer());

    // A positive fee needs the builder's vault. Revocation supplies no ATA.
    deployment
        .mint_or_transfer_to("fBTC", &builder_user, 0)
        .await?;

    let collateral_amount = 100_000;
    deployment
        .mint_or_transfer_to_user("fBTC", Deployment::DEFAULT_USER, collateral_amount)
        .await?;

    // A limit order priced far from the market stays pending for the whole
    // test, which is the state a checkpoint requires. The escrow is what makes
    // it fee-eligible: without it the final output token is never initialized.
    let size = 5_000 * MARKET_USD_UNIT;
    let price = 400_000 * MARKET_USD_UNIT / 10u128.pow(fbtc.config.decimals as u32);
    let (rpc, order) = owner
        .limit_increase(
            store,
            market_token,
            false,
            size,
            price,
            true,
            collateral_amount,
        )
        .prepare_final_output_token_escrow(true)
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%order, %signature, "created a fee-eligible limit increase order");

    deployment
        .with_builder_fee_cap(CAP, async {
            let signature = builder
                .set_builder_fee_factor(store, CAP)?
                .send_without_preflight()
                .await?;
            tracing::info!(%signature, "the builder advertised its factor");

            let err = owner
                .set_builder_fee(
                    store,
                    &order,
                    &builder_user,
                    CAP,
                    Some(
                        SetBuilderFeeHint::builder()
                            .market(wrong_market)
                            .final_output_token(fbtc.address)
                            .build(),
                    ),
                )
                .await?
                .send()
                .await
                .expect_err("a checkpoint for another market must be rejected");
            assert_eq!(
                gmsol_sdk::Error::from(err).anchor_error_code(),
                Some(CoreError::MarketMismatched.into()),
            );

            let err = owner
                .store_transaction()
                .anchor_accounts(accounts::SetBuilderFee {
                    owner: owner.payer(),
                    store: *store,
                    market,
                    order,
                    builder: builder_user,
                    final_output_token: fbtc.address,
                    claim_vault: None,
                    user_token_controller: find_user_token_controller_address(
                        &builder_user,
                        &fbtc.address,
                        owner.store_program_id(),
                    )
                    .0,
                    token_program: anchor_spl::token::ID,
                    event_authority: owner.store_event_authority(),
                    program: *owner.store_program_id(),
                })
                .anchor_args(args::SetBuilderFee {
                    expected_factor: CAP,
                })
                .send()
                .await
                .expect_err("a positive factor must require the builder ATA");
            assert_eq!(
                gmsol_sdk::Error::from(err).anchor_error_code(),
                Some(CoreError::TokenAccountNotProvided.into()),
            );

            // The checkpoint carries the factor the owner signed for, and
            // one unit off in either direction is rejected. Exact equality is
            // what stops a builder raising its rate after the owner decided.
            for expected in [CAP - 1, CAP + 1] {
                let err = owner
                    .set_builder_fee(store, &order, &builder_user, expected, None)
                    .await?
                    .send()
                    .await
                    .expect_err("should reject a factor the builder is not advertising");
                assert_eq!(
                    gmsol_sdk::Error::from(err).anchor_error_code(),
                    Some(CoreError::BuilderFeeFactorMismatched.into()),
                );
            }

            // Only the order's owner may checkpoint onto it. Signed here by
            // the builder, which is the party that would gain from it.
            let err = builder
                .set_builder_fee(store, &order, &builder_user, CAP, None)
                .await?
                .send()
                .await
                .expect_err("should reject a checkpoint signed by anyone but the order's owner");
            assert_eq!(
                gmsol_sdk::Error::from(err).anchor_error_code(),
                Some(CoreError::OwnerMismatched.into()),
            );

            // The happy path.
            let signature = owner
                .set_builder_fee(store, &order, &builder_user, CAP, None)
                .await?
                .send_without_preflight()
                .await?;
            tracing::info!(%signature, "checkpointed the builder fee");

            let checkpointed = owner.order(&order).await?;
            assert_eq!(
                checkpointed.builder, builder_user,
                "the builder must be recorded on the order"
            );
            assert_eq!(
                checkpointed.builder_fee_factor, CAP,
                "the advertised factor must be the one recorded"
            );

            // Updating the order is not a way to change the checkpoint.
            // `update_order_v2` writes none of these fields, and this is the
            // regression guard for that.
            let signature = owner
                .update_order(
                    store,
                    market_token,
                    &order,
                    UpdateOrderParams {
                        trigger_price: Some(price / 2),
                        ..Default::default()
                    },
                    None,
                )
                .await?
                .send()
                .await?;
            tracing::info!(%signature, "updated the order after checkpointing");

            let after_update = owner.order(&order).await?;
            assert_eq!(
                after_update.builder, builder_user,
                "an order update must leave the checkpointed builder untouched"
            );
            assert_eq!(
                after_update.builder_fee_factor, CAP,
                "an order update must leave the checkpointed factor untouched"
            );

            // Revocation. A fresh User Account advertises zero, so checkpointing
            // one is how a builder is dropped; the owner's own account is the
            // natural choice and is deliberately allowed.
            let signature = owner
                .set_builder_fee(store, &order, &owner_user, 0, None)
                .await?
                .send_without_preflight()
                .await?;
            tracing::info!(%signature, "revoked the builder fee");

            let revoked = owner.order(&order).await?;
            assert_eq!(revoked.builder, owner_user);
            assert_eq!(
                revoked.builder_fee_factor, 0,
                "checkpointing a zero-advertising account must clear the fee"
            );
            let err = owner
                .store_transaction()
                .anchor_accounts(accounts::SetBuilderFee {
                    owner: owner.payer(),
                    store: *store,
                    market,
                    order,
                    builder: owner_user,
                    final_output_token: fbtc.address,
                    claim_vault: Some(get_associated_token_address(&builder_user, &fbtc.address)),
                    user_token_controller: find_user_token_controller_address(
                        &owner_user,
                        &fbtc.address,
                        owner.store_program_id(),
                    )
                    .0,
                    token_program: anchor_spl::token::ID,
                    event_authority: owner.store_event_authority(),
                    program: *owner.store_program_id(),
                })
                .anchor_args(args::SetBuilderFee { expected_factor: 0 })
                .send()
                .await
                .expect_err("a supplied ATA must belong to the selected builder");
            assert_eq!(
                gmsol_sdk::Error::from(err).anchor_error_code(),
                Some(ErrorCode::ConstraintTokenOwner.into()),
            );

            // The cap is enforced again at checkpoint time, not only when
            // the rate is advertised, so a rate that was legal when advertised
            // stops being payable once the cap drops under it.
            let signature = keeper
                .insert_global_factor_by_key(store, FactorKey::MaxBuilderFeeFactor, &(CAP / 2))
                .send_without_preflight()
                .await?;
            tracing::info!(%signature, "lowered the cap under the advertised factor");

            let err = owner
                .set_builder_fee(store, &order, &builder_user, CAP, None)
                .await?
                .send()
                .await
                .expect_err("should reject a factor above the lowered cap");
            assert_eq!(
                gmsol_sdk::Error::from(err).anchor_error_code(),
                Some(CoreError::BuilderFeeFactorExceedsMaxFactor.into()),
            );

            let unchanged = owner.order(&order).await?;
            assert_eq!(
                unchanged.builder, owner_user,
                "a rejected checkpoint must leave the previous one in place"
            );

            // The builder's User Account is shared with other tests, so put its
            // advertised factor back where it was found.
            builder
                .set_builder_fee_factor(store, 0)?
                .send_without_preflight()
                .await?;

            Ok::<_, eyre::Report>(())
        })
        .await?;

    let signature = owner.close_order(&order)?.build().await?.send().await?;
    tracing::info!(%order, %signature, "cancelled the order");

    Ok(())
}

/// Disabling builder fees blocks nonzero checkpoints, but not revocation of an
/// existing fee. Uses a locked builder so its advertised factor stays unchanged
/// across the separately locked cap and feature-flag windows.
#[tokio::test]
async fn set_builder_fee_allows_revocation_when_disabled() -> eyre::Result<()> {
    const CAP: u128 = MARKET_USD_UNIT / 100;

    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let owner = deployment.user_client(Deployment::DEFAULT_USER)?;
    let builder = deployment.locked_user_client().await?;
    let store = &deployment.store;
    let fbtc = deployment.token("fBTC").expect("must exist");
    let market_token = deployment
        .prepare_market(["fBTC", "fBTC", "USDG"], 1_000_011, 6_000_000_000_007, true)
        .await?;

    owner.prepare_user(store)?.send().await?;
    builder.prepare_user(store)?.send().await?;
    let owner_user = owner.find_user_address(store, &owner.payer());
    let builder_user = builder.find_user_address(store, &builder.payer());
    for user in [&owner_user, &builder_user] {
        deployment.mint_or_transfer_to("fBTC", user, 0).await?;
    }

    let collateral_amount = 100_000;
    deployment
        .mint_or_transfer_to_user("fBTC", Deployment::DEFAULT_USER, collateral_amount)
        .await?;
    let price = 400_000 * MARKET_USD_UNIT / 10u128.pow(fbtc.config.decimals as u32);
    let (rpc, order) = owner
        .limit_increase(
            store,
            market_token,
            false,
            5_000 * MARKET_USD_UNIT,
            price,
            true,
            collateral_amount,
        )
        .prepare_final_output_token_escrow(true)
        .build_with_address()
        .await?;
    rpc.send().await?;

    deployment
        .with_builder_fee_cap(CAP, async {
            builder.set_builder_fee_factor(store, CAP)?.send().await?;
            owner
                .set_builder_fee(store, &order, &builder_user, CAP, None)
                .await?
                .send()
                .await?;
            let checkpointed = owner.order(&order).await?;
            assert_eq!(checkpointed.builder, builder_user);
            assert_eq!(checkpointed.builder_fee_factor, CAP);
            Ok(())
        })
        .await?;

    deployment
        .with_builder_fee_disabled(async {
            // The feature gate still rejects a correctly authorized nonzero
            // factor, even though the cap has also returned to zero.
            let err = owner
                .set_builder_fee(store, &order, &builder_user, CAP, None)
                .await?
                .send()
                .await
                .expect_err("nonzero checkpoints must remain disabled");
            assert_eq!(
                gmsol_sdk::Error::from(err).anchor_error_code(),
                Some(CoreError::FeatureDisabled.into()),
            );

            let err = builder
                .set_builder_fee(store, &order, &owner_user, 0, None)
                .await?
                .send()
                .await
                .expect_err("only the order owner may revoke the fee");
            assert_eq!(
                gmsol_sdk::Error::from(err).anchor_error_code(),
                Some(CoreError::OwnerMismatched.into()),
            );
            let unchanged = owner.order(&order).await?;
            assert_eq!(unchanged.builder, builder_user);
            assert_eq!(unchanged.builder_fee_factor, CAP);

            owner
                .set_builder_fee(store, &order, &owner_user, 0, None)
                .await?
                .send()
                .await?;
            let revoked = owner.order(&order).await?;
            assert_eq!(revoked.builder, owner_user);
            assert_eq!(revoked.builder_fee_factor, 0);

            // Supplying expected_factor = 0 cannot bypass the advertised rate.
            let err = owner
                .set_builder_fee(store, &order, &builder_user, 0, None)
                .await?
                .send()
                .await
                .expect_err("revocation must still match the advertised factor");
            assert_eq!(
                gmsol_sdk::Error::from(err).anchor_error_code(),
                Some(CoreError::BuilderFeeFactorMismatched.into()),
            );

            Ok(())
        })
        .await?;

    // Once the feature and cap are restored, nonzero checkpoints work again.
    deployment
        .with_builder_fee_cap(CAP, async {
            owner
                .set_builder_fee(store, &order, &builder_user, CAP, None)
                .await?
                .send()
                .await?;
            let checkpointed = owner.order(&order).await?;
            assert_eq!(checkpointed.builder, builder_user);
            assert_eq!(checkpointed.builder_fee_factor, CAP);
            builder.set_builder_fee_factor(store, 0)?.send().await?;
            Ok(())
        })
        .await?;

    owner.close_order(&order)?.build().await?.send().await?;
    Ok(())
}

/// The orders and account shapes a checkpoint must refuse.
///
/// None of these need the fee cap raised: the builder here is the caller's own
/// User Account, which advertises zero, and zero is payable under any cap. That
/// keeps this test independent of the cap and feature-flag windows in the
/// other checkpoint tests.
///
/// Liquidation and `AutoDeleveraging` are the two keeper-initiated kinds, and
/// they are deliberately absent: `create_order` refuses both (`OrderKindNotAllowed`,
/// `instructions/exchange/order.rs`) and the keeper builds a liquidation inside
/// the transaction that executes it, so no pending order of either kind can be
/// reached from a test. They are covered instead by the unit tests on
/// `OrderKind::is_user_initiated_position` in `crates/utils/src/order.rs`.
///
/// `BuilderFeeFinalOutputTokenEscrowNotInitialized` is absent for the same
/// reason. `TokenAndAccount::init` writes the mint and the escrow address
/// together from one token account, so no creation path can leave an order
/// holding the first without the second; the check guards against a future
/// path that does, not against a state reachable today.
#[tokio::test]
async fn set_builder_fee_rejects_ineligible_orders() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("set_builder_fee_rejects_ineligible_orders");
    let _enter = span.enter();

    let client = deployment.funded_client().await?;
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let store = &deployment.store;
    let fbtc = deployment.token("fBTC").expect("must exist");
    let usdg = deployment.token("USDG").expect("must exist");

    let market_token = deployment
        .prepare_market(["fBTC", "fBTC", "USDG"], 1_000_011, 6_000_000_000_007, true)
        .await?;
    let market = client.find_market_address(store, market_token);

    // The caller is its own builder here. A User Account advertises zero until
    // its owner sets a factor, and nothing else in the suite moves this one, so
    // the expected factor stays zero without touching the cap.
    client.prepare_user(store)?.send_without_preflight().await?;
    let user = client.find_user_address(store, &client.payer());
    deployment.mint_or_transfer_to("fBTC", &user, 0).await?;

    let collateral_amount = 100_000;
    let swap_amount = 1_000_000;
    deployment
        .mint_or_transfer_to("fBTC", &client.payer(), collateral_amount)
        .await?;
    deployment
        .mint_or_transfer_to("USDG", &client.payer(), swap_amount + 17)
        .await?;

    let size = 5_000 * MARKET_USD_UNIT;
    let price = 400_000 * MARKET_USD_UNIT / 10u128.pow(fbtc.config.decimals as u32);

    // A swap order is not a position order, so it can carry no builder.
    // Swapping into the long token makes fBTC the final output token, which is
    // the mint the claim vault above was opened for, so the account constraints
    // are satisfied and the kind check is what actually rejects this.
    let (rpc, swap_order) = client
        .market_swap(
            store,
            market_token,
            true,
            &usdg.address,
            swap_amount,
            [market_token],
        )
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%swap_order, %signature, "created a swap order");

    let err = client
        .set_builder_fee(store, &swap_order, &user, 0, None)
        .await?
        .send()
        .await
        .expect_err("should reject a checkpoint onto a swap order");
    assert_eq!(
        gmsol_sdk::Error::from(err).anchor_error_code(),
        Some(CoreError::BuilderFeeOrderKindNotAllowed.into()),
    );

    let signature = client
        .close_order(&swap_order)?
        .build()
        .await?
        .send()
        .await?;
    tracing::info!(%swap_order, %signature, "cancelled the swap order");

    // An increase order created without the escrow has no final output
    // token, and so no bucket a fee could ever be paid from.
    let (rpc, bare_order) = client
        .limit_increase(
            store,
            market_token,
            false,
            size,
            price,
            true,
            collateral_amount,
        )
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%bare_order, %signature, "created an increase order without the escrow");

    // The SDK refuses to build the instruction at all, since it reads the mint
    // off the order and there is none to read.
    let err = client
        .set_builder_fee(store, &bare_order, &user, 0, None)
        .await
        .err()
        .ok_or_eyre("the SDK must refuse to build a checkpoint for an order with no fee token")?;
    tracing::info!(%err, "the SDK rejected the order before building");

    // Forcing a mint past that guard reaches the program's own check, which is
    // the one that has to hold whatever the caller does.
    let err = client
        .set_builder_fee(
            store,
            &bare_order,
            &user,
            0,
            Some(
                SetBuilderFeeHint::builder()
                    .market(market)
                    .final_output_token(fbtc.address)
                    .build(),
            ),
        )
        .await?
        .send()
        .await
        .expect_err("should reject a checkpoint onto an order with no final output token");
    assert_eq!(
        gmsol_sdk::Error::from(err).anchor_error_code(),
        Some(CoreError::BuilderFeeFinalOutputTokenNotInitialized.into()),
    );

    let signature = client
        .close_order(&bare_order)?
        .build()
        .await?
        .send()
        .await?;
    tracing::info!(%bare_order, %signature, "cancelled the order without the escrow");

    // The two builder-account cases below need an order that passes everything
    // else.
    deployment
        .mint_or_transfer_to("fBTC", &client.payer(), collateral_amount)
        .await?;
    let (rpc, order) = client
        .limit_increase(
            store,
            market_token,
            false,
            size,
            price,
            true,
            collateral_amount,
        )
        .prepare_final_output_token_escrow(true)
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%order, %signature, "created a fee-eligible limit increase order");

    // A zero-factor checkpoint works even when the builder's ATA is absent.
    keeper.prepare_user(store)?.send_without_preflight().await?;
    let keeper_user = keeper.find_user_address(store, &keeper.payer());
    assert_eq!(
        deployment
            .get_ata_amount(&fbtc.address, &keeper_user)
            .await?,
        None,
        "this case is only meaningful while that claim vault does not exist"
    );

    client
        .set_builder_fee(store, &order, &keeper_user, 0, None)
        .await?
        .send()
        .await?;

    // The controller PDA. The SDK always derives it, so a mismatch has to
    // be built by hand; the one here is the controller of a different mint.
    let wrong_controller =
        find_user_token_controller_address(&user, &usdg.address, client.store_program_id()).0;
    let err = client
        .store_transaction()
        .anchor_accounts(accounts::SetBuilderFee {
            owner: client.payer(),
            store: *store,
            market,
            order,
            builder: user,
            final_output_token: fbtc.address,
            claim_vault: None,
            user_token_controller: wrong_controller,
            token_program: anchor_spl::token::ID,
            event_authority: client.store_event_authority(),
            program: *client.store_program_id(),
        })
        .anchor_args(args::SetBuilderFee { expected_factor: 0 })
        .send()
        .await
        .expect_err("should reject a controller that is not the derived PDA");
    assert_eq!(
        gmsol_sdk::Error::from(err).anchor_error_code(),
        Some(ErrorCode::ConstraintSeeds.into()),
    );

    // Positive control: the same order accepts a valid zero-factor checkpoint.
    let signature = client
        .set_builder_fee(store, &order, &user, 0, None)
        .await?
        .send_without_preflight()
        .await?;
    tracing::info!(%order, %signature, "checkpointed a valid zero factor");

    let signature = client.close_order(&order)?.build().await?.send().await?;
    tracing::info!(%order, %signature, "cancelled the order");

    Ok(())
}

/// A `CollateralToPnlToken` decrease order can carry no nonzero fee.
///
/// That swap type moves the whole collateral-token output into the pnl token
/// before the receive swap runs, so the bucket a fee would be charged from is
/// empty on every such order. A zero factor stays allowed, since it charges
/// nothing and is how a checkpoint gets cleared.
///
/// A decrease order needs a position. Other tests trade as
/// [`Deployment::DEFAULT_USER`] on this market concurrently, so this test uses the
/// exclusive locked user. It takes that lock before the builder fee
/// globals; no other test takes them in the opposite order.
#[tokio::test]
async fn set_builder_fee_rejects_collateral_to_pnl_swap() -> eyre::Result<()> {
    /// One percent, in the market factor unit.
    const CAP: u128 = MARKET_USD_UNIT / 100;

    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("set_builder_fee_rejects_collateral_to_pnl_swap");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let builder = deployment.user_client(Deployment::USER_1)?;
    let store = &deployment.store;
    let oracle = &deployment.oracle();
    let fbtc = deployment.token("fBTC").expect("must exist");

    let market_token = deployment
        .prepare_market(["fBTC", "fBTC", "USDG"], 1_000_011, 6_000_000_000_007, true)
        .await?;

    let owner = deployment.locked_user_client().await?;

    for signature in [
        owner.prepare_user(store)?.send_without_preflight().await?,
        builder
            .prepare_user(store)?
            .send_without_preflight()
            .await?,
    ] {
        tracing::info!(%signature, "prepared a user account");
    }
    let builder_user = builder.find_user_address(store, &builder.payer());
    deployment
        .mint_or_transfer_to("fBTC", &builder_user, 0)
        .await?;

    // Deliberately small: this market is shared with the other order tests and
    // the position opened here is left behind, so it keeps its footprint on
    // open interest and pool balances negligible.
    let collateral_amount = 10_000;
    deployment
        .mint_or_transfer_to("fBTC", &owner.payer(), collateral_amount * 2)
        .await?;

    let size = 100 * MARKET_USD_UNIT;
    let (rpc, increase) = owner
        .market_increase(store, market_token, true, collateral_amount, true, size)
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%increase, %signature, "created the increase order");

    let mut execution = keeper.execute_order(store, oracle, &increase, false)?;
    deployment
        .execute_with_pyth(
            execution
                .add_alt(deployment.common_alt().clone())
                .add_alt(deployment.market_alt().clone()),
            None,
            true,
            true,
        )
        .await?;
    tracing::info!(%increase, "executed the increase order, opening the position");

    // Never executed, only checkpointed onto and then cancelled. A limit order
    // permits the later zero-factor checkpoint after the swap-type rejection.
    let price = 400_000 * MARKET_USD_UNIT / 10u128.pow(fbtc.config.decimals as u32);
    let (rpc, order) = owner
        .limit_decrease(store, market_token, true, size, price, true, 0)
        .decrease_position_swap_type(Some(DecreasePositionSwapType::CollateralToPnlToken))
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%order, %signature, "created a CollateralToPnlToken decrease order");

    deployment
        .with_builder_fee_cap(CAP, async {
            let signature = builder
                .set_builder_fee_factor(store, CAP)?
                .send_without_preflight()
                .await?;
            tracing::info!(%signature, "the builder advertised its factor");

            let err = owner
                .set_builder_fee(store, &order, &builder_user, CAP, None)
                .await?
                .send()
                .await
                .expect_err("should reject a nonzero fee on a CollateralToPnlToken order");
            assert_eq!(
                gmsol_sdk::Error::from(err).anchor_error_code(),
                Some(CoreError::BuilderFeeSwapTypeNotAllowed.into()),
            );

            // The same order accepts a zero factor, which is what keeps the
            // revocation path open on an order that can never carry a fee.
            let signature = builder
                .set_builder_fee_factor(store, 0)?
                .send_without_preflight()
                .await?;
            tracing::info!(%signature, "the builder opted back out");

            let signature = owner
                .set_builder_fee(store, &order, &builder_user, 0, None)
                .await?
                .send_without_preflight()
                .await?;
            tracing::info!(%signature, "checkpointed a zero fee on the same order");

            let checkpointed = owner.order(&order).await?;
            assert_eq!(checkpointed.builder, builder_user);
            assert_eq!(checkpointed.builder_fee_factor, 0);

            Ok::<_, eyre::Report>(())
        })
        .await?;

    let signature = owner.close_order(&order)?.build().await?.send().await?;
    tracing::info!(%order, %signature, "cancelled the decrease order");

    Ok(())
}

/// Executing a fee-bearing order charges the fee.
///
/// The amount follows the factor checkpointed onto the order rather than whatever the builder
/// advertises by the time the order executes; the pending amount recorded on the order, the balance
/// left in the order's escrow and the `BuilderFeeCharged` event all agree; and the order cannot be
/// closed until the fee has been settled into the builder's claim vault.
///
/// Trades as the exclusive locked user: the assertions read an escrow and a claim vault that no
/// concurrently running test may also be moving.
#[tokio::test]
async fn charges_builder_fee_on_execution() -> eyre::Result<()> {
    /// One percent, in the market factor unit.
    const CAP: u128 = MARKET_USD_UNIT / 100;

    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("charges_builder_fee_on_execution");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let builder = deployment.user_client(Deployment::USER_1)?;
    let store = &deployment.store;
    let oracle = &deployment.oracle();
    let fbtc = deployment.token("fBTC").expect("must exist");

    let market_token = deployment
        .prepare_market(["fBTC", "fBTC", "USDG"], 1_000_011, 6_000_000_000_007, true)
        .await?;

    let owner = deployment.locked_user_client().await?;

    for signature in [
        owner.prepare_user(store)?.send_without_preflight().await?,
        builder
            .prepare_user(store)?
            .send_without_preflight()
            .await?,
    ] {
        tracing::info!(%signature, "prepared a user account");
    }

    // The vault settlement pays into. `set_builder_fee` requires it to exist; the balance it starts
    // from is read under the lock below, since this builder is shared with the other builder fee
    // tests and one of them settles into this very vault.
    let builder_user = builder.find_user_address(store, &builder.payer());
    deployment
        .mint_or_transfer_to("fBTC", &builder_user, 0)
        .await?;

    // Deliberately small: this market is shared with the other order tests and the position opened
    // here is left behind, so it keeps its footprint on open interest and pool balances negligible.
    let collateral_amount = 10_000;
    deployment
        .mint_or_transfer_to("fBTC", &owner.payer(), collateral_amount)
        .await?;

    let size = 100 * MARKET_USD_UNIT;

    deployment
        .with_builder_fee_cap(CAP, async {
            let claim_vault_before = deployment
                .get_ata_amount(&fbtc.address, &builder_user)
                .await?
                .ok_or_eyre("the claim vault must exist")?;

            let signature = builder
                .set_builder_fee_factor(store, CAP)?
                .send_without_preflight()
                .await?;
            tracing::info!(%signature, "the builder advertised its factor");

            // The escrow is what makes an increase order fee-eligible: the fee is charged in the
            // final output token and lands in that token's escrow under the order.
            let (rpc, order) = owner
                .market_increase(store, market_token, true, collateral_amount, true, size)
                .prepare_final_output_token_escrow(true)
                .build_with_address()
                .await?;
            let checkpoint = owner
                .set_builder_fee(
                    store,
                    &order,
                    &builder_user,
                    CAP,
                    Some(builder_fee_hint(owner.find_market_address(store, market_token), fbtc.address)),
                )
                .await?;
            let signature = rpc.merge(checkpoint).send_without_preflight().await?;
            tracing::info!(%order, %signature, "created the increase order with its builder fee checkpoint");

            // Whatever the builder advertises from here on must not reach this order. Opting out
            // entirely is the strongest form of that: the charge below is non-zero only if it is
            // computed from the checkpoint rather than from the builder's current factor.
            let signature = builder
                .set_builder_fee_factor(store, 0)?
                .send_without_preflight()
                .await?;
            tracing::info!(%signature, "the builder opted back out after the checkpoint");

            let escrow = owner
                .order(&order)
                .await?
                .tokens
                .final_output_token
                .account()
                .ok_or_eyre("the order must carry a final output token escrow")?;

            let mut execution = keeper.execute_order(store, oracle, &order, false)?;
            deployment
                .execute_with_pyth(
                    execution
                        .add_alt(deployment.common_alt().clone())
                        .add_alt(deployment.market_alt().clone()),
                    None,
                    true,
                    true,
                )
                .await?;
            tracing::info!(%order, "executed the fee-bearing order");

            let executed = owner.order(&order).await?;
            let pending_amount = executed.builder_fee_amount;
            assert_ne!(
                pending_amount, 0,
                "the checkpointed factor must be charged even though the builder now advertises 0"
            );
            assert_eq!(executed.builder, builder_user);

            // The escrow of an increase order receives nothing but the fee, so its whole balance is
            // what settlement has to pay out.
            assert_eq!(
                deployment.get_token_account_amount(&escrow).await?,
                Some(pending_amount),
                "the escrow must hold exactly the amount recorded as pending"
            );

            let charged = last_builder_fee_charged(&keeper, &order).await?;
            assert_eq!(charged.paid_amount, u128::from(pending_amount));
            assert_eq!(
                charged.payable_amount, charged.paid_amount,
                "an increase order errors out rather than charging a partial amount"
            );
            assert_eq!(charged.token, fbtc.address);

            let trade = last_trade_event(&keeper, &order).await?;
            assert_eq!(
                trade.final_output_token, fbtc.address,
                "the increase trade event must identify the builder fee token"
            );
            assert_eq!(
                trade.transfer_out.final_output_token, pending_amount,
                "the trade event must report the fee routed into the final output escrow"
            );

            // The fee is unsettled, so the order is not closable yet.
            let err = owner
                .close_order(&order)?
                .build()
                .await?
                .send()
                .await
                .expect_err("should reject closing an order with an unsettled builder fee");
            assert_eq!(
                gmsol_sdk::Error::from(err).anchor_error_code(),
                Some(CoreError::UnsettledBuilderFee.into()),
            );

            // Settlement is permissionless, so the keeper can do it.
            let signature = keeper
                .settle_builder_fee(store, &order, None)
                .await?
                .send_without_preflight()
                .await?;
            tracing::info!(%order, %signature, "settled the builder fee");

            assert_eq!(
                owner.order(&order).await?.builder_fee_amount,
                0,
                "settlement must clear the pending amount"
            );
            assert_eq!(
                deployment
                    .get_ata_amount(&fbtc.address, &builder_user)
                    .await?,
                Some(claim_vault_before + pending_amount),
                "the settled fee must land in the builder's claim vault"
            );

            // Closable once nothing is pending.
            let signature = owner.close_order(&order)?.build().await?.send().await?;
            tracing::info!(%order, %signature, "closed the settled order");

            Ok::<_, eyre::Report>(())
        })
        .await?;

    Ok(())
}

/// An order whose builder fee was revoked must still be closed by the bundled close.
///
/// Revocation writes the builder key like any other checkpoint (see `set_builder_fee`, which
/// asserts the same pair), so the order is left with `builder` set and `builder_fee_factor` at
/// zero. Nothing is charged, `builder_fee_amount` stays zero, and `CloseOrderV2` therefore
/// accepts the close. Gating the bundled close on the builder's presence rather than on the
/// factor skips a close that works and leaves the order open, with no `settle_builder_fee`
/// command in the CLI to recover it.
///
/// Trades as the exclusive locked user: it executes an order and leaves a position behind.
#[tokio::test]
async fn revoked_builder_fee_still_closes_in_bundle() -> eyre::Result<()> {
    /// One percent, in the market factor unit.
    const CAP: u128 = MARKET_USD_UNIT / 100;

    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("revoked_builder_fee_still_closes_in_bundle");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let store = &deployment.store;
    let oracle = &deployment.oracle();
    let fbtc = deployment.token("fBTC").expect("must exist");

    let market_token = deployment
        .prepare_market(["fBTC", "fBTC", "USDG"], 1_000_011, 6_000_000_000_007, true)
        .await?;

    let owner = deployment.locked_user_client().await?;

    let signature = owner.prepare_user(store)?.send_without_preflight().await?;
    tracing::info!(%signature, "prepared a user account");

    // The revocation checkpoint names the owner's own User Account, which advertises zero.
    // This test also uses its claim vault later, so open it here with a zero mint.
    let owner_user = owner.find_user_address(store, &owner.payer());
    deployment
        .mint_or_transfer_to("fBTC", &owner_user, 0)
        .await?;

    // Deliberately small, for the same reason as the charging test: this market is shared and
    // the position opened here is left behind.
    let collateral_amount = 10_000;
    deployment
        .mint_or_transfer_to("fBTC", &owner.payer(), collateral_amount)
        .await?;

    let size = 100 * MARKET_USD_UNIT;

    deployment
        .with_builder_fee_cap(CAP, async {
            let (rpc, order) = owner
                .market_increase(store, market_token, true, collateral_amount, true, size)
                .prepare_final_output_token_escrow(true)
                .build_with_address()
                .await?;
            // Straight to the revoked state: a zero-advertising account is what clears a
            // checkpoint, and checkpointing one on a fresh order reaches the same pair without
            // needing a paying checkpoint first.
            let checkpoint = owner
                .set_builder_fee(
                    store,
                    &order,
                    &owner_user,
                    0,
                    Some(builder_fee_hint(owner.find_market_address(store, market_token), fbtc.address)),
                )
                .await?;
            let signature = rpc.merge(checkpoint).send_without_preflight().await?;
            tracing::info!(%order, %signature, "created the increase order with a zero-fee checkpoint");

            let checkpointed = owner.order(&order).await?;
            assert_eq!(
                checkpointed.builder, owner_user,
                "the checkpoint must leave the builder set, which is what makes this case"
            );
            assert_eq!(
                checkpointed.builder_fee_factor, 0,
                "the checkpoint must leave nothing payable"
            );

            // The default bundled close, i.e. what the CLI keeper runs.
            let mut execution = keeper.execute_order(store, oracle, &order, false)?;
            deployment
                .execute_with_pyth(
                    execution
                        .add_alt(deployment.common_alt().clone())
                        .add_alt(deployment.market_alt().clone()),
                    None,
                    true,
                    true,
                )
                .await?;
            tracing::info!(%order, "executed the order with the bundled close");

            let trade = last_trade_event(&keeper, &order).await?;
            assert_eq!(
                trade.final_output_token,
                Pubkey::default(),
                "an increase without a builder fee must keep the default final output mint"
            );
            assert_eq!(trade.transfer_out.final_output_token, 0);

            let err = owner
                .order(&order)
                .await
                .err()
                .ok_or_eyre("the bundled close must have closed an order that pays no fee")?;
            assert!(
                matches!(err, gmsol_sdk::Error::NotFound),
                "expected the order account to be absent, got {err:?}"
            );

            Ok::<_, eyre::Report>(())
        })
        .await?;

    Ok(())
}

/// An execution that soft-fails must leave no builder fee recorded on the order.
///
/// The fee is written to the `Order` account part-way through execution, and that account is not
/// revertible: `perform_execution` takes it as a plain `&mut Order`, unlike the position and the
/// markets. When a later step fails and the keeper opted into cancellation, the `TransferOut` that
/// was supposed to fund the fee is discarded while the record survives it, leaving an amount payable
/// out of an escrow nothing was routed into. The order is then refused by every close path until
/// someone calls `settle_builder_fee`, and on the increase path the principal refunded by the same
/// cancellation lands in the very escrow settlement pays from.
///
/// The lever is a decrease order with an unreachable `min_output_amount`, which fails
/// `validate_decrease_output_amounts` after the fee has been recorded, with `should_throw_error`
/// left `false` so the failure lands in the soft-failure arm rather than reverting the transaction.
/// The decrease path is used because that minimum is a parameter the test controls; the increase
/// path reaches the same arm only through a market condition.
///
/// Executes with the bundled close disabled, so the assertion lands on the recorded amount itself
/// rather than on the close guard tripping. Closing is then exercised separately, since being unable
/// to close without an extra settlement is the user-visible half of the defect.
///
/// Trades as the exclusive locked user because it needs a position of its own while other
/// tests trade as [`Deployment::DEFAULT_USER`] on this market concurrently. It takes that
/// lock before the builder fee globals, like `set_builder_fee_rejects_collateral_to_pnl_swap`;
/// no test takes them in the opposite order.
#[tokio::test]
async fn soft_failed_execution_records_no_builder_fee() -> eyre::Result<()> {
    /// One percent, in the market factor unit.
    const CAP: u128 = MARKET_USD_UNIT / 100;

    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("soft_failed_execution_records_no_builder_fee");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let builder = deployment.user_client(Deployment::USER_1)?;
    let store = &deployment.store;
    let oracle = &deployment.oracle();
    let fbtc = deployment.token("fBTC").expect("must exist");

    let market_token = deployment
        .prepare_market(["fBTC", "fBTC", "USDG"], 1_000_011, 6_000_000_000_007, true)
        .await?;

    let owner = deployment.locked_user_client().await?;

    for signature in [
        owner.prepare_user(store)?.send_without_preflight().await?,
        builder
            .prepare_user(store)?
            .send_without_preflight()
            .await?,
    ] {
        tracing::info!(%signature, "prepared a user account");
    }

    // This positive-factor checkpoint requires the claim vault even though nothing is settled here.
    let builder_user = builder.find_user_address(store, &builder.payer());
    deployment
        .mint_or_transfer_to("fBTC", &builder_user, 0)
        .await?;

    // Deliberately small: this market is shared with the other order tests and the position opened
    // here is left behind, so it keeps its footprint on open interest and pool balances negligible.
    let collateral_amount = 10_000;
    deployment
        .mint_or_transfer_to("fBTC", &owner.payer(), collateral_amount * 2)
        .await?;

    let size = 100 * MARKET_USD_UNIT;
    let (rpc, increase) = owner
        .market_increase(store, market_token, true, collateral_amount, true, size)
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%increase, %signature, "created the increase order");

    let mut execution = keeper.execute_order(store, oracle, &increase, false)?;
    deployment
        .execute_with_pyth(
            execution
                .add_alt(deployment.common_alt().clone())
                .add_alt(deployment.market_alt().clone()),
            None,
            true,
            true,
        )
        .await?;
    tracing::info!(%increase, "executed the increase order, opening the position");

    // A full close, so the whole collateral is released and the fee computed from the executed size
    // is comfortably covered by the output amount it is clamped against. The minimum output is what
    // makes the execution fail, after that fee has been recorded. The swap type is left at its
    // default: `CollateralToPnlToken` is refused a non-zero checkpoint outright.
    deployment
        .with_builder_fee_cap(CAP, async {
            let signature = builder
                .set_builder_fee_factor(store, CAP)?
                .send_without_preflight()
                .await?;
            tracing::info!(%signature, "the builder advertised its factor");

            let (rpc, order) = owner
                .market_decrease(store, market_token, true, 0, true, size)
                .min_output_amount(u128::MAX)
                .build_with_address()
                .await?;
            let checkpoint = owner
                .set_builder_fee(
                    store,
                    &order,
                    &builder_user,
                    CAP,
                    Some(builder_fee_hint(owner.find_market_address(store, market_token), fbtc.address)),
                )
                .await?;
            let signature = rpc.merge(checkpoint).send_without_preflight().await?;
            tracing::info!(%order, %signature, "created the decrease order with its builder fee checkpoint");

            let before = owner.order(&order).await?;
            assert_eq!(before.builder_fee_factor, CAP);
            let recorded_before = before.builder_fee_amount;

            // `true` opts into cancellation, which is what routes the failure into the soft-failure
            // arm instead of reverting the whole transaction and with it the record.
            let mut execution = keeper.execute_order(store, oracle, &order, true)?;
            deployment
                .execute_with_pyth(
                    execution
                        .close(false)
                        .add_alt(deployment.common_alt().clone())
                        .add_alt(deployment.market_alt().clone()),
                    None,
                    true,
                    true,
                )
                .await?;
            tracing::info!(%order, "executed the decrease order, which must have soft-failed");

            let executed = owner.order(&order).await?;

            // Without this the test would also pass on a successful execution that happened to
            // charge nothing, which is the one way it could go quietly vacuous.
            assert!(
                matches!(executed.header.action_state()?, ActionState::Cancelled),
                "the execution must have failed and cancelled the order, not completed it"
            );

            assert_eq!(
                executed.builder_fee_amount, recorded_before,
                "a discarded execution must leave the recorded builder fee untouched"
            );

            // The event half of the same defect, reported externally on #433. `BuilderFeeCharged`
            // used to be emitted where the fee was computed, several fallible steps above the
            // record, and `emit_cpi` is a self-CPI: once it returns, the event is in the
            // transaction, and the soft-failure arm commits that transaction rather than reverting
            // it. So a discarded execution announced a charge the order never recorded. Measured
            // before the fix, this returned payable/paid `(13, 13)` against a recorded 0.
            let (charged, total) = builder_fee_charged_count(&keeper, &order).await?;
            assert!(
                total > 0,
                "read no events at all from the cancelled execution, so the absence asserted \
                 below would prove nothing"
            );
            assert_eq!(
                charged, 0,
                "a discarded execution must not announce a builder fee charge"
            );

            // The other half of the defect: the close guard refuses any order carrying a recorded
            // fee, so before the fix this order could not be closed until it had been settled.
            let signature = owner.close_order(&order)?.build().await?.send().await?;
            tracing::info!(%order, %signature, "closed the cancelled order without settling anything");

            let signature = builder
                .set_builder_fee_factor(store, 0)?
                .send_without_preflight()
                .await?;
            tracing::info!(%signature, "the builder opted back out");

            Ok::<_, eyre::Report>(())
        })
        .await?;

    Ok(())
}

/// A decrease order that executes successfully must record the builder fee it charged.
///
/// The counterpart to [`soft_failed_execution_records_no_builder_fee`]. That test pins the failure
/// path, where nothing may be recorded; this one pins the success path through the same code, where
/// the amount has to survive. Only the pair is a real check: an assertion that a soft failure
/// records zero is equally satisfied by a decrease path that records nothing at all, so moving where
/// the fee is written to the order could pay builders nothing on every decrease order and still
/// leave the suite green.
///
/// The increase path already has both halves (`charges_builder_fee_on_execution` is its success
/// half). The decrease path had only the zero.
///
/// The bundled close is left enabled, which is the realistic keeper path: the checkpointed factor is
/// non-zero, so the close guard skips it and the order survives execution carrying the fee. That is
/// the same gate `revoked_builder_fee_still_closes_in_bundle` covers from the other side.
///
/// Trades as the exclusive locked user: it needs a position of its own, and it takes that lock
/// before the builder fee globals, matching the tests above; no test takes them in the opposite
/// order.
#[tokio::test]
async fn decrease_execution_records_builder_fee() -> eyre::Result<()> {
    /// One percent, in the market factor unit.
    const CAP: u128 = MARKET_USD_UNIT / 100;

    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("decrease_execution_records_builder_fee");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let builder = deployment.user_client(Deployment::USER_1)?;
    let store = &deployment.store;
    let oracle = &deployment.oracle();
    let fbtc = deployment.token("fBTC").expect("must exist");

    let market_token = deployment
        .prepare_market(["fBTC", "fBTC", "USDG"], 1_000_011, 6_000_000_000_007, true)
        .await?;

    let owner = deployment.locked_user_client().await?;

    for signature in [
        owner.prepare_user(store)?.send_without_preflight().await?,
        builder
            .prepare_user(store)?
            .send_without_preflight()
            .await?,
    ] {
        tracing::info!(%signature, "prepared a user account");
    }

    // `set_builder_fee` requires the claim vault to exist, and settlement below pays into it.
    let builder_user = builder.find_user_address(store, &builder.payer());
    deployment
        .mint_or_transfer_to("fBTC", &builder_user, 0)
        .await?;

    // Deliberately small: this market is shared with the other order tests, so the position opened
    // here keeps its footprint on open interest and pool balances negligible. It is closed again by
    // the decrease order below.
    let collateral_amount = 10_000;
    deployment
        .mint_or_transfer_to("fBTC", &owner.payer(), collateral_amount * 2)
        .await?;

    let size = 100 * MARKET_USD_UNIT;
    let (rpc, increase) = owner
        .market_increase(store, market_token, true, collateral_amount, true, size)
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%increase, %signature, "created the increase order");

    let mut execution = keeper.execute_order(store, oracle, &increase, false)?;
    deployment
        .execute_with_pyth(
            execution
                .add_alt(deployment.common_alt().clone())
                .add_alt(deployment.market_alt().clone()),
            None,
            true,
            true,
        )
        .await?;
    tracing::info!(%increase, "executed the increase order, opening the position");

    // A full close, so the whole collateral is released and the fee computed from the executed size
    // is comfortably covered by the output amount it is clamped against. The minimum output is left
    // at its default, which is the only thing separating this from the soft-failure case.
    deployment
        .with_builder_fee_cap(CAP, async {
            let signature = builder
                .set_builder_fee_factor(store, CAP)?
                .send_without_preflight()
                .await?;
            tracing::info!(%signature, "the builder advertised its factor");

            let (rpc, order) = owner
                .market_decrease(store, market_token, true, 0, true, size)
                .build_with_address()
                .await?;
            let checkpoint = owner
                .set_builder_fee(
                    store,
                    &order,
                    &builder_user,
                    CAP,
                    Some(builder_fee_hint(owner.find_market_address(store, market_token), fbtc.address)),
                )
                .await?;
            let signature = rpc.merge(checkpoint).send_without_preflight().await?;
            tracing::info!(%order, %signature, "created the decrease order with its builder fee checkpoint");

            let claim_vault_before = deployment
                .get_ata_amount(&fbtc.address, &builder_user)
                .await?
                .ok_or_eyre("the claim vault must exist")?;

            // `false` throws on an execution error instead of cancelling, so a failure here is loud
            // rather than turning into the neighbouring test's scenario.
            let mut execution = keeper.execute_order(store, oracle, &order, false)?;
            deployment
                .execute_with_pyth(
                    execution
                        .add_alt(deployment.common_alt().clone())
                        .add_alt(deployment.market_alt().clone()),
                    None,
                    true,
                    true,
                )
                .await?;
            tracing::info!(%order, "executed the decrease order");

            let executed = owner.order(&order).await?;

            // Without this the non-zero assertion below could be met by an order that never
            // executed at all, which is the one way this could go quietly vacuous.
            assert!(
                matches!(executed.header.action_state()?, ActionState::Completed),
                "the execution must have completed, not been cancelled"
            );

            let pending_amount = executed.builder_fee_amount;
            assert_ne!(
                pending_amount, 0,
                "a decrease execution that succeeded must record the fee it charged"
            );
            assert_eq!(executed.builder, builder_user);

            // The event is emitted where the fee is computed and the record is written at the end of
            // the execution, so these two agreeing is a check on the amount surviving the distance
            // between them, not a restatement.
            let charged = last_builder_fee_charged(&keeper, &order).await?;
            assert_eq!(
                charged.paid_amount,
                u128::from(pending_amount),
                "the recorded amount must be the one the event reported as paid"
            );
            assert_eq!(charged.token, fbtc.address);

            // The recorded fee blocks the close until it is settled, same as on the increase path.
            let err = owner
                .close_order(&order)?
                .build()
                .await?
                .send()
                .await
                .expect_err("should reject closing an order with an unsettled builder fee");
            assert_eq!(
                gmsol_sdk::Error::from(err).anchor_error_code(),
                Some(CoreError::UnsettledBuilderFee.into()),
            );

            let signature = keeper
                .settle_builder_fee(store, &order, None)
                .await?
                .send_without_preflight()
                .await?;
            tracing::info!(%order, %signature, "settled the builder fee");

            assert_eq!(
                owner.order(&order).await?.builder_fee_amount,
                0,
                "settlement must clear the pending amount"
            );
            assert_eq!(
                deployment
                    .get_ata_amount(&fbtc.address, &builder_user)
                    .await?,
                Some(claim_vault_before + pending_amount),
                "the settled fee must land in the builder's claim vault"
            );

            // Closable once nothing is pending.
            let signature = owner.close_order(&order)?.build().await?.send().await?;
            tracing::info!(%order, %signature, "closed the settled order");

            let signature = builder
                .set_builder_fee_factor(store, 0)?
                .send_without_preflight()
                .await?;
            tracing::info!(%signature, "the builder opted back out");

            Ok::<_, eyre::Report>(())
        })
        .await?;

    Ok(())
}

/// `settle_builder_fee` is buildable and succeeds as a no-op on an order whose final output token
/// escrow was never initialized.
///
/// This case was previously **unconstructible**: the accounts struct required `final_output_token`
/// and `escrow`, and the SDK refused before building anything with "order has no final output
/// token". So the handler's own doc comment, which promises the call is "safe to call in any order
/// state", was not true for exactly the orders that need it least and hit it most: a keeper
/// composing execute + settle + close settles blindly.
#[tokio::test]
async fn settle_builder_fee_is_a_no_op_without_escrow() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("settle_builder_fee_no_escrow");
    let _enter = span.enter();

    let store = &deployment.store;
    let fbtc = deployment.token("fBTC").expect("must exist");

    let market_token = deployment
        .prepare_market(["fBTC", "fBTC", "USDG"], 1_000_011, 6_000_000_000_007, true)
        .await?;

    // Trades as the exclusive locked user rather than `DEFAULT_USER`. Every test in this module
    // mints into and spends from that shared balance with no lock over it, so adding two more
    // consumers of it made the documented `0x1` InsufficientFunds contention fire on order
    // creation, alternating between these two tests across three runs.
    let client = deployment.locked_user_client().await?;

    let collateral_amount = 100_000;
    deployment
        .mint_or_transfer_to("fBTC", &client.payer(), collateral_amount)
        .await?;

    // `false` leaves the final output token escrow uninitialized, the same shape
    // `increase_order_without_escrow_leaves_final_output_token_uninitialized` asserts.
    let size = 5_000 * MARKET_USD_UNIT;
    let price = 400_000 * MARKET_USD_UNIT / 10u128.pow(fbtc.config.decimals as u32);
    let (rpc, order) = client
        .limit_increase(
            store,
            market_token,
            false,
            size,
            price,
            true,
            collateral_amount,
        )
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%order, %signature, "created an order with no final output token escrow");

    let before = client.order(&order).await?;
    assert!(
        before.tokens.final_output_token.token_and_account().is_none(),
        "the fixture must produce an order with no final output token, otherwise this test is vacuous"
    );
    assert_eq!(
        before.builder_fee_amount, 0,
        "an order that never had a builder must record no fee"
    );

    // The assertion is that this builds at all: the SDK used to error here.
    let signature = client
        .settle_builder_fee(store, &order, None)
        .await?
        .send()
        .await?;
    tracing::info!(%order, %signature, "settled a builder fee on an order with no escrow");

    let after = client.order(&order).await?;
    assert_eq!(
        after.builder_fee_amount, 0,
        "a no-op settlement must not touch the recorded amount"
    );
    assert_eq!(
        after.header.action_state()?,
        before.header.action_state()?,
        "a no-op settlement must not change the order's state"
    );

    let signature = client.close_order(&order)?.build().await?.send().await?;
    tracing::info!(%order, %signature, "closed the order after the no-op settlement");

    Ok(())
}

/// The other half of the no-op: an order that **does** have the escrow but has no builder, so its
/// recorded fee is zero.
///
/// Separate from the case above because the two fail differently if the predicate is ever changed
/// from the recorded amount to the presence of a builder: this one would still build and start
/// touching accounts, while the other would not build at all.
#[tokio::test]
async fn settle_builder_fee_is_a_no_op_with_escrow_and_zero_fee() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("settle_builder_fee_zero_fee");
    let _enter = span.enter();

    let store = &deployment.store;
    let fbtc = deployment.token("fBTC").expect("must exist");

    let market_token = deployment
        .prepare_market(["fBTC", "fBTC", "USDG"], 1_000_011, 6_000_000_000_007, true)
        .await?;

    // Trades as the exclusive locked user rather than `DEFAULT_USER`. Every test in this module
    // mints into and spends from that shared balance with no lock over it, so adding two more
    // consumers of it made the documented `0x1` InsufficientFunds contention fire on order
    // creation, alternating between these two tests across three runs.
    let client = deployment.locked_user_client().await?;

    let collateral_amount = 100_000;
    deployment
        .mint_or_transfer_to("fBTC", &client.payer(), collateral_amount)
        .await?;

    // The escrow is opted into with `prepare_final_output_token_escrow`, not through any of the
    // positional arguments; without that call the order comes out with the slot uninitialized,
    // which is the previous test's fixture rather than this one's.
    let size = 5_000 * MARKET_USD_UNIT;
    let price = 400_000 * MARKET_USD_UNIT / 10u128.pow(fbtc.config.decimals as u32);
    let (rpc, order) = client
        .limit_increase(
            store,
            market_token,
            false,
            size,
            price,
            true,
            collateral_amount,
        )
        .prepare_final_output_token_escrow(true)
        .build_with_address()
        .await?;
    let signature = rpc.send().await?;
    tracing::info!(%order, %signature, "created an order with an escrow and no builder");

    let before = client.order(&order).await?;
    assert!(
        before.tokens.final_output_token.token_and_account().is_some(),
        "the fixture must produce an order that has the escrow, otherwise this duplicates the previous test"
    );
    assert_eq!(before.builder_fee_amount, 0, "no builder means no fee");

    let signature = client
        .settle_builder_fee(store, &order, None)
        .await?
        .send()
        .await?;
    tracing::info!(%order, %signature, "settled a builder fee on an order with a zero fee");

    let after = client.order(&order).await?;
    assert_eq!(
        after.builder_fee_amount, 0,
        "a no-op settlement must not touch the recorded amount"
    );

    let signature = client.close_order(&order)?.build().await?.send().await?;
    tracing::info!(%order, %signature, "closed the order after the no-op settlement");

    Ok(())
}

/// A `settle_builder_fee` built while the order is still pending must succeed once the order has
/// been executed.
///
/// The fee is recorded by the execution, so the order a settlement is built from records no amount
/// yet. The settlement used to be built without its accounts for that reason, and then reverted
/// with `TokenMintNotProvided` once the amount turned non-zero. Which accounts it carries is decided
/// when it is built, and what it checks when it lands, so landing it in a later transaction exercises
/// the same mismatch as landing it after an execution earlier in the same one: the program reads the
/// amount at landing time either way.
///
/// Trades as the exclusive locked user, and takes that lock before the builder fee globals, like
/// the other tests that execute a fee-bearing order.
#[tokio::test]
async fn settle_built_before_execution_succeeds_after_it() -> eyre::Result<()> {
    /// One percent, in the market factor unit.
    const CAP: u128 = MARKET_USD_UNIT / 100;

    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("settle_built_before_execution_succeeds_after_it");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let builder = deployment.user_client(Deployment::USER_1)?;
    let store = &deployment.store;
    let oracle = &deployment.oracle();
    let fbtc = deployment.token("fBTC").expect("must exist");

    let market_token = deployment
        .prepare_market(["fBTC", "fBTC", "USDG"], 1_000_011, 6_000_000_000_007, true)
        .await?;

    let owner = deployment.locked_user_client().await?;

    for signature in [
        owner.prepare_user(store)?.send_without_preflight().await?,
        builder
            .prepare_user(store)?
            .send_without_preflight()
            .await?,
    ] {
        tracing::info!(%signature, "prepared a user account");
    }

    // The vault settlement pays into; `set_builder_fee` requires it to exist.
    let builder_user = builder.find_user_address(store, &builder.payer());
    deployment
        .mint_or_transfer_to("fBTC", &builder_user, 0)
        .await?;

    let collateral_amount = 10_000;
    deployment
        .mint_or_transfer_to("fBTC", &owner.payer(), collateral_amount)
        .await?;

    let size = 100 * MARKET_USD_UNIT;

    deployment
        .with_builder_fee_cap(CAP, async {
            let claim_vault_before = deployment
                .get_ata_amount(&fbtc.address, &builder_user)
                .await?
                .ok_or_eyre("the claim vault must exist")?;

            let signature = builder
                .set_builder_fee_factor(store, CAP)?
                .send_without_preflight()
                .await?;
            tracing::info!(%signature, "the builder advertised its factor");

            let (rpc, order) = owner
                .market_increase(store, market_token, true, collateral_amount, true, size)
                .prepare_final_output_token_escrow(true)
                .build_with_address()
                .await?;
            let checkpoint = owner
                .set_builder_fee(
                    store,
                    &order,
                    &builder_user,
                    CAP,
                    Some(builder_fee_hint(owner.find_market_address(store, market_token), fbtc.address)),
                )
                .await?;
            let signature = rpc.merge(checkpoint).send_without_preflight().await?;
            tracing::info!(%order, %signature, "created the increase order with its builder fee checkpoint");

            // Built now, while nothing has been charged: this is the read a keeper composing
            // execute and settle has to work from.
            let pending = owner.order(&order).await?;
            assert_eq!(
                pending.builder_fee_amount, 0,
                "nothing may be recorded before the execution"
            );
            assert_eq!(pending.builder, builder_user);
            assert_ne!(pending.builder_fee_factor, 0);
            let settle = keeper.settle_builder_fee(store, &order, None).await?;

            let mut execution = keeper.execute_order(store, oracle, &order, false)?;
            deployment
                .execute_with_pyth(
                    execution
                        .add_alt(deployment.common_alt().clone())
                        .add_alt(deployment.market_alt().clone()),
                    None,
                    true,
                    true,
                )
                .await?;
            let executed = owner.order(&order).await?;
            let pending_amount = executed.builder_fee_amount;
            assert_ne!(
                pending_amount, 0,
                "the execution must have recorded the fee after the settlement was built"
            );

            // Before the fix this fails with `TokenMintNotProvided`: the instruction was built
            // without the accounts, and the amount it reads on landing is no longer zero.
            let signature = settle.send_without_preflight().await?;
            tracing::info!(%order, %signature, "landed the settlement built before the execution");

            assert_eq!(
                owner.order(&order).await?.builder_fee_amount,
                0,
                "settlement must clear the pending amount"
            );
            assert_eq!(
                deployment
                    .get_ata_amount(&fbtc.address, &builder_user)
                    .await?,
                Some(claim_vault_before + pending_amount),
                "the settled fee must land in the builder's claim vault"
            );

            let signature = owner.close_order(&order)?.build().await?.send().await?;
            tracing::info!(%order, %signature, "closed the settled order");

            Ok::<_, eyre::Report>(())
        })
        .await?;

    Ok(())
}

/// An execution with a settlement transaction appended after it, so that both land in one
/// transaction.
///
/// The settlement is pushed as a mergeable group after everything the execution builds, which is
/// what `Surround::post_transaction` does, and the bundle then packs it into the execution's own
/// transaction when it fits. It stays after the execution, so it runs once the fee is recorded.
/// The oracle wrapper needs the price-consumer side as well, which is forwarded untouched.
struct ExecuteThenSettle<'a> {
    execute: ExecuteOrderBuilder<'a, SignerRef>,
    settle: TransactionBuilder<'a, SignerRef>,
}

impl PullOraclePriceConsumer for ExecuteThenSettle<'_> {
    async fn feed_ids(&mut self) -> gmsol_sdk::Result<FeedIds> {
        self.execute.feed_ids().await
    }

    fn process_feeds(
        &mut self,
        provider: PriceProviderKind,
        map: FeedAddressMap,
    ) -> gmsol_sdk::Result<()> {
        self.execute.process_feeds(provider, map)
    }
}

impl<'a> MakeBundleBuilder<'a, SignerRef> for ExecuteThenSettle<'a> {
    async fn build_with_options(
        &mut self,
        options: BundleOptions,
    ) -> gmsol_solana_utils::Result<BundleBuilder<'a, SignerRef>> {
        let mut bundle = self.execute.build_with_options(options).await?;
        bundle.push(self.settle.clone())?;
        Ok(bundle)
    }
}

/// Read the builder fee events of the most recent transaction touching `order`.
///
/// Both come from that one transaction, so a caller finding the two together has found them in the
/// same transaction. When the settlement is sent separately the last transaction carries only the
/// settlement event.
async fn last_builder_fee_events(
    client: &Client<SignerRef>,
    order: &Pubkey,
) -> eyre::Result<(Option<BuilderFeeCharged>, Option<BuilderFeeSettled>)> {
    let slot = client.get_slot(None).await?;
    let events = client
        .last_order_events(order, slot, CommitmentConfig::confirmed())
        .await?;
    eyre::ensure!(
        !events.is_empty(),
        "no events were read, so nothing can be concluded"
    );

    let mut charged = None;
    let mut settled = None;
    for event in events {
        match event {
            GMSOLCPIEvent::BuilderFeeCharged(event) => charged = Some(event),
            GMSOLCPIEvent::BuilderFeeSettled(event) => settled = Some(event),
            _ => {}
        }
    }
    Ok((charged, settled))
}

/// Execution and settlement of a fee-bearing order in a single transaction.
///
/// The settlement is built while the order is pending, when nothing is recorded yet, and placed
/// after the execution in the same transaction. The execution records the fee, then the
/// settlement, which reads the recorded amount when it runs, moves it to the builder. Before the
/// settlement carried its accounts for a builder that can still be charged, it was built without
/// them for this very reason and the whole transaction, execution included, reverted with
/// `TokenMintNotProvided`.
///
/// That both instructions share a transaction is asserted from the events: the most recent
/// transaction touching the order carries `BuilderFeeCharged` and `BuilderFeeSettled` together.
///
/// Trades as the exclusive locked user, and takes that lock before the builder fee globals, like
/// the other tests that execute a fee-bearing order.
#[tokio::test]
async fn execute_and_settle_in_one_transaction() -> eyre::Result<()> {
    /// One percent, in the market factor unit.
    const CAP: u128 = MARKET_USD_UNIT / 100;

    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("execute_and_settle_in_one_transaction");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let builder = deployment.user_client(Deployment::USER_1)?;
    let store = &deployment.store;
    let oracle = &deployment.oracle();
    let fbtc = deployment.token("fBTC").expect("must exist");

    let market_token = deployment
        .prepare_market(["fBTC", "fBTC", "USDG"], 1_000_011, 6_000_000_000_007, true)
        .await?;

    let owner = deployment.locked_user_client().await?;

    for signature in [
        owner.prepare_user(store)?.send_without_preflight().await?,
        builder
            .prepare_user(store)?
            .send_without_preflight()
            .await?,
    ] {
        tracing::info!(%signature, "prepared a user account");
    }

    // The vault settlement pays into; `set_builder_fee` requires it to exist.
    let builder_user = builder.find_user_address(store, &builder.payer());
    deployment
        .mint_or_transfer_to("fBTC", &builder_user, 0)
        .await?;

    let collateral_amount = 10_000;
    deployment
        .mint_or_transfer_to("fBTC", &owner.payer(), collateral_amount)
        .await?;

    let size = 100 * MARKET_USD_UNIT;

    deployment
        .with_builder_fee_cap(CAP, async {
            // Read under the lock, since this builder is shared with the other builder fee tests
            // and some of them settle into this very vault.
            let claim_vault_before = deployment
                .get_ata_amount(&fbtc.address, &builder_user)
                .await?
                .ok_or_eyre("the claim vault must exist")?;

            let signature = builder
                .set_builder_fee_factor(store, CAP)?
                .send_without_preflight()
                .await?;
            tracing::info!(%signature, "the builder advertised its factor");

            let (rpc, order) = owner
                .market_increase(store, market_token, true, collateral_amount, true, size)
                .prepare_final_output_token_escrow(true)
                .build_with_address()
                .await?;
            let checkpoint = owner
                .set_builder_fee(
                    store,
                    &order,
                    &builder_user,
                    CAP,
                    Some(builder_fee_hint(owner.find_market_address(store, market_token), fbtc.address)),
                )
                .await?;
            let signature = rpc.merge(checkpoint).send_without_preflight().await?;
            tracing::info!(%order, %signature, "created the increase order with its builder fee checkpoint");

            let pending = owner.order(&order).await?;
            assert_eq!(
                pending.builder_fee_amount, 0,
                "nothing may be recorded before the execution"
            );
            assert_ne!(pending.builder_fee_factor, 0);
            let escrow = pending
                .tokens
                .final_output_token
                .account()
                .ok_or_eyre("the order must carry a final output token escrow")?;

            // Built now, from the pending order: this is exactly the read a keeper composing the
            // two into one transaction has to work from.
            let settle = keeper.settle_builder_fee(store, &order, None).await?;

            let mut execution = keeper.execute_order(store, oracle, &order, false)?;
            execution
                .add_alt(deployment.common_alt().clone())
                .add_alt(deployment.market_alt().clone());
            let mut execute_and_settle = ExecuteThenSettle {
                execute: execution,
                settle,
            };
            deployment
                .execute_with_pyth(&mut execute_and_settle, None, true, true)
                .await?;
            tracing::info!(%order, "executed the order and settled its fee in one transaction");

            // The two events come from the most recent transaction touching the order, so finding
            // both is finding both in the same transaction.
            let (charged, settled) = last_builder_fee_events(&keeper, &order).await?;
            let charged = charged
                .ok_or_eyre("the execution transaction must carry the `BuilderFeeCharged` event")?;
            let settled = settled.ok_or_eyre(
                "the same transaction must carry `BuilderFeeSettled`; the settlement did not land in the execution transaction",
            )?;

            let paid = u64::try_from(charged.paid_amount)?;
            assert_ne!(paid, 0, "the fee must have been charged");
            assert_eq!(settled.order, order);
            assert_eq!(settled.builder, builder_user);
            assert_eq!(settled.token, fbtc.address);
            assert_eq!(
                settled.recorded_amount, paid,
                "the settlement must have seen the amount the execution recorded"
            );
            assert_eq!(
                settled.settled_amount, paid,
                "the whole recorded amount must have been paid out"
            );

            assert_eq!(
                owner.order(&order).await?.builder_fee_amount,
                0,
                "no builder fee may be left outstanding"
            );
            assert_eq!(
                deployment
                    .get_ata_amount(&fbtc.address, &builder_user)
                    .await?,
                Some(claim_vault_before + paid),
                "the claim vault must have grown by exactly the fee"
            );
            assert_eq!(
                deployment.get_token_account_amount(&escrow).await?,
                Some(0),
                "the escrow of an increase order holds nothing but the fee, so it must be empty"
            );

            // Nothing is owed any more, so the order closes.
            let signature = owner.close_order(&order)?.build().await?.send().await?;
            tracing::info!(%order, %signature, "closed the settled order");

            Ok::<_, eyre::Report>(())
        })
        .await?;

    Ok(())
}

/// A revoked checkpoint keeps its builder, charges nothing, and does not need the builder to have a
/// claim vault, so `settle_builder_fee` for it must stay account-less and succeed as a no-op.
///
/// The builder has a fresh, separately funded owner and a real User account. Its claim vault is
/// deliberately absent, as the precondition below verifies. A settlement that attached the vault
/// for every order with a builder would fail because the program validates every supplied account.
/// Revocation only requires the vault for a non-zero factor.
///
/// Executes with the bundled close disabled, so the settlement is exercised after the execution as
/// well, then closes by hand.
///
/// Trades as the exclusive locked user.
#[tokio::test]
async fn revoked_order_settles_as_a_no_op_without_a_claim_vault() -> eyre::Result<()> {
    /// One percent, in the market factor unit.
    const CAP: u128 = MARKET_USD_UNIT / 100;

    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("revoked_order_settles_as_a_no_op_without_a_claim_vault");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let store = &deployment.store;
    let oracle = &deployment.oracle();
    let fbtc = deployment.token("fBTC").expect("must exist");

    let market_token = deployment
        .prepare_market(["fBTC", "fBTC", "USDG"], 1_000_011, 6_000_000_000_007, true)
        .await?;

    let owner = deployment.locked_user_client().await?;
    let zero_advertiser = deployment.funded_client().await?;

    for signature in [
        owner.prepare_user(store)?.send_without_preflight().await?,
        zero_advertiser
            .prepare_user(store)?
            .send_without_preflight()
            .await?,
    ] {
        tracing::info!(%signature, "prepared a user account");
    }

    // No fBTC is minted to this builder's User PDA.
    let zero_user = zero_advertiser.find_user_address(store, &zero_advertiser.payer());
    assert_eq!(
        deployment.get_ata_amount(&fbtc.address, &zero_user).await?,
        None,
        "the fixture needs a builder without a claim vault, otherwise this test is vacuous"
    );

    let collateral_amount = 10_000;
    deployment
        .mint_or_transfer_to("fBTC", &owner.payer(), collateral_amount)
        .await?;

    let size = 100 * MARKET_USD_UNIT;

    deployment
        .with_builder_fee_cap(CAP, async {
            let (rpc, order) = owner
                .market_increase(store, market_token, true, collateral_amount, true, size)
                .prepare_final_output_token_escrow(true)
                .build_with_address()
                .await?;
            let checkpoint = owner
                .set_builder_fee(
                    store,
                    &order,
                    &zero_user,
                    0,
                    Some(builder_fee_hint(owner.find_market_address(store, market_token), fbtc.address)),
                )
                .await?;
            let signature = rpc.merge(checkpoint).send_without_preflight().await?;
            tracing::info!(%order, %signature, "created the increase order with a revoked checkpoint");

            let revoked = owner.order(&order).await?;
            assert_eq!(revoked.builder, zero_user, "the builder stays set");
            assert_eq!(revoked.builder_fee_factor, 0, "and nothing is payable");

            // Pending, builder set, no vault: must build account-less and land as a no-op.
            let signature = keeper
                .settle_builder_fee(store, &order, None)
                .await?
                .send_without_preflight()
                .await?;
            tracing::info!(%order, %signature, "settled the revoked order while pending");

            let mut execution = keeper.execute_order(store, oracle, &order, false)?;
            execution.close(false);
            deployment
                .execute_with_pyth(
                    execution
                        .add_alt(deployment.common_alt().clone())
                        .add_alt(deployment.market_alt().clone()),
                    None,
                    true,
                    true,
                )
                .await?;
            assert_eq!(
                owner.order(&order).await?.builder_fee_amount,
                0,
                "a revoked checkpoint must charge nothing"
            );

            let signature = keeper
                .settle_builder_fee(store, &order, None)
                .await?
                .send_without_preflight()
                .await?;
            tracing::info!(%order, %signature, "settled the revoked order after execution");
            assert_eq!(
                deployment
                    .get_ata_amount(&fbtc.address, &zero_user)
                    .await?,
                None,
                "settling a revoked order must not create or touch a claim vault"
            );

            let signature = owner.close_order(&order)?.build().await?.send().await?;
            tracing::info!(%order, %signature, "closed the revoked order");

            Ok::<_, eyre::Report>(())
        })
        .await?;

    Ok(())
}
