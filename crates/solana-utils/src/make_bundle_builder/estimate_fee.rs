use std::ops::Deref;

use crate::bundle_builder::{BundleBuilder, BundleOptions};
use solana_sdk::signer::Signer;

use super::MakeBundleBuilder;

/// Estimate Execution Fee.
pub struct EstimateFee<T> {
    builder: T,
    compute_unit_price_micro_lamports: Option<u64>,
    compute_unit_min_priority_lamports: Option<u64>,
}

impl<T> EstimateFee<T> {
    /// Estiamte fee before building the transaction.
    pub fn new(
        builder: T,
        compute_unit_price_micro_lamports: Option<u64>,
        compute_unit_min_priority_lamports: Option<u64>,
    ) -> Self {
        Self {
            builder,
            compute_unit_price_micro_lamports,
            compute_unit_min_priority_lamports,
        }
    }
}

/// Set Execution Fee.
pub trait SetExecutionFee {
    /// Whether the execution fee needed to be estiamted.
    fn is_execution_fee_estimation_required(&self) -> bool {
        true
    }

    /// Set execution fee.
    fn set_execution_fee(&mut self, lamports: u64) -> &mut Self;
}

// Lets a caller wrap `&mut builder` in `EstimateFee` and still read `builder` after sending.
impl<T: SetExecutionFee> SetExecutionFee for &mut T {
    fn is_execution_fee_estimation_required(&self) -> bool {
        (**self).is_execution_fee_estimation_required()
    }

    fn set_execution_fee(&mut self, lamports: u64) -> &mut Self {
        (**self).set_execution_fee(lamports);
        self
    }
}

impl<'a, C: Deref<Target = impl Signer> + Clone, T> MakeBundleBuilder<'a, C> for EstimateFee<T>
where
    T: SetExecutionFee,
    T: MakeBundleBuilder<'a, C>,
{
    async fn build_with_options(
        &mut self,
        mut options: BundleOptions,
    ) -> crate::Result<BundleBuilder<'a, C>> {
        if let Some(v1) = &mut options.v1 {
            v1.compute_unit_price_micro_lamports = v1
                .compute_unit_price_micro_lamports
                .or(self.compute_unit_price_micro_lamports);
            v1.compute_unit_min_priority_lamports = v1
                .compute_unit_min_priority_lamports
                .or(self.compute_unit_min_priority_lamports);
        }
        let mut tx = self.builder.build_with_options(options.clone()).await?;

        if self.builder.is_execution_fee_estimation_required() {
            let lamports = if options.v1.is_some() {
                tx.build()?.try_estimate_execution_fee(None, None)?
            } else {
                tx.build()?.estimate_execution_fee(
                    self.compute_unit_price_micro_lamports,
                    self.compute_unit_min_priority_lamports,
                )
            };
            self.builder.set_execution_fee(lamports);
            tracing::info!(%lamports, "execution fee estimated");
            tx = self.builder.build_with_options(options).await?;
        }

        Ok(tx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fee {
        lamports: u64,
        required: bool,
    }

    impl SetExecutionFee for Fee {
        fn is_execution_fee_estimation_required(&self) -> bool {
            self.required
        }

        fn set_execution_fee(&mut self, lamports: u64) -> &mut Self {
            self.lamports = lamports;
            self
        }
    }

    /// Same bound `EstimateFee` uses, so `&mut Fee` must go through the blanket impl.
    fn estimate<T: SetExecutionFee>(mut builder: T) -> bool {
        builder.set_execution_fee(5_000);
        builder.is_execution_fee_estimation_required()
    }

    #[test]
    fn mut_ref_forwards_to_the_builder() {
        let mut fee = Fee {
            lamports: 0,
            required: false,
        };
        assert!(!estimate(&mut fee));
        assert_eq!(fee.lamports, 5_000);
    }

    struct NativeFeeBuilder {
        cfg: crate::transaction_builder::Config<std::sync::Arc<solana_sdk::signature::Keypair>>,
        program: solana_sdk::pubkey::Pubkey,
        builds: usize,
        execution_fee: u64,
    }

    impl SetExecutionFee for NativeFeeBuilder {
        fn set_execution_fee(&mut self, lamports: u64) -> &mut Self {
            self.execution_fee = lamports;
            self
        }
    }

    impl<'a> MakeBundleBuilder<'a, std::sync::Arc<solana_sdk::signature::Keypair>>
        for NativeFeeBuilder
    {
        async fn build_with_options(
            &mut self,
            options: BundleOptions,
        ) -> crate::Result<BundleBuilder<'a, std::sync::Arc<solana_sdk::signature::Keypair>>>
        {
            assert!(options.v1.is_some());
            assert_eq!(options.max_packet_size, Some(4096));
            assert_eq!(options.max_instructions_for_one_tx, 64);
            self.builds += 1;
            let mut bundle = BundleBuilder::from_rpc_client_with_options(
                solana_client::nonblocking::rpc_client::RpcClient::new_mock("succeeds".into()),
                options,
            );
            for size in [1700, 300] {
                let mut data = vec![1; size];
                data.extend_from_slice(&self.execution_fee.to_le_bytes());
                bundle.push(
                    crate::transaction_builder::TransactionBuilder::new(self.program, &self.cfg)
                        .args(data)
                        .compute_budget(
                            crate::compute_budget::ComputeBudget::default().with_limit(300_000),
                        ),
                )?;
            }
            Ok(bundle)
        }
    }

    #[tokio::test]
    async fn v1_estimation_and_rebuild_use_native_packing_and_rounded_inline_fee() {
        use crate::{
            cluster::Cluster, transaction_builder::Config, transaction_v1::TransactionOptions,
        };
        use solana_sdk::{
            commitment_config::CommitmentConfig, hash::Hash, pubkey::Pubkey, signature::Keypair,
        };
        let mut consumer = NativeFeeBuilder {
            cfg: Config::new(
                Cluster::Devnet,
                std::sync::Arc::new(Keypair::new()),
                CommitmentConfig::confirmed(),
            ),
            program: Pubkey::new_unique(),
            builds: 0,
            execution_fee: 0,
        };
        let bundle = EstimateFee::new(&mut consumer, Some(1), Some(0))
            .build_v1(TransactionOptions::default())
            .await
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(consumer.builds, 2);
        assert_eq!(consumer.execution_fee, 5001);
        assert_eq!(bundle.len(), 1);
        assert_eq!(bundle.try_estimate_execution_fee(None, None).unwrap(), 5001);
        let transactions = bundle
            .v1_transactions_with_blockhash(Hash::new_unique(), |_| Ok(()))
            .unwrap();
        let tx = &transactions[0][0];
        assert!(tx.serialize().len() > solana_sdk::packet::PACKET_DATA_SIZE);
        assert_eq!(tx.message().config().compute_unit_limit, 600_000);
        assert_eq!(tx.message().config().priority_fee_lamports, 1);
        assert!(tx
            .message()
            .instructions()
            .iter()
            .all(|ix| ix.data.ends_with(&5001u64.to_le_bytes())));
    }
}
