use std::{collections::HashMap, future::Future, ops::Deref, sync::Arc};

use gmsol_solana_utils::{
    bundle_builder::{BundleBuilder, BundleOptions},
    make_bundle_builder::{MakeBundleBuilder, SetExecutionFee},
    transaction_builder::TransactionBuilder,
};

use gmsol_utils::{oracle::PriceProviderKind, token_config::TokensWithFeed};
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_sdk::{pubkey::Pubkey, signer::Signer};
use time::OffsetDateTime;

use super::{feeds_parser::FeedAddressMap, Client};

/// Build with pull oracle instructions.
pub struct WithPullOracle<O, T>
where
    O: PullOracle,
{
    builder: T,
    pull_oracle: O,
    price_updates: O::PriceUpdates,
    temporary_accounts: Vec<Pubkey>,
}

impl<O: PullOracle, T> WithPullOracle<O, T> {
    /// Construct transactions with the given pull oracle and price updates.
    pub fn with_price_updates(pull_oracle: O, builder: T, price_updates: O::PriceUpdates) -> Self {
        Self {
            builder,
            pull_oracle,
            price_updates,
            temporary_accounts: vec![],
        }
    }

    /// Temporary oracle accounts created by the most recent build. Empty if it failed.
    ///
    /// The built bundle closes them in its last batch. If sending stops before that batch,
    /// close them with
    /// [`PythPullOracle::close_temporary_accounts`](crate::client::pyth::PythPullOracle::close_temporary_accounts).
    /// Empty before the first build.
    ///
    /// Only the layer whose oracle creates the accounts records them; an outer layer wrapping
    /// it does not see the inner list. When nesting oracles, pass the Pyth layer as `&mut` so
    /// it can still be read after sending:
    ///
    /// ```ignore
    /// let mut with_pyth = WithPullOracle::new(pyth, consumer, None).await?;
    /// let mut with_switchboard = WithPullOracle::new(switchboard, &mut with_pyth, None).await?;
    /// let bundle = with_switchboard.build().await?;
    /// // ...send `bundle`; if it fails before its close batch:
    /// let accounts = with_pyth.temporary_accounts();
    /// ```
    pub fn temporary_accounts(&self) -> &[Pubkey] {
        &self.temporary_accounts
    }

    /// Fetch the required price updates and use them to construct transactions.
    pub async fn from_consumer(
        pull_oracle: O,
        mut builder: T,
        after: Option<OffsetDateTime>,
    ) -> crate::Result<(Self, FeedIds)>
    where
        T: PullOraclePriceConsumer,
    {
        let feed_ids = builder.feed_ids().await?;
        let price_updates = pull_oracle.fetch_price_updates(&feed_ids, after).await?;

        Ok((
            Self::with_price_updates(pull_oracle, builder, price_updates),
            feed_ids,
        ))
    }

    /// Fetch the required price updates and use them to construct transactions.
    pub async fn new(
        pull_oracle: O,
        builder: T,
        after: Option<OffsetDateTime>,
    ) -> crate::Result<Self>
    where
        T: PullOraclePriceConsumer,
    {
        Ok(Self::from_consumer(pull_oracle, builder, after).await?.0)
    }
}

impl<'a, C: Deref<Target = impl Signer> + Clone, O, T> MakeBundleBuilder<'a, C>
    for WithPullOracle<O, T>
where
    O: PostPullOraclePrices<'a, C>,
    T: PullOraclePriceConsumer + MakeBundleBuilder<'a, C>,
{
    async fn build_with_options(
        &mut self,
        options: BundleOptions,
    ) -> gmsol_solana_utils::Result<BundleBuilder<'a, C>> {
        // A failed build must not leave the previous build's accounts behind.
        self.temporary_accounts.clear();
        let (instructions, map) = self
            .pull_oracle
            .fetch_price_update_instructions(&self.price_updates, options.clone())
            .await
            .map_err(gmsol_solana_utils::Error::custom)?;

        for (kind, map) in map {
            self.builder
                .process_feeds(kind, map)
                .map_err(gmsol_solana_utils::Error::custom)?;
        }

        let consume = self.builder.build_with_options(options).await?;

        let PriceUpdateInstructions {
            rpc,
            options: bundle_options,
            post,
            close,
            temporary_accounts,
        } = instructions;
        // Overwrite, not extend: `EstimateFee` builds twice and only the last build is sent.
        self.temporary_accounts = temporary_accounts;

        let mut tx = post.unwrap_or_else(|| {
            BundleBuilder::from_shared_rpc_client_with_options(rpc, bundle_options)
        });
        tx.append(consume, false)?;
        // A close bundle that was never used has nothing to append.
        if let Some(close) = close {
            tx.append(close, true)?;
        }

        Ok(tx)
    }
}

impl<O: PullOracle, T: SetExecutionFee> SetExecutionFee for WithPullOracle<O, T> {
    fn is_execution_fee_estimation_required(&self) -> bool {
        self.builder.is_execution_fee_estimation_required()
    }

    fn set_execution_fee(&mut self, lamports: u64) -> &mut Self {
        self.builder.set_execution_fee(lamports);
        self
    }
}

impl<O: PullOracle, T: PullOraclePriceConsumer> PullOraclePriceConsumer for WithPullOracle<O, T> {
    fn feed_ids(&mut self) -> impl Future<Output = crate::Result<FeedIds>> {
        self.builder.feed_ids()
    }

    fn process_feeds(
        &mut self,
        provider: PriceProviderKind,
        map: FeedAddressMap,
    ) -> crate::Result<()> {
        self.builder.process_feeds(provider, map)
    }
}

/// Feed IDs.
#[derive(Debug, Clone)]
pub struct FeedIds {
    store: Pubkey,
    tokens_with_feed: TokensWithFeed,
}

impl FeedIds {
    /// Get the store address.
    pub fn store(&self) -> &Pubkey {
        &self.store
    }

    /// Create from `store` and `tokens_with_feed`.
    pub fn new(store: Pubkey, tokens_with_feed: TokensWithFeed) -> Self {
        Self {
            store,
            tokens_with_feed,
        }
    }
}

impl Deref for FeedIds {
    type Target = TokensWithFeed;

    fn deref(&self) -> &Self::Target {
        &self.tokens_with_feed
    }
}

/// Pull Oracle.
pub trait PullOracle {
    /// Price Updates.
    type PriceUpdates;

    /// Fetch Price Update.
    fn fetch_price_updates(
        &self,
        feed_ids: &FeedIds,
        after: Option<OffsetDateTime>,
    ) -> impl Future<Output = crate::Result<Self::PriceUpdates>>;
}

/// Price Update Instructions.
///
/// The `post` and `close` bundles are created on first use, so an instance that never receives an
/// instruction (for example a provider with no updates to post) allocates no bundles. Both use the
/// client's shared RPC client, so building price updates opens no connection of its own.
/// Everything observable through the public API is the same as if they were created up front.
pub struct PriceUpdateInstructions<'a, C> {
    /// The client's shared RPC client, which every bundle is built on.
    rpc: Arc<RpcClient>,
    options: BundleOptions,
    post: Option<BundleBuilder<'a, C>>,
    close: Option<BundleBuilder<'a, C>>,
    temporary_accounts: Vec<Pubkey>,
}

impl<'a, C: Deref<Target = impl Signer> + Clone> PriceUpdateInstructions<'a, C> {
    /// Create a new empty price update instructions.
    pub fn new(client: &'a Client<C>, options: BundleOptions) -> Self {
        Self {
            rpc: client.shared_rpc(),
            options,
            post: None,
            close: None,
            temporary_accounts: vec![],
        }
    }

    /// Whether no bundle has been created yet.
    #[cfg(test)]
    pub(crate) fn is_unallocated(&self) -> bool {
        self.post.is_none() && self.close.is_none()
    }

    fn new_bundle(rpc: &Arc<RpcClient>, options: &BundleOptions) -> BundleBuilder<'a, C> {
        BundleBuilder::from_shared_rpc_client_with_options(rpc.clone(), options.clone())
    }

    fn post_mut(&mut self) -> &mut BundleBuilder<'a, C> {
        let Self {
            rpc, options, post, ..
        } = self;
        post.get_or_insert_with(|| Self::new_bundle(rpc, options))
    }

    fn close_mut(&mut self) -> &mut BundleBuilder<'a, C> {
        let Self {
            rpc,
            options,
            close,
            ..
        } = self;
        close.get_or_insert_with(|| Self::new_bundle(rpc, options))
    }
}

impl<'a, C: Deref<Target = impl Signer> + Clone> PriceUpdateInstructions<'a, C> {
    /// Push a post price update instruction.
    #[allow(clippy::result_large_err)]
    pub fn try_push_post(
        &mut self,
        instruction: TransactionBuilder<'a, C>,
    ) -> Result<(), (TransactionBuilder<'a, C>, gmsol_solana_utils::Error)> {
        self.post_mut().try_push(instruction)?;
        Ok(())
    }

    /// Get the mutable references to the [`BundleBuilder`]s.
    pub fn split_mut(&mut self) -> (&mut BundleBuilder<'a, C>, &mut BundleBuilder<'a, C>) {
        let Self {
            rpc,
            options,
            post,
            close,
            ..
        } = self;
        (
            post.get_or_insert_with(|| Self::new_bundle(rpc, options)),
            close.get_or_insert_with(|| Self::new_bundle(rpc, options)),
        )
    }

    /// Returns the inner [`BundleBuilder`].
    pub fn split(self) -> (BundleBuilder<'a, C>, BundleBuilder<'a, C>) {
        let Self {
            rpc,
            options,
            post,
            close,
            ..
        } = self;
        (
            post.unwrap_or_else(|| Self::new_bundle(&rpc, &options)),
            close.unwrap_or_else(|| Self::new_bundle(&rpc, &options)),
        )
    }

    /// Push a close instruction.
    #[allow(clippy::result_large_err)]
    pub fn try_push_close(
        &mut self,
        instruction: TransactionBuilder<'a, C>,
    ) -> Result<(), (TransactionBuilder<'a, C>, gmsol_solana_utils::Error)> {
        self.close_mut().try_push(instruction)?;
        Ok(())
    }

    /// Record an account that `post` creates and `close` closes, so it can still be closed
    /// when the bundle stops before its `close` batch.
    pub fn push_temporary_account(&mut self, account: Pubkey) {
        self.temporary_accounts.push(account);
    }

    /// Accounts recorded with [`Self::push_temporary_account`].
    pub fn temporary_accounts(&self) -> &[Pubkey] {
        &self.temporary_accounts
    }

    /// Merge.
    pub fn merge(&mut self, other: Self) -> gmsol_solana_utils::Result<()> {
        let Self {
            post,
            close,
            temporary_accounts,
            ..
        } = other;
        // A side that was never used holds nothing to append.
        if let Some(post) = post {
            self.post_mut().append(post, false)?;
        }
        if let Some(close) = close {
            self.close_mut().append(close, false)?;
        }
        self.temporary_accounts.extend(temporary_accounts);
        Ok(())
    }
}

/// Post pull oracle price updates.
pub trait PostPullOraclePrices<'a, C>: PullOracle {
    /// Fetch instructions to post the price updates.
    fn fetch_price_update_instructions(
        &self,
        price_updates: &Self::PriceUpdates,
        options: BundleOptions,
    ) -> impl Future<
        Output = crate::Result<(
            PriceUpdateInstructions<'a, C>,
            HashMap<PriceProviderKind, FeedAddressMap>,
        )>,
    >;
}

/// Pull Oracle Price Consumer.
pub trait PullOraclePriceConsumer {
    /// Returns a reference to tokens and their associated feed IDs that require price updates.
    fn feed_ids(&mut self) -> impl Future<Output = crate::Result<FeedIds>>;

    /// Processes the feed address map returned from the pull oracle.
    fn process_feeds(
        &mut self,
        provider: PriceProviderKind,
        map: FeedAddressMap,
    ) -> crate::Result<()>;
}

impl<T: PullOraclePriceConsumer> PullOraclePriceConsumer for &mut T {
    fn feed_ids(&mut self) -> impl Future<Output = crate::Result<FeedIds>> {
        (**self).feed_ids()
    }

    fn process_feeds(
        &mut self,
        provider: PriceProviderKind,
        map: FeedAddressMap,
    ) -> crate::Result<()> {
        (**self).process_feeds(provider, map)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gmsol_solana_utils::cluster::Cluster;
    use solana_sdk::signature::Keypair;

    use super::*;

    type TestClient = Client<Arc<Keypair>>;

    /// Records one new account per build, like Pyth does with fresh keypairs.
    struct FakeOracle<'a>(&'a TestClient);

    impl PullOracle for FakeOracle<'_> {
        type PriceUpdates = ();

        async fn fetch_price_updates(
            &self,
            _feed_ids: &FeedIds,
            _after: Option<OffsetDateTime>,
        ) -> crate::Result<()> {
            Ok(())
        }
    }

    impl<'a> PostPullOraclePrices<'a, Arc<Keypair>> for FakeOracle<'a> {
        async fn fetch_price_update_instructions(
            &self,
            _price_updates: &(),
            options: BundleOptions,
        ) -> crate::Result<(
            PriceUpdateInstructions<'a, Arc<Keypair>>,
            HashMap<PriceProviderKind, FeedAddressMap>,
        )> {
            let mut ixns = PriceUpdateInstructions::new(self.0, options);
            ixns.push_temporary_account(Pubkey::new_unique());
            Ok((ixns, HashMap::new()))
        }
    }

    struct FakeConsumer<'a> {
        client: &'a TestClient,
        fail: bool,
    }

    impl PullOraclePriceConsumer for FakeConsumer<'_> {
        async fn feed_ids(&mut self) -> crate::Result<FeedIds> {
            unreachable!("built with `with_price_updates`")
        }

        fn process_feeds(&mut self, _: PriceProviderKind, _: FeedAddressMap) -> crate::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeBundleBuilder<'a, Arc<Keypair>> for FakeConsumer<'a> {
        async fn build_with_options(
            &mut self,
            options: BundleOptions,
        ) -> gmsol_solana_utils::Result<BundleBuilder<'a, Arc<Keypair>>> {
            if self.fail {
                return Err(gmsol_solana_utils::Error::custom("consumer build failed"));
            }
            Ok(self.client.bundle_with_options(options))
        }
    }

    #[tokio::test]
    async fn keeps_only_the_last_build_temporary_accounts() {
        let client = Client::new(Cluster::Devnet, Arc::new(Keypair::new())).unwrap();
        let consumer = FakeConsumer {
            client: &client,
            fail: false,
        };
        let mut with_oracle = WithPullOracle::with_price_updates(FakeOracle(&client), consumer, ());
        assert!(with_oracle.temporary_accounts().is_empty());

        with_oracle.build().await.unwrap();
        let first = with_oracle.temporary_accounts().to_vec();
        with_oracle.build().await.unwrap();
        let second = with_oracle.temporary_accounts().to_vec();

        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn failed_build_clears_temporary_accounts() {
        let client = Client::new(Cluster::Devnet, Arc::new(Keypair::new())).unwrap();
        let consumer = FakeConsumer {
            client: &client,
            fail: false,
        };
        let mut with_oracle = WithPullOracle::with_price_updates(FakeOracle(&client), consumer, ());
        with_oracle.build().await.unwrap();
        assert_eq!(with_oracle.temporary_accounts().len(), 1);

        with_oracle.builder.fail = true;
        assert!(with_oracle.build().await.is_err());

        assert!(with_oracle.temporary_accounts().is_empty());
    }

    #[test]
    fn merge_keeps_both_sides_temporary_accounts() {
        let client = Client::new(Cluster::Devnet, Arc::new(Keypair::new())).unwrap();
        let (a, b) = (Pubkey::new_unique(), Pubkey::new_unique());
        let mut left = PriceUpdateInstructions::new(&client, Default::default());
        left.push_temporary_account(a);
        let mut right = PriceUpdateInstructions::new(&client, Default::default());
        right.push_temporary_account(b);

        left.merge(right).unwrap();

        assert_eq!(left.temporary_accounts(), [a, b]);
    }

    /// `try_push*` hands the rejected builder back, which cannot be printed.
    trait PushResult {
        fn must(self);
    }

    impl<'a, T> PushResult
        for Result<
            T,
            (
                gmsol_solana_utils::transaction_builder::TransactionBuilder<'a, Arc<Keypair>>,
                gmsol_solana_utils::Error,
            ),
        >
    {
        fn must(self) {
            if let Err((_, err)) = self {
                panic!("push rejected: {err}");
            }
        }
    }

    fn instruction(
        client: &TestClient,
        byte: u8,
    ) -> gmsol_solana_utils::transaction_builder::TransactionBuilder<'_, Arc<Keypair>> {
        client.store_transaction().pre_instruction(
            solana_sdk::system_instruction::transfer(
                &Pubkey::new_from_array([byte; 32]),
                &Pubkey::new_from_array([byte.wrapping_add(1); 32]),
                1,
            ),
            false,
        )
    }

    fn groups(bundle: BundleBuilder<'_, Arc<Keypair>>) -> String {
        format!("{:?}", bundle.into_parallel_groups())
    }

    fn new_client() -> TestClient {
        Client::new(Cluster::Devnet, Arc::new(Keypair::new())).unwrap()
    }

    #[test]
    fn nothing_is_allocated_until_a_bundle_is_used() {
        let client = new_client();
        let mut ixns = PriceUpdateInstructions::new(&client, Default::default());
        assert!(ixns.is_unallocated());
        ixns.push_temporary_account(Pubkey::new_unique());
        assert!(ixns.is_unallocated());

        ixns.try_push_post(instruction(&client, 1)).must();
        assert!(ixns.post.is_some() && ixns.close.is_none());
        ixns.try_push_close(instruction(&client, 3)).must();
        assert!(ixns.post.is_some() && ixns.close.is_some());

        let mut untouched = PriceUpdateInstructions::new(&client, Default::default());
        let (post, close) = untouched.split_mut();
        assert!(post.is_empty() && close.is_empty());
        assert!(!untouched.is_unallocated());

        let (post, close) = PriceUpdateInstructions::new(&client, Default::default()).split();
        assert!(post.is_empty() && close.is_empty());
    }

    #[test]
    fn lazy_bundles_use_the_clients_cluster_commitment_and_options() {
        let cluster = Cluster::Custom("http://127.0.0.1:1".into(), "ws://127.0.0.1:2".into());
        let client = Client::new(cluster, Arc::new(Keypair::new())).unwrap();
        let options = BundleOptions {
            max_packet_size: Some(777),
            ..Default::default()
        };
        let eager = client.bundle_with_options(options.clone());
        let lazy = PriceUpdateInstructions::new(&client, options).split().0;
        assert_eq!(lazy.client().url(), eager.client().url());
        assert_eq!(lazy.client().commitment(), eager.client().commitment());
        assert_eq!(lazy.packet_size(), eager.packet_size());
    }

    /// Reference for `merge`: both bundles exist up front, as they did before they were lazy.
    fn eager_merge(
        client: &TestClient,
        left: (Option<u8>, Option<u8>),
        right: (Option<u8>, Option<u8>),
    ) -> (String, String) {
        let fill = |(post, close): (Option<u8>, Option<u8>)| {
            let (mut p, mut c) = (client.bundle(), client.bundle());
            if let Some(byte) = post {
                p.try_push(instruction(client, byte)).must();
            }
            if let Some(byte) = close {
                c.try_push(instruction(client, byte)).must();
            }
            (p, c)
        };
        let ((mut post, mut close), (other_post, other_close)) = (fill(left), fill(right));
        post.append(other_post, false).unwrap();
        close.append(other_close, false).unwrap();
        (groups(post), groups(close))
    }

    #[test]
    fn merge_matches_bundles_created_up_front() {
        let client = new_client();
        let cases = [
            ((None, None), (None, None)),
            ((Some(1), None), (None, Some(3))),
            ((None, None), (Some(5), Some(7))),
            ((Some(1), Some(3)), (None, None)),
            ((Some(1), Some(3)), (Some(5), Some(7))),
            ((None, Some(3)), (Some(5), None)),
        ];
        for (left, right) in cases {
            let build = |(post, close): (Option<u8>, Option<u8>)| {
                let mut ixns = PriceUpdateInstructions::new(&client, Default::default());
                if let Some(byte) = post {
                    ixns.try_push_post(instruction(&client, byte)).must();
                }
                if let Some(byte) = close {
                    ixns.try_push_close(instruction(&client, byte)).must();
                }
                ixns
            };
            let mut merged = build(left);
            merged.merge(build(right)).unwrap();
            let (post, close) = merged.split();
            assert_eq!(
                (groups(post), groups(close)),
                eager_merge(&client, left, right),
                "left {left:?}, right {right:?}"
            );
        }
    }

    /// Posts `post`, closes with `close`, and returns nothing else.
    struct PushingOracle<'a> {
        client: &'a TestClient,
        post: Option<u8>,
        close: Option<u8>,
    }

    impl PullOracle for PushingOracle<'_> {
        type PriceUpdates = ();

        async fn fetch_price_updates(
            &self,
            _feed_ids: &FeedIds,
            _after: Option<OffsetDateTime>,
        ) -> crate::Result<()> {
            Ok(())
        }
    }

    impl<'a> PostPullOraclePrices<'a, Arc<Keypair>> for PushingOracle<'a> {
        async fn fetch_price_update_instructions(
            &self,
            _price_updates: &(),
            options: BundleOptions,
        ) -> crate::Result<(
            PriceUpdateInstructions<'a, Arc<Keypair>>,
            HashMap<PriceProviderKind, FeedAddressMap>,
        )> {
            let mut ixns = PriceUpdateInstructions::new(self.client, options);
            if let Some(byte) = self.post {
                ixns.try_push_post(instruction(self.client, byte))
                    .map_err(|(_, err)| err)?;
            }
            if let Some(byte) = self.close {
                ixns.try_push_close(instruction(self.client, byte))
                    .map_err(|(_, err)| err)?;
            }
            Ok((ixns, HashMap::new()))
        }
    }

    /// Builds one instruction, the way the order builder does.
    struct OneInstruction<'a>(&'a TestClient);

    impl PullOraclePriceConsumer for OneInstruction<'_> {
        async fn feed_ids(&mut self) -> crate::Result<FeedIds> {
            unreachable!("built with `with_price_updates`")
        }

        fn process_feeds(&mut self, _: PriceProviderKind, _: FeedAddressMap) -> crate::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeBundleBuilder<'a, Arc<Keypair>> for OneInstruction<'a> {
        async fn build_with_options(
            &mut self,
            options: BundleOptions,
        ) -> gmsol_solana_utils::Result<BundleBuilder<'a, Arc<Keypair>>> {
            let mut bundle = self.0.bundle_with_options(options);
            bundle
                .try_push(instruction(self.0, 9))
                .map_err(|(_, e)| e)?;
            Ok(bundle)
        }
    }

    #[tokio::test]
    async fn built_bundle_orders_post_then_consumer_then_close() {
        let client = new_client();
        for (post, close) in [
            (None, None),
            (Some(1), None),
            (None, Some(3)),
            (Some(1), Some(3)),
        ] {
            let oracle = PushingOracle {
                client: &client,
                post,
                close,
            };
            let mut with_oracle =
                WithPullOracle::with_price_updates(oracle, OneInstruction(&client), ());
            let built = with_oracle.build().await.unwrap();

            // Up front: post, then the consumer's bundle appended to it, then the close bundle
            // that must start a new transaction.
            let (mut expected, mut closing) = (client.bundle(), client.bundle());
            if let Some(byte) = post {
                expected.try_push(instruction(&client, byte)).must();
            }
            if let Some(byte) = close {
                closing.try_push(instruction(&client, byte)).must();
            }
            let mut consume = client.bundle();
            consume.try_push(instruction(&client, 9)).must();
            expected.append(consume, false).unwrap();
            expected.append(closing, true).unwrap();

            assert_eq!(
                groups(built),
                groups(expected),
                "post {post:?} close {close:?}"
            );
        }
    }

    #[test]
    fn everything_a_client_builds_shares_its_rpc_client() {
        let client = Client::new(Cluster::Devnet, Arc::new(Keypair::new())).unwrap();
        let shared = client.shared_rpc();
        let same = |rpc: &solana_client::nonblocking::rpc_client::RpcClient| {
            std::ptr::eq(rpc, Arc::as_ptr(&shared))
        };

        assert!(same(client.rpc()));
        assert!(same(&client.store_program().shared_rpc()));
        assert!(same(&client.program(Pubkey::new_unique()).shared_rpc()));
        assert!(same(client.bundle().client()));
        assert!(same(
            client.bundle_with_options(Default::default()).client()
        ));

        let mut updates = PriceUpdateInstructions::new(&client, Default::default());
        let (post, close) = updates.split_mut();
        assert!(same(post.client()));
        assert!(same(close.client()));
        let (post, close) = updates.split();
        assert!(same(post.client()));
        assert!(same(close.client()));

        // A fresh price update that only gets a post side still builds on the same client.
        let mut updates = PriceUpdateInstructions::new(&client, Default::default());
        updates.try_push_post(instruction(&client, 1)).must();
        let (post, _close) = updates.split();
        assert!(same(post.client()));

        // A clone of the client reads through the same connection pool.
        assert!(same(client.try_clone().unwrap().rpc()));
        assert!(Arc::ptr_eq(
            &client.try_clone().unwrap().shared_rpc(),
            &shared
        ));
    }

    #[test]
    fn a_client_on_another_cluster_gets_its_own_rpc_client() {
        let client = Client::new(Cluster::Devnet, Arc::new(Keypair::new())).unwrap();
        let other = Client::new(Cluster::Mainnet, Arc::new(Keypair::new())).unwrap();

        assert!(!Arc::ptr_eq(&client.shared_rpc(), &other.shared_rpc()));
        assert_eq!(other.shared_rpc().url(), Cluster::Mainnet.url());
        assert_eq!(client.shared_rpc().url(), Cluster::Devnet.url());
    }
}
