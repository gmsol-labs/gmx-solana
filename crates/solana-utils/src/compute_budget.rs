use std::ops::AddAssign;

use solana_sdk::{compute_budget::ComputeBudgetInstruction, instruction::Instruction};

/// Compute Budget.
#[derive(Debug, Clone, Copy)]
pub struct ComputeBudget {
    min_priority_lamports: Option<u64>,
    limit_units: u32,
    price_micro_lamports: u64,
}

impl Default for ComputeBudget {
    fn default() -> Self {
        Self {
            min_priority_lamports: Some(Self::DEFAULT_MIN_PRIORITY_LAMPORTS),
            limit_units: 200_000,
            price_micro_lamports: 50_000,
        }
    }
}

impl ComputeBudget {
    const MICRO_LAMPORTS: u64 = 10u64.pow(6);

    /// Minimum priority lamports.
    pub const DEFAULT_MIN_PRIORITY_LAMPORTS: u64 = 10000;

    /// Max compute unit.
    pub const MAX_COMPUTE_UNIT: u32 = 1_400_000;

    /// Resolve v1 inline limits and total priority fee without changing v0 behavior.
    pub fn v1_transaction_config(
        &self,
        options: &crate::transaction_v1::TransactionOptions,
        extra_compute_units: u32,
    ) -> crate::Result<crate::transaction_v1::TransactionConfig> {
        let compute_unit_limit = self
            .limit_units
            .checked_add(extra_compute_units)
            .filter(|units| (1..=Self::MAX_COMPUTE_UNIT).contains(units))
            .ok_or_else(|| crate::Error::custom("v1 compute unit limit must be in 1..=1400000"))?;
        let priority_fee_lamports = match options.priority_fee_lamports {
            Some(fee) => fee,
            None => {
                let price = options
                    .compute_unit_price_micro_lamports
                    .unwrap_or(self.price_micro_lamports);
                let product = u128::from(compute_unit_limit) * u128::from(price);
                let fee = product.div_ceil(u128::from(Self::MICRO_LAMPORTS));
                let fee = fee.max(u128::from(
                    options
                        .compute_unit_min_priority_lamports
                        .or(self.min_priority_lamports)
                        .unwrap_or(0),
                ));
                u64::try_from(fee)
                    .map_err(|_| crate::Error::custom("v1 priority fee exceeds u64 lamports"))?
            }
        };
        let config = crate::transaction_v1::TransactionConfig {
            priority_fee_lamports,
            compute_unit_limit,
            loaded_accounts_data_size_limit: options
                .loaded_accounts_data_size_limit
                .unwrap_or(64 * 1024 * 1024),
            heap_size: options.heap_size,
        };
        config.validate()?;
        Ok(config)
    }

    /// Set compute units limit.
    #[inline]
    pub fn with_limit(mut self, units: u32) -> Self {
        self.set_limit(units);
        self
    }

    /// Set compute unit price.
    #[inline]
    pub fn with_price(mut self, micro_lamports: u64) -> Self {
        self.set_price(micro_lamports);
        self
    }

    /// Set min priority lamports.
    #[inline]
    pub fn with_min_priority_lamports(mut self, lamports: Option<u64>) -> Self {
        self.set_min_priority_lamports(lamports);
        self
    }

    /// Set min priority lamports.
    #[inline]
    pub fn set_min_priority_lamports(&mut self, lamports: Option<u64>) -> &mut Self {
        self.min_priority_lamports = lamports;
        self
    }

    /// Set compute unit price.
    pub fn set_price(&mut self, micro_lamports: u64) -> &mut Self {
        self.price_micro_lamports = micro_lamports;
        self
    }

    /// Set compute unit limit.
    pub fn set_limit(&mut self, units: u32) -> &mut Self {
        self.limit_units = units;
        self
    }

    fn budget_price(
        &self,
        compute_unit_price_micro_lamports: Option<u64>,
        compute_unit_min_priority_lamports: Option<u64>,
        extra_compute_units: u32,
    ) -> u64 {
        let mut price = compute_unit_price_micro_lamports.unwrap_or(self.price_micro_lamports);
        let min_priority_lamports =
            compute_unit_min_priority_lamports.or(self.min_priority_lamports);
        if let Some(min_price) = min_priority_lamports.and_then(|min_lamports| {
            min_lamports
                .checked_mul(Self::MICRO_LAMPORTS)?
                .checked_div(self.budget_units(extra_compute_units) as u64)
        }) {
            price = price.max(min_price)
        }
        price
    }

    fn budget_units(&self, extra_compute_units: u32) -> u32 {
        (self.limit_units.saturating_add(extra_compute_units)).min(Self::MAX_COMPUTE_UNIT)
    }

    /// Build compute budget instructions.
    pub fn compute_budget_instructions(
        &self,
        compute_unit_price_micro_lamports: Option<u64>,
        compute_unit_min_priority_lamports: Option<u64>,
    ) -> Vec<Instruction> {
        self.compute_budget_instructions_with_extra_units(
            compute_unit_price_micro_lamports,
            compute_unit_min_priority_lamports,
            0,
        )
    }

    /// Build compute budget instructions with extra unit.
    pub fn compute_budget_instructions_with_extra_units(
        &self,
        compute_unit_price_micro_lamports: Option<u64>,
        compute_unit_min_priority_lamports: Option<u64>,
        extra_compute_units: u32,
    ) -> Vec<Instruction> {
        let price = self.budget_price(
            compute_unit_price_micro_lamports,
            compute_unit_min_priority_lamports,
            extra_compute_units,
        );
        vec![
            ComputeBudgetInstruction::set_compute_unit_limit(
                self.budget_units(extra_compute_units),
            ),
            ComputeBudgetInstruction::set_compute_unit_price(price),
        ]
    }

    /// Get compute unit limit.
    pub fn limit(&self) -> u32 {
        self.limit_units
    }

    /// Get compute unit price in mciro lamports.
    pub fn price(&self) -> u64 {
        self.price_micro_lamports
    }

    /// Estimate priority fee.
    pub fn fee(
        &self,
        compute_unit_price_micro_lamports: Option<u64>,
        compute_unit_min_priority_lamports: Option<u64>,
    ) -> u64 {
        self.fee_with_extra_units(
            compute_unit_price_micro_lamports,
            compute_unit_min_priority_lamports,
            0,
        )
    }

    /// Estimate priority fee with extra units.
    pub fn fee_with_extra_units(
        &self,
        compute_unit_price_micro_lamports: Option<u64>,
        compute_unit_min_priority_lamports: Option<u64>,
        extra_compute_units: u32,
    ) -> u64 {
        self.budget_units(extra_compute_units) as u64
            * self.budget_price(
                compute_unit_price_micro_lamports,
                compute_unit_min_priority_lamports,
                extra_compute_units,
            )
            / Self::MICRO_LAMPORTS
    }
}

impl AddAssign for ComputeBudget {
    fn add_assign(&mut self, rhs: Self) {
        self.limit_units += rhs.limit_units;
        self.price_micro_lamports = self.price_micro_lamports.max(rhs.price_micro_lamports);
        let min_lamports = match (self.min_priority_lamports, rhs.min_priority_lamports) {
            (Some(lamports), None) => Some(lamports),
            (None, Some(lamports)) => Some(lamports),
            (Some(lhs), Some(rhs)) => Some(lhs.max(rhs)),
            (None, None) => None,
        };
        self.min_priority_lamports = min_lamports;
    }
}

#[cfg(test)]
mod v1_tests {
    use super::*;
    use crate::transaction_v1::TransactionOptions;

    #[test]
    fn derives_budget_and_applies_overrides() {
        let budget = ComputeBudget::default().with_limit(300_000);
        let derived = budget
            .v1_transaction_config(&Default::default(), 50_000)
            .unwrap();
        assert_eq!(derived.compute_unit_limit, 350_000);
        assert_eq!(derived.priority_fee_lamports, 17_500);
        assert_eq!(derived.loaded_accounts_data_size_limit, 64 * 1024 * 1024);
        let options = TransactionOptions {
            compute_unit_price_micro_lamports: Some(1),
            compute_unit_min_priority_lamports: Some(42),
            ..Default::default()
        };
        assert_eq!(
            budget
                .v1_transaction_config(&options, 0)
                .unwrap()
                .priority_fee_lamports,
            42
        );
        let options = TransactionOptions {
            priority_fee_lamports: Some(0),
            ..options
        };
        assert_eq!(
            budget
                .v1_transaction_config(&options, 0)
                .unwrap()
                .priority_fee_lamports,
            0
        );
    }

    #[test]
    fn rounds_up_and_checks_fee_overflow() {
        let budget = ComputeBudget::default()
            .with_limit(1)
            .with_price(1)
            .with_min_priority_lamports(None);
        assert_eq!(
            budget
                .v1_transaction_config(&Default::default(), 0)
                .unwrap()
                .priority_fee_lamports,
            1
        );
        let budget = budget.with_limit(1_400_000).with_price(u64::MAX);
        assert!(budget
            .v1_transaction_config(&Default::default(), 0)
            .is_err());
        assert_eq!(
            budget
                .v1_transaction_config(
                    &TransactionOptions {
                        priority_fee_lamports: Some(u64::MAX),
                        ..Default::default()
                    },
                    0
                )
                .unwrap()
                .priority_fee_lamports,
            u64::MAX
        );
        let budget = budget
            .with_price(0)
            .with_min_priority_lamports(Some(u64::MAX));
        assert_eq!(
            budget
                .v1_transaction_config(&Default::default(), 0)
                .unwrap()
                .priority_fee_lamports,
            u64::MAX
        );
    }

    #[test]
    fn rejects_invalid_limits_without_clamping() {
        for (units, extra) in [(0, 0), (1_400_000, 1), (u32::MAX, 1)] {
            assert!(ComputeBudget::default()
                .with_limit(units)
                .v1_transaction_config(&Default::default(), extra)
                .is_err());
        }
        for options in [
            TransactionOptions {
                loaded_accounts_data_size_limit: Some(0),
                ..Default::default()
            },
            TransactionOptions {
                heap_size: Some(32_769),
                ..Default::default()
            },
        ] {
            assert!(ComputeBudget::default()
                .v1_transaction_config(&options, 0)
                .is_err());
        }
    }
}
