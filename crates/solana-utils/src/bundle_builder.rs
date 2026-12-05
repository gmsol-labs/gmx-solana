use std::{collections::HashMap, ops::Deref};

use futures_util::{stream::FuturesOrdered, FutureExt, StreamExt};
use solana_client::{
    nonblocking::rpc_client::RpcClient, rpc_client::SerializableTransaction,
    rpc_config::RpcSendTransactionConfig,
};
use solana_sdk::{
    commitment_config::CommitmentConfig, hash::Hash, message::VersionedMessage,
    packet::PACKET_DATA_SIZE, pubkey::Pubkey, signature::Signature, signer::Signer,
    transaction::VersionedTransaction,
};
use solana_transaction_status::UiTransactionEncoding;

use crate::{
    address_lookup_table::AddressLookupTables,
    client::SendAndConfirm,
    cluster::Cluster,
    instruction_group::{AtomicGroupOptions, ComputeBudgetOptions, ParallelGroupOptions},
    signer::TransactionSigners,
    transaction_builder::{default_before_sign, TransactionBuilder},
    transaction_group::TransactionGroupOptions,
    transaction_v1::{
        Message as V1Message, Transaction as V1Transaction,
        TransactionOptions as V1TransactionOptions, MAX_INSTRUCTIONS as V1_MAX_INSTRUCTIONS,
        MAX_TRANSACTION_SIZE as V1_MAX_TRANSACTION_SIZE,
    },
    utils::{inspect_transaction, WithSlot},
    AtomicGroup, ParallelGroup, TransactionGroup,
};

const TRANSACTION_SIZE_LIMIT: usize = PACKET_DATA_SIZE;
/// Default max instruction for one transaction.
pub const DEFAULT_MAX_INSTRUCTIONS_FOR_ONE_TX: usize = 14;

/// Bundle Options.
#[derive(Debug, Clone)]
pub struct BundleOptions {
    /// Whether to force one transaction.
    pub force_one_transaction: bool,
    /// Max packet size.
    pub max_packet_size: Option<usize>,
    /// Max number of instructions for one transaction.
    pub max_instructions_for_one_tx: usize,
    /// Select native v1 validation, packing and inline budget derivation.
    /// Use [`Self::v1`] to also select v1's default size/instruction limits.
    pub v1: Option<V1TransactionOptions>,
}

impl Default for BundleOptions {
    fn default() -> Self {
        Self {
            force_one_transaction: false,
            max_packet_size: None,
            max_instructions_for_one_tx: DEFAULT_MAX_INSTRUCTIONS_FOR_ONE_TX,
            v1: None,
        }
    }
}

impl BundleOptions {
    /// Native v1 packing with inline accounts and inherited compute budgets.
    pub fn v1(options: V1TransactionOptions) -> Self {
        Self {
            max_packet_size: Some(V1_MAX_TRANSACTION_SIZE),
            max_instructions_for_one_tx: V1_MAX_INSTRUCTIONS,
            v1: Some(options),
            ..Default::default()
        }
    }
}

/// Create Bundle Options.
#[derive(Debug, Clone, Default)]
pub struct CreateBundleOptions {
    /// Cluster.
    pub cluster: Cluster,
    /// Commitment config.
    pub commitment: CommitmentConfig,
    /// Bundle options.
    pub options: BundleOptions,
}

/// Send Bundle Options.
#[derive(Debug, Clone, Default)]
pub struct SendBundleOptions {
    /// Whether to send without compute budget.
    pub without_compute_budget: bool,
    /// Set the compute unit price.
    pub compute_unit_price_micro_lamports: Option<u64>,
    /// Set the min priority lamports.
    /// `None` means the value is left unchanged.
    pub compute_unit_min_priority_lamports: Option<u64>,
    /// Whether to continue on error.
    pub continue_on_error: bool,
    /// RPC config.
    pub config: RpcSendTransactionConfig,
    /// Whether to trace transaction error.
    pub disable_error_tracing: bool,
    /// Cluster of the inspector url.
    pub inspector_cluster: Option<Cluster>,
    /// Blockhash to sign every transaction with. `None` fetches the latest one.
    ///
    /// Set it when you need the blockhash's last valid block height afterwards, e.g. to wait
    /// with [`crate::client::wait_for_blockhash_expiry`] until an unresolved send can no
    /// longer land: fetch both with `get_latest_blockhash_with_commitment` and pass the hash.
    pub recent_blockhash: Option<Hash>,
}

/// Builder for transaction bundle.
pub struct BundleBuilder<'a, C> {
    ctx: Ctx<'a, C>,
    options: BundleOptions,
    groups: Vec<ParallelGroup>,
    luts: AddressLookupTables,
}

impl<C> BundleBuilder<'_, C> {
    /// Create a new [`BundleBuilder`] for the given cluster.
    pub fn new(cluster: Cluster) -> Self {
        Self::new_with_options(CreateBundleOptions {
            cluster,
            ..Default::default()
        })
    }

    /// Create a new [`BundleBuilder`] with the given options.
    pub fn new_with_options(options: CreateBundleOptions) -> Self {
        let rpc = options.cluster.rpc(options.commitment);

        Self::from_rpc_client_with_options(rpc, options.options)
    }

    /// Replaces the bundle options with the given.
    pub fn set_options(&mut self, options: BundleOptions) -> &mut Self {
        self.options = options;
        self
    }

    /// Create a new [`BundleBuilder`] from [`RpcClient`].
    pub fn from_rpc_client(client: RpcClient) -> Self {
        Self::from_rpc_client_with_options(client, Default::default())
    }

    /// Create a new [`BundleBuilder`] from [`RpcClient`] with the given options.
    pub fn from_rpc_client_with_options(client: RpcClient, options: BundleOptions) -> Self {
        Self {
            groups: Default::default(),
            options,
            ctx: Ctx {
                client,
                cfg_signers: Default::default(),
                signers: Default::default(),
            },
            luts: Default::default(),
        }
    }

    /// Get packet size.
    pub fn packet_size(&self) -> usize {
        self.options
            .max_packet_size
            .unwrap_or(if self.options.v1.is_some() {
                V1_MAX_TRANSACTION_SIZE
            } else {
                TRANSACTION_SIZE_LIMIT
            })
    }

    /// Get the client.
    pub fn client(&self) -> &RpcClient {
        &self.ctx.client
    }

    /// Is empty.
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    /// Get total number of transactions.
    pub fn len(&self) -> usize {
        self.groups.iter().map(|pg| pg.len()).sum()
    }

    /// Try clone empty.
    pub fn try_clone_empty(&self) -> crate::Result<Self> {
        let cluster = self.ctx.client.url().parse()?;
        let commitment = self.ctx.client.commitment();
        Ok(Self::new_with_options(CreateBundleOptions {
            cluster,
            commitment,
            options: self.options.clone(),
        }))
    }

    /// Push a [`ParallelGroup`].
    pub fn push_parallel_group(&mut self, group: ParallelGroup) -> &mut Self {
        if !group.is_empty() {
            self.groups.push(group);
        }
        self
    }
}

impl<'a, C: Deref<Target = impl Signer> + Clone> BundleBuilder<'a, C> {
    fn register_transaction_builder(
        &mut self,
        txn: TransactionBuilder<'a, C>,
        options: AtomicGroupOptions,
    ) -> AtomicGroup {
        txn.into_atomic_group(
            &mut self.ctx.cfg_signers,
            &mut self.ctx.signers,
            &mut self.luts,
            options,
        )
    }

    /// Push a [`TransactionBuilder`] with options.
    #[allow(clippy::result_large_err)]
    pub fn try_push_with_opts(
        &mut self,
        txn: TransactionBuilder<'a, C>,
        new_transaction: bool,
    ) -> Result<&mut Self, (TransactionBuilder<'a, C>, crate::Error)> {
        let ag = self.register_transaction_builder(
            txn,
            AtomicGroupOptions {
                is_mergeable: !new_transaction,
            },
        );
        self.push_parallel_group(ParallelGroup::with_options(
            [ag],
            ParallelGroupOptions {
                is_mergeable: !new_transaction,
            },
        ));
        Ok(self)
    }

    /// Push multiple transactions that can be sent simultaneously.
    pub fn push_parallel(&mut self) -> PushParallel<'_, 'a, C> {
        self.push_parallel_with_options(Default::default())
    }

    /// Push multiple transactions that can be sent simultaneously with the given options.
    pub fn push_parallel_with_options(
        &mut self,
        options: ParallelGroupOptions,
    ) -> PushParallel<'_, 'a, C> {
        PushParallel::new(self, options)
    }

    /// Try to push a [`TransactionBuilder`] to the builder.
    #[allow(clippy::result_large_err)]
    #[inline]
    pub fn try_push(
        &mut self,
        txn: TransactionBuilder<'a, C>,
    ) -> Result<&mut Self, (TransactionBuilder<'a, C>, crate::Error)> {
        self.try_push_with_opts(txn, false)
    }

    /// Push a [`TransactionBuilder`].
    pub fn push(&mut self, txn: TransactionBuilder<'a, C>) -> crate::Result<&mut Self> {
        self.try_push(txn).map_err(|(_, err)| err)
    }

    /// Push [`TransactionBuilder`]s.
    pub fn push_many(
        &mut self,
        txns: impl IntoIterator<Item = TransactionBuilder<'a, C>>,
        new_transaction: bool,
    ) -> crate::Result<&mut Self> {
        for (idx, txn) in txns.into_iter().enumerate() {
            self.try_push_with_opts(txn, (idx == 0) && new_transaction)
                .map_err(|(_, err)| err)?;
        }
        Ok(self)
    }

    /// Returns the transaction groups.
    pub fn into_parallel_groups(self) -> Vec<ParallelGroup> {
        self.groups
    }

    /// Insert all the transaction groups of `other` into `self`.
    ///
    /// If `new_transaction` is `true`, then a new transaction will be created before pushing.
    pub fn append(&mut self, other: Self, new_transaction: bool) -> crate::Result<()> {
        let Self {
            mut groups,
            ctx:
                Ctx {
                    mut cfg_signers,
                    signers,
                    ..
                },
            luts,
            ..
        } = other;

        if let Some(first) = groups.first_mut() {
            first.set_is_mergeable(first.is_mergeable() && !new_transaction);
        }

        self.groups.append(&mut groups);
        self.ctx.cfg_signers.merge(&mut cfg_signers);
        self.ctx.signers.extend(signers);
        self.luts.extend(luts);

        Ok(())
    }

    /// Get the reference of the address lookup table cache.
    pub fn luts(&self) -> &AddressLookupTables {
        &self.luts
    }

    /// Require this native v1 bundle's nonempty instructions to execute atomically.
    ///
    /// Preserves instruction order and rejects existing nonmergeable boundaries or
    /// different payers. Empty groups contribute neither instructions nor compute
    /// budget. The resulting batch cannot merge with surrounding batches; normal
    /// [`Self::build`] validation rejects it if it exceeds native transaction limits.
    pub fn try_into_v1_atomic(mut self) -> crate::Result<Self> {
        if self.options.v1.is_none() {
            return Err(crate::Error::custom(
                "atomic v1 composition requires native v1 bundle options",
            ));
        }
        let mut merged: Option<AtomicGroup> = None;
        let mut previous_batch: Option<&ParallelGroup> = None;
        let mut units = 0u64;
        for batch in &self.groups {
            if batch.iter().all(|atomic| atomic.is_empty()) {
                continue;
            }
            if let Some(previous) = previous_batch {
                if !previous.is_mergeable() || !batch.is_mergeable() {
                    return Err(crate::Error::custom(
                        "atomic v1 composition cannot cross a nonmergeable boundary",
                    ));
                }
            }
            previous_batch = Some(batch);
            for atomic in batch.iter().filter(|atomic| !atomic.is_empty()) {
                units += u64::from(atomic.compute_budget().limit());
                if units > u64::from(crate::compute_budget::ComputeBudget::MAX_COMPUTE_UNIT) {
                    return Err(crate::Error::custom(
                        "atomic v1 composition exceeds the compute unit limit",
                    ));
                }
                if let Some(first) = &mut merged {
                    if !first.is_mergeable() || !atomic.is_mergeable() {
                        return Err(crate::Error::custom(
                            "atomic v1 composition cannot cross a nonmergeable boundary",
                        ));
                    }
                    if first.payer() != atomic.payer() {
                        return Err(crate::Error::custom(
                            "atomic v1 composition requires the same payer",
                        ));
                    }
                    first.merge(atomic.clone());
                } else {
                    merged = Some(atomic.clone());
                }
            }
        }
        self.groups = merged
            .map(|atomic| {
                ParallelGroup::with_options(
                    [atomic],
                    ParallelGroupOptions {
                        is_mergeable: false,
                    },
                )
            })
            .into_iter()
            .collect();
        Ok(self)
    }

    /// Get the mutable reference of the address lookup table cache.
    pub fn luts_mut(&mut self) -> &mut AddressLookupTables {
        &mut self.luts
    }

    /// Build the [`Bundle`].
    pub fn build(self) -> crate::Result<Bundle<'a, C>> {
        self.build_with_options(|options| {
            Ok(TransactionGroupOptions {
                max_transaction_size: options.max_packet_size.unwrap_or(if options.v1.is_some() {
                    V1_MAX_TRANSACTION_SIZE
                } else {
                    TRANSACTION_SIZE_LIMIT
                }),
                max_instructions_per_tx: options.max_instructions_for_one_tx,
                memo: None,
                memo_signers: None,
                extra_compute_units: None,
            })
        })
    }

    /// Build [`Bundle`] with options builder `f`.
    pub fn build_with_options(
        self,
        f: impl FnOnce(BundleOptions) -> crate::Result<TransactionGroupOptions>,
    ) -> crate::Result<Bundle<'a, C>> {
        let Self {
            groups,
            options,
            ctx,
            luts,
        } = self;
        let v1 = options.v1;
        let force_one = options.force_one_transaction;
        let mut group = match v1 {
            Some(v1) => TransactionGroup::with_v1_options_and_luts(f(options)?, luts, v1),
            None => TransactionGroup::with_options_and_luts(f(options)?, luts),
        };
        for pg in groups {
            group.add(pg)?;
        }
        group.optimize(false);
        if v1.is_some() && force_one && group.len() > 1 {
            return Err(crate::Error::custom(
                "v1 bundle cannot fit in one transaction within its boundaries and limits",
            ));
        }
        Ok(Bundle { ctx, group })
    }
}

struct Ctx<'a, C> {
    client: RpcClient,
    cfg_signers: TransactionSigners<C>,
    signers: HashMap<Pubkey, &'a dyn Signer>,
}

/// Push multiple transactions that can be sent simultaneously to the [`BundleBuilder`].
pub struct PushParallel<'a, 'ctx, C> {
    bundle: &'a mut BundleBuilder<'ctx, C>,
    pg: Option<ParallelGroup>,
}

impl<'a, 'ctx, C> PushParallel<'a, 'ctx, C> {
    fn new(bundle: &'a mut BundleBuilder<'ctx, C>, options: ParallelGroupOptions) -> Self {
        Self {
            bundle,
            pg: Some(ParallelGroup::with_options([], options)),
        }
    }
}

impl<'ctx, C: Deref<Target = impl Signer> + Clone> PushParallel<'_, 'ctx, C> {
    /// Add a [`TransactionBuilder`] to the parallel group with the given options.
    pub fn add_with_options(
        &mut self,
        txn: TransactionBuilder<'ctx, C>,
        options: AtomicGroupOptions,
    ) -> &mut Self {
        let ag = self.bundle.register_transaction_builder(txn, options);
        self.pg.as_mut().expect("the builder is dropped").add(ag);
        self
    }

    /// Add a [`TransactionBuilder`] to the parallel group.
    pub fn add(&mut self, txn: TransactionBuilder<'ctx, C>) -> &mut Self {
        self.add_with_options(txn, Default::default())
    }
}

impl<C> Drop for PushParallel<'_, '_, C> {
    fn drop(&mut self) {
        if let Some(pg) = self.pg.take() {
            self.bundle.push_parallel_group(pg);
        }
    }
}

/// A bundle of transactions.
pub struct Bundle<'a, C> {
    ctx: Ctx<'a, C>,
    group: TransactionGroup,
}

impl<C: Deref<Target = impl Signer> + Clone> Bundle<'_, C> {
    /// Is empty.
    pub fn is_empty(&self) -> bool {
        self.group.is_empty()
    }

    /// Get total number of transactions.
    pub fn len(&self) -> usize {
        self.group.len()
    }

    /// Returns the inner [`TransactionGroup`].
    pub fn into_group(self) -> TransactionGroup {
        self.group
    }

    /// Consumes the [`Bundle`] and runs `f` with the inner [`TransactionGroup`] and [`TransactionSigners`].
    pub fn with_inner<'a, T>(
        &'a self,
        f: impl FnOnce(&'a RpcClient, &'a TransactionGroup, TransactionSigners<&'a dyn Signer>) -> T,
    ) -> T {
        let Self { ctx, group } = self;
        let Ctx {
            client,
            cfg_signers,
            signers,
        } = ctx;

        let mut transaction_signers = cfg_signers.to_local();
        transaction_signers.extend(signers.clone().into_values());
        f(client, group, transaction_signers)
    }

    /// Sign transactions packed with [`BundleOptions::v1`].
    ///
    /// Packing, fee estimation and signing use the same stored v1 options and
    /// each final group's compute budget. Limits and fees are encoded inline;
    /// memo, instruction order and configured/owned signers are preserved.
    /// A bundle previously packed as v0 must be rebuilt using v1 options.
    pub fn v1_transactions_with_blockhash(
        &self,
        recent_blockhash: Hash,
        mut before_sign: impl FnMut(&V1Message) -> crate::Result<()>,
    ) -> crate::Result<Vec<Vec<V1Transaction>>> {
        self.with_inner(|_, group, signers| {
            let v1 = group.v1_options().ok_or_else(|| {
                crate::Error::custom(
                    "v1 transactions require native packing with BundleOptions::v1",
                )
            })?;
            let options = group.options();
            group
                .groups()
                .iter()
                .map(|batch| {
                    batch
                        .iter()
                        .map(|ag| {
                            signers.sign_v1_atomic_instruction_group(
                                ag,
                                recent_blockhash,
                                options.instruction_options(&Default::default()),
                                v1,
                                &mut before_sign,
                            )
                        })
                        .collect()
                })
                .collect()
        })
    }

    /// Build, submit and confirm v1 transactions using the existing batch order.
    ///
    /// All transactions are built before any RPC submission. Build errors cause
    /// no sends and never fall back to v0 or split transactions. Results retain
    /// the same per-index, unresolved-send and abort semantics as
    /// [`Self::send_all_with_opts_detailed`]. The caller supplies the blockhash so
    /// its lifetime can be tracked when reconciling an unresolved signature.
    pub async fn send_all_v1_with_options(
        &self,
        recent_blockhash: Hash,
        mut config: RpcSendTransactionConfig,
        continue_on_error: bool,
        before_sign: impl FnMut(&V1Message) -> crate::Result<()>,
    ) -> crate::Result<Vec<crate::Result<WithSlot<Signature>>>> {
        let txns = self.v1_transactions_with_blockhash(recent_blockhash, before_sign)?;
        config.encoding = Some(UiTransactionEncoding::Base64);
        config.preflight_commitment = config
            .preflight_commitment
            .or(Some(self.ctx.client.commitment().commitment));
        Ok(send_transaction_batches_detailed(
            &self.ctx.client,
            txns,
            config,
            continue_on_error,
            |batch_idx, idx, txn, err| {
                let hash = txn.message().recent_blockhash();
                let signature = txn.signature();
                tracing::error!(%err, %hash, %signature, ?config,
                    "[batch {batch_idx}] v1 transaction {idx} failed");
            },
        )
        .await)
    }

    /// Estimate fees, saturating unrepresentable v1 totals at `u64::MAX`.
    ///
    /// V1 uses its stored pricing policy. Prefer [`Self::try_estimate_execution_fee`]
    /// when callers need errors rather than a conservative upper bound.
    pub fn estimate_execution_fee(
        &self,
        compute_unit_price_micro_lamports: Option<u64>,
        compute_unit_min_priority_lamports: Option<u64>,
    ) -> u64 {
        self.group.estimate_execution_fee(
            compute_unit_price_micro_lamports,
            compute_unit_min_priority_lamports,
        )
    }

    /// Estimate checked fees for the selected version and packed groups.
    ///
    /// V1 pricing is fixed before packing through [`BundleOptions::v1`]; pass
    /// `None` for both legacy pricing arguments when estimating a v1 bundle.
    pub fn try_estimate_execution_fee(
        &self,
        compute_unit_price_micro_lamports: Option<u64>,
        compute_unit_min_priority_lamports: Option<u64>,
    ) -> crate::Result<u64> {
        self.group.try_estimate_execution_fee(
            compute_unit_price_micro_lamports,
            compute_unit_min_priority_lamports,
        )
    }

    /// Send all in order and returns the signatures of the success transactions.
    pub async fn send_all(
        self,
        skip_preflight: bool,
    ) -> Result<Vec<Signature>, (Vec<Signature>, crate::Error)> {
        match self
            .send_all_with_opts_detailed(
                SendBundleOptions {
                    config: RpcSendTransactionConfig {
                        skip_preflight,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                default_before_sign,
            )
            .await
        {
            Ok(results) => match compress_send_results(results) {
                Ok(signatures) => Ok(signatures
                    .into_iter()
                    .map(|with_slot| with_slot.into_value())
                    .collect()),
                Err((signatures, err)) => Err((
                    signatures
                        .into_iter()
                        .map(|with_slot| with_slot.into_value())
                        .collect(),
                    err,
                )),
            },
            Err(err) => Err((vec![], err)),
        }
    }

    /// Send all transactions and return one result per bundle index.
    ///
    /// The returned vector has the same length as the number of transactions in the
    /// bundle. Index `i` corresponds to transaction `i` in build order (flat across
    /// parallel batches). Each entry is one of:
    ///
    /// | Entry | Meaning | Safe to resend? |
    /// |---|---|---|
    /// | `Ok(signature)` | sent and confirmed | no, it landed |
    /// | [`crate::Error::SendAborted`] | never sent: an earlier batch failed and `continue_on_error` is `false` | yes |
    /// | [`crate::Error::SendUnresolved`] | may have been sent, outcome unknown (e.g. send timed out, blockhash expired) | only after looking up `signature` |
    /// | any other `Err` | rejected by the RPC node (e.g. preflight), or failed on-chain | yes |
    ///
    /// Transactions in one parallel batch are sent together, so when `continue_on_error` is
    /// `false` the failing batch still reports every real outcome; only later batches are
    /// reported as [`crate::Error::SendAborted`].
    ///
    /// `before_sign` runs once per built transaction, before it is signed.
    pub async fn send_all_with_opts_detailed(
        self,
        opts: SendBundleOptions,
        before_sign: impl FnMut(&VersionedMessage) -> crate::Result<()>,
    ) -> Result<Vec<Result<WithSlot<Signature>, crate::Error>>, crate::Error> {
        if self.group.v1_options().is_some() {
            return Err(crate::Error::custom(
                "use the v1 sender for a v1-packed bundle",
            ));
        }
        let SendBundleOptions {
            without_compute_budget,
            compute_unit_price_micro_lamports,
            compute_unit_min_priority_lamports,
            continue_on_error,
            mut config,
            disable_error_tracing,
            inspector_cluster,
            recent_blockhash,
        } = opts;
        config.preflight_commitment = config
            .preflight_commitment
            .or(Some(self.ctx.client.commitment().commitment));

        let Self {
            ctx:
                Ctx {
                    client,
                    cfg_signers,
                    signers,
                },
            group,
        } = self;

        let latest_hash = match recent_blockhash {
            Some(hash) => hash,
            None => client
                .get_latest_blockhash()
                .await
                .map_err(|err| -> crate::Error { Box::new(err).into() })?,
        };

        let mut transaction_signers = cfg_signers.to_local();
        transaction_signers.extend(signers.into_values());

        let txns = group
            .to_transactions_with_options(
                &transaction_signers,
                latest_hash,
                false,
                ComputeBudgetOptions {
                    without_compute_budget,
                    compute_unit_price_micro_lamports,
                    compute_unit_min_priority_lamports,
                },
                before_sign,
            )
            .collect::<crate::Result<Vec<_>>>()?;
        tracing::debug!(commitment = ?client.commitment(), ?config, "sending bundle");
        let inspector_cluster = inspector_cluster.or_else(|| client.url().parse().ok());
        Ok(send_all_txns_detailed(
            &client,
            txns,
            config,
            continue_on_error,
            !disable_error_tracing,
            inspector_cluster,
        )
        .await)
    }

    /// Send all in order with the given options and returns the signatures of the success transactions.
    ///
    /// Compatibility wrapper around [`Self::send_all_with_opts_detailed`]. Prefer the detailed
    /// API when you need per-transaction outcomes (stable bundle indices).
    ///
    /// Legacy behavior is preserved: successful signatures are collected in send order, and when
    /// multiple transactions fail the returned error is the **last** real send failure (not
    /// [`crate::Error::SendAborted`] placeholders for unsent txs).
    ///
    /// `before_sign` runs once per built transaction, before it is signed.
    #[deprecated(
        since = "0.11.0",
        note = "use `send_all_with_opts_detailed` for per-tx results; this wrapper keeps the legacy compressed signature list"
    )]
    pub async fn send_all_with_opts(
        self,
        opts: SendBundleOptions,
        before_sign: impl FnMut(&VersionedMessage) -> crate::Result<()>,
    ) -> SendAllSignaturesResult {
        match self.send_all_with_opts_detailed(opts, before_sign).await {
            Ok(results) => compress_send_results(results),
            Err(err) => Err((vec![], err)),
        }
    }
}

/// Result type returned by [`compress_send_results`] and the deprecated
/// [`Bundle::send_all_with_opts`].
pub type SendAllSignaturesResult =
    Result<Vec<WithSlot<Signature>>, (Vec<WithSlot<Signature>>, crate::Error)>;

/// Compress detailed per-tx results into the legacy success-signature list.
///
/// Matches pre-detailed `send_all_with_opts` semantics: each real failure overwrites
/// the pending error (last failure wins and gets returned). [`crate::Error::SendAborted`] entries are
/// ignored when selecting the returned error so early-abort padding does not replace
/// the real failure.
///
/// Exception: a [`crate::Error::SendUnresolved`] is only replaced by a later unresolved one, so
/// its signature stays visible for reconciliation. Callers that need every unresolved signature
/// should inspect the detailed results with [`crate::Error::unresolved_signature`] instead.
pub fn compress_send_results(
    results: Vec<Result<WithSlot<Signature>, crate::Error>>,
) -> SendAllSignaturesResult {
    let mut signatures = Vec::new();
    let mut error = None;
    for result in results {
        match result {
            Ok(signature) => signatures.push(signature),
            Err(crate::Error::SendAborted { .. }) => {}
            Err(err) => {
                let pending_is_unresolved = error
                    .as_ref()
                    .is_some_and(|pending: &crate::Error| pending.unresolved_signature().is_some());
                if !pending_is_unresolved || err.unresolved_signature().is_some() {
                    error = Some(err);
                }
            }
        }
    }
    match error {
        None => Ok(signatures),
        Some(err) => Err((signatures, err)),
    }
}

async fn send_all_txns_detailed(
    client: &impl SendAndConfirm,
    txns: Vec<Vec<VersionedTransaction>>,
    config: RpcSendTransactionConfig,
    continue_on_error: bool,
    enable_tracing: bool,
    inspector_cluster: Option<Cluster>,
) -> Vec<Result<WithSlot<Signature>, crate::Error>> {
    send_transaction_batches_detailed(
        client,
        txns,
        config,
        continue_on_error,
        |batch_idx, idx, txn, err| {
            if enable_tracing {
                let inspector_url =
                    inspect_transaction(&txn.message, inspector_cluster.as_ref(), false);
                let hash = txn.message.recent_blockhash();
                tracing::error!(%err, %hash, ?config,
                    "[batch {batch_idx}] transaction {idx} failed: {inspector_url}");
            }
        },
    )
    .await
}

async fn send_transaction_batches_detailed<T: SerializableTransaction>(
    client: &impl SendAndConfirm,
    txns: Vec<Vec<T>>,
    config: RpcSendTransactionConfig,
    continue_on_error: bool,
    on_error: impl Fn(usize, usize, &T, &crate::Error),
) -> Vec<Result<WithSlot<Signature>, crate::Error>> {
    let size = txns.iter().map(|txns| txns.len()).sum();
    let mut results = Vec::with_capacity(size);
    let mut failed_at = None;
    for (batch_idx, txns) in txns.into_iter().enumerate() {
        let mut batch = txns
            .iter()
            .enumerate()
            .map(|(idx, txn)| {
                tracing::debug!(%batch_idx, "sending transaction {idx}");
                let on_error = &on_error;
                client
                    .send_and_confirm_transaction_detailed(txn, config)
                    .then(move |res| match res {
                        Ok(signature) => std::future::ready(Ok(signature)),
                        Err(err) => {
                            on_error(batch_idx, idx, txn, &err);
                            std::future::ready(Err(err))
                        }
                    })
            })
            .collect::<FuturesOrdered<_>>();
        // Every transaction in a batch is already in flight, so a failure must not stop us
        // from recording the real outcome of the others: dropping them would report a
        // submitted (maybe confirmed) transaction as never sent.
        while let Some(res) = batch.next().await {
            if res.is_err() && failed_at.is_none() {
                failed_at = Some(results.len());
            }
            results.push(res);
        }
        if failed_at.is_some() && !continue_on_error {
            break;
        }
    }
    // Pads only the batches that were never started; a no-op when `continue_on_error`.
    if let Some(failed_at) = failed_at {
        while results.len() < size {
            results.push(Err(crate::Error::SendAborted { failed_at }));
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_sig(slot: u64) -> Result<WithSlot<Signature>, crate::Error> {
        Ok(WithSlot::new(slot, Signature::new_unique()))
    }

    fn err_msg(msg: &str) -> Result<WithSlot<Signature>, crate::Error> {
        Err(crate::Error::custom(msg))
    }

    /// What [`ScriptedClient`] returns for one transaction.
    #[derive(Clone, Copy)]
    enum Outcome {
        Landed,
        Failed,
        Unresolved,
    }

    /// Fake RPC client that answers each transaction by its signature.
    struct ScriptedClient(HashMap<Signature, Outcome>);

    impl SendAndConfirm for ScriptedClient {
        async fn send_and_confirm_transaction_with_config(
            &self,
            _transaction: &impl solana_client::rpc_client::SerializableTransaction,
            _config: RpcSendTransactionConfig,
        ) -> Result<WithSlot<Signature>, solana_client::client_error::ClientError> {
            unreachable!("the bundle sender only calls `send_and_confirm_transaction_detailed`")
        }

        async fn send_and_confirm_transaction_detailed(
            &self,
            transaction: &impl solana_client::rpc_client::SerializableTransaction,
            _config: RpcSendTransactionConfig,
        ) -> crate::Result<WithSlot<Signature>> {
            let signature = *transaction.get_signature();
            match self.0[&signature] {
                Outcome::Landed => Ok(WithSlot::new(1, signature)),
                Outcome::Failed => Err(crate::Error::custom("failed")),
                Outcome::Unresolved => Err(crate::Error::SendUnresolved {
                    signature,
                    source: Box::new(
                        solana_client::rpc_request::RpcError::ForUser("timeout".to_string()).into(),
                    ),
                }),
            }
        }
    }

    /// Build one dummy transaction per outcome, grouped into the same batches.
    fn scripted_bundle(batches: &[&[Outcome]]) -> (ScriptedClient, Vec<Vec<VersionedTransaction>>) {
        let mut outcomes = HashMap::new();
        let txns = batches
            .iter()
            .map(|batch| {
                batch
                    .iter()
                    .map(|outcome| {
                        let signature = Signature::new_unique();
                        outcomes.insert(signature, *outcome);
                        VersionedTransaction {
                            signatures: vec![signature],
                            message: VersionedMessage::Legacy(Default::default()),
                        }
                    })
                    .collect()
            })
            .collect();
        (ScriptedClient(outcomes), txns)
    }

    async fn send_scripted(
        batches: &[&[Outcome]],
        continue_on_error: bool,
    ) -> Vec<Result<WithSlot<Signature>, crate::Error>> {
        let (client, txns) = scripted_bundle(batches);
        send_all_txns_detailed(
            &client,
            txns,
            RpcSendTransactionConfig::default(),
            continue_on_error,
            false,
            None,
        )
        .await
    }

    /// Render results as short tags so a whole bundle fits in one `assert_eq!`.
    fn tags(results: &[Result<WithSlot<Signature>, crate::Error>]) -> Vec<&'static str> {
        results
            .iter()
            .map(|result| match result {
                Ok(_) => "ok",
                Err(crate::Error::SendAborted { .. }) => "aborted",
                Err(crate::Error::SendUnresolved { .. }) => "unresolved",
                Err(_) => "failed",
            })
            .collect()
    }

    #[tokio::test]
    async fn continue_on_error_reports_every_outcome() {
        use Outcome::*;
        let results = send_scripted(&[&[Failed, Landed], &[Unresolved, Landed]], true).await;
        assert_eq!(tags(&results), ["failed", "ok", "unresolved", "ok"]);
    }

    #[tokio::test]
    async fn abort_pads_later_batches_with_send_aborted() {
        use Outcome::*;
        let results = send_scripted(&[&[Failed], &[Landed, Landed]], false).await;
        assert_eq!(tags(&results), ["failed", "aborted", "aborted"]);
        assert!(matches!(
            results[1],
            Err(crate::Error::SendAborted { failed_at: 0 })
        ));
    }

    #[tokio::test]
    async fn abort_keeps_real_outcomes_of_the_failing_batch() {
        use Outcome::*;
        let results = send_scripted(
            &[&[Landed, Failed, Landed, Unresolved], &[Landed, Landed]],
            false,
        )
        .await;
        assert_eq!(
            tags(&results),
            ["ok", "failed", "ok", "unresolved", "aborted", "aborted"]
        );
        assert!(matches!(
            results[4],
            Err(crate::Error::SendAborted { failed_at: 1 })
        ));
    }

    #[tokio::test]
    async fn abort_after_last_batch_pads_nothing() {
        use Outcome::*;
        let results = send_scripted(&[&[Landed], &[Failed, Landed]], false).await;
        assert_eq!(tags(&results), ["ok", "failed", "ok"]);
    }

    fn err_unresolved() -> (Signature, Result<WithSlot<Signature>, crate::Error>) {
        let signature = Signature::new_unique();
        let source = solana_client::rpc_request::RpcError::ForUser("timeout".to_string());
        let err = crate::Error::SendUnresolved {
            signature,
            source: Box::new(source.into()),
        };
        (signature, Err(err))
    }

    #[test]
    fn compress_send_results_keeps_unresolved_over_later_failure() {
        let (signature, unresolved) = err_unresolved();
        let results = vec![ok_sig(1), unresolved, err_msg("later")];
        let (sigs, err) = compress_send_results(results).unwrap_err();
        assert_eq!(sigs.len(), 1);
        assert_eq!(err.unresolved_signature(), Some(&signature));
    }

    #[test]
    fn compress_send_results_later_unresolved_replaces_failure() {
        let (signature, unresolved) = err_unresolved();
        let results = vec![err_msg("first"), unresolved];
        let (_, err) = compress_send_results(results).unwrap_err();
        assert_eq!(err.unresolved_signature(), Some(&signature));
    }

    #[test]
    fn compress_send_results_all_ok() {
        let results = vec![ok_sig(1), ok_sig(2), ok_sig(3)];
        let compressed = compress_send_results(results).unwrap();
        assert_eq!(compressed.len(), 3);
        assert_eq!(compressed[0].slot(), 1);
        assert_eq!(compressed[2].slot(), 3);
    }

    #[test]
    fn compress_send_results_partial_failure() {
        let results = vec![ok_sig(1), err_msg("middle"), ok_sig(3)];
        let (sigs, err) = compress_send_results(results).unwrap_err();
        assert_eq!(sigs.len(), 2);
        assert_eq!(sigs[0].slot(), 1);
        assert_eq!(sigs[1].slot(), 3);
        assert_eq!(err.to_string(), "custom: middle");
    }

    #[test]
    fn compress_send_results_last_real_failure_wins() {
        // Legacy continue_on_error=true overwrote `error` on every failure.
        let results = vec![ok_sig(1), err_msg("first"), ok_sig(3), err_msg("last")];
        let (sigs, err) = compress_send_results(results).unwrap_err();
        assert_eq!(sigs.len(), 2);
        assert_eq!(sigs[0].slot(), 1);
        assert_eq!(sigs[1].slot(), 3);
        assert_eq!(err.to_string(), "custom: last");
    }

    #[test]
    fn compress_send_results_ignores_send_aborted_padding() {
        let failed_at = 0;
        let results = vec![
            err_msg("first"),
            Err(crate::Error::SendAborted { failed_at }),
            Err(crate::Error::SendAborted { failed_at }),
        ];
        let (sigs, err) = compress_send_results(results).unwrap_err();
        assert!(sigs.is_empty());
        assert_eq!(err.to_string(), "custom: first");
    }

    #[tokio::test]
    async fn send_signs_with_the_given_blockhash() {
        use std::sync::Arc;

        use solana_sdk::{signature::Keypair, system_instruction, system_program};

        use crate::transaction_builder::Config;

        let payer = Arc::new(Keypair::new());
        let cfg = Config::new(
            Cluster::Devnet,
            payer.clone(),
            CommitmentConfig::confirmed(),
        );
        let transfer = system_instruction::transfer(&payer.pubkey(), &payer.pubkey(), 1);
        let txn =
            TransactionBuilder::new(system_program::ID, &cfg).pre_instruction(transfer, false);
        let mut bundle =
            BundleBuilder::from_rpc_client(RpcClient::new_mock("succeeds".to_string()));
        bundle.push(txn).unwrap();

        let given = Hash::new_unique();
        let mut signed_with = vec![];
        let results = bundle
            .build()
            .unwrap()
            .send_all_with_opts_detailed(
                SendBundleOptions {
                    recent_blockhash: Some(given),
                    ..Default::default()
                },
                |message| {
                    signed_with.push(*message.recent_blockhash());
                    Ok(())
                },
            )
            .await
            .unwrap();

        assert!(results.iter().all(Result::is_ok), "{results:?}");
        assert_eq!(signed_with, [given]);
    }

    fn v1_test_bundle() -> Bundle<'static, std::sync::Arc<solana_sdk::signature::Keypair>> {
        v1_test_bundle_with_options(Default::default())
    }

    fn v1_test_bundle_with_options(
        v1: V1TransactionOptions,
    ) -> Bundle<'static, std::sync::Arc<solana_sdk::signature::Keypair>> {
        use crate::transaction_builder::Config;
        use solana_sdk::{instruction::AccountMeta, signature::Keypair};
        use std::sync::Arc;

        let cfg = Config::new(
            Cluster::Devnet,
            Arc::new(Keypair::new()),
            CommitmentConfig::confirmed(),
        );
        let owned = Arc::new(Keypair::new());
        let txn = |marker| TransactionBuilder::new(Pubkey::new_unique(), &cfg).args(vec![marker]);
        let mut bundle = BundleBuilder::from_rpc_client_with_options(
            RpcClient::new_mock("succeeds".into()),
            BundleOptions::v1(v1),
        );
        {
            let mut parallel = bundle.push_parallel();
            parallel.add_with_options(
                txn(1)
                    .accounts(vec![AccountMeta::new_readonly(owned.pubkey(), true)])
                    .owned_signer(owned),
                AtomicGroupOptions {
                    is_mergeable: false,
                },
            );
            parallel.add_with_options(
                txn(2),
                AtomicGroupOptions {
                    is_mergeable: false,
                },
            );
        }
        bundle
            .try_push_with_opts(txn(3), true)
            .map_err(|(_, err)| err)
            .unwrap();
        bundle
            .build_with_options(|options| {
                Ok(TransactionGroupOptions {
                    max_transaction_size: options.max_packet_size.unwrap(),
                    max_instructions_per_tx: options.max_instructions_for_one_tx,
                    memo: Some("keeper-v1".into()),
                    ..Default::default()
                })
            })
            .unwrap()
    }

    #[test]
    fn v1_bundle_preserves_batches_memos_and_owned_signers() {
        let bundle = v1_test_bundle_with_options(V1TransactionOptions {
            priority_fee_lamports: Some(123),
            ..Default::default()
        });
        let hash = Hash::new_unique();
        let config = crate::transaction_v1::TransactionConfig {
            compute_unit_limit: 250_000,
            priority_fee_lamports: 123,
            ..Default::default()
        };
        let mut callbacks = 0;
        let txns = bundle
            .v1_transactions_with_blockhash(hash, |_| {
                callbacks += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(txns.iter().map(Vec::len).collect::<Vec<_>>(), [2, 1]);
        assert_eq!(callbacks, 3);
        assert_eq!(txns[0][0].signatures().len(), 2);
        for (index, tx) in txns.iter().flatten().enumerate() {
            let message = tx.message();
            assert_eq!(message.recent_blockhash(), &hash);
            assert_eq!(message.config(), &config);
            assert_eq!(message.instructions().len(), 2);
            assert_eq!(message.instructions()[0].data, b"keeper-v1");
            assert_eq!(message.instructions()[1].data, [index as u8 + 1]);
            assert!(!message
                .account_keys()
                .contains(&solana_sdk::compute_budget::id()));
            for (key, signature) in message.account_keys().iter().zip(tx.signatures()) {
                assert!(signature.verify(key.as_ref(), &message.serialize()));
            }
        }
        // Memo signatures and the payer are included in the compiled header.
        assert_eq!(
            bundle.try_estimate_execution_fee(None, None).unwrap(),
            20_369
        );
        assert!(bundle.try_estimate_execution_fee(Some(1), None).is_err());
    }

    #[test]
    fn v1_fee_overflow_is_reported_and_v0_packing_cannot_be_reused() {
        let bundle = v1_test_bundle_with_options(V1TransactionOptions {
            priority_fee_lamports: Some(u64::MAX),
            ..Default::default()
        });
        assert!(bundle
            .try_estimate_execution_fee(None, None)
            .unwrap_err()
            .to_string()
            .contains("overflow"));
        let v0 = BundleBuilder::<std::sync::Arc<solana_sdk::signature::Keypair>>::from_rpc_client(
            RpcClient::new_mock("succeeds".into()),
        )
        .build()
        .unwrap();
        assert!(v0
            .v1_transactions_with_blockhash(Hash::new_unique(), |_| panic!("not v1 packed"))
            .unwrap_err()
            .to_string()
            .contains("native packing"));
    }

    #[test]
    fn v1_atomic_composition_preserves_order_and_ignores_empty_budgets() {
        use crate::{compute_budget::ComputeBudget, transaction_builder::Config};
        use solana_sdk::signature::Keypair;
        use std::sync::Arc;

        let cfg = Config::new(
            Cluster::Devnet,
            Arc::new(Keypair::new()),
            CommitmentConfig::confirmed(),
        );
        let mut builder = BundleBuilder::from_rpc_client_with_options(
            RpcClient::new_mock("succeeds".into()),
            BundleOptions::v1(Default::default()),
        );
        for tag in [1, 2] {
            builder
                .try_push(
                    TransactionBuilder::new(Pubkey::new_unique(), &cfg)
                        .args(vec![tag])
                        .compute_budget(ComputeBudget::default().with_limit(700_000)),
                )
                .map_err(|(_, err)| err)
                .unwrap();
            builder.push_parallel_group(ParallelGroup::from(AtomicGroup::new(&cfg.payer())));
        }
        let builder = builder.try_into_v1_atomic().unwrap();
        assert_eq!(builder.groups.len(), 1);
        assert!(!builder.groups[0].is_mergeable());
        let atomic = builder.groups[0].single().unwrap();
        assert_eq!(atomic.compute_budget().limit(), 1_400_000);
        assert_eq!(
            atomic.iter().map(|ix| ix.data[0]).collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(builder.build().unwrap().len(), 1);
    }

    #[test]
    fn v1_atomic_composition_rejects_oversized_transactions_without_splitting() {
        use crate::{compute_budget::ComputeBudget, transaction_builder::Config};
        use solana_sdk::signature::Keypair;
        use std::sync::Arc;

        let cfg = Config::new(
            Cluster::Localnet,
            Arc::new(Keypair::new()),
            CommitmentConfig::confirmed(),
        );
        for (units, bytes, expected) in
            [(800_000, 0, "compute unit limit"), (400_000, 2200, "4096")]
        {
            let mut builder = BundleBuilder::from_rpc_client_with_options(
                RpcClient::new_mock("succeeds".into()),
                BundleOptions::v1(Default::default()),
            );
            for _ in 0..2 {
                builder
                    .push(
                        TransactionBuilder::new(Pubkey::new_unique(), &cfg)
                            .args(vec![1; bytes])
                            .compute_budget(ComputeBudget::default().with_limit(units)),
                    )
                    .unwrap();
            }
            let error = builder
                .try_into_v1_atomic()
                .and_then(BundleBuilder::build)
                .err()
                .expect("an oversized atomic transaction must fail construction");
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn v1_builder_ignores_empty_groups_and_honors_nonempty_flags() {
        use crate::transaction_builder::Config;
        use solana_sdk::signature::Keypair;
        use std::sync::Arc;
        for (force_one_transaction, separate) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let cfg = Config::new(
                Cluster::Devnet,
                Arc::new(Keypair::new()),
                CommitmentConfig::confirmed(),
            );
            let mut builder = BundleBuilder::from_rpc_client_with_options(
                RpcClient::new_mock("succeeds".into()),
                BundleOptions {
                    force_one_transaction,
                    ..BundleOptions::v1(Default::default())
                },
            );
            builder
                .push(TransactionBuilder::new(Pubkey::new_unique(), &cfg).args(vec![1]))
                .unwrap();
            builder.push_parallel_group(ParallelGroup::with_options(
                [],
                ParallelGroupOptions {
                    is_mergeable: false,
                },
            ));
            builder
                .try_push_with_opts(
                    TransactionBuilder::new(Pubkey::new_unique(), &cfg).args(vec![2]),
                    separate,
                )
                .map_err(|(_, err)| err)
                .unwrap();
            assert_eq!(builder.len(), 2);
            if force_one_transaction && separate {
                assert!(builder
                    .build()
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("one transaction"));
            } else {
                assert_eq!(builder.build().unwrap().len(), if separate { 2 } else { 1 });
            }
        }
    }

    struct V1Sender {
        expected: HashMap<Signature, Vec<u8>>,
        first: Signature,
        outcome: Outcome,
        submitted: std::sync::Arc<std::sync::Mutex<Vec<Signature>>>,
    }

    impl solana_client::rpc_sender::RpcSender for V1Sender {
        fn send<'a, 'b>(
            &'a self,
            request: solana_client::rpc_request::RpcRequest,
            params: serde_json::Value,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = solana_client::client_error::Result<serde_json::Value>,
                    > + Send
                    + 'b,
            >,
        >
        where
            'a: 'b,
            Self: 'b,
        {
            use base64::{engine::general_purpose::STANDARD, Engine};
            use serde_json::json;
            use solana_client::rpc_request::RpcRequest;
            Box::pin(async move {
                match request {
                    RpcRequest::SendTransaction => {
                        assert_eq!(params[1]["encoding"], "base64");
                        assert_eq!(params[1]["preflightCommitment"], "confirmed");
                        let wire = STANDARD.decode(params[0].as_str().unwrap()).unwrap();
                        assert_eq!(wire[0], 0x81);
                        let signature = *self
                            .expected
                            .iter()
                            .find(|(_, expected)| **expected == wire)
                            .expect("unexpected signed v1 wire bytes")
                            .0;
                        self.submitted.lock().unwrap().push(signature);
                        if signature == self.first && matches!(self.outcome, Outcome::Unresolved) {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "mock send timeout",
                            )
                            .into());
                        }
                        Ok(json!(signature.to_string()))
                    }
                    RpcRequest::GetSignatureStatuses => {
                        let signature: Signature = params[0][0].as_str().unwrap().parse().unwrap();
                        let err =
                            if signature == self.first && matches!(self.outcome, Outcome::Failed) {
                                json!("AccountNotFound")
                            } else {
                                serde_json::Value::Null
                            };
                        let status = if err.is_null() {
                            json!({"Ok": null})
                        } else {
                            json!({"Err": err})
                        };
                        Ok(json!({"context": {"slot": 42}, "value": [{
                            "slot": 42, "confirmations": null, "err": err,
                            "status": status, "confirmationStatus": "finalized"
                        }]}))
                    }
                    _ => panic!("unexpected RPC request: {request:?}"),
                }
            })
        }

        fn get_transport_stats(&self) -> solana_client::rpc_sender::RpcTransportStats {
            Default::default()
        }
        fn url(&self) -> String {
            "mock-v1-bundle".into()
        }
    }

    #[tokio::test]
    async fn v1_bundle_sends_exact_wire_with_stable_outcomes_and_abort_indices() {
        use solana_client::rpc_client::RpcClientConfig;
        use std::sync::{Arc, Mutex};
        for (outcome, continue_on_error, expected_tags) in [
            (Outcome::Failed, false, ["failed", "ok", "aborted"]),
            (Outcome::Failed, true, ["failed", "ok", "ok"]),
            (Outcome::Unresolved, false, ["unresolved", "ok", "aborted"]),
        ] {
            let mut bundle = v1_test_bundle();
            let hash = Hash::new_unique();
            let signed = bundle
                .v1_transactions_with_blockhash(hash, |_| Ok(()))
                .unwrap();
            let first = *signed[0][0].signature();
            let submitted = Arc::new(Mutex::new(vec![]));
            bundle.ctx.client = RpcClient::new_sender(
                V1Sender {
                    expected: signed
                        .iter()
                        .flatten()
                        .map(|tx| (*tx.signature(), tx.serialize()))
                        .collect(),
                    first,
                    outcome,
                    submitted: submitted.clone(),
                },
                RpcClientConfig {
                    commitment_config: CommitmentConfig::confirmed(),
                    ..Default::default()
                },
            );
            let results = bundle
                .send_all_v1_with_options(
                    hash,
                    RpcSendTransactionConfig {
                        encoding: Some(UiTransactionEncoding::Base58),
                        ..Default::default()
                    },
                    continue_on_error,
                    |_| Ok(()),
                )
                .await
                .unwrap();
            assert_eq!(tags(&results), expected_tags);
            assert_eq!(
                submitted.lock().unwrap().len(),
                if continue_on_error { 3 } else { 2 }
            );
            if matches!(outcome, Outcome::Unresolved) {
                assert_eq!(
                    results[0].as_ref().unwrap_err().unresolved_signature(),
                    Some(&first)
                );
            }
            if !continue_on_error {
                assert!(matches!(
                    results[2],
                    Err(crate::Error::SendAborted { failed_at: 0 })
                ));
            }
        }
    }

    #[tokio::test]
    async fn v1_bundle_build_failure_submits_nothing() {
        use crate::transaction_builder::Config;
        use solana_sdk::{instruction::AccountMeta, signature::Keypair};
        use std::sync::Arc;

        for oversized in [false, true] {
            let cfg = Config::new(
                Cluster::Devnet,
                Arc::new(Keypair::new()),
                CommitmentConfig::confirmed(),
            );
            let mut builder = BundleBuilder::from_rpc_client_with_options(
                RpcClient::new_sender(
                    V1Sender {
                        expected: HashMap::new(),
                        first: Signature::default(),
                        outcome: Outcome::Landed,
                        submitted: Default::default(),
                    },
                    Default::default(),
                ),
                BundleOptions {
                    max_packet_size: Some(8192),
                    ..BundleOptions::v1(Default::default())
                },
            );
            builder
                .try_push_with_opts(
                    TransactionBuilder::new(Pubkey::new_unique(), &cfg).args(vec![1]),
                    true,
                )
                .map_err(|(_, err)| err)
                .unwrap();
            let invalid = TransactionBuilder::new(Pubkey::new_unique(), &cfg);
            let invalid = if oversized {
                invalid.args(vec![0; 4096])
            } else {
                invalid
                    .args(vec![2])
                    .accounts(vec![AccountMeta::new_readonly(Pubkey::new_unique(), true)])
            };
            builder
                .try_push_with_opts(invalid, true)
                .map_err(|(_, err)| err)
                .unwrap();
            let result = match builder.build() {
                Ok(bundle) => {
                    bundle
                        .send_all_v1_with_options(
                            Hash::new_unique(),
                            Default::default(),
                            false,
                            |_| Ok(()),
                        )
                        .await
                }
                Err(err) => Err(err),
            };
            let error = result.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(if oversized { "4096" } else { "missing signer" }),
                "{error}"
            );
        }
    }
}
