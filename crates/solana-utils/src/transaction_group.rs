use std::{borrow::BorrowMut, ops::Deref};

use solana_sdk::{
    hash::Hash, message::VersionedMessage, packet::PACKET_DATA_SIZE, pubkey::Pubkey,
    signer::Signer, transaction::VersionedTransaction,
};

use crate::{
    address_lookup_table::AddressLookupTables,
    instruction_group::{ComputeBudgetOptions, GetInstructionsOptions},
    signer::TransactionSigners,
    transaction_builder::default_before_sign,
    AtomicGroup, ParallelGroup,
};

const DEFAULT_MEMO_COMPUTE_UNITS: u32 = 50_000;

/// Transaction Group Options.
#[derive(Debug, Clone)]
pub struct TransactionGroupOptions {
    /// Max transaction size.
    pub max_transaction_size: usize,
    /// Max instructions per transaction.
    /// # Note
    /// - Compute budget instructions are ignored.
    pub max_instructions_per_tx: usize,
    /// Memo for each transaction in this group.
    pub memo: Option<String>,
    /// If set, the signer list for the memo instruction will be replaced.
    pub memo_signers: Option<Vec<Pubkey>>,
    /// Extra compute units.
    pub extra_compute_units: Option<u32>,
}

impl Default for TransactionGroupOptions {
    fn default() -> Self {
        Self {
            max_transaction_size: PACKET_DATA_SIZE,
            max_instructions_per_tx: 14,
            memo: None,
            memo_signers: None,
            extra_compute_units: None,
        }
    }
}

impl TransactionGroupOptions {
    pub(crate) fn instruction_options(
        &self,
        compute_budget: &ComputeBudgetOptions,
    ) -> GetInstructionsOptions {
        GetInstructionsOptions {
            compute_budget: compute_budget.clone(),
            memo: self.memo.clone(),
            memo_signers: self.memo_signers.clone(),
            extra_compute_units: self.extra_compute_units(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_transaction_batch<C: Deref<Target = impl Signer + ?Sized>>(
        &self,
        recent_blockhash: Hash,
        luts: &AddressLookupTables,
        compute_budget: &ComputeBudgetOptions,
        group: &ParallelGroup,
        signers: &TransactionSigners<C>,
        allow_partial_sign: bool,
        mut before_sign: impl FnMut(&VersionedMessage) -> crate::Result<()>,
    ) -> crate::Result<Vec<VersionedTransaction>> {
        group
            .iter()
            .map(|ag| {
                signers.sign_atomic_instruction_group(
                    ag,
                    recent_blockhash,
                    self.instruction_options(compute_budget),
                    Some(luts),
                    allow_partial_sign,
                    &mut before_sign,
                )
            })
            .collect()
    }

    fn optimizable(
        &self,
        x: &AtomicGroup,
        y: &AtomicGroup,
        luts: &AddressLookupTables,
        allow_payer_change: bool,
    ) -> bool {
        if !x.is_mergeable() || !y.is_mergeable() {
            return false;
        }

        if !allow_payer_change && x.payer() != y.payer() {
            return false;
        }

        let num_ixs = x.len() + y.len();
        if num_ixs > self.max_instructions_per_tx {
            return false;
        }

        let size = x.transaction_size_after_merge(
            y,
            true,
            Some(luts),
            self.instruction_options(&Default::default()),
        );
        if size > self.max_transaction_size {
            return false;
        }

        true
    }

    pub(crate) fn optimize<T: BorrowMut<AtomicGroup>>(
        &self,
        groups: &mut [T],
        luts: &AddressLookupTables,
        allow_payer_change: bool,
    ) -> bool {
        let indices = (0..groups.len()).collect::<Vec<_>>();

        let mut merged = false;
        let default_pubkey = Pubkey::default();
        for pair in indices.windows(2) {
            let [i, j] = *pair else { unreachable!() };
            if groups[i].borrow().is_empty() {
                // If the current group is empty, it can be considered as already merged into the following group.
                merged = true;
                continue;
            }
            if !self.optimizable(
                groups[i].borrow(),
                groups[j].borrow(),
                luts,
                allow_payer_change,
            ) {
                continue;
            }
            let mut group = AtomicGroup::new(&default_pubkey);
            std::mem::swap(groups[i].borrow_mut(), &mut group);
            std::mem::swap(groups[j].borrow_mut(), &mut group);
            groups[j].borrow_mut().merge(group);
            merged = true;
        }

        merged
    }

    pub(crate) fn extra_compute_units(&self) -> u32 {
        let default_extra_compute_units = match self.memo {
            Some(_) => {
                // TODO: estimate the default extra compute units based on the length of memo.
                DEFAULT_MEMO_COMPUTE_UNITS
            }
            None => 0,
        };
        self.extra_compute_units
            .unwrap_or(default_extra_compute_units)
    }
}

/// Transaction Group.
#[derive(Debug, Clone, Default)]
pub struct TransactionGroup {
    options: TransactionGroupOptions,
    luts: AddressLookupTables,
    groups: Vec<ParallelGroup>,
    v1: Option<crate::transaction_v1::TransactionOptions>,
}

impl TransactionGroup {
    /// Create with the given [`TransactionGroupOptions`] and [`AddressLookupTables`].
    pub fn with_options_and_luts(
        options: TransactionGroupOptions,
        luts: AddressLookupTables,
    ) -> Self {
        Self {
            options,
            luts,
            groups: Default::default(),
            v1: None,
        }
    }

    /// Create a group whose validation and packing use native v1 rules.
    #[cfg(any(client, test))]
    pub(crate) fn with_v1_options_and_luts(
        options: TransactionGroupOptions,
        luts: AddressLookupTables,
        v1: crate::transaction_v1::TransactionOptions,
    ) -> Self {
        Self {
            options,
            luts,
            groups: Vec::new(),
            v1: Some(v1),
        }
    }

    pub(crate) fn v1_options(&self) -> Option<&crate::transaction_v1::TransactionOptions> {
        self.v1.as_ref()
    }

    fn validate_one(&self, group: &AtomicGroup) -> crate::Result<()> {
        if let Some(v1) = &self.v1 {
            let message = group.v1_message_with_blockhash_and_options(
                Hash::default(),
                v1,
                self.options.instruction_options(&Default::default()),
            )?;
            if message.instructions().len() > self.options.max_instructions_per_tx {
                return Err(crate::Error::AddTransaction(
                    "Too many instructions for a single v1 transaction",
                ));
            }
            if message.serialized_size() > self.options.max_transaction_size {
                return Err(crate::Error::AddTransaction(
                    "v1 transaction size exceeds the configured maximum",
                ));
            }
            return Ok(());
        }
        if group.len() > self.options.max_instructions_per_tx {
            return Err(crate::Error::AddTransaction(
                "Too many instructions for a signle transaction",
            ));
        }
        let size = group.transaction_size(true, Some(&self.luts), Default::default());
        if size > self.options.max_transaction_size {
            return Err(crate::Error::AddTransaction(
                "Transaction size exceeds the `max_transaction_size` config",
            ));
        }
        Ok(())
    }

    /// Returns [`Ok`] if the given [`ParallelGroup`] can be added without error.
    pub fn validate_instruction_group(&self, group: &ParallelGroup) -> crate::Result<()> {
        for insts in group.iter() {
            if self.v1.is_some() && insts.is_empty() {
                continue;
            }
            self.validate_one(insts)?;
        }
        Ok(())
    }

    /// Add a [`ParallelGroup`].
    pub fn add(&mut self, group: impl Into<ParallelGroup>) -> crate::Result<&mut Self> {
        let group = group.into();
        if group.is_empty() {
            return Ok(self);
        }
        self.validate_instruction_group(&group)?;
        self.groups.push(group);
        Ok(self)
    }

    /// Optimize the transactions by repacking instructions to maximize space efficiency.
    pub fn optimize(&mut self, allow_payer_change: bool) -> &mut Self {
        if self.v1.is_some() {
            return self.optimize_v1(allow_payer_change);
        }
        for group in self.groups.iter_mut() {
            group.optimize(&self.options, &self.luts, allow_payer_change);
        }

        let indices = (0..self.groups.len()).collect::<Vec<_>>();
        let groups = &mut self.groups;

        let mut merged = false;
        for pair in indices.windows(2) {
            let [i, j] = *pair else {
                unreachable!();
            };
            let pg_i = &groups[i];
            let pg_j = &groups[j];

            if !pg_i.is_mergeable() || !pg_j.is_mergeable() {
                continue;
            }

            let (Some(group_i), Some(group_j)) = (pg_i.single(), pg_j.single()) else {
                continue;
            };
            if !self
                .options
                .optimizable(group_i, group_j, &self.luts, allow_payer_change)
            {
                continue;
            }
            let mut group = std::mem::take(&mut groups[i]);
            std::mem::swap(&mut groups[j], &mut group);
            groups[j]
                .single_mut()
                .unwrap()
                .merge(group.into_single().unwrap());
            merged = true;
        }

        if merged {
            self.groups = self
                .groups
                .drain(..)
                .filter(|group| !group.is_empty())
                .collect();
        }

        self
    }

    fn merge_v1_candidate(
        &self,
        first: &AtomicGroup,
        second: &AtomicGroup,
        allow_payer_change: bool,
    ) -> Option<AtomicGroup> {
        if !first.is_mergeable()
            || !second.is_mergeable()
            || (!allow_payer_change && first.payer() != second.payer())
        {
            return None;
        }
        let mut candidate = first.clone();
        candidate.merge(second.clone());
        // Match v0's effective CU cap, reserving the per-transaction extra units.
        let max_units = crate::compute_budget::ComputeBudget::MAX_COMPUTE_UNIT
            - self.options.extra_compute_units();
        let units = candidate.compute_budget().limit().min(max_units);
        candidate.compute_budget_mut().set_limit(units);
        self.validate_one(&candidate).ok()?;
        Some(candidate)
    }

    fn optimize_v1(&mut self, allow_payer_change: bool) -> &mut Self {
        let mut batches: Vec<ParallelGroup> = Vec::new();
        for batch in std::mem::take(&mut self.groups) {
            let options = batch.options().clone();
            let mut packed: Vec<AtomicGroup> = Vec::new();
            for atomic in batch.iter().filter(|atomic| !atomic.is_empty()) {
                if let Some(previous) = packed.last() {
                    if let Some(candidate) =
                        self.merge_v1_candidate(previous, atomic, allow_payer_change)
                    {
                        *packed.last_mut().unwrap() = candidate;
                        continue;
                    }
                }
                packed.push(atomic.clone());
            }
            if packed.is_empty() {
                continue;
            }
            let current = ParallelGroup::with_options(packed, options);
            if let Some(previous) = batches.last() {
                if previous.is_mergeable() && current.is_mergeable() {
                    if let (Some(first), Some(second)) = (previous.single(), current.single()) {
                        if let Some(candidate) =
                            self.merge_v1_candidate(first, second, allow_payer_change)
                        {
                            let merged_options = previous.options().clone();
                            *batches.last_mut().unwrap() =
                                ParallelGroup::with_options([candidate], merged_options);
                            continue;
                        }
                    }
                }
            }
            batches.push(current);
        }
        self.groups = batches;
        self
    }

    /// Build transactions.
    pub fn to_transactions<'a, C: Deref<Target = impl Signer + ?Sized>>(
        &'a self,
        signers: &'a TransactionSigners<C>,
        recent_blockhash: Hash,
        allow_partial_sign: bool,
    ) -> TransactionGroupIter<'a, C, fn(&VersionedMessage) -> crate::Result<()>> {
        self.to_transactions_with_options(
            signers,
            recent_blockhash,
            allow_partial_sign,
            Default::default(),
            default_before_sign,
        )
    }

    /// Build transactions.
    pub fn to_transactions_with_options<'a, C: Deref<Target = impl Signer + ?Sized>, F>(
        &'a self,
        signers: &'a TransactionSigners<C>,
        recent_blockhash: Hash,
        allow_partial_sign: bool,
        compute_budget: ComputeBudgetOptions,
        before_sign: F,
    ) -> TransactionGroupIter<'a, C, F>
    where
        F: FnMut(&VersionedMessage) -> crate::Result<()>,
    {
        TransactionGroupIter {
            signers,
            recent_blockhash,
            compute_budget,
            options: &self.options,
            luts: &self.luts,
            iter: self.groups.iter(),
            allow_partial_sign,
            before_sign,
            v1: self.v1.is_some(),
        }
    }

    /// Returns whether the transaction group is empty.
    pub fn is_empty(&self) -> bool {
        if self.v1.is_some() {
            self.len() == 0
        } else {
            self.groups.is_empty()
        }
    }

    /// Returns the total number of transactions.
    pub fn len(&self) -> usize {
        if self.v1.is_some() {
            self.groups
                .iter()
                .flat_map(|pg| pg.iter())
                .filter(|ag| !ag.is_empty())
                .count()
        } else {
            self.groups.iter().map(|pg| pg.len()).sum()
        }
    }

    /// Returns the options.
    pub fn options(&self) -> &TransactionGroupOptions {
        &self.options
    }

    /// Estimates the execution fee using this group's selected packing policy.
    ///
    /// For v1, fees come from the stored native settings; legacy overrides are
    /// ignored. Returns `u64::MAX` if the native total cannot be represented.
    /// Use [`Self::try_estimate_execution_fee`] for checked v1 estimation.
    pub fn estimate_execution_fee(
        &self,
        compute_unit_price_micro_lamports: Option<u64>,
        compute_unit_min_priority_lamports: Option<u64>,
    ) -> u64 {
        let (price, minimum) = if self.v1.is_some() {
            (None, None)
        } else {
            (
                compute_unit_price_micro_lamports,
                compute_unit_min_priority_lamports,
            )
        };
        self.try_estimate_execution_fee(price, minimum)
            .unwrap_or(u64::MAX)
    }

    /// Estimates the execution fee with checked native v1 arithmetic.
    ///
    /// V1 fee overrides must be selected before packing; passing either legacy
    /// override for a v1 group returns an error.
    pub fn try_estimate_execution_fee(
        &self,
        compute_unit_price_micro_lamports: Option<u64>,
        compute_unit_min_priority_lamports: Option<u64>,
    ) -> crate::Result<u64> {
        if let Some(v1) = self.v1_options() {
            if compute_unit_price_micro_lamports.is_some()
                || compute_unit_min_priority_lamports.is_some()
            {
                return Err(crate::Error::custom(
                    "v1 fee settings must be selected before packing",
                ));
            }
            return self
                .groups
                .iter()
                .flat_map(|pg| pg.iter())
                .filter(|ag| !ag.is_empty())
                .try_fold(0u64, |total, ag| {
                    let message = ag.v1_message_with_blockhash_and_options(
                        Hash::default(),
                        v1,
                        self.options.instruction_options(&Default::default()),
                    )?;
                    u64::from(message.header().num_required_signatures)
                        .checked_mul(5_000)
                        .and_then(|base| base.checked_add(message.config().priority_fee_lamports))
                        .and_then(|fee| total.checked_add(fee))
                        .ok_or_else(|| crate::Error::custom("v1 execution fee overflow"))
                });
        }
        let extra_compute_units = self.options.extra_compute_units();
        Ok(self
            .groups
            .iter()
            .map(|pg| {
                pg.estimate_execution_fee_with_extra_units(
                    compute_unit_price_micro_lamports,
                    compute_unit_min_priority_lamports,
                    extra_compute_units,
                )
            })
            .sum())
    }

    /// Returns [`ParallelGroup`]s.
    pub fn groups(&self) -> &[ParallelGroup] {
        &self.groups
    }

    /// Returns Address Lookup Tables.
    pub fn luts(&self) -> &AddressLookupTables {
        &self.luts
    }
}

/// Transaction Group Iter.
pub struct TransactionGroupIter<'a, C, F> {
    signers: &'a TransactionSigners<C>,
    recent_blockhash: Hash,
    compute_budget: ComputeBudgetOptions,
    options: &'a TransactionGroupOptions,
    luts: &'a AddressLookupTables,
    iter: std::slice::Iter<'a, ParallelGroup>,
    allow_partial_sign: bool,
    before_sign: F,
    v1: bool,
}

impl<C: Deref<Target = impl Signer + ?Sized>, F> Iterator for TransactionGroupIter<'_, C, F>
where
    F: FnMut(&VersionedMessage) -> crate::Result<()>,
{
    type Item = crate::Result<Vec<VersionedTransaction>>;

    fn next(&mut self) -> Option<Self::Item> {
        let group = self.iter.next()?;
        if self.v1 {
            return Some(Err(crate::Error::custom(
                "v1-packed groups require native v1 serialization",
            )));
        }
        Some(self.options.build_transaction_batch(
            self.recent_blockhash,
            self.luts,
            &self.compute_budget,
            group,
            self.signers,
            self.allow_partial_sign,
            &mut self.before_sign,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use solana_sdk::{
        pubkey::Pubkey,
        signature::{Keypair, Signature},
    };

    use super::*;

    #[test]
    fn fully_sign() -> crate::Result<()> {
        use solana_sdk::system_instruction::transfer;

        let payer_1 = Arc::new(Keypair::new());
        let payer_1_pubkey = payer_1.pubkey();

        let payer_2 = Arc::new(Keypair::new());
        let payer_2_pubkey = payer_2.pubkey();

        let payer_3 = Arc::new(Keypair::new());
        let payer_3_pubkey = payer_3.pubkey();

        let signers = TransactionSigners::from_iter([payer_1, payer_2, payer_3]);

        let ig = [
            {
                let mut ag = AtomicGroup::with_instructions(
                    &payer_1_pubkey,
                    [
                        transfer(&payer_1_pubkey, &Pubkey::new_unique(), 1),
                        transfer(&payer_2_pubkey, &payer_1_pubkey, 1),
                    ],
                );
                ag.add_signer(&payer_2_pubkey);
                ag
            },
            AtomicGroup::with_instructions(
                &payer_3_pubkey,
                [
                    transfer(&payer_3_pubkey, &Pubkey::new_unique(), 1),
                    transfer(&payer_3_pubkey, &Pubkey::new_unique(), 1),
                ],
            ),
        ]
        .into_iter()
        .collect::<ParallelGroup>();

        let mut group = TransactionGroup::default();
        let txns = group
            .add(ig)?
            .to_transactions(&signers, Hash::default(), false);

        for (idx, res) in txns.enumerate() {
            for txn in res.inspect_err(|err| eprintln!("[{idx}]: {err}"))? {
                txn.verify_and_hash_message()
                    .expect("should be fully signed");
            }
        }
        Ok(())
    }

    #[test]
    fn partially_sign() -> crate::Result<()> {
        use solana_sdk::system_instruction::transfer;

        let payer_1 = Arc::new(Keypair::new());
        let payer_1_pubkey = payer_1.pubkey();

        let payer_2 = Arc::new(Keypair::new());
        let payer_2_pubkey = payer_2.pubkey();

        let payer_3 = Arc::new(Keypair::new());
        let payer_3_pubkey = payer_3.pubkey();

        let signers = TransactionSigners::from_iter([payer_1, payer_3]);

        let ig = [
            {
                let mut ag = AtomicGroup::with_instructions(
                    &payer_1_pubkey,
                    [
                        transfer(&payer_1_pubkey, &Pubkey::new_unique(), 1),
                        transfer(&payer_2_pubkey, &payer_1_pubkey, 1),
                    ],
                );
                ag.add_signer(&payer_2_pubkey);
                ag
            },
            AtomicGroup::with_instructions(
                &payer_3_pubkey,
                [
                    transfer(&payer_3_pubkey, &Pubkey::new_unique(), 1),
                    transfer(&payer_3_pubkey, &Pubkey::new_unique(), 1),
                ],
            ),
        ]
        .into_iter()
        .collect::<ParallelGroup>();

        let mut group = TransactionGroup::default();
        let txns = group
            .add(ig)?
            .to_transactions(&signers, Hash::default(), true);

        for res in txns {
            for txn in res? {
                let results = txn.verify_with_results();
                for (idx, result) in results.into_iter().enumerate() {
                    if !result {
                        assert_eq!(txn.signatures[idx], Signature::default());
                    }
                }
            }
        }

        Ok(())
    }

    #[test]
    fn optimize() -> crate::Result<()> {
        use solana_sdk::system_instruction::transfer;

        let payer_1 = Arc::new(Keypair::new());
        let payer_1_pubkey = payer_1.pubkey();

        let payer_2 = Arc::new(Keypair::new());
        let payer_2_pubkey = payer_2.pubkey();

        let payer_3 = Arc::new(Keypair::new());
        let payer_3_pubkey = payer_3.pubkey();

        let signers = TransactionSigners::from_iter([payer_1, payer_2, payer_3]);

        let ig_1 = [
            {
                let mut ag = AtomicGroup::with_instructions(
                    &payer_1_pubkey,
                    [
                        transfer(&payer_1_pubkey, &Pubkey::new_unique(), 1),
                        transfer(&payer_2_pubkey, &payer_1_pubkey, 1),
                    ],
                );
                ag.add_signer(&payer_2_pubkey);
                ag
            },
            AtomicGroup::with_instructions(
                &payer_3_pubkey,
                [
                    transfer(&payer_3_pubkey, &Pubkey::new_unique(), 1),
                    transfer(&payer_3_pubkey, &Pubkey::new_unique(), 1),
                ],
            ),
        ]
        .into_iter()
        .collect::<ParallelGroup>();

        let ig_2 = [
            {
                let mut ag = AtomicGroup::with_instructions(
                    &payer_1_pubkey,
                    [
                        transfer(&payer_1_pubkey, &Pubkey::new_unique(), 1),
                        transfer(&payer_2_pubkey, &payer_1_pubkey, 1),
                    ],
                );
                ag.add_signer(&payer_2_pubkey);
                ag
            },
            AtomicGroup::with_instructions(
                &payer_3_pubkey,
                [
                    transfer(&payer_3_pubkey, &Pubkey::new_unique(), 1),
                    transfer(&payer_3_pubkey, &Pubkey::new_unique(), 1),
                ],
            ),
        ]
        .into_iter()
        .collect::<ParallelGroup>();

        let mut group = TransactionGroup::default();
        let txns = group
            .add(ig_1)?
            .add(ig_2)?
            .optimize(true)
            .to_transactions(&signers, Hash::default(), false)
            .flat_map(|res| match res {
                Ok(txns) => txns.into_iter().map(Ok).collect(),
                Err(err) => vec![Err(err)],
            })
            .collect::<crate::Result<Vec<_>>>()?;
        assert_eq!(txns.len(), 1);
        assert!(bincode::serialize(&txns[0]).unwrap().len() <= PACKET_DATA_SIZE);
        txns[0]
            .verify_and_hash_message()
            .expect("should be fully signed");
        Ok(())
    }

    #[test]
    fn optimize_deny_payer_change() -> crate::Result<()> {
        use solana_sdk::system_instruction::transfer;

        let payer_1 = Arc::new(Keypair::new());
        let payer_1_pubkey = payer_1.pubkey();

        let payer_2 = Arc::new(Keypair::new());
        let payer_2_pubkey = payer_2.pubkey();

        let payer_3 = Arc::new(Keypair::new());
        let payer_3_pubkey = payer_3.pubkey();

        let signers = TransactionSigners::from_iter([payer_1, payer_2, payer_3]);

        let ig_1 = [
            {
                let mut ag = AtomicGroup::with_instructions(
                    &payer_1_pubkey,
                    [
                        transfer(&payer_1_pubkey, &Pubkey::new_unique(), 1),
                        transfer(&payer_2_pubkey, &payer_1_pubkey, 1),
                    ],
                );
                ag.add_signer(&payer_2_pubkey);
                ag
            },
            {
                let mut ag = AtomicGroup::with_instructions(
                    &payer_1_pubkey,
                    [
                        transfer(&payer_3_pubkey, &Pubkey::new_unique(), 1),
                        transfer(&payer_3_pubkey, &Pubkey::new_unique(), 1),
                    ],
                );
                ag.add_signer(&payer_3_pubkey);
                ag
            },
        ]
        .into_iter()
        .collect::<ParallelGroup>();

        let ig_2 = [
            {
                let mut ag = AtomicGroup::with_instructions(
                    &payer_3_pubkey,
                    [
                        transfer(&payer_1_pubkey, &Pubkey::new_unique(), 1),
                        transfer(&payer_2_pubkey, &payer_1_pubkey, 1),
                    ],
                );
                ag.add_signer(&payer_1_pubkey).add_signer(&payer_2_pubkey);
                ag
            },
            AtomicGroup::with_instructions(
                &payer_3_pubkey,
                [
                    transfer(&payer_3_pubkey, &Pubkey::new_unique(), 1),
                    transfer(&payer_3_pubkey, &Pubkey::new_unique(), 1),
                ],
            ),
        ]
        .into_iter()
        .collect::<ParallelGroup>();

        let mut group = TransactionGroup::default();
        let txns = group
            .add(ig_1)?
            .add(ig_2)?
            .optimize(false)
            .to_transactions(&signers, Hash::default(), false)
            .flat_map(|res| match res {
                Ok(txns) => txns.into_iter().map(Ok).collect(),
                Err(err) => vec![Err(err)],
            })
            .collect::<crate::Result<Vec<_>>>()?;
        assert_eq!(txns.len(), 2);

        for txn in txns {
            assert!(bincode::serialize(&txn).unwrap().len() <= PACKET_DATA_SIZE);
            txn.verify_and_hash_message()
                .expect("should be fully signed");
        }

        Ok(())
    }
}

#[cfg(test)]
mod v1_tests {
    use super::*;
    use solana_sdk::instruction::{AccountMeta, Instruction};

    fn options() -> TransactionGroupOptions {
        TransactionGroupOptions {
            max_transaction_size: 4096,
            max_instructions_per_tx: 64,
            ..Default::default()
        }
    }

    fn native(options: TransactionGroupOptions) -> TransactionGroup {
        TransactionGroup::with_v1_options_and_luts(options, Default::default(), Default::default())
    }

    fn atomic(payer: &Pubkey, count: usize, data_len: usize, units: u32) -> AtomicGroup {
        let ix = Instruction {
            program_id: Pubkey::new_unique(),
            accounts: vec![],
            data: vec![7; data_len],
        };
        let mut group = AtomicGroup::with_instructions(payer, vec![ix; count]);
        group.compute_budget_mut().set_limit(units);
        group
    }

    #[test]
    fn packs_using_native_size_and_instruction_limits() -> crate::Result<()> {
        let payer = Pubkey::new_unique();
        let mut group = native(options());
        group.add(atomic(&payer, 1, 700, 200_000))?;
        group.add(atomic(&payer, 1, 700, 200_000))?;
        group.optimize(false);
        assert_eq!(group.len(), 1);
        let message = group.groups()[0][0].v1_message_with_blockhash_and_options(
            Hash::default(),
            group.v1_options().unwrap(),
            Default::default(),
        )?;
        assert!(message.serialized_size() > PACKET_DATA_SIZE);
        assert_eq!(message.config().compute_unit_limit, 400_000);

        let mut group = native(options());
        group.add(atomic(&payer, 32, 0, 100_000))?;
        group.add(atomic(&payer, 32, 0, 100_000))?;
        group.add(atomic(&payer, 1, 0, 100_000))?;
        group.optimize(false);
        assert_eq!(group.len(), 2);
        assert_eq!(group.groups()[0][0].len(), 64);
        Ok(())
    }

    #[test]
    fn validates_cu_and_keeps_oversized_parallel_groups() -> crate::Result<()> {
        let payer = Pubkey::new_unique();
        let mut group = native(options());
        group.add(ParallelGroup::from_iter([
            atomic(&payer, 1, 2100, 800_000),
            atomic(&payer, 1, 2100, 800_000),
        ]))?;
        group.add(atomic(&payer, 1, 0, 100_000))?;
        group.optimize(false);
        assert_eq!(group.groups().len(), 2);
        assert_eq!(group.groups()[0].len(), 2);
        assert_eq!(group.groups()[1].len(), 1);
        assert!(native(options())
            .add(atomic(&payer, 1, 0, 1_400_001))
            .is_err());
        assert!(native(options()).add(atomic(&payer, 1, 0, 0)).is_err());
        Ok(())
    }

    #[test]
    fn caps_merged_cu_without_splitting_valid_transactions() -> crate::Result<()> {
        use solana_sdk::signature::Keypair;

        let payer = Keypair::new();
        for extra_units in [0, 50_000] {
            let mut opts = options();
            opts.extra_compute_units = Some(extra_units);
            let mut group = native(opts);
            let mut instructions = Vec::new();
            // Price updates, account preparation, execution and account cleanup.
            for (count, units) in [(2, 400_000), (2, 600_000), (3, 800_000), (2, 600_000)] {
                let ag = atomic(&payer.pubkey(), count, 20, units);
                instructions.extend(ag.iter().cloned());
                group.add(ag)?;
            }
            group.optimize(false);
            assert_eq!(group.len(), 1);
            let ag = &group.groups()[0][0];
            assert_eq!(ag.compute_budget().limit(), 1_400_000 - extra_units);
            let message = ag.v1_message_with_blockhash_and_options(
                Hash::new_unique(),
                group.v1_options().unwrap(),
                group.options.instruction_options(&Default::default()),
            )?;
            let txn = message.try_sign(&[&payer])?;
            let message = txn.message();
            assert_eq!(message.config().compute_unit_limit, 1_400_000);
            assert_eq!(message.config().priority_fee_lamports, 70_000);
            assert_eq!(message.instructions().len(), instructions.len());
            for (actual, expected) in message.instructions().iter().zip(&instructions) {
                assert_eq!(
                    message.account_keys()[usize::from(actual.program_id_index)],
                    expected.program_id,
                );
                assert_eq!(actual.data, expected.data);
            }
            assert_eq!(
                group.try_estimate_execution_fee(None, None)?,
                5_000 + message.config().priority_fee_lamports,
            );
        }
        Ok(())
    }

    #[test]
    fn honors_exact_signed_size_and_custom_lower_caps() -> crate::Result<()> {
        let payer = Pubkey::new_unique();
        let mut ag = atomic(&payer, 1, 0, 100_000);
        let overhead = ag
            .v1_message_with_blockhash_and_options(
                Hash::default(),
                &Default::default(),
                Default::default(),
            )?
            .serialized_size();
        // Use the same program account so only instruction data grows.
        let mut ix = ag[0].clone();
        ix.data.resize(4096 - overhead, 7);
        ag = AtomicGroup::with_instructions(&payer, [ix.clone()]);
        let mut group = native(options());
        group.add(ag)?;
        ix.data.push(7);
        assert!(native(options())
            .add(AtomicGroup::with_instructions(&payer, [ix]))
            .is_err());
        let mut lower = options();
        lower.max_transaction_size = 200;
        assert!(native(lower).add(atomic(&payer, 1, 200, 100_000)).is_err());
        Ok(())
    }

    #[test]
    fn inline_accounts_and_signatures_ignore_lookup_tables() -> crate::Result<()> {
        let payer = Pubkey::new_unique();
        let keys = (0..63).map(|_| Pubkey::new_unique()).collect::<Vec<_>>();
        let luts = AddressLookupTables::from_iter([(Pubkey::new_unique(), keys.clone())]);
        let mut group =
            TransactionGroup::with_v1_options_and_luts(options(), luts, Default::default());
        let mut ix = Instruction {
            program_id: Pubkey::new_unique(),
            accounts: keys[..62]
                .iter()
                .map(|key| AccountMeta::new_readonly(*key, false))
                .collect(),
            data: vec![],
        };
        group.add(AtomicGroup::with_instructions(&payer, [ix.clone()]))?;
        ix.accounts.push(AccountMeta::new_readonly(keys[62], false));
        assert!(group
            .add(AtomicGroup::with_instructions(&payer, [ix.clone()]))
            .is_err());
        ix.accounts = keys[..11]
            .iter()
            .map(|key| AccountMeta::new_readonly(*key, true))
            .collect();
        native(options()).add(AtomicGroup::with_instructions(&payer, [ix.clone()]))?;
        ix.accounts.push(AccountMeta::new_readonly(keys[11], true));
        assert!(native(options())
            .add(AtomicGroup::with_instructions(&payer, [ix]))
            .is_err());
        Ok(())
    }

    #[test]
    fn memo_is_included_in_packing_budget_and_order() -> crate::Result<()> {
        let payer = Pubkey::new_unique();
        let memo_signer = Pubkey::new_unique();
        let mut opts = options();
        opts.memo = Some("native packing".to_owned());
        opts.memo_signers = Some(vec![memo_signer]);
        assert!(native(opts.clone())
            .add(atomic(&payer, 1, 0, 1_360_000))
            .is_err());
        assert!(native(opts.clone())
            .add(atomic(&payer, 64, 0, 100_000))
            .is_err());
        let mut group = native(opts);
        group.add(atomic(&payer, 1, 10, 100_000))?;
        group.add(atomic(&payer, 1, 20, 200_000))?;
        group.optimize(false);
        let ag = &group.groups()[0][0];
        let message = ag.v1_message_with_blockhash_and_options(
            Hash::default(),
            group.v1_options().unwrap(),
            group.options.instruction_options(&Default::default()),
        )?;
        assert_eq!(message.config().compute_unit_limit, 350_000);
        assert_eq!(message.instructions().len(), 3);
        assert_eq!(message.instructions()[0].data, b"native packing");
        assert_eq!(message.instructions()[1].data.len(), 10);
        assert_eq!(message.instructions()[2].data.len(), 20);
        assert_eq!(message.header().num_required_signatures, 2);
        Ok(())
    }

    #[test]
    fn native_fee_uses_resolved_priority_and_checks_overflow() -> crate::Result<()> {
        use crate::transaction_v1::TransactionOptions;
        let payer = Pubkey::new_unique();
        let make = |priority_fee_lamports| {
            TransactionGroup::with_v1_options_and_luts(
                options(),
                Default::default(),
                TransactionOptions {
                    priority_fee_lamports: Some(priority_fee_lamports),
                    ..Default::default()
                },
            )
        };
        let mut group = make(123);
        group.add(atomic(&payer, 1, 0, 100_000))?;
        assert_eq!(group.estimate_execution_fee(None, None), 5_123);
        assert_eq!(group.try_estimate_execution_fee(None, None)?, 5_123);
        assert!(group.try_estimate_execution_fee(Some(1), None).is_err());
        assert!(group.try_estimate_execution_fee(None, Some(1)).is_err());
        let mut group = make(u64::MAX);
        group.add(atomic(&payer, 1, 0, 100_000))?;
        assert!(group.try_estimate_execution_fee(None, None).is_err());
        let mut group = make(u64::MAX / 2);
        group.add(atomic(&payer, 1, 0, 100_000))?;
        group.add(atomic(&payer, 1, 0, 100_000))?;
        assert!(group.try_estimate_execution_fee(None, None).is_err());
        Ok(())
    }

    #[test]
    fn native_group_cannot_use_v0_serializer() -> crate::Result<()> {
        use solana_sdk::signature::Keypair;
        use std::sync::Arc;
        let payer = Arc::new(Keypair::new());
        let mut group = native(options());
        group.add(atomic(&payer.pubkey(), 1, 1500, 100_000))?;
        let signers = TransactionSigners::from_iter([payer]);
        let mut called = false;
        let result = group
            .to_transactions_with_options(
                &signers,
                Hash::default(),
                false,
                Default::default(),
                |_| {
                    called = true;
                    Ok(())
                },
            )
            .next()
            .unwrap();
        assert!(result.is_err());
        assert!(!called);
        Ok(())
    }

    #[test]
    fn respects_merge_flags_and_payers_while_ignoring_empty_groups() -> crate::Result<()> {
        use crate::instruction_group::{AtomicGroupOptions, ParallelGroupOptions};

        let payer = Pubkey::new_unique();
        for blocked in 0..2 {
            let mut group = native(options());
            for idx in 0..2 {
                let ag = AtomicGroup::with_instructions_and_options(
                    &payer,
                    [atomic(&payer, 1, 0, 100_000)[0].clone()],
                    AtomicGroupOptions {
                        is_mergeable: idx != blocked,
                    },
                );
                group.add(ag)?;
            }
            group.optimize(false);
            assert_eq!(group.len(), 2);
            let mut group = native(options());
            for idx in 0..2 {
                let mut pg = ParallelGroup::from(atomic(&payer, 1, 0, 100_000));
                pg.set_is_mergeable(idx != blocked);
                group.add(pg)?;
            }
            group.optimize(false);
            assert_eq!(group.len(), 2);
        }
        let mut group = native(options());
        group.add(atomic(&payer, 1, 0, 100_000))?;
        group.add(ParallelGroup::with_options(
            [],
            ParallelGroupOptions {
                is_mergeable: false,
            },
        ))?;
        let empty = AtomicGroup::with_instructions_and_options(
            &payer,
            [],
            AtomicGroupOptions {
                is_mergeable: false,
            },
        );
        group.add(ParallelGroup::with_options(
            [empty.clone()],
            ParallelGroupOptions {
                is_mergeable: false,
            },
        ))?;
        group.optimize(false);
        group.add(atomic(&payer, 1, 0, 100_000))?;
        group.optimize(false);
        assert_eq!(group.len(), 1);
        assert!(group.groups()[0].is_mergeable());
        assert!(group.groups()[0][0].is_mergeable());
        let mut group = native(options());
        group.add(ParallelGroup::from_iter([
            atomic(&payer, 1, 0, 100_000),
            empty,
            atomic(&payer, 1, 0, 100_000),
        ]))?;
        group.optimize(false);
        assert_eq!(group.len(), 1);
        assert!(group.groups()[0][0].is_mergeable());
        let mut group = native(options());
        group.add(atomic(&payer, 1, 0, 100_000))?;
        group.add(atomic(&Pubkey::new_unique(), 1, 0, 100_000))?;
        group.optimize(false);
        assert_eq!(group.len(), 2);
        Ok(())
    }
}
