use std::{
    collections::{HashMap, HashSet},
    ops::Deref,
};

#[cfg(client)]
use std::sync::{Arc, OnceLock};

use solana_sdk::{
    address_lookup_table::AddressLookupTableAccount,
    commitment_config::CommitmentConfig,
    hash::Hash,
    instruction::{AccountMeta, Instruction},
    message::{v0, VersionedMessage},
    pubkey::Pubkey,
    signer::Signer,
    transaction::VersionedTransaction,
};

#[cfg(anchor)]
use anchor_lang::prelude::*;

#[cfg(client)]
use solana_client::{nonblocking::rpc_client::RpcClient, rpc_config::RpcSendTransactionConfig};

#[cfg(client)]
use solana_sdk::signature::Signature;

use crate::{
    address_lookup_table::AddressLookupTables,
    cluster::Cluster,
    compute_budget::ComputeBudget,
    instruction_group::{AtomicGroupOptions, ComputeBudgetOptions, GetInstructionsOptions},
    signer::{BoxClonableSigner, TransactionSigners},
    AtomicGroup,
};

#[cfg(client)]
use crate::{
    bundle_builder::{BundleBuilder, BundleOptions},
    client::SendAndConfirm,
    rent_cache::RentCache,
    utils::WithSlot,
};

/// Wallet Config.
#[derive(Clone)]
pub struct Config<C> {
    cluster: Cluster,
    payer: C,
    options: CommitmentConfig,
    /// Shared by the clones of this config. Replaced when the cluster or options change.
    #[cfg(client)]
    rent_cache: Arc<RentCache>,
    /// Shared by the clones of this config. Replaced when the cluster or options change.
    #[cfg(client)]
    shared_rpc: Arc<OnceLock<Arc<RpcClient>>>,
}

impl<C> Config<C> {
    /// Create a new wallet config.
    pub fn new(cluster: Cluster, payer: C, options: CommitmentConfig) -> Self {
        Self {
            cluster,
            payer,
            options,
            #[cfg(client)]
            rent_cache: Default::default(),
            #[cfg(client)]
            shared_rpc: Default::default(),
        }
    }

    /// Get cluster.
    pub fn cluster(&self) -> &Cluster {
        &self.cluster
    }

    /// Get commitment config.
    pub fn commitment(&self) -> &CommitmentConfig {
        &self.options
    }

    /// Create a Solana RPC Client.
    ///
    /// Every call creates a new client with its own connection pool. Prefer
    /// [`Self::shared_rpc`] on paths that run repeatedly.
    #[cfg(client)]
    pub fn rpc(&self) -> RpcClient {
        self.cluster.rpc(self.options)
    }

    /// Get the Solana RPC Client shared by this config and all of its clones.
    ///
    /// The client is created on first use and keeps its connection pool for as long as any clone
    /// of the config (or any bundle built from it) is alive. [`Self::set_cluster`] and
    /// [`Self::set_options`] start a new one.
    #[cfg(client)]
    pub fn shared_rpc(&self) -> Arc<RpcClient> {
        self.shared_rpc.get_or_init(|| Arc::new(self.rpc())).clone()
    }

    /// Get the minimum balance for rent exemption of an account with `data_len` bytes of data.
    ///
    /// The value is read from the cluster once per data length and then reused by every clone of
    /// this config for a few minutes, so building many accounts of the same size does not make an
    /// RPC call each. [`Self::set_cluster`] and [`Self::set_options`] drop what was cached.
    #[cfg(client)]
    pub async fn minimum_balance_for_rent_exemption(&self, data_len: usize) -> crate::Result<u64> {
        if let Some(lamports) = self.rent_cache.get(data_len) {
            return Ok(lamports);
        }
        let lamports = self
            .shared_rpc()
            .get_minimum_balance_for_rent_exemption(data_len)
            .await
            .map_err(crate::Error::custom)?;
        self.rent_cache.insert(data_len, lamports);
        Ok(lamports)
    }

    /// Set payer.
    pub fn set_payer<C2>(self, payer: C2) -> Config<C2> {
        Config {
            cluster: self.cluster,
            payer,
            options: self.options,
            #[cfg(client)]
            rent_cache: self.rent_cache,
            #[cfg(client)]
            shared_rpc: self.shared_rpc,
        }
    }

    /// Set cluster.
    pub fn set_cluster(mut self, url: impl AsRef<str>) -> crate::Result<Self> {
        self.cluster = url.as_ref().parse()?;
        #[cfg(client)]
        {
            self.rent_cache = Default::default();
            self.shared_rpc = Default::default();
        }
        Ok(self)
    }

    /// Set options.
    pub fn set_options(mut self, options: CommitmentConfig) -> Self {
        self.options = options;
        #[cfg(client)]
        {
            self.rent_cache = Default::default();
            self.shared_rpc = Default::default();
        }
        self
    }
}

impl<C: Deref<Target = impl Signer>> Config<C> {
    /// Get payer pubkey.
    pub fn payer(&self) -> Pubkey {
        self.payer.pubkey()
    }
}

/// A builder for a transaction.
#[must_use = "transaction builder do nothing if not built"]
#[derive(Clone)]
pub struct TransactionBuilder<'a, C, T = ()> {
    output: T,
    program_id: Pubkey,
    cfg: Config<C>,
    signers: Vec<&'a dyn Signer>,
    owned_signers: Vec<BoxClonableSigner<'static>>,
    pre_instructions: Vec<Instruction>,
    accounts: Vec<AccountMeta>,
    instruction_data: Option<Vec<u8>>,
    compute_budget: ComputeBudget,
    luts: HashMap<Pubkey, Vec<Pubkey>>,
}

impl<'a, C: Deref<Target = impl Signer> + Clone> TransactionBuilder<'a, C> {
    /// Create a new transaction builder.
    pub fn new(program_id: Pubkey, cfg: &Config<C>) -> Self {
        Self {
            output: (),
            program_id,
            cfg: cfg.clone(),
            signers: Default::default(),
            owned_signers: Default::default(),
            pre_instructions: Default::default(),
            accounts: Default::default(),
            instruction_data: None,
            compute_budget: ComputeBudget::default(),
            luts: Default::default(),
        }
    }

    /// Merge other [`TransactionBuilder`]. The rpc fields will be empty after merging,
    /// i.e., `take_rpc` will return `None`.
    /// ## Panics
    /// Return if there are any errors.
    /// ## Notes
    /// - All options including `cluster`, `commiment` and `program_id` will still be
    ///   the same of `self` after merging.
    #[inline]
    pub fn merge(mut self, mut other: Self) -> Self {
        self.try_merge(&mut other)
            .unwrap_or_else(|err| panic!("failed to merge: {err}"));
        self
    }

    /// Merge other [`TransactionBuilder`]. The rpc fields will be empty after merging,
    /// i.e., `take_rpc` will return `None`.
    /// ## Errors
    /// Return error if the `payer`s are not the same.
    /// ## Notes
    /// - When success, the `other` will become a empty [`TransactionBuilder`].
    /// - All options including `cluster`, `commiment`, and `program_id` will still be
    ///   the same of `self` after merging.
    pub fn try_merge(&mut self, other: &mut Self) -> crate::Result<()> {
        if self.cfg.payer() != other.cfg.payer() {
            return Err(crate::Error::MergeTransaction("payer mismatched"));
        }

        // Push the rpc ix before merging.
        if let Some(ix) = self.take_instruction() {
            self.pre_instructions.push(ix);
        }

        // Merge ixs.
        self.pre_instructions.append(&mut other.pre_instructions);
        if let Some(ix) = other.take_instruction() {
            self.pre_instructions.push(ix);
        }

        // Merge signers.
        self.signers.append(&mut other.signers);

        // Merge owned signers.
        self.owned_signers.append(&mut other.owned_signers);

        // Merge compute budget.
        self.compute_budget += std::mem::take(&mut other.compute_budget);

        // Merge LUTs.
        self.luts.extend(other.luts.drain());
        Ok(())
    }

    /// Convert into a [`BundleBuilder`] with the given options.
    #[cfg(client)]
    pub fn into_bundle_with_options(
        self,
        options: BundleOptions,
    ) -> crate::Result<BundleBuilder<'a, C>> {
        let mut bundle =
            BundleBuilder::from_shared_rpc_client_with_options(self.cfg.shared_rpc(), options);
        bundle.push(self)?;
        Ok(bundle)
    }

    /// Convert into a [`BundleBuilder`].
    #[cfg(client)]
    pub fn into_bundle(self) -> crate::Result<BundleBuilder<'a, C>> {
        self.into_bundle_with_options(Default::default())
    }

    /// Converts into a [`AtomicGroup`].
    pub fn into_atomic_group(
        self,
        cfg_signers: &mut TransactionSigners<C>,
        signers: &mut HashMap<Pubkey, &'a dyn Signer>,
        luts: &mut AddressLookupTables,
        options: AtomicGroupOptions,
    ) -> AtomicGroup {
        let payer = self.get_payer();
        let instructions = self.instructions_with_options(true, None, None);
        let mut group = AtomicGroup::with_instructions_and_options(&payer, instructions, options);
        for signer in self.signers.iter() {
            group.add_signer(&signer.pubkey());
        }
        for signer in self.owned_signers {
            group.add_owned_signer(signer);
        }
        *group.compute_budget_mut() = self.compute_budget;
        cfg_signers.insert(self.cfg.payer);
        signers.extend(self.signers.into_iter().map(|k| (k.pubkey(), k)));
        luts.extend(self.luts);
        group
    }
}

impl<'a, C: Deref<Target = impl Signer> + Clone, T> TransactionBuilder<'a, C, T> {
    /// Set payer.
    pub fn payer<C2>(self, payer: C2) -> TransactionBuilder<'a, C2, T> {
        TransactionBuilder {
            output: self.output,
            program_id: self.program_id,
            cfg: self.cfg.set_payer(payer),
            signers: self.signers,
            owned_signers: self.owned_signers,
            pre_instructions: self.pre_instructions,
            accounts: self.accounts,
            instruction_data: self.instruction_data,
            compute_budget: self.compute_budget,
            luts: self.luts,
        }
    }

    /// Get the pubkey of the payer.
    pub fn get_payer(&self) -> Pubkey {
        self.cfg.payer()
    }

    /// Set cluster.
    pub fn cluster(mut self, url: impl AsRef<str>) -> crate::Result<Self> {
        self.cfg = self.cfg.set_cluster(url)?;
        Ok(self)
    }

    /// Set commiment options.
    pub fn options(mut self, options: CommitmentConfig) -> Self {
        self.cfg = self.cfg.set_options(options);
        self
    }

    /// Add a signer to the signer list.
    pub fn signer(mut self, signer: &'a dyn Signer) -> Self {
        self.signers.push(signer);
        self
    }

    /// Add a owned signer to the signer list.
    pub fn owned_signer(mut self, signer: impl Signer + Clone + 'static) -> Self {
        self.owned_signers.push(BoxClonableSigner::new(signer));
        self
    }

    /// Set program id.
    pub fn program(mut self, program_id: Pubkey) -> Self {
        self.program_id = program_id;
        self
    }

    /// Append accounts for the main instruction.
    pub fn accounts(mut self, mut accounts: Vec<AccountMeta>) -> Self {
        self.accounts.append(&mut accounts);
        self
    }

    /// Append accounts for the main instruction.
    #[cfg(feature = "anchor")]
    pub fn anchor_accounts(self, accounts: impl ToAccountMetas) -> Self {
        self.accounts(accounts.to_account_metas(None))
    }

    /// Set arguments for the main instruction.
    pub fn args(mut self, args: Vec<u8>) -> Self {
        self.instruction_data = Some(args);
        self
    }

    /// Set arguments for the main instruction.
    #[cfg(feature = "anchor")]
    pub fn anchor_args(self, args: impl anchor_lang::InstructionData) -> Self {
        self.args(args.data())
    }

    /// Set compute budget.
    pub fn compute_budget(mut self, budget: ComputeBudget) -> Self {
        self.compute_budget = budget;
        self
    }

    /// Get mutable reference to the compute budget.
    pub fn compute_budget_mut(&mut self) -> &mut ComputeBudget {
        &mut self.compute_budget
    }

    fn get_compute_budget_instructions(
        &self,
        compute_unit_price_micro_lamports: Option<u64>,
        compute_unit_min_priority_lamports: Option<u64>,
    ) -> Vec<Instruction> {
        self.compute_budget.compute_budget_instructions(
            compute_unit_price_micro_lamports,
            compute_unit_min_priority_lamports,
        )
    }

    /// Take and construct the "main" instruction if present.
    pub fn take_instruction(&mut self) -> Option<Instruction> {
        let ix_data = self.instruction_data.take()?;
        Some(Instruction {
            program_id: self.program_id,
            data: ix_data,
            accounts: std::mem::take(&mut self.accounts),
        })
    }

    /// Construct the "main" instruction if present.
    fn get_instruction(&self) -> Option<Instruction> {
        let ix_data = self.instruction_data.as_ref()?;
        Some(Instruction {
            program_id: self.program_id,
            data: ix_data.clone(),
            accounts: self.accounts.clone(),
        })
    }

    /// Construct all instructions.
    pub fn instructions(&self) -> Vec<Instruction> {
        self.instructions_with_options(false, None, None)
    }

    /// Construct all instructions with options.
    pub fn instructions_with_options(
        &self,
        without_compute_budget: bool,
        compute_unit_price_micro_lamports: Option<u64>,
        compute_unit_min_priority_lamports: Option<u64>,
    ) -> Vec<Instruction> {
        let mut instructions = if without_compute_budget {
            Vec::default()
        } else {
            self.get_compute_budget_instructions(
                compute_unit_price_micro_lamports,
                compute_unit_min_priority_lamports,
            )
        };
        instructions.append(&mut self.pre_instructions.clone());
        if let Some(ix) = self.get_instruction() {
            instructions.push(ix);
        }
        instructions
    }

    /// Get the output.
    pub fn get_output(&self) -> &T {
        &self.output
    }

    /// Set the output and return the previous.
    pub fn swap_output<U>(self, output: U) -> (TransactionBuilder<'a, C, U>, T) {
        let Self {
            cfg,
            signers,
            owned_signers,
            output: previous,
            program_id,
            pre_instructions,
            accounts,
            instruction_data,
            compute_budget,
            luts,
        } = self;

        (
            TransactionBuilder {
                cfg,
                signers,
                owned_signers,
                output,
                program_id,
                pre_instructions,
                accounts,
                instruction_data,
                compute_budget,
                luts,
            },
            previous,
        )
    }

    /// Set the output.
    pub fn output<U>(self, output: U) -> TransactionBuilder<'a, C, U> {
        self.swap_output(output).0
    }

    /// Clear the output.
    pub fn clear_output(self) -> TransactionBuilder<'a, C, ()> {
        self.swap_output(()).0
    }

    /// Insert an instruction before the "main" instruction.
    pub fn pre_instruction(mut self, ix: Instruction, append: bool) -> Self {
        if append {
            self.pre_instructions.push(ix);
        } else {
            self.pre_instructions.insert(0, ix);
        }

        self
    }

    /// Insert instructions before the "main" instruction.
    pub fn pre_instructions(mut self, mut ixs: Vec<Instruction>, append: bool) -> Self {
        if append {
            self.pre_instructions.append(&mut ixs);
        } else {
            ixs.append(&mut self.pre_instructions);
            self.pre_instructions = ixs;
        }

        self
    }

    /// Insert an [`AtomicGroup`] before the "main" instruction.
    pub fn pre_atomic_group(self, ag: AtomicGroup, append: bool) -> Self {
        let ixs = ag
            .instructions_with_options(GetInstructionsOptions {
                compute_budget: ComputeBudgetOptions {
                    without_compute_budget: true,
                    ..Default::default()
                },
                ..Default::default()
            })
            .map(|ix| (*ix).clone())
            .collect();
        self.pre_instructions(ixs, append)
    }

    /// Insert an address lookup table account.
    pub fn lookup_table(mut self, account: AddressLookupTableAccount) -> Self {
        self.luts.insert(account.key, account.addresses);
        self
    }

    /// Insert many address lookup tables.
    pub fn lookup_tables(
        mut self,
        tables: impl IntoIterator<Item = (Pubkey, Vec<Pubkey>)>,
    ) -> Self {
        self.luts.extend(tables);
        self
    }

    fn v0_message_with_blockhash_and_options(
        &self,
        latest_hash: Hash,
        without_compute_budget: bool,
        compute_unit_price_micro_lamports: Option<u64>,
        compute_unit_min_priority_lamports: Option<u64>,
        with_luts: bool,
    ) -> crate::Result<v0::Message> {
        let instructions = self.instructions_with_options(
            without_compute_budget,
            compute_unit_price_micro_lamports,
            compute_unit_min_priority_lamports,
        );
        let luts = if with_luts {
            self.luts
                .iter()
                .map(|(key, addresses)| AddressLookupTableAccount {
                    key: *key,
                    addresses: addresses.clone(),
                })
                .collect::<Vec<_>>()
        } else {
            vec![]
        };
        let message =
            v0::Message::try_compile(&self.cfg.payer(), &instructions, &luts, latest_hash)?;

        Ok(message)
    }

    /// Get versioned message with the given hash and options.
    pub fn message_with_blockhash_and_options(
        &self,
        latest_hash: Hash,
        without_compute_budget: bool,
        compute_unit_price_micro_lamports: Option<u64>,
        compute_unit_min_priority_lamports: Option<u64>,
    ) -> crate::Result<VersionedMessage> {
        Ok(VersionedMessage::V0(
            self.v0_message_with_blockhash_and_options(
                latest_hash,
                without_compute_budget,
                compute_unit_price_micro_lamports,
                compute_unit_min_priority_lamports,
                true,
            )?,
        ))
    }

    /// Get versioned message with options.
    #[cfg(client)]
    pub async fn message_with_options(
        &self,
        without_compute_budget: bool,
        compute_unit_price_micro_lamports: Option<u64>,
        compute_unit_min_priority_lamports: Option<u64>,
    ) -> crate::Result<VersionedMessage> {
        let client = self.cfg.shared_rpc();
        let latest_hash = client.get_latest_blockhash().await.map_err(Box::new)?;

        self.message_with_blockhash_and_options(
            latest_hash,
            without_compute_budget,
            compute_unit_price_micro_lamports,
            compute_unit_min_priority_lamports,
        )
    }

    /// Compile and sign a v1 transaction using the caller's blockhash and inline limits.
    ///
    /// Preserves instruction order and derives inline limits and fees from the builder
    /// compute budget and supplied overrides. Lookup tables are unused.
    /// The callback inspects the compiled message before requesting signatures.
    pub fn v1_transaction_with_blockhash(
        &self,
        recent_blockhash: Hash,
        options: crate::transaction_v1::TransactionOptions,
        before_sign: impl FnOnce(&crate::transaction_v1::Message) -> crate::Result<()>,
    ) -> crate::Result<crate::transaction_v1::Transaction> {
        let config = self.compute_budget.v1_transaction_config(&options, 0)?;
        let instructions = self.instructions_with_options(true, None, None);
        let message = crate::transaction_v1::Message::try_compile(
            &self.get_payer(),
            &instructions,
            recent_blockhash,
            config,
        )?;
        before_sign(&message)?;
        let signers = crate::signer::unique_signers(
            std::iter::once(&*self.cfg.payer as &dyn Signer)
                .chain(self.signers.iter().copied())
                .chain(
                    self.owned_signers
                        .iter()
                        .map(|signer| signer as &dyn Signer),
                ),
        )?;
        message.try_sign(&signers)
    }

    /// Sign and send v1 with an explicit blockhash and inline transaction limits.
    ///
    /// Unresolved sends retain the signed signature for caller reconciliation.
    #[cfg(client)]
    pub async fn send_v1_with_options(
        &self,
        recent_blockhash: Hash,
        transaction_options: crate::transaction_v1::TransactionOptions,
        send_config: RpcSendTransactionConfig,
        before_sign: impl FnOnce(&crate::transaction_v1::Message) -> crate::Result<()>,
    ) -> crate::Result<WithSlot<Signature>> {
        let tx =
            self.v1_transaction_with_blockhash(recent_blockhash, transaction_options, before_sign)?;
        tx.send_and_confirm(self.cfg.shared_rpc().as_ref(), send_config)
            .await
    }

    /// Get signed transaction with blockhash and options.
    pub fn signed_transaction_with_blockhash_and_options(
        &self,
        latest_hash: Hash,
        without_compute_budget: bool,
        compute_unit_price_micro_lamports: Option<u64>,
        compute_unit_min_priority_lamports: Option<u64>,
        before_sign: impl FnOnce(&VersionedMessage) -> crate::Result<()>,
    ) -> crate::Result<VersionedTransaction> {
        let message = self.message_with_blockhash_and_options(
            latest_hash,
            without_compute_budget,
            compute_unit_price_micro_lamports,
            compute_unit_min_priority_lamports,
        )?;
        (before_sign)(&message)?;
        let mut signers = self.signers.clone();
        signers.push(&*self.cfg.payer);
        for signer in self.owned_signers.iter() {
            signers.push(signer);
        }

        let tx = VersionedTransaction::try_new(message, &signers)?;

        Ok(tx)
    }

    /// Get signed transactoin with options.
    #[cfg(client)]
    pub async fn signed_transaction_with_options(
        &self,
        without_compute_budget: bool,
        compute_unit_price_micro_lamports: Option<u64>,
        compute_unit_min_priority_lamports: Option<u64>,
        before_sign: impl FnOnce(&VersionedMessage) -> crate::Result<()>,
    ) -> crate::Result<VersionedTransaction> {
        let client = self.cfg.shared_rpc();
        let latest_hash = client.get_latest_blockhash().await.map_err(Box::new)?;

        self.signed_transaction_with_blockhash_and_options(
            latest_hash,
            without_compute_budget,
            compute_unit_price_micro_lamports,
            compute_unit_min_priority_lamports,
            before_sign,
        )
    }

    /// Sign and send the transaction with options.
    #[cfg(client)]
    pub async fn send_with_options(
        &self,
        without_compute_budget: bool,
        compute_unit_price_micro_lamports: Option<u64>,
        compute_unit_min_priority_lamports: Option<u64>,
        mut config: RpcSendTransactionConfig,
        before_sign: impl FnOnce(&VersionedMessage) -> crate::Result<()>,
    ) -> crate::Result<WithSlot<Signature>> {
        let client = self.cfg.shared_rpc();
        let latest_hash = client.get_latest_blockhash().await.map_err(Box::new)?;

        let tx = self.signed_transaction_with_blockhash_and_options(
            latest_hash,
            without_compute_budget,
            compute_unit_price_micro_lamports,
            compute_unit_min_priority_lamports,
            before_sign,
        )?;

        config.preflight_commitment = config
            .preflight_commitment
            .or(Some(client.commitment().commitment));

        let signature = client
            .send_and_confirm_transaction_with_config(&tx, config)
            .await
            .map_err(Box::new)?;

        Ok(signature)
    }

    /// Build and send the transaction without preflight.
    #[cfg(client)]
    pub async fn send_without_preflight(self) -> crate::Result<Signature> {
        Ok(self
            .send_with_options(
                false,
                None,
                None,
                RpcSendTransactionConfig {
                    skip_preflight: true,
                    ..Default::default()
                },
                default_before_sign,
            )
            .await?
            .into_value())
    }

    /// Build and send the transaction with default options.
    #[cfg(client)]
    pub async fn send(self) -> crate::Result<Signature> {
        Ok(self
            .send_with_options(false, None, None, Default::default(), default_before_sign)
            .await?
            .into_value())
    }

    /// Get complete lookup table.
    pub fn get_complete_lookup_table(&self) -> HashSet<Pubkey> {
        self.luts
            .values()
            .flatten()
            .copied()
            .collect::<HashSet<_>>()
    }

    /// Get luts.
    pub fn get_luts(&self) -> &HashMap<Pubkey, Vec<Pubkey>> {
        &self.luts
    }

    /// Estimates the size of the result transaction.
    ///
    /// See [`transaction_size()`](crate::utils::transaction_size()) for more information.
    pub fn transaction_size(&self, is_versioned_transaction: bool) -> usize {
        let lookup_table = self.get_complete_lookup_table();
        crate::utils::transaction_size(
            self.get_payer(),
            &self.instructions(),
            is_versioned_transaction,
            Some(&lookup_table),
            self.get_luts().len(),
        )
    }

    /// Estimated the execution fee of the result transaction.
    #[cfg(client)]
    pub async fn estimate_execution_fee(
        &self,
        _client: &RpcClient,
        compute_unit_price_micro_lamports: Option<u64>,
    ) -> crate::Result<u64> {
        let ixs = self.instructions_with_options(true, None, None);

        let num_signers = ixs
            .iter()
            .flat_map(|ix| ix.accounts.iter())
            .filter(|meta| meta.is_signer)
            .map(|meta| &meta.pubkey)
            .collect::<HashSet<_>>()
            .len() as u64;
        let fee = num_signers * 5_000
            + self
                .compute_budget
                .fee(compute_unit_price_micro_lamports, None);
        Ok(fee)
    }
}

/// Default `before_sign` callback.
pub fn default_before_sign(_message: &VersionedMessage) -> crate::Result<()> {
    Ok(())
}

#[cfg(test)]
mod v1_tests {
    use std::{cell::Cell, rc::Rc};

    use solana_sdk::signature::{Keypair, Signature};

    use super::*;
    use crate::transaction_v1::{TransactionConfig, TransactionOptions};

    fn config(payer: Rc<Keypair>) -> Config<Rc<Keypair>> {
        Config::new(Cluster::Localnet, payer, CommitmentConfig::confirmed())
    }

    fn instruction(program_id: Pubkey, data: u8) -> Instruction {
        Instruction {
            program_id,
            accounts: vec![],
            data: vec![data],
        }
    }

    #[test]
    fn v1_preserves_instructions_inline_config_and_all_real_signers() {
        let payer = Rc::new(Keypair::new());
        let borrowed = Keypair::new();
        let owned = Rc::new(Keypair::new());
        let account = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let blockhash = Hash::new_unique();
        let limits = TransactionConfig {
            priority_fee_lamports: 123,
            compute_unit_limit: 321_000,
            loaded_accounts_data_size_limit: 65_536,
            heap_size: Some(65_536),
        };
        let options = TransactionOptions {
            priority_fee_lamports: Some(123),
            loaded_accounts_data_size_limit: Some(65_536),
            heap_size: Some(65_536),
            ..Default::default()
        };
        let builder = TransactionBuilder::new(program, &config(payer.clone()))
            .pre_instruction(instruction(program, 1), true)
            .pre_instruction(instruction(program, 2), true)
            .accounts(vec![
                AccountMeta::new_readonly(borrowed.pubkey(), true),
                AccountMeta::new_readonly(owned.pubkey(), true),
                AccountMeta::new_readonly(account, false),
            ])
            .args(vec![3])
            .signer(&*payer)
            .signer(&borrowed)
            .owned_signer(owned.clone())
            .compute_budget(ComputeBudget::default().with_limit(321_000))
            .lookup_table(AddressLookupTableAccount {
                key: Pubkey::new_unique(),
                addresses: vec![account],
            });
        let tx = builder
            .v1_transaction_with_blockhash(blockhash, options, |message| {
                assert_eq!(message.config(), &limits);
                assert_eq!(message.recent_blockhash(), &blockhash);
                assert_eq!(message.instructions().len(), 3);
                Ok(())
            })
            .unwrap();
        let message = tx.message();
        assert_eq!(message.serialize()[0], 0x81);
        assert!(message.account_keys().contains(&account));
        assert!(!message
            .account_keys()
            .contains(&solana_sdk::compute_budget::id()));
        assert_eq!(
            message
                .instructions()
                .iter()
                .map(|ix| ix.data.clone())
                .collect::<Vec<_>>(),
            vec![vec![1], vec![2], vec![3]],
        );
        assert_eq!(tx.signatures().len(), 3);
        for (key, signature) in message.account_keys().iter().zip(tx.signatures()) {
            assert!(signature.verify(key.as_ref(), &message.serialize()));
        }
        let without_luts = TransactionBuilder {
            luts: HashMap::new(),
            ..builder.clone()
        };
        assert_eq!(
            tx,
            without_luts
                .v1_transaction_with_blockhash(blockhash, options, |_| Ok(()))
                .unwrap(),
        );
    }

    #[derive(Clone)]
    struct CountingSigner {
        keypair: Rc<Keypair>,
        calls: Rc<Cell<usize>>,
    }

    impl Signer for CountingSigner {
        fn pubkey(&self) -> Pubkey {
            self.keypair.pubkey()
        }

        fn try_pubkey(&self) -> std::result::Result<Pubkey, solana_sdk::signer::SignerError> {
            self.keypair.try_pubkey()
        }

        fn sign_message(&self, message: &[u8]) -> Signature {
            self.calls.set(self.calls.get() + 1);
            self.keypair.sign_message(message)
        }

        fn try_sign_message(
            &self,
            message: &[u8],
        ) -> std::result::Result<Signature, solana_sdk::signer::SignerError> {
            Ok(self.sign_message(message))
        }

        fn is_interactive(&self) -> bool {
            false
        }
    }

    #[test]
    fn v1_rejects_before_signing_and_requires_every_signer() {
        let calls = Rc::new(Cell::new(0));
        let payer = Rc::new(CountingSigner {
            keypair: Rc::new(Keypair::new()),
            calls: calls.clone(),
        });
        let cfg = Config::new(Cluster::Localnet, payer, CommitmentConfig::confirmed());
        let builder = TransactionBuilder::new(Pubkey::new_unique(), &cfg).args(vec![1]);
        let err = builder
            .v1_transaction_with_blockhash(Hash::new_unique(), Default::default(), |_| {
                Err(crate::Error::custom("callback rejected"))
            })
            .unwrap_err();
        assert!(err.to_string().contains("callback rejected"));
        assert_eq!(calls.get(), 0);
        let oversized = builder.clone().args(vec![1; 4096]);
        assert!(oversized
            .v1_transaction_with_blockhash(Hash::new_unique(), Default::default(), |_| {
                panic!("oversized message must fail before callback")
            })
            .is_err());
        let missing = builder.accounts(vec![AccountMeta::new_readonly(Pubkey::new_unique(), true)]);
        assert!(missing
            .v1_transaction_with_blockhash(Hash::new_unique(), Default::default(), |_| Ok(()))
            .is_err());
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn existing_builder_path_still_emits_v0() {
        let payer = Rc::new(Keypair::new());
        let builder = TransactionBuilder::new(Pubkey::new_unique(), &config(payer)).args(vec![1]);
        let tx = builder
            .signed_transaction_with_blockhash_and_options(
                Hash::new_unique(),
                true,
                None,
                None,
                |_| Ok(()),
            )
            .unwrap();
        assert!(matches!(tx.message, VersionedMessage::V0(_)));
    }
}
