use std::{
    collections::{hash_map::Entry, HashMap},
    fmt,
    future::Future,
    panic::{resume_unwind, AssertUnwindSafe},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use event_listener::Event;
use eyre::{eyre, OptionExt};

use futures_util::{FutureExt, StreamExt};
use gmsol_programs::{
    gmsol_evm_proxy::{
        client::{accounts as proxy_accounts, args as proxy_args},
        types::ConfigAddressKind,
    },
    gmsol_store::client::{accounts as store_accounts, args as store_args},
};
use gmsol_sdk::{
    client::{
        chainlink::pull_oracle::ChainlinkPullOracleFactory,
        feeds_parser::FeedAddressMap,
        ops::{
            exchange::order::ExecuteOrderBuilder, AddressLookupTableOps, ConfigOps, EvmProxyOps,
            ExchangeOps, GlvOps, GtOps, MarketOps, OracleOps, RoleOps, StoreOps, SystemProgramOps,
            TokenConfigOps, TreasuryOps,
        },
        pull_oracle::{FeedIds, PullOraclePriceConsumer, WithPullOracle},
        pyth::{pull_oracle::PythPullOracleWithHermes, Hermes, PythPullOracle},
        ClientOptions,
    },
    constants::MARKET_USD_UNIT,
    ops::{token_config::UpdateFeedConfig, VirtualInventoryOps},
    Client,
};
use gmsol_solana_utils::{
    bundle_builder::{compress_send_results, BundleBuilder, BundleOptions, SendBundleOptions},
    cluster::Cluster,
    make_bundle_builder::MakeBundleBuilder,
    signer::{shared_signer, SignerRef},
    transaction_builder::default_before_sign,
    ProgramExt,
};
use gmsol_utils::{
    config::{ActionDisabledFlag, AmountKey, DomainDisabledFlag, FactorKey},
    glv::GlvMarketFlag,
    market::MarketConfigKey,
    oracle::PriceProviderKind,
    role::RoleKey,
    token_config::{TokenFlag, UpdateTokenConfigParams},
};
use rand::{rngs::StdRng, CryptoRng, RngCore, SeedableRng};
use solana_client::{
    rpc_client::GetConfirmedSignaturesForAddress2Config,
    rpc_config::{RpcSendTransactionConfig, RpcTransactionConfig},
};
use solana_sdk::{
    address_lookup_table::AddressLookupTableAccount,
    commitment_config::CommitmentConfig,
    instruction::Instruction,
    native_token::LAMPORTS_PER_SOL,
    pubkey::Pubkey,
    signature::{Keypair, Signature},
    signer::{EncodableKey, Signer},
    system_instruction, system_program,
};
use tokio::{
    fs,
    sync::{Mutex, OnceCell, OwnedMutexGuard},
    time::sleep,
};
use tracing::{level_filters::LevelFilter, Instrument};
use tracing_subscriber::EnvFilter;

const ENV_ANCHOR_PROVIDER: &str = "ANCHOR_PROVIDER_URL";
const ENV_ANCHOR_WALLET: &str = "ANCHOR_WALLET";
const ENV_GMSOL_RANDOM_STORE: &str = "GMSOL_RANDOM_STORE";
const ENV_GMSOL_RNG: &str = "GMSOL_RNG";
const ENV_GMSOL_REFUND_WAIT: &str = "GMSOL_REFUND_WAIT";
const ENV_GMSOL_CLAIM_FEES_WAIT: &str = "GMSOL_CLAIM_FEES_WAIT";
const ENV_GMSOL_NO_MOCK: &str = "GMSOL_NO_MOCK";
const ENV_CHAINLINK_ACCESS_CONTROLLER: &str = "CHAINLINK_ACCESS_CONTROLLER";
const ENV_GMSOL_WRITE_OUTPUT: &str = "GMSOL_WRITE_OUTPUT";
const ENV_GMSOL_EXTRA_USERS: &str = "GMSOL_EXTRA_USERS";

/// Seconds `teardown` waits before it takes back the users' SOL. It must outlast a full run, since
/// tests queued on a lock have not registered their use of the accounts yet.
const DEFAULT_REFUND_WAIT_SECS: u64 = 900;

const MAX_DEVIATION_FACTOR: u128 = MARKET_USD_UNIT / 100_000;

/// Serializes the tests that move a builder fee global: the cap, or the
/// `BuilderFee` feature flag. See [`Deployment::lock_builder_fee_globals`].
static BUILDER_FEE_GLOBALS_LOCK: Mutex<()> = Mutex::const_new(());
pub(super) static GT_EXCHANGE_WINDOW_LOCK: Mutex<()> = Mutex::const_new(());
static EVM_PROXY_CONFIG_LOCK: Mutex<()> = Mutex::const_new(());

const PYTH_FETCH_MAX_RETRIES: usize = 3;
const PYTH_FETCH_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Delay before fetching Pyth prices so the validator clock advances past the
/// action's creation time; otherwise the freshly fetched price can be rejected
/// on-chain as `OracleTimestampsAreSmallerThanRequired`.
const PYTH_EXECUTE_CLOCK_ADVANCE_DELAY: Duration = Duration::from_secs(5);

/// How often [`Deployment::execute_with_latest_pyth`] reads the validator clock
/// while it waits to send.
const LAND_AT_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Select execution metadata after oracle preparation, before deriving claimable accounts.
pub(crate) struct CurrentOrderTimestamp<'a, 'b> {
    pub(crate) execute: &'b mut ExecuteOrderBuilder<'a, SignerRef>,
    pub(crate) clock_client: &'b Client<SignerRef>,
}

impl PullOraclePriceConsumer for CurrentOrderTimestamp<'_, '_> {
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

impl<'a> MakeBundleBuilder<'a, SignerRef> for CurrentOrderTimestamp<'a, '_> {
    async fn build_with_options(
        &mut self,
        options: BundleOptions,
    ) -> gmsol_solana_utils::Result<BundleBuilder<'a, SignerRef>> {
        self.execute
            .recent_timestamp(Deployment::clock_timestamp(self.clock_client).await?);
        self.execute.build_with_options(options).await
    }
}

/// Deployment.
pub struct Deployment {
    rng: StdRng,
    /// Hermes.
    pub hermes: Hermes,
    /// Pyth Oracle.
    pub pyth: PythPullOracle<SignerRef>,
    /// Client.
    pub client: Client<SignerRef>,
    /// Users.
    pub users: Users,
    /// Extra user count.
    pub extra_user_count: usize,
    /// Store key.
    pub store_key: String,
    /// Store.
    pub store: Pubkey,
    /// Token Map.
    token_map: Keypair,
    /// Oracle.
    oracle: Keypair,
    /// Treasury oracle, controlled by the treasury config.
    treasury_oracle: Keypair,
    /// GLV mint.
    pub glv_token: Pubkey,
    /// Tokens.
    tokens: HashMap<String, Token>,
    /// Synthetic tokens.
    synthetic_tokens: HashMap<String, Token>,
    /// Market tokens.
    market_tokens: HashMap<[String; 3], Pubkey>,
    common_alt: AddressLookupTableAccount,
    market_alt: AddressLookupTableAccount,
    claim_fees_enabled_at: Instant,
    /// Chainlink verifirer Program.
    pub chainlink_verifier_program: Pubkey,
    /// Chainlink access controller.
    pub chainlink_access_controller: Pubkey,
    /// Chainlink Feed Index.
    pub chainlink_feed_index: u16,
    /// Callback program.
    pub callback_program: Pubkey,
    /// Callback config.
    pub callback_shared_data: Pubkey,
    /// Liquidity provider program.
    pub liquidity_provider_program: Pubkey,
    /// Liquidity provider global state.
    pub liquidity_provider_global_state: Pubkey,
    /// Liquidity provider oracle.
    liquidity_provider_oracle: Keypair,
}

impl fmt::Debug for Deployment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Deployment")
            .field("cluster", self.client.cluster())
            .field("payer", &self.client.payer())
            .field("users", &self.users)
            .field("store", &self.store)
            .field("token_map", &self.token_map.pubkey())
            .field("oracle", &self.oracle)
            .field("glv", &self.glv_token)
            .field("tokens", &self.tokens)
            .field("synthetic_tokens", &self.synthetic_tokens)
            .finish_non_exhaustive()
    }
}

impl Deployment {
    /// Default user.
    pub const DEFAULT_USER: &'static str = "user_0";

    /// User 1.
    pub const USER_1: &'static str = "user_1";

    /// Extra user prefix.
    pub const EXTRA_USER_PREFIX: &'static str = "extra";

    /// Default keeper.
    pub const DEFAULT_KEEPER: &'static str = "keeper";

    /// Lamports given to each client created by [`Deployment::funded_client`].
    pub const FUNDED_CLIENT_LAMPORTS: u64 = LAMPORTS_PER_SOL / 10;

    /// Market selector for liquidation test.
    pub const SELECT_LIQUIDATION_MARKET: [&'static str; 3] = ["fBTC", "USDG", "fBTC"];

    /// Market selector for ADL test.
    pub const SELECT_ADL_MARKET: [&'static str; 3] = ["SOL", "USDG", "fBTC"];

    /// Market selector for first deposit test.
    pub const SELECT_FIRST_DEPOSIT_MARKET: [&'static str; 3] = ["fBTC", "USDG", "WSOL"];

    pub const TOKEN_FOR_SWAP_TEST: &'static str = "qBTC";

    /// Tokens accepted by the treasury vault.
    pub const TREASURY_TOKENS: [&'static str; 2] = ["USDG", "fBTC"];

    /// Index of the treasury vault config.
    pub const TREASURY_VAULT_CONFIG_INDEX: u16 = 0;

    /// Decimals of every unregistered mint. Arbitrary; nothing prices these
    /// mints.
    pub(crate) const UNREGISTERED_MINT_DECIMALS: u8 = 6;

    /// Decimals the deployment initializes Store's GT with.
    pub(crate) const GT_DECIMALS: u8 = 7;

    /// The log of an execution that closes the position account.
    pub(crate) const POSITION_REMOVED_LOG: &'static str =
        "Program log: [Position] the position is removed";

    /// The log of an execution that empties the position and keeps its
    /// account.
    pub(crate) const POSITION_KEPT_LOG: &'static str =
        "Program log: [Position] the position is empty, keeping the position account";

    /// Market selector for cross-market swap source test.
    pub const SELECT_SWAP_SOURCE_MARKET: [&'static str; 3] =
        [Self::TOKEN_FOR_SWAP_TEST, Self::TOKEN_FOR_SWAP_TEST, "USDG"];

    /// Market selector for cross-market swap destination test.
    pub const SELECT_SWAP_TARGET_MARKET: [&'static str; 3] = [
        Self::TOKEN_FOR_SWAP_TEST,
        Self::TOKEN_FOR_SWAP_TEST,
        Self::TOKEN_FOR_SWAP_TEST,
    ];

    const SOL_PYTH_FEED_ID: [u8; 32] = [
        0xef, 0x0d, 0x8b, 0x6f, 0xda, 0x2c, 0xeb, 0xa4, 0x1d, 0xa1, 0x5d, 0x40, 0x95, 0xd1, 0xda,
        0x39, 0x2a, 0x0d, 0x2f, 0x8e, 0xd0, 0xc6, 0xc7, 0xbc, 0x0f, 0x4c, 0xfa, 0xc8, 0xc2, 0x80,
        0xb5, 0x6d,
    ];
    const BTC_PYTH_FEED_ID: [u8; 32] = [
        0xe6, 0x2d, 0xf6, 0xc8, 0xb4, 0xa8, 0x5f, 0xe1, 0xa6, 0x7d, 0xb4, 0x4d, 0xc1, 0x2d, 0xe5,
        0xdb, 0x33, 0x0f, 0x7a, 0xc6, 0x6b, 0x72, 0xdc, 0x65, 0x8a, 0xfe, 0xdf, 0x0f, 0x4a, 0x41,
        0x5b, 0x43,
    ];
    const USDC_PYTH_FEED_ID: [u8; 32] = [
        0xea, 0xa0, 0x20, 0xc6, 0x1c, 0xc4, 0x79, 0x71, 0x28, 0x13, 0x46, 0x1c, 0xe1, 0x53, 0x89,
        0x4a, 0x96, 0xa6, 0xc0, 0x0b, 0x21, 0xed, 0x0c, 0xfc, 0x27, 0x98, 0xd1, 0xf9, 0xa9, 0xe9,
        0xc9, 0x4a,
    ];

    const ETH_CHAINLINK_FEED_ID: [u8; 32] = [
        0x00, 0x03, 0x59, 0x84, 0x3a, 0x54, 0x3e, 0xe2, 0xfe, 0x41, 0x4d, 0xc1, 0x4c, 0x7e, 0x79,
        0x20, 0xef, 0x10, 0xf4, 0x37, 0x29, 0x90, 0xb7, 0x9d, 0x63, 0x61, 0xcd, 0xc0, 0xdd, 0x1b,
        0xa7, 0x82,
    ];

    const USDT_CHAINLINK_FEED_ID: [u8; 32] = [
        0x00, 0x03, 0x28, 0x74, 0x07, 0x72, 0x16, 0x15, 0x59, 0x26, 0xe2, 0x6c, 0x15, 0x9c, 0x1c,
        0x20, 0xa5, 0x72, 0x92, 0x13, 0x71, 0xd9, 0xde, 0x60, 0x5f, 0xe9, 0x63, 0x3e, 0x48, 0xd1,
        0x36, 0xf9,
    ];

    async fn connect() -> eyre::Result<Self> {
        let mut rng = Self::get_rng()?;
        let (client, store_key, store) = Self::get_client_and_store().await?;
        let oracle = Keypair::generate(&mut rng);
        let treasury_oracle = Keypair::generate(&mut rng);
        let token_map = Keypair::generate(&mut rng);

        let (rpc, common_alt) = client.create_alt().await?;
        let signature = rpc.send_without_preflight().await?;
        tracing::info!(%common_alt, %signature, "created an ALT for common addresses");

        let (rpc, market_alt) = client.create_alt().await?;
        let signature = rpc.send_without_preflight().await?;
        tracing::info!(%market_alt, %signature, "created an ALT for market addresses");

        // Initialize liquidity provider program
        let liquidity_provider_program = gmsol_liquidity_provider::ID;
        let (liquidity_provider_global_state, _) = Pubkey::find_program_address(
            &[gmsol_liquidity_provider::GLOBAL_STATE_SEED],
            &liquidity_provider_program,
        );
        let liquidity_provider_oracle = Keypair::generate(&mut rng);

        Ok(Self {
            users: Users::new(&mut rng),
            extra_user_count: 0,
            rng,
            // Hermes rejects unauthenticated requests, so pick up `PYTH_API_KEY` when it is set.
            // Falls back to the unauthenticated client when it is not, keeping the previous
            // behaviour for contributors and CI runs without a key.
            hermes: Hermes::from_default_envs().unwrap_or_default(),
            pyth: PythPullOracle::try_new(&client)?,
            client,
            store_key,
            store,
            token_map,
            oracle,
            treasury_oracle,
            glv_token: Default::default(),
            tokens: Default::default(),
            synthetic_tokens: Default::default(),
            market_tokens: Default::default(),
            common_alt: AddressLookupTableAccount {
                key: common_alt,
                addresses: vec![],
            },
            market_alt: AddressLookupTableAccount {
                key: market_alt,
                addresses: vec![],
            },
            claim_fees_enabled_at: Instant::now(),
            chainlink_verifier_program: Default::default(),
            chainlink_access_controller: Default::default(),
            chainlink_feed_index: 42,
            callback_program: Default::default(),
            callback_shared_data: Default::default(),
            liquidity_provider_program,
            liquidity_provider_global_state,
            liquidity_provider_oracle,
        })
    }

    async fn init() -> eyre::Result<Self> {
        Self::init_tracing()?;

        let mut deployment = Self::connect().await?;

        deployment.setup().await?;

        Ok(deployment)
    }

    async fn setup(&mut self) -> eyre::Result<()> {
        tracing::info!("[Setting up everything...]");

        if let Err(err) = self.initialize_mock().await {
            tracing::warn!(%err, "failed to initialize chainlink mock, maybe it has been initialized");
        }

        self.add_users()?;

        let _guard = self.use_accounts().await?;

        self.create_tokens([
            (
                "fBTC",
                TokenConfig {
                    provider: PriceProviderKind::Pyth,
                    decimals: 6,
                    feed_id: Pubkey::new_from_array(Self::BTC_PYTH_FEED_ID),
                    precision: 3,
                    max_deviation_factor: Some(MAX_DEVIATION_FACTOR),
                },
            ),
            (
                "USDG",
                TokenConfig {
                    provider: PriceProviderKind::Pyth,
                    decimals: 8,
                    feed_id: Pubkey::new_from_array(Self::USDC_PYTH_FEED_ID),
                    precision: 6,
                    max_deviation_factor: Some(MAX_DEVIATION_FACTOR),
                },
            ),
            (
                Self::TOKEN_FOR_SWAP_TEST,
                TokenConfig {
                    provider: PriceProviderKind::Pyth,
                    decimals: 6,
                    feed_id: Pubkey::new_from_array(Self::BTC_PYTH_FEED_ID),
                    precision: 3,
                    max_deviation_factor: Some(MAX_DEVIATION_FACTOR),
                },
            ),
            (
                "fETH",
                TokenConfig {
                    provider: PriceProviderKind::ChainlinkDataStreams,
                    decimals: 6,
                    feed_id: Pubkey::new_from_array(Self::ETH_CHAINLINK_FEED_ID),
                    precision: 4,
                    max_deviation_factor: Some(MAX_DEVIATION_FACTOR),
                },
            ),
            (
                "USDH",
                TokenConfig {
                    provider: PriceProviderKind::ChainlinkDataStreams,
                    decimals: 6,
                    feed_id: Pubkey::new_from_array(Self::USDT_CHAINLINK_FEED_ID),
                    precision: 6,
                    max_deviation_factor: Some(MAX_DEVIATION_FACTOR),
                },
            ),
        ])
        .await?;
        self.add_synthetic_tokens([(
            "SOL",
            Pubkey::default(),
            TokenConfig {
                provider: PriceProviderKind::Pyth,
                decimals: 9,
                feed_id: Pubkey::new_from_array(Self::SOL_PYTH_FEED_ID),
                precision: 4,
                max_deviation_factor: Some(MAX_DEVIATION_FACTOR),
            },
        )]);
        // self.create_token_accounts().await?;
        self.initialize_store().await?;
        self.initialize_token_map().await?;
        self.initialize_markets([
            ["SOL", "WSOL", "USDG"],
            ["SOL", "WSOL", "WSOL"],
            ["fBTC", "fBTC", "USDG"],
            ["fBTC", "WSOL", "USDG"],
            ["SOL", "fBTC", "fBTC"],
            ["SOL", "fBTC", "USDG"],
            // For liquidation test only
            Self::SELECT_LIQUIDATION_MARKET,
            // For ADL test only
            Self::SELECT_ADL_MARKET,
            // For first deposit test only
            Self::SELECT_FIRST_DEPOSIT_MARKET,
            ["fETH", "fETH", "USDH"],
            // For cross-market swap source test only
            Self::SELECT_SWAP_SOURCE_MARKET,
            // For cross-market swap destination test only
            Self::SELECT_SWAP_TARGET_MARKET,
        ])
        .await?;
        self.initialize_glv("fBTC", "USDG").await?;

        self.initialize_alts().await?;

        self.initialize_gt(Self::GT_DECIMALS).await?;

        self.initialize_treasury().await?;

        self.initialize_liquidity_provider().await?;

        self.initialize_lp_token_controllers().await?;

        self.initialize_gt_incentive().await?;
        self.initialize_evm_proxy().await?;

        self.initialize_claim_fees_sleep().await?;

        self.initialize_callback().await?;

        self.initialize_virtual_inventories(
            [
                (0, vec![["SOL", "WSOL", "USDG"], ["fBTC", "WSOL", "USDG"]]),
                (1, vec![["SOL", "fBTC", "USDG"], ["fBTC", "fBTC", "USDG"]]),
            ],
            [
                ("fBTC", vec![["fBTC", "USDG"], ["WSOL", "USDG"]]),
                (
                    "SOL",
                    vec![
                        ["WSOL", "USDG"],
                        ["WSOL", "WSOL"],
                        ["fBTC", "fBTC"],
                        ["fBTC", "USDG"],
                    ],
                ),
            ],
        )
        .await?;

        Ok(())
    }

    async fn initialize_liquidity_provider(&mut self) -> eyre::Result<()> {
        use gmsol_liquidity_provider as lp;

        self.liquidity_provider_program = lp::ID;

        let client = self.user_client(Self::DEFAULT_KEEPER)?;

        // Now initialize the liquidity provider
        let initial_apy: u128 = 1_000_000_000_000_000_000u128; // 1% (1e20-scaled)

        let init_ix = client
            .store_transaction()
            .program(lp::id())
            .anchor_args(lp::instruction::Initialize {
                min_stake_value: 1_000_000_000_000_000_000_000u128, // 1e21
                initial_apy,
            })
            .anchor_accounts(lp::accounts::Initialize {
                global_state: self.liquidity_provider_global_state,
                authority: client.payer(),
                system_program: system_program::ID,
            });

        let signature = init_ix.send().await?;
        tracing::info!(%signature, "initialized liquidity provider program");

        // Grant GT_CONTROLLER role to the liquidity provider's GlobalState PDA
        // This is required for the liquidity provider to call GT program CPIs
        // Note: We need to use the admin client (self.client) to grant roles, not the keeper client
        let grant_role_ix = self.client.grant_role(
            &self.store,
            &self.liquidity_provider_global_state,
            "GT_CONTROLLER",
        );

        let signature = grant_role_ix.send().await?;
        tracing::info!(%signature, "granted GT_CONTROLLER role to liquidity provider GlobalState");

        // Create a dedicated oracle for liquidity provider with GlobalState as authority
        // (Oracle keypair was already generated in connect method)

        // Initialize the LP oracle with GlobalState PDA as authority
        let init_lp_oracle_ix = self
            .client
            .initialize_oracle(
                &self.store,
                &self.liquidity_provider_oracle,
                Some(&self.liquidity_provider_global_state),
            )
            .await?
            .0;

        let signature = init_lp_oracle_ix.send().await?;
        tracing::info!(
            %signature,
            oracle=%self.liquidity_provider_oracle.pubkey(),
            authority=%self.liquidity_provider_global_state,
            "initialized liquidity provider oracle with GlobalState authority"
        );

        Ok(())
    }

    async fn initialize_lp_token_controllers(&mut self) -> eyre::Result<()> {
        use gmsol_liquidity_provider as lp;

        let client = self.user_client(Self::DEFAULT_KEEPER)?;
        let global_state = self.liquidity_provider_global_state;

        // Create controllers for GM tokens (market tokens)
        let mut builder = client.bundle();

        for (market_name, market_token) in &self.market_tokens {
            let controller_index = 0u64;
            let controller_seeds = &[
                lp::LP_TOKEN_CONTROLLER_SEED,
                global_state.as_ref(),
                market_token.as_ref(),
                &controller_index.to_le_bytes(),
            ];
            let (controller, _) = Pubkey::find_program_address(controller_seeds, &lp::ID);

            let create_controller_ix = client
                .store_transaction()
                .program(lp::id())
                .anchor_args(lp::instruction::CreateLpTokenController {
                    lp_token_mint: *market_token,
                    controller_index,
                })
                .anchor_accounts(lp::accounts::CreateLpTokenController {
                    global_state,
                    controller,
                    authority: client.payer(),
                    system_program: solana_sdk::system_program::ID,
                });

            builder.try_push(create_controller_ix).map_err(|(_, e)| e)?;

            tracing::info!(
                "Creating LP token controller for GM market {:?}: controller={}, token={}",
                market_name,
                controller,
                market_token
            );
        }

        // Create controller for GLV token
        if self.glv_token != Pubkey::default() {
            let controller_index = 0u64;
            let controller_seeds = &[
                lp::LP_TOKEN_CONTROLLER_SEED,
                global_state.as_ref(),
                self.glv_token.as_ref(),
                &controller_index.to_le_bytes(),
            ];
            let (controller, _) = Pubkey::find_program_address(controller_seeds, &lp::ID);

            let create_controller_ix = client
                .store_transaction()
                .program(lp::id())
                .anchor_args(lp::instruction::CreateLpTokenController {
                    lp_token_mint: self.glv_token,
                    controller_index,
                })
                .anchor_accounts(lp::accounts::CreateLpTokenController {
                    global_state,
                    controller,
                    authority: client.payer(),
                    system_program: solana_sdk::system_program::ID,
                });

            builder.try_push(create_controller_ix).map_err(|(_, e)| e)?;

            tracing::info!(
                "Creating LP token controller for GLV: controller={}, token={}",
                controller,
                self.glv_token
            );
        }

        match builder.build()?.send_all(false).await {
            Ok(signatures) => {
                tracing::info!("Created LP token controllers with signatures: {signatures:#?}");
            }
            Err((signatures, err)) => {
                tracing::error!(%err, "Failed to create LP token controllers, successful txns: {signatures:#?}");
                return Err(err.into());
            }
        }

        Ok(())
    }

    async fn initialize_gt_incentive(&mut self) -> eyre::Result<()> {
        use gmsol_gt_incentive as gt_incentive;

        let client = self.user_client(Self::DEFAULT_KEEPER)?;

        let init_ix = client
            .store_transaction()
            .program(gt_incentive::ID)
            .anchor_args(gt_incentive::instruction::Initialize {})
            .anchor_accounts(gt_incentive::accounts::Initialize {
                authority: client.payer(),
                system_program: system_program::ID,
            });

        let signature = init_ix.send().await?;
        tracing::info!(%signature, "initialized gt-incentive program");

        Ok(())
    }

    async fn initialize_evm_proxy(&mut self) -> eyre::Result<()> {
        initialize_evm_proxy_config(self).await
    }

    async fn get_client_and_store() -> eyre::Result<(Client<SignerRef>, String, Pubkey)> {
        use rand::{distributions::Alphanumeric, thread_rng, Rng};
        use std::env;

        let endpoint = env::var(ENV_ANCHOR_PROVIDER)
            .map_err(|_| eyre!("env `{ENV_ANCHOR_PROVIDER}` is not set"))?;
        let wallet = env::var(ENV_ANCHOR_WALLET)
            .map_err(|_| eyre!("env `{ENV_ANCHOR_WALLET}` is not set"))?;
        let wallet = shellexpand::full(&wallet)?;

        let random_store =
            env::var(ENV_GMSOL_RANDOM_STORE).is_ok() || endpoint == Cluster::Devnet.url();
        let store_key = if random_store {
            let mut rng = thread_rng();
            (&mut rng)
                .sample_iter(Alphanumeric)
                .take(16)
                .collect::<String>()
        } else {
            Default::default()
        };

        let client = Client::new_with_options(
            endpoint.parse().map_err(eyre::Error::msg)?,
            shared_signer(
                Keypair::read_from_file(&*wallet)
                    .map_err(|err| eyre::Error::msg(err.to_string()))?,
            ),
            ClientOptions::builder()
                .commitment(CommitmentConfig::confirmed())
                .build(),
        )?;
        let store = client.find_store_address(&store_key);
        Ok((client, store_key, store))
    }

    fn get_rng() -> eyre::Result<StdRng> {
        match std::env::var(ENV_GMSOL_RNG) {
            Ok(value) => {
                let seed: u64 = value.parse()?;
                Ok(StdRng::seed_from_u64(seed))
            }
            Err(_) => Ok(StdRng::from_entropy()),
        }
    }

    fn init_tracing() -> eyre::Result<()> {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                EnvFilter::builder()
                    .with_default_directive(LevelFilter::ERROR.into())
                    .from_env_lossy(),
            )
            .try_init();
        Ok(())
    }

    async fn initialize_mock(&mut self) -> eyre::Result<()> {
        use gmsol_mock_chainlink_verifier::{
            accounts, instruction, DEFAULT_ACCESS_CONTROLLER_ACCOUNT_SEEDS,
            DEFAULT_VERIFIER_ACCOUNT_SEEDS, ID,
        };

        if std::env::var(ENV_GMSOL_NO_MOCK).is_ok() {
            let access_controller = std::env::var(ENV_CHAINLINK_ACCESS_CONTROLLER)?;
            self.chainlink_access_controller = access_controller.parse()?;
            self.chainlink_verifier_program = gmsol_chainlink_datastreams::verifier::ID;

            return Ok(());
        }

        let chainlink_verifier =
            Pubkey::find_program_address(&[DEFAULT_VERIFIER_ACCOUNT_SEEDS], &ID).0;
        let access_controller =
            Pubkey::find_program_address(&[DEFAULT_ACCESS_CONTROLLER_ACCOUNT_SEEDS], &ID).0;

        self.chainlink_verifier_program = ID;
        self.chainlink_access_controller = access_controller;

        let signature = self
            .client
            .store_transaction()
            .program(ID)
            .anchor_accounts(accounts::Initialize {
                payer: self.client.payer(),
                verifier_account: chainlink_verifier,
                access_controller,
                system_program: system_program::ID,
            })
            .anchor_args(instruction::Initialize { user: self.store })
            .send()
            .await?;

        tracing::info!(%signature, "initialized chainlink mock");

        Ok(())
    }

    fn add_users(&mut self) -> eyre::Result<()> {
        self.users.add_user(Self::DEFAULT_USER, &mut self.rng)?;
        self.users.add_user(Self::USER_1, &mut self.rng)?;
        self.users.add_user(Self::DEFAULT_KEEPER, &mut self.rng)?;

        if let Ok(num) = std::env::var(ENV_GMSOL_EXTRA_USERS) {
            let num: usize = num.parse()?;
            self.extra_user_count = num;
            for idx in 0..self.extra_user_count {
                self.users
                    .add_user(&self.extra_user_name(idx), &mut self.rng)?;
            }
        }

        Ok(())
    }

    fn extra_user_name(&self, idx: usize) -> String {
        format!("{}_{}", Self::EXTRA_USER_PREFIX, idx)
    }

    fn add_synthetic_tokens<T: ToString>(
        &mut self,
        configs: impl IntoIterator<Item = (T, Pubkey, TokenConfig)>,
    ) {
        for (name, address, config) in configs {
            self.synthetic_tokens
                .insert(name.to_string(), Token { address, config });
        }
    }

    async fn create_tokens<T: ToString>(
        &mut self,
        configs: impl IntoIterator<Item = (T, TokenConfig)>,
    ) -> eyre::Result<()> {
        use anchor_spl::token::spl_token::native_mint;

        self.tokens = self.do_create_tokens(configs).await?;
        if let Entry::Vacant(entry) = self.tokens.entry("WSOL".to_string()) {
            entry.insert(Token {
                address: native_mint::ID,
                config: TokenConfig {
                    provider: PriceProviderKind::Pyth,
                    decimals: native_mint::DECIMALS,
                    feed_id: Pubkey::new_from_array(Self::SOL_PYTH_FEED_ID),
                    precision: 4,
                    max_deviation_factor: Some(MAX_DEVIATION_FACTOR),
                },
            });
        }
        Ok(())
    }

    async fn do_create_tokens<T>(
        &mut self,
        configs: impl IntoIterator<Item = (T, TokenConfig)>,
    ) -> eyre::Result<HashMap<String, Token>>
    where
        T: ToString,
    {
        use anchor_spl::token::{spl_token::instruction, Mint, ID};

        let client = self.client.store_program().rpc();
        let rent = client
            .get_minimum_balance_for_rent_exemption(Mint::LEN)
            .await?;
        let mut builder = BundleBuilder::from_rpc_client(client);

        let tokens = configs
            .into_iter()
            .map(|(name, config)| (name.to_string(), (Keypair::generate(&mut self.rng), config)))
            .collect::<HashMap<_, _>>();

        let payer = self.client.payer();

        for (name, (token, config)) in tokens.iter() {
            let pubkey = token.pubkey();
            tracing::info!(%name, "creating mint account {pubkey}");
            let rpc = self
                .client
                .store_transaction()
                .signer(token)
                .pre_instruction(
                    system_instruction::create_account(
                        &payer,
                        &pubkey,
                        rent,
                        Mint::LEN as u64,
                        &ID,
                    ),
                    true,
                )
                .pre_instruction(
                    instruction::initialize_mint2(
                        &ID,
                        &token.pubkey(),
                        &payer,
                        None,
                        config.decimals,
                    )?,
                    true,
                );
            builder.try_push(rpc).map_err(|(_, err)| err)?;
        }

        match builder.build()?.send_all(false).await {
            Ok(signatures) => {
                tracing::info!("created tokens with {signatures:#?}");
            }
            Err((signatures, err)) => {
                tracing::error!(%err, "failed to create tokens, successful txns: {signatures:#?}");
            }
        }

        Ok(tokens
            .into_iter()
            .map(|(name, (keypair, config))| {
                (
                    name,
                    Token {
                        address: keypair.pubkey(),
                        config,
                    },
                )
            })
            .collect())
    }

    async fn _create_token_accounts(&self) -> eyre::Result<()> {
        use anchor_spl::{associated_token::spl_associated_token_account::instruction, token::ID};

        let client = self.client.store_program().rpc();
        let mut builder = BundleBuilder::from_rpc_client(client);

        let payer = self.client.payer();

        for (name, token) in self.tokens.iter() {
            for user in self.users.keypairs().await {
                let pubkey = user.pubkey();
                tracing::info!(token=%name, mint=%token.address, "creating token account for {pubkey}");
                let rpc = self.client.store_transaction().pre_instruction(
                    instruction::create_associated_token_account(
                        &payer,
                        &pubkey,
                        &token.address,
                        &ID,
                    ),
                    true,
                );
                builder.try_push(rpc).map_err(|(_, err)| err)?;
            }
        }

        match builder
            .build()?
            .send_all_with_opts_detailed(
                SendBundleOptions {
                    config: RpcSendTransactionConfig {
                        skip_preflight: true,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                default_before_sign,
            )
            .await
        {
            Ok(results) => match compress_send_results(results) {
                Ok(signatures) => {
                    tracing::info!("created token accounts with {signatures:#?}");
                }
                Err((signatures, err)) => {
                    tracing::error!(%err, "failed to create token accounts, successful txns: {signatures:#?}");
                }
            },
            Err(err) => {
                tracing::error!(%err, "failed to create token accounts");
            }
        }

        Ok(())
    }

    async fn initialize_store(&self) -> eyre::Result<()> {
        let client = &self.client;
        let store = &self.store;
        let keeper_keypair = self
            .user_keypair(Self::DEFAULT_KEEPER)
            .ok_or_eyre("the default keeper is not initialized")?;
        let keeper = keeper_keypair.pubkey();
        let user_1 = self.user(Self::USER_1)?;

        let mut builder = client.bundle();

        builder
            .push(client.initialize_store::<Keypair>(&self.store_key, None, None, None))?
            .push_many(
                [
                    RoleKey::GT_CONTROLLER,
                    RoleKey::MARKET_KEEPER,
                    RoleKey::ORDER_KEEPER,
                    RoleKey::PRICE_KEEPER,
                    RoleKey::FEATURE_KEEPER,
                    RoleKey::CONFIG_KEEPER,
                    RoleKey::MARKET_CONFIG_KEEPER,
                ]
                .iter()
                .map(|role| client.enable_role(store, role)),
                false,
            )?
            .push(client.grant_role(store, &keeper, RoleKey::MARKET_KEEPER))?
            .push(client.grant_role(store, &keeper, RoleKey::ORDER_KEEPER))?
            .push(client.grant_role(store, &keeper, RoleKey::PRICE_KEEPER))?
            .push(client.grant_role(store, &keeper, RoleKey::FEATURE_KEEPER))?
            .push(client.grant_role(store, &keeper, RoleKey::CONFIG_KEEPER))?
            .push(client.grant_role(store, &keeper, RoleKey::GT_CONTROLLER))?
            .push(client.grant_role(store, &user_1, RoleKey::MARKET_CONFIG_KEEPER))?;

        _ = builder.build()?
            .send_all(false)
            .await.
            inspect(|signatures| {
                tracing::info!("initialized store with txns: {signatures:#?}");
            })
            .inspect_err(|(signatures, err)| {
                tracing::error!(%err, "failed to initialize store, successful txns: {signatures:#?}");
            });

        Ok(())
    }

    async fn initialize_token_map(&mut self) -> eyre::Result<()> {
        let client = self.user_client(Self::DEFAULT_KEEPER)?;
        let store = &self.store;

        let mut builder = client.bundle();

        let (rpc, address) = client.initialize_token_map(store, &self.token_map);

        builder
            .push(rpc)?
            .push(client.set_token_map(store, &address))?
            .push_many(
                self.tokens
                    .iter()
                    .map(|(name, token)| (name, token, false))
                    .chain(
                        self.synthetic_tokens
                            .iter()
                            .map(|(name, token)| (name, token, true)),
                    )
                    .map(|(name, token, synthetic)| {
                        let config = UpdateTokenConfigParams::default()
                            .update_price_feed(&token.config.provider, token.config.feed_id, None)?
                            .with_expected_provider(token.config.provider)
                            .with_precision(token.config.precision);
                        let insert = if synthetic {
                            client.insert_synthetic_token_config(
                                store,
                                &address,
                                name,
                                &token.address,
                                token.config.decimals,
                                config,
                                true,
                                true,
                            )
                        } else {
                            client.insert_token_config(
                                store,
                                &address,
                                name,
                                &token.address,
                                config,
                                true,
                                true,
                            )
                        };

                        let set_max_deviation = client.update_feed_config(
                            store,
                            &address,
                            &token.address,
                            token.config.provider,
                            UpdateFeedConfig::builder()
                                .max_deviation_factor(
                                    token.config.max_deviation_factor.map(Into::into),
                                )
                                .build(),
                        )?;

                        let enable_price_adjustment = client.toggle_token_price_adjustment(
                            store,
                            &address,
                            &token.address,
                            true,
                        );

                        Ok(insert
                            .merge(set_max_deviation)
                            .merge(enable_price_adjustment))
                    })
                    .collect::<eyre::Result<Vec<_>>>()?,
                false,
            )?
            .push(client.initialize_oracle(store, &self.oracle, None).await?.0)?
            .push(client.insert_global_amount_by_key(
                store,
                AmountKey::OracleMaxFutureTimestampExcess,
                &1,
            ))?;

        _ = builder.build()?
            .send_all(false)
            .await.
            inspect(|signatures| {
                tracing::info!("initialized token map with txns: {signatures:#?}");
            })
            .inspect_err(|(signatures, err)| {
                tracing::error!(%err, "failed to initialize token map, successful txns: {signatures:#?}");
            });

        tracing::info!(oracle=%self.oracle(), "initialized oracle");
        Ok(())
    }

    async fn initialize_markets<T: AsRef<str>>(
        &mut self,
        triples: impl IntoIterator<Item = [T; 3]>,
    ) -> eyre::Result<()> {
        let market_triples = triples.into_iter().filter_map(|[index, long, short]| {
            let index_token = self
                .synthetic_tokens
                .get(index.as_ref())
                .or(self.tokens.get(index.as_ref()))?;
            let long_token = self.tokens.get(long.as_ref())?;
            let short_token = self.tokens.get(short.as_ref())?;
            let name = [
                index.as_ref().to_string(),
                long.as_ref().to_string(),
                short.as_ref().to_string(),
            ];
            Some((
                name,
                [index_token.address, long_token.address, short_token.address],
            ))
        });

        let client = self.user_client(Self::DEFAULT_KEEPER)?;
        let mut builder = client.bundle();
        let store = &self.store;
        let token_map = self.token_map.pubkey();
        for (name, [index, long, short]) in market_triples {
            let market_name = format!("{}/USD[{}-{}]", name[0], name[1], name[2]);
            let Entry::Vacant(entry) = self.market_tokens.entry(name) else {
                continue;
            };
            let (rpc, market_token) = client
                .create_market(
                    store,
                    &market_name,
                    &index,
                    &long,
                    &short,
                    true,
                    Some(&token_map),
                )
                .await?;
            builder.push(rpc)?;
            entry.insert(market_token);
            let rpc = client.update_market_config_by_key(
                store,
                &market_token,
                MarketConfigKey::MaxPoolValueForDepositForLongToken,
                &(10_000_000 * MARKET_USD_UNIT),
            )?;
            builder.push(rpc)?;
            let rpc = client.update_market_config_by_key(
                store,
                &market_token,
                MarketConfigKey::MaxPoolValueForDepositForShortToken,
                &(10_000_000 * MARKET_USD_UNIT),
            )?;
            builder.push(rpc)?;
            let rpc = client.update_market_config_by_key(
                store,
                &market_token,
                MarketConfigKey::MaxPoolAmountForShortToken,
                &1_000_000_000_000_000_000,
            )?;
            builder.push(rpc)?;
            let rpc = client.update_market_config_by_key(
                store,
                &market_token,
                MarketConfigKey::MaxPoolAmountForLongToken,
                &1_000_000_000_000_000_000,
            )?;
            builder.push(rpc)?;
            let rpc = client.update_market_config_by_key(
                store,
                &market_token,
                MarketConfigKey::MaxPoolAmountForShortToken,
                &1_000_000_000_000_000_000,
            )?;
            builder.push(rpc)?;
            let rpc = client.toggle_gt_minting(store, &market_token, true);
            builder.push(rpc)?;
        }
        _ = builder
            .build()?
            .send_all(false)
            .await
            .inspect(|signatures| {
                tracing::info!("created markets with txns: {signatures:#?}");
            })
            .inspect_err(|(signatures, err)| {
                tracing::error!(%err, "failed to create markets, successful txns: {signatures:#?}");
            });
        Ok(())
    }

    async fn initialize_alts(&mut self) -> eyre::Result<()> {
        debug_assert!(self.common_alt.addresses.is_empty());
        debug_assert!(self.market_alt.addresses.is_empty());

        // Init common ALT.
        let event_authority = self.client.store_event_authority();
        let callback_authority = self.client.find_callback_authority_address();
        let mut addresses = vec![
            self.store,
            self.client.find_store_wallet_address(&self.store),
            self.token_map(),
            self.oracle(),
            event_authority,
            anchor_spl::token::ID,
            anchor_spl::token_2022::ID,
            anchor_spl::associated_token::ID,
            system_program::ID,
            callback_authority,
        ];

        for token in self.tokens.values() {
            addresses.push(token.address);
            addresses.push(
                self.client
                    .find_market_vault_address(&self.store, &token.address),
            );
        }

        let signatures = self
            .client
            .extend_alt(&self.common_alt.key, addresses.clone(), None)?
            .build()?
            .send_all(false)
            .await
            .map_err(|(_, err)| err)?;

        tracing::info!(len=%addresses.len(), ?signatures, "common ALT extended");
        self.common_alt.addresses = addresses;

        // Init market ALT.
        let mut addresses = vec![];
        for market_token in self.market_tokens.values() {
            let market = self.client.find_market_address(&self.store, market_token);
            addresses.push(market);
            addresses.push(*market_token);
            addresses.push(
                self.client
                    .find_market_vault_address(&self.store, market_token),
            );
        }

        let signatures = self
            .client
            .extend_alt(&self.market_alt.key, addresses.clone(), None)?
            .build()?
            .send_all(false)
            .await
            .map_err(|(_, err)| err)?;

        tracing::info!(len=%addresses.len(), ?signatures, "market ALT extended");
        self.market_alt.addresses = addresses;

        Ok(())
    }

    async fn initialize_glv(&mut self, long_token: &str, short_token: &str) -> eyre::Result<()> {
        let keeper = self.user_client(Self::DEFAULT_KEEPER)?;

        let market_tokens = self
            .market_tokens
            .iter()
            .filter_map(|([_, long, short], address)| {
                if long == long_token && short == short_token {
                    Some(*address)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();

        let (rpc, glv_token) =
            keeper.initialize_glv(&self.store, 0, market_tokens.iter().copied())?;

        let signature = rpc.send_without_preflight().await?;
        tracing::info!(%signature, %glv_token, "initialized a new GLV token");

        self.glv_token = glv_token;

        let mut txn = keeper.bundle();

        for market_token in market_tokens {
            txn.push(keeper.toggle_glv_market_flag(
                &self.store,
                &glv_token,
                &market_token,
                GlvMarketFlag::IsDepositAllowed,
                true,
            ))?;
        }

        match txn.build()?.send_all(true).await {
            Ok(signatures) => {
                tracing::info!(%glv_token, "GLV deposit enabled, signatures: {signatures:#?}");
            }
            Err((signatures, err)) => {
                tracing::error!(%err, %glv_token, "enabling GLV deposit failed, signatures: {signatures:#?}");
            }
        }

        Ok(())
    }

    async fn initialize_gt(&mut self, decimals: u8) -> eyre::Result<()> {
        let client = self.user_client(Self::DEFAULT_KEEPER)?;
        let store = &self.store;

        let mut tx = client.bundle();

        let gt_unit = 10u64.pow(decimals as u32);

        tx.push(client.initialize_gt(
            store,
            decimals,
            MARKET_USD_UNIT / 100 / 10u128.pow(decimals as u32),
            101 * MARKET_USD_UNIT / 100,
            10 * gt_unit,
            vec![
                10 * gt_unit,
                30 * gt_unit,
                300 * gt_unit,
                1_000 * gt_unit,
                3_000 * gt_unit,
                10_000 * gt_unit,
                30_000 * gt_unit,
                100_000 * gt_unit,
                300_000 * gt_unit,
            ],
        ))?
        .push(client.insert_global_factor_by_key(
            store,
            FactorKey::OrderFeeDiscountForReferredUser,
            &(10 * MARKET_USD_UNIT / 100),
        ))?
        .push(
            client.gt_set_order_fee_discount_factors(
                store,
                [0, 25, 50, 75, 100, 125, 150, 175, 200, 225]
                    .iter()
                    .map(|base| *base * MARKET_USD_UNIT / 1_000)
                    .collect(),
            ),
        )?
        .push(
            client.gt_set_referral_reward_factors(
                store,
                [5, 10, 11, 12, 13, 15, 18, 23, 31, 44]
                    .iter()
                    .map(|base| *base * MARKET_USD_UNIT / 100)
                    .collect(),
            ),
        )?;

        tx.build()?
            .send_all(false)
            .instrument(tracing::info_span!("initalize GT"))
            .await
            .inspect(|signatures| {
                tracing::info!("initialized GT with txns: {signatures:#?}");
            })
            .inspect_err(|(signatures, err)| {
                tracing::error!(%err, "failed to initialize GT, successful txns: {signatures:#?}");
            })
            .ok();

        Ok(())
    }

    async fn initialize_treasury(&self) -> eyre::Result<()> {
        const TREASURY_ROLES: [&str; 3] = ["TREASURY_OWNER", "TREASURY_ADMIN", "TREASURY_KEEPER"];

        let client = &self.client;
        let store = &self.store;
        let admin = client.payer();
        let config = client.find_treasury_config_address(store);
        let receiver = client.find_treasury_receiver_address(&config);
        let vault_config =
            client.find_treasury_vault_config_address(&config, Self::TREASURY_VAULT_CONFIG_INDEX);

        let mut builder = client.bundle();
        builder
            .push_many(
                TREASURY_ROLES
                    .iter()
                    .chain([&RoleKey::ORACLE_CONTROLLER])
                    .map(|role| client.enable_role(store, role)),
                false,
            )?
            .push_many(
                TREASURY_ROLES
                    .iter()
                    .map(|role| client.grant_role(store, &admin, role)),
                false,
            )?
            .push(client.grant_role(store, &config, RoleKey::GT_CONTROLLER))?
            .push(client.grant_role(store, &config, RoleKey::ORACLE_CONTROLLER))?
            // Initializing the config takes the store receiver role.
            // Hand it back to the admin, which other tests use to claim fees.
            .push(StoreOps::transfer_receiver(client, store, &receiver))?
            .push(client.initialize_config(store).clear_output())?
            .push(TreasuryOps::transfer_receiver(client, store, &admin))?
            .push(
                client
                    .store_transaction()
                    .anchor_accounts(store_accounts::AcceptReceiver {
                        next_receiver: admin,
                        store: *store,
                    })
                    .anchor_args(store_args::AcceptReceiver {}),
            )?
            .push(
                client
                    .initialize_treasury_vault_config(store, Self::TREASURY_VAULT_CONFIG_INDEX)
                    .clear_output(),
            )?
            .push(client.set_treasury_vault_config(store, &vault_config))?
            .push(client.set_gt_factor(store, MARKET_USD_UNIT)?)?
            .push(client.set_buyback_factor(store, MARKET_USD_UNIT)?)?
            .push(
                client
                    .initialize_oracle(store, &self.treasury_oracle, Some(&config))
                    .await?
                    .0,
            )?;
        for name in Self::TREASURY_TOKENS {
            let token = self.token(name).ok_or_eyre("treasury token must exist")?;
            builder
                .push(
                    client
                        .insert_token_to_treasury(store, Some(&vault_config), &token.address)
                        .await?,
                )?
                .push(
                    client
                        .toggle_token_flag(
                            store,
                            Some(&vault_config),
                            &token.address,
                            TokenFlag::AllowDeposit,
                            true,
                        )
                        .await?,
                )?;
        }

        builder
            .build()?
            .send_all(false)
            .instrument(tracing::info_span!("initialize treasury"))
            .await
            .map_err(|(signatures, err)| {
                eyre!("failed to initialize treasury: {err}, successful txns: {signatures:#?}")
            })?;

        Ok(())
    }

    async fn initialize_claim_fees_sleep(&mut self) -> eyre::Result<()> {
        let wait = match std::env::var(ENV_GMSOL_CLAIM_FEES_WAIT) {
            Ok(wait) => Duration::from_secs(wait.parse()?),
            _ => Duration::from_secs(60),
        };
        self.claim_fees_enabled_at = Instant::now() + wait;

        Ok(())
    }

    async fn initialize_callback(&mut self) -> eyre::Result<()> {
        use gmsol_callback::{accounts, instruction, states::CONFIG_SEED, ID};
        self.callback_program = ID;
        self.callback_shared_data = Pubkey::find_program_address(&[CONFIG_SEED], &ID).0;

        let client = self.user_client(Self::DEFAULT_KEEPER)?;
        let init = client
            .store_transaction()
            .anchor_args(gmsol_store::instruction::InitializeCallbackAuthority {})
            .anchor_accounts(gmsol_store::accounts::InitializeCallbackAuthority {
                payer: client.payer(),
                callback_authority: client.find_callback_authority_address(),
                system_program: system_program::ID,
            });
        let mut tx = client.bundle();
        tx.push(init)?.push(
            client
                .store_transaction()
                .program(ID)
                .anchor_args(instruction::InitializeConfig {})
                .anchor_accounts(accounts::InitializeConfig {
                    payer: client.payer(),
                    config: self.callback_shared_data,
                    system_program: system_program::ID,
                }),
        )?;
        tx.build()?.send_all(false)
            .instrument(tracing::info_span!("initalize callback"))
            .await
            .inspect(|signatures| {
                tracing::info!("initialized callback with txns: {signatures:#?}");
            })
            .inspect_err(|(signatures, err)| {
                tracing::error!(%err, "failed to initialize callback, successful txns: {signatures:#?}");
            })
            .ok();
        Ok(())
    }

    async fn initialize_virtual_inventories<T: AsRef<str>>(
        &self,
        for_swaps: impl IntoIterator<Item = (u32, Vec<[T; 3]>)>,
        for_positions: impl IntoIterator<Item = (T, Vec<[T; 2]>)>,
    ) -> eyre::Result<()> {
        let client = self.user_client(Self::DEFAULT_KEEPER)?;
        let store = &self.store;
        let mut bundle = client.bundle();
        for (index, selectors) in for_swaps {
            let mut selectors = selectors.into_iter().peekable();
            let Some([_, long, short]) = selectors.peek() else {
                continue;
            };
            let long_amount_decimals = self
                .token(long.as_ref())
                .ok_or_else(|| eyre::eyre!("long token not found"))?
                .config
                .decimals;
            let short_amount_decimals = self
                .token(short.as_ref())
                .ok_or_else(|| eyre::eyre!("short token not found"))?
                .config
                .decimals;
            let (txn, virtual_inventory) = client
                .create_virtual_inventory_for_swaps(
                    store,
                    index,
                    long_amount_decimals,
                    short_amount_decimals,
                )?
                .swap_output(());
            bundle.push(txn)?;
            for [index, long, short] in selectors {
                let market_token = self
                    .market_token(index.as_ref(), long.as_ref(), short.as_ref())
                    .ok_or_else(|| eyre::eyre!("market token not found"))?;
                let market = client.find_market_address(store, market_token);
                bundle.push(
                    client
                        .join_virtual_inventory_for_swaps(store, &market, &virtual_inventory, None)
                        .await?,
                )?;
            }
        }
        for (index_token, selectors) in for_positions {
            let index_token_pubkey = if index_token.as_ref() == "SOL" {
                Pubkey::default()
            } else {
                self.token(index_token.as_ref())
                    .ok_or_eyre("index token not found")?
                    .address
            };
            let (txn, virtual_inventory) = client
                .create_virtual_inventory_for_positions(store, &index_token_pubkey)?
                .swap_output(());
            bundle.push(txn)?;
            for [long, short] in selectors {
                let market_token = self
                    .market_token(index_token.as_ref(), long.as_ref(), short.as_ref())
                    .ok_or_else(|| eyre::eyre!("market token not found"))?;
                let market = client.find_market_address(store, market_token);

                bundle.push(client.join_virtual_inventory_for_positions(
                    store,
                    &market,
                    &virtual_inventory,
                )?)?;
            }
        }
        bundle.build()?.send_all(false)
            .instrument(tracing::info_span!("initalize virtual inventories"))
            .await
            .inspect(|signatures| {
                tracing::info!("initialized virtual inventories with txns: {signatures:#?}");
            })
            .inspect_err(|(signatures, err)| {
                tracing::error!(%err, "failed to initialize virtual inventories, successful txns: {signatures:#?}");
            })
            .ok();
        Ok(())
    }

    async fn fund_users(&self) -> eyre::Result<()> {
        const LAMPORTS: u64 = 2_000_000_000;

        let client = self.client.store_program().rpc();
        let payer = self.client.payer();
        let lamports = client.get_balance(&payer).await?;
        tracing::info!(%payer, "before funding users: {lamports}");

        let mut builder = BundleBuilder::from_rpc_client(client);
        builder.push_many(
            self.users
                .pubkeys()
                .into_iter()
                .inspect(|user| tracing::info!(%user, "funding user with lamports {LAMPORTS}"))
                .map(|user| {
                    self.client
                        .transfer(&user, LAMPORTS)
                        .expect("amount must not be zero")
                }),
            false,
        )?;

        match builder.build()?.send_all(false).await {
            Ok(signatures) => {
                tracing::info!("funded users with {signatures:#?}");
            }
            Err((signatures, err)) => {
                tracing::error!(%err, "failed to fund users, successful txns: {signatures:#?}");
            }
        }

        Ok(())
    }
    async fn close_native_token_accounts(&self) -> eyre::Result<()> {
        use anchor_spl::{
            associated_token::spl_associated_token_account::get_associated_token_address,
            token::{
                spl_token::{instruction, native_mint},
                TokenAccount, ID,
            },
        };

        let payer = self.client.payer();
        let mut builder = self.client.bundle();

        let users = self.users.keypairs().await.into_iter().collect::<Vec<_>>();
        for user in &users {
            let pubkey = user.pubkey();
            let address = get_associated_token_address(&pubkey, &native_mint::ID);
            let Some(_account) = self
                .client
                .account_with_config::<TokenAccount>(&address, Default::default())
                .await?
                .into_value()
            else {
                continue;
            };
            builder
                .try_push(
                    self.client
                        .store_transaction()
                        .signer(user)
                        .pre_instruction(
                            instruction::close_account(&ID, &address, &payer, &pubkey, &[&pubkey])?,
                            true,
                        ),
                )
                .map_err(|(_, err)| err)?;
        }

        match builder.build()?.send_all(false).await {
            Ok(signatures) => {
                tracing::info!("closed native token accounts with {signatures:#?}");
            }
            Err((signatures, err)) => {
                tracing::error!(%err, "failed to close native token accounts, successful txns: {signatures:#?}");
            }
        }
        Ok(())
    }

    async fn refund_payer(&self) -> eyre::Result<()> {
        let client = self.client.store_program().rpc();
        let payer = self.client.payer();

        let mut builder = self.client.bundle();

        let users = self.users.keypairs().await.into_iter().collect::<Vec<_>>();
        for user in &users {
            let pubkey = user.pubkey();
            let lamports = client.get_balance(&user.pubkey()).await?;
            if lamports == 0 {
                continue;
            }
            tracing::info!(user = %pubkey, %lamports, "refund from user");
            let ix = system_instruction::transfer(&user.pubkey(), &payer, lamports);
            builder
                .try_push(
                    self.client
                        .store_transaction()
                        .signer(user)
                        .pre_instruction(ix, true),
                )
                .map_err(|(_, err)| err)?;
        }

        match builder.build()?.send_all(false).await {
            Ok(signatures) => {
                tracing::info!("refunded the payer with {signatures:#?}");
            }
            Err((signatures, err)) => {
                tracing::error!(%err, "failed to refund the payer, successful txns: {signatures:#?}");
            }
        }

        self.users.funded.store(false, Ordering::SeqCst);

        let lamports = client.get_balance(&payer).await?;
        tracing::info!(%payer, "after refunding the payer: {lamports}");
        Ok(())
    }

    /// Exclusive access to the store's builder fee globals: the
    /// [`FactorKey::MaxBuilderFeeFactor`] cap and the `BuilderFee` feature flag.
    ///
    /// Needed by any test that moves either, and equally by one that asserts
    /// what happens at a particular value: "a nonzero factor is rejected while
    /// the cap is zero" only holds while nobody else has it raised. Hold the
    /// guard for as long as the assumption has to stay true.
    ///
    /// One lock covers both because a test that moves either one wants every
    /// other checkpoint held off regardless of which global it was: a call
    /// caught inside a raised-cap window and a call caught inside a
    /// feature-disabled window both come back with an error the waiting test was
    /// not asserting.
    ///
    /// [`with_builder_fee_cap`](Self::with_builder_fee_cap) and
    /// [`with_builder_fee_disabled`](Self::with_builder_fee_disabled) are the
    /// shorthands for the common cases and take this lock themselves, so do not
    /// call both.
    pub(crate) async fn lock_builder_fee_globals() -> tokio::sync::MutexGuard<'static, ()> {
        BUILDER_FEE_GLOBALS_LOCK.lock().await
    }

    /// Read the validator Clock's Unix timestamp at processed commitment.
    pub(crate) async fn clock_timestamp(
        client: &Client<SignerRef>,
    ) -> gmsol_solana_utils::Result<i64> {
        let account = client
            .rpc()
            .get_account_with_commitment(
                &solana_sdk::sysvar::clock::id(),
                CommitmentConfig::processed(),
            )
            .await
            .map_err(gmsol_solana_utils::Error::custom)?
            .value
            .ok_or_else(|| gmsol_solana_utils::Error::custom("validator clock account missing"))?;
        let clock: solana_sdk::clock::Clock = solana_sdk::account::from_account(&account)
            .ok_or_else(|| gmsol_solana_utils::Error::custom("invalid validator clock"))?;
        Ok(clock.unix_timestamp)
    }

    /// Read the log messages of the last confirmed transaction of `address`.
    pub(crate) async fn last_transaction_logs(
        &self,
        address: &Pubkey,
    ) -> eyre::Result<Vec<String>> {
        let rpc = self.client.rpc();
        let signature = rpc
            .get_signatures_for_address_with_config(
                address,
                GetConfirmedSignaturesForAddress2Config {
                    limit: Some(1),
                    commitment: Some(CommitmentConfig::confirmed()),
                    ..Default::default()
                },
            )
            .await?
            .first()
            .ok_or_eyre("no transaction found")?
            .signature
            .parse()?;
        let transaction = rpc
            .get_transaction_with_config(
                &signature,
                RpcTransactionConfig {
                    encoding: None,
                    commitment: Some(CommitmentConfig::confirmed()),
                    max_supported_transaction_version: Some(0),
                },
            )
            .await?;
        Option::from(
            transaction
                .transaction
                .meta
                .ok_or_eyre("the transaction must have a status")?
                .log_messages,
        )
        .ok_or_eyre("the transaction must have log messages")
    }

    /// Create the EVM proxy of `evm_address`, or validate an existing one,
    /// with `payer` paying rent.
    pub(crate) async fn create_evm_proxy(
        payer: &Client<SignerRef>,
        evm_address: [u8; gmsol_evm_proxy::EVM_ADDRESS_LEN],
    ) -> eyre::Result<Pubkey> {
        let program = payer.evm_proxy_program_for_builders();
        let proxy = gmsol_sdk::pda::find_proxy_address(&evm_address, &program.id).0;
        payer
            .store_transaction()
            .pre_instruction(create_proxy_instruction(payer, proxy, evm_address), true)
            .send()
            .await?;
        Ok(proxy)
    }

    /// Run `fut` with the store's [`FactorKey::MaxBuilderFeeFactor`] raised to
    /// `cap`, then put it back to `0`.
    ///
    /// The cap is a single global on the store, and the store is one fixture
    /// shared by every test in this binary running concurrently, so raising it
    /// is not a private setup step: whoever restores it first does so under the
    /// feet of everyone else, and a checkpoint caught mid-window fails with
    /// `BuilderFeeFactorExceedsMaxFactor`. Holding one lock across the whole
    /// raised window is what keeps those tests apart, so a test that needs a
    /// nonzero cap either comes through here or holds
    /// [`lock_builder_fee_globals`](Self::lock_builder_fee_globals) itself for
    /// as long as its own assumption about the cap has to hold. Moving the
    /// factor without either is what breaks the other tests.
    ///
    /// The restore is reached however the body ends, including a failed
    /// assertion, which is why the panic is caught rather than just awaited: a
    /// cap left raised leaks into unrelated tests.
    pub(crate) async fn with_builder_fee_cap<Fut, T>(&self, cap: u128, fut: Fut) -> eyre::Result<T>
    where
        Fut: Future<Output = eyre::Result<T>>,
    {
        let _lock = Self::lock_builder_fee_globals().await;
        let keeper = self.user_client(Self::DEFAULT_KEEPER)?;

        let signature = keeper
            .insert_global_factor_by_key(&self.store, FactorKey::MaxBuilderFeeFactor, &cap)
            .send_without_preflight()
            .await?;
        tracing::info!(%signature, %cap, "raised the builder fee cap");

        let result = AssertUnwindSafe(fut).catch_unwind().await;

        let restored = keeper
            .insert_global_factor_by_key(&self.store, FactorKey::MaxBuilderFeeFactor, &0)
            .send_without_preflight()
            .await;

        // The body's failure is the interesting one, so report it before the
        // restore's.
        let value = match result {
            Ok(result) => result?,
            Err(panic) => resume_unwind(panic),
        };

        let signature = restored?;
        tracing::info!(%signature, "lowered the builder fee cap again");

        Ok(value)
    }

    /// Run `fut` with the EVM proxy Config at its baseline, then put the
    /// baseline back.
    ///
    /// The Config is a singleton shared by every test in this binary, so a test
    /// that changes it, or asserts anything about its state, holds one lock for
    /// the whole window. The baseline is what the fixture creates: the
    /// deployment client is admin with no pending nomination, intents are paused,
    /// no chain is allowed and no GT Verifier, SR Verifier or Vault is recorded.
    /// `admins` are the signers needed to hand administration back after a
    /// handover.
    ///
    /// The restore is reached however the body ends, including a failed
    /// assertion, which is why the panic is caught rather than just awaited: a
    /// Config left changed fails the baseline check of every later test.
    pub(crate) async fn with_evm_proxy_config<Fut, T>(
        &self,
        admins: &[&Client<SignerRef>],
        fut: Fut,
    ) -> eyre::Result<T>
    where
        Fut: Future<Output = eyre::Result<T>>,
    {
        let _lock = EVM_PROXY_CONFIG_LOCK.lock().await;
        self.assert_evm_proxy_config_baseline().await?;

        let result = AssertUnwindSafe(fut).catch_unwind().await;

        let restored = self
            .restore_evm_proxy_config(admins)
            .await
            .inspect_err(|error| tracing::error!(%error, "failed to restore the EVM proxy Config"));

        // The body's failure is the interesting one, so report it before the
        // restore's.
        let value = match result {
            Ok(result) => result?,
            Err(panic) => resume_unwind(panic),
        };

        restored?;

        Ok(value)
    }

    async fn assert_evm_proxy_config_baseline(&self) -> eyre::Result<()> {
        let client = &self.client;
        let program_id = *client.evm_proxy_program_for_builders().id;
        let bump = gmsol_sdk::pda::find_proxy_config_address(&program_id).1;
        let state = client.proxy_config_account().await?;
        assert_eq!(state.bump, bump);
        assert_eq!(state.store, self.store);
        assert_eq!(
            state.genesis_hash,
            client.rpc().get_genesis_hash().await?.to_bytes()
        );
        assert_eq!(state.admin, client.payer());
        assert_eq!(state.next_admin(), None);
        assert!(state.is_paused());
        assert!(state.allowed_chains.is_empty());
        assert_eq!(state.gt_verifier(), None);
        assert_eq!(state.sr_verifier(), None);
        assert_eq!(state.vault(), None);
        Ok(())
    }

    async fn restore_evm_proxy_config(&self, admins: &[&Client<SignerRef>]) -> eyre::Result<()> {
        let client = &self.client;
        let state = client.proxy_config_account().await?;
        if state.admin != client.payer() {
            let admin = admins
                .iter()
                .find(|admin| admin.payer() == state.admin)
                .ok_or_eyre("restore lacks the current EVM proxy admin signer")?;
            if state.next_admin() != Some(&client.payer()) {
                admin.transfer_proxy_admin(client.payer()).send().await?;
            }
            client.accept_proxy_admin().send().await?;
        } else if state.next_admin().is_some() {
            client.transfer_proxy_admin(client.payer()).send().await?;
        }
        if !state.is_paused() {
            client.set_proxy_paused(true).send().await?;
        }
        for (chain_id, _) in state.allowed_chains.entries() {
            client
                .set_proxy_chain_allowed(*chain_id, false)
                .send()
                .await?;
        }
        for (kind, address) in [
            (ConfigAddressKind::GtVerifier, state.gt_verifier()),
            (ConfigAddressKind::SrVerifier, state.sr_verifier()),
            (ConfigAddressKind::Vault, state.vault()),
        ] {
            if address.is_some() {
                client.clear_proxy_config_address(kind).send().await?;
            }
        }
        self.assert_evm_proxy_config_baseline().await
    }

    /// Run `fut` with the store's `BuilderFee` feature disabled, then enable it
    /// again.
    ///
    /// Takes the same lock as [`with_builder_fee_cap`](Self::with_builder_fee_cap),
    /// which holds off nonzero checkpoints that would otherwise come back with
    /// `FeatureDisabled` instead of the error they were asserting. Zero-factor
    /// checkpoints do not depend on this flag. Keep the body short for the same
    /// reason the raised-cap windows are short.
    ///
    /// The restore is reached however the body ends, including a failed
    /// assertion, which is why the panic is caught rather than just awaited: the
    /// feature left disabled would fail later nonzero checkpoints in the binary.
    pub(crate) async fn with_builder_fee_disabled<Fut, T>(&self, fut: Fut) -> eyre::Result<T>
    where
        Fut: Future<Output = eyre::Result<T>>,
    {
        let _lock = Self::lock_builder_fee_globals().await;
        let keeper = self.user_client(Self::DEFAULT_KEEPER)?;

        let signature = keeper
            .toggle_feature(
                &self.store,
                DomainDisabledFlag::BuilderFee,
                ActionDisabledFlag::Default,
                false,
            )
            .send_without_preflight()
            .await?;
        tracing::info!(%signature, "disabled the builder fee feature");

        let result = AssertUnwindSafe(fut).catch_unwind().await;

        let restored = keeper
            .toggle_feature(
                &self.store,
                DomainDisabledFlag::BuilderFee,
                ActionDisabledFlag::Default,
                true,
            )
            .send_without_preflight()
            .await;

        // The body's failure is the interesting one, so report it before the
        // restore's.
        let value = match result {
            Ok(result) => result?,
            Err(panic) => resume_unwind(panic),
        };

        let signature = restored?;
        tracing::info!(%signature, "enabled the builder fee feature again");

        Ok(value)
    }

    pub(crate) async fn use_accounts(&self) -> eyre::Result<Guard> {
        let guard = self.users.use_accounts();

        if self
            .users
            .funded
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            self.fund_users().await?;
        }

        Ok(guard)
    }

    pub(crate) async fn refund_payer_when_not_in_use(&self, wait: Duration) -> eyre::Result<()> {
        tokio::time::sleep(wait).await;
        self.users.wait_until_not_in_use().await;
        tracing::info!("[Cleanup...]");
        _ = self
            .close_native_token_accounts()
            .await
            .inspect_err(|err| tracing::error!(%err, "close native token accounts error"));
        self.refund_payer().await?;
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) fn token_map(&self) -> Pubkey {
        self.token_map.pubkey()
    }

    pub(crate) fn token(&self, token: &str) -> Option<&Token> {
        self.tokens.get(token)
    }

    /// `None` means the locked user.
    pub(crate) fn user(&self, name: &str) -> eyre::Result<Pubkey> {
        let user = self.users.user(name).ok_or_eyre("no such suer")?;
        Ok(user)
    }

    /// Get a mutex-protected signer to prevent concurrent transactions.
    pub(crate) async fn locked_user_client(&self) -> eyre::Result<Client<Arc<LockedSigner>>> {
        let signer = self.users.locked_user_signer().await;
        Ok(self.client.try_clone_with_payer(signer)?)
    }

    fn user_keypair(&self, name: &str) -> Option<&SignerRef> {
        self.users.users.get(name)
    }

    pub(crate) fn user_client(&self, name: &str) -> eyre::Result<Client<SignerRef>> {
        let Some(signer) = self.user_keypair(name) else {
            eyre::bail!("no such user");
        };
        Ok(self.client.try_clone_with_payer(signer.clone())?)
    }

    pub(crate) fn extra_user_client(&self, idx: usize) -> eyre::Result<Client<SignerRef>> {
        if idx < self.extra_user_count {
            let name = self.extra_user_name(idx);
            self.user_client(&name)
        } else {
            Err(eyre::eyre!(
                "index out of range, idx={idx}, extra_user_count={}",
                self.extra_user_count
            ))
        }
    }

    /// Returns a client with a fresh payer funded by the admin, so that no other
    /// test touches its balances.
    pub(crate) async fn funded_client(&self) -> eyre::Result<Client<SignerRef>> {
        let client = self
            .client
            .try_clone_with_payer(shared_signer(Keypair::new()))?;
        self.client
            .transfer(&client.payer(), Self::FUNDED_CLIENT_LAMPORTS)?
            .send()
            .await?;
        Ok(client)
    }

    pub(crate) async fn get_ata_amount(
        &self,
        token: &Pubkey,
        user: &Pubkey,
    ) -> eyre::Result<Option<u64>> {
        use anchor_spl::associated_token::spl_associated_token_account::get_associated_token_address;

        self.get_token_account_amount(&get_associated_token_address(user, token))
            .await
    }

    /// Read the balance of a token account by address, `None` if the account does not exist.
    ///
    /// Unlike [`get_ata_amount`](Self::get_ata_amount) this makes no assumption about how the
    /// account is derived, which is what an order's escrow needs.
    pub(crate) async fn get_token_account_amount(
        &self,
        account: &Pubkey,
    ) -> eyre::Result<Option<u64>> {
        use anchor_spl::token::TokenAccount;

        let account = self
            .client
            .account_with_config::<TokenAccount>(account, Default::default())
            .await?
            .into_value();
        Ok(account.map(|a| a.amount))
    }

    pub(crate) async fn get_user_ata_amount(
        &self,
        token: &Pubkey,
        user: Option<&str>,
    ) -> eyre::Result<Option<u64>> {
        let user = match user {
            Some(name) => self.user(name)?,
            None => self.users.locked_user_pubkey,
        };
        self.get_ata_amount(token, &user).await
    }

    pub(crate) async fn mint_or_transfer_to(
        &self,
        token_name: &str,
        user: &Pubkey,
        amount: u64,
    ) -> eyre::Result<Signature> {
        use anchor_spl::{
            associated_token::{
                spl_associated_token_account,
                spl_associated_token_account::get_associated_token_address,
            },
            token::{
                spl_token::{instruction, native_mint},
                ID,
            },
        };

        let token = self.token(token_name).ok_or_eyre("no such token")?;
        let account = get_associated_token_address(user, &token.address);
        let payer = self.client.payer();

        let prepare =
            spl_associated_token_account::instruction::create_associated_token_account_idempotent(
                &payer,
                user,
                &token.address,
                &ID,
            );

        let signature = if token.address == native_mint::ID {
            self.client
                .store_transaction()
                .pre_instruction(prepare, true)
                .pre_instruction(system_instruction::transfer(&payer, &account, amount), true)
                .pre_instruction(instruction::sync_native(&ID, &account)?, true)
                .send()
                .await?
        } else {
            self.client
                .store_transaction()
                .pre_instruction(prepare, true)
                .pre_instruction(
                    instruction::mint_to_checked(
                        &ID,
                        &token.address,
                        &account,
                        &payer,
                        &[],
                        amount,
                        token.config.decimals,
                    )?,
                    true,
                )
                .send()
                .await?
        };

        tracing::info!(%signature, token=%token_name, "minted or tranferred {amount} to {user}");

        Ok(signature)
    }

    pub(crate) async fn mint_or_transfer_to_user(
        &self,
        token_name: &str,
        user: &str,
        amount: u64,
    ) -> eyre::Result<()> {
        let user = self.user(user)?;

        self.mint_or_transfer_to(token_name, &user, amount).await?;

        Ok(())
    }

    /// Create a fresh mint, along with the associated token account of `owner`
    /// for it.
    ///
    /// The mint is registered nowhere and named by nothing, so no other test
    /// can touch it. That is what a case asserting on the absence of a token
    /// account needs, since the suite runs concurrently against one deployment.
    pub(crate) async fn create_unregistered_mint(
        &self,
        owner: &Pubkey,
    ) -> eyre::Result<(Pubkey, Pubkey)> {
        self.create_unregistered_mint_with_program(owner, &anchor_spl::token::ID)
            .await
    }

    /// [`create_unregistered_mint`](Self::create_unregistered_mint) owned by
    /// `token_program`, SPL Token or Token-2022.
    pub(crate) async fn create_unregistered_mint_with_program(
        &self,
        owner: &Pubkey,
        token_program: &Pubkey,
    ) -> eyre::Result<(Pubkey, Pubkey)> {
        use anchor_spl::{
            associated_token::{
                spl_associated_token_account,
                spl_associated_token_account::get_associated_token_address_with_program_id,
            },
            token::Mint,
            token_2022::spl_token_2022::instruction,
        };

        let mint = Keypair::generate(&mut rand::thread_rng());
        let mint_address = mint.pubkey();
        let payer = self.client.payer();
        let rent = self
            .client
            .store_program()
            .rpc()
            .get_minimum_balance_for_rent_exemption(Mint::LEN)
            .await?;

        let signature = self
            .client
            .store_transaction()
            .signer(&mint)
            .pre_instruction(
                system_instruction::create_account(
                    &payer,
                    &mint_address,
                    rent,
                    Mint::LEN as u64,
                    token_program,
                ),
                true,
            )
            .pre_instruction(
                instruction::initialize_mint2(
                    token_program,
                    &mint_address,
                    &payer,
                    None,
                    Self::UNREGISTERED_MINT_DECIMALS,
                )?,
                true,
            )
            .pre_instruction(
                spl_associated_token_account::instruction::create_associated_token_account_idempotent(
                    &payer,
                    owner,
                    &mint_address,
                    token_program,
                ),
                true,
            )
            .send()
            .await?;

        tracing::info!(%signature, mint=%mint_address, "created an unregistered mint");

        Ok((
            mint_address,
            get_associated_token_address_with_program_id(owner, &mint_address, token_program),
        ))
    }

    /// Create the SPL Token associated token account of `owner` for `mint`,
    /// or keep an existing one.
    pub(crate) async fn create_ata(&self, owner: &Pubkey, mint: &Pubkey) -> eyre::Result<Pubkey> {
        use anchor_spl::{
            associated_token::spl_associated_token_account::{
                get_associated_token_address,
                instruction::create_associated_token_account_idempotent,
            },
            token::ID,
        };

        let signature = self
            .client
            .store_transaction()
            .pre_instruction(
                create_associated_token_account_idempotent(&self.client.payer(), owner, mint, &ID),
                true,
            )
            .send()
            .await?;

        tracing::info!(%signature, %mint, "created the token account of {owner}");

        Ok(get_associated_token_address(owner, mint))
    }

    /// Mint `amount` of an SPL Token unregistered mint to `account`.
    pub(crate) async fn mint_unregistered(
        &self,
        mint: &Pubkey,
        account: &Pubkey,
        amount: u64,
    ) -> eyre::Result<()> {
        use anchor_spl::token::{spl_token::instruction, ID};

        let signature = self
            .client
            .store_transaction()
            .pre_instruction(
                instruction::mint_to_checked(
                    &ID,
                    mint,
                    account,
                    &self.client.payer(),
                    &[],
                    amount,
                    Self::UNREGISTERED_MINT_DECIMALS,
                )?,
                true,
            )
            .send()
            .await?;

        tracing::info!(%signature, %mint, "minted {amount} to {account}");

        Ok(())
    }

    pub(crate) fn market_token(&self, index: &str, long: &str, short: &str) -> Option<&Pubkey> {
        self.market_tokens
            .get(&[index.to_string(), long.to_string(), short.to_string()])
    }

    pub(crate) async fn execute_with_pyth<'a, T>(
        &'a self,
        execute: &mut T,
        compute_unit_price_micro_lamports: Option<u64>,
        skip_preflight: bool,
        enable_tracing: bool,
    ) -> gmsol_sdk::Result<()>
    where
        T: PullOraclePriceConsumer + MakeBundleBuilder<'a, SignerRef>,
    {
        sleep(PYTH_EXECUTE_CLOCK_ADVANCE_DELAY).await;
        self.execute_with_latest_pyth(
            execute,
            None,
            None,
            compute_unit_price_micro_lamports,
            skip_preflight,
            enable_tracing,
        )
        .await
    }

    /// Execute with the latest Pyth prices, fetched now.
    ///
    /// With `after`, the prices must be published at or after it. With
    /// `land_at`, the transactions are sent once the validator clock reaches it.
    pub(crate) async fn execute_with_latest_pyth<'a, T>(
        &'a self,
        execute: &mut T,
        after: Option<time::OffsetDateTime>,
        land_at: Option<i64>,
        compute_unit_price_micro_lamports: Option<u64>,
        skip_preflight: bool,
        enable_tracing: bool,
    ) -> gmsol_sdk::Result<()>
    where
        T: PullOraclePriceConsumer + MakeBundleBuilder<'a, SignerRef>,
    {
        let mut with_oracle = {
            let mut attempt = 0;
            loop {
                let oracle =
                    PythPullOracleWithHermes::from_parts(&self.client, &self.hermes, &self.pyth);
                // `execute` is `&mut T` and `WithPullOracle::new` takes the
                // consumer by value, so reborrow with `&mut *execute` to keep
                // `execute` usable across retry iterations.
                match WithPullOracle::new(oracle, &mut *execute, after).await {
                    Ok(with_oracle) => break with_oracle,
                    Err(err) if attempt < PYTH_FETCH_MAX_RETRIES => {
                        attempt += 1;
                        tracing::warn!(%err, attempt, "pyth fetch failed, retrying");
                        sleep(PYTH_FETCH_RETRY_DELAY).await;
                    }
                    Err(err) => return Err(err),
                }
            }
        };

        let bundle = with_oracle.build().await?.build()?;
        if let Some(land_at) = land_at {
            while Self::clock_timestamp(&self.client).await? < land_at {
                sleep(LAND_AT_POLL_INTERVAL).await;
            }
        }

        match bundle
            .send_all_with_opts_detailed(
                SendBundleOptions {
                    compute_unit_price_micro_lamports,
                    disable_error_tracing: !enable_tracing,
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
                Ok(signatures) => {
                    if enable_tracing {
                        tracing::info!("executed, txns={signatures:?}");
                    }

                    Ok(())
                }

                Err((signatures, err)) => {
                    if enable_tracing {
                        tracing::error!(%err, "executed, txns={signatures:?}");
                    }

                    Err(err.into())
                }
            },
            Err(err) => Err(err.into()),
        }
    }

    pub(crate) async fn prepare_market(
        &self,
        selector: [&str; 3],
        mut long_token_amount: u64,
        mut short_token_amount: u64,
        skip_preflight: bool,
    ) -> eyre::Result<&Pubkey> {
        long_token_amount += rand::random::<u8>() as u64;
        short_token_amount += rand::random::<u8>() as u64;

        let [index, long_token, short_token] = selector;
        let market_token = self
            .market_token(index, long_token, short_token)
            .ok_or_eyre("market not found")?;
        self.mint_or_transfer_to_user(long_token, Deployment::DEFAULT_USER, long_token_amount)
            .await?;
        self.mint_or_transfer_to_user(short_token, Deployment::DEFAULT_USER, short_token_amount)
            .await?;

        let client = self.user_client(Self::DEFAULT_USER)?;
        let keeper = self.user_client(Self::DEFAULT_KEEPER)?;

        let (rpc, deposit) = client
            .create_deposit(&self.store, market_token)
            .long_token(long_token_amount, None, None)
            .short_token(short_token_amount, None, None)
            .build_with_address()
            .await?;
        let signature = rpc
            .send_with_options(
                false,
                None,
                None,
                RpcSendTransactionConfig {
                    skip_preflight,
                    ..Default::default()
                },
                default_before_sign,
            )
            .await?;
        tracing::info!(%deposit, slot=%signature.slot(), signature=%signature.value(), "created a deposit");
        let mut builder = keeper.execute_deposit(&self.store, &self.oracle(), &deposit, false);
        self.execute_with_pyth(&mut builder, None, skip_preflight, true)
            .await?;
        Ok(market_token)
    }

    pub(crate) fn common_alt(&self) -> &AddressLookupTableAccount {
        &self.common_alt
    }

    pub(crate) fn market_alt(&self) -> &AddressLookupTableAccount {
        &self.market_alt
    }

    pub(crate) async fn wait_until_claim_fees_enabled(&self) {
        tokio::time::sleep_until(self.claim_fees_enabled_at.into()).await
    }

    pub(crate) fn oracle(&self) -> Pubkey {
        self.oracle.pubkey()
    }

    pub(crate) fn liquidity_provider_oracle(&self) -> Pubkey {
        self.liquidity_provider_oracle.pubkey()
    }

    pub(crate) fn treasury_oracle(&self) -> Pubkey {
        self.treasury_oracle.pubkey()
    }

    pub(crate) async fn chainlink_pull_oracle(
        &self,
        gmsol: &Client<SignerRef>,
    ) -> eyre::Result<Arc<ChainlinkPullOracleFactory>> {
        let oracle = ChainlinkPullOracleFactory::with_program_id_and_access_controller(
            &self.store,
            self.chainlink_feed_index,
            &self.chainlink_verifier_program,
            &self.chainlink_access_controller,
        );

        let feed_ids = self
            .tokens
            .iter()
            .chain(self.synthetic_tokens.iter())
            .filter(|(_name, token)| {
                matches!(
                    token.config.provider,
                    PriceProviderKind::ChainlinkDataStreams
                )
            })
            .map(|(_name, token)| (token.address, token.config.feed_id.to_bytes()))
            .collect();

        oracle.prepare_feeds(gmsol, feed_ids).await?;

        Ok(Arc::new(oracle))
    }
}

/// Users.
pub struct Users {
    locked_user_pubkey: Pubkey,
    locked_user: Arc<Mutex<SignerRef>>,
    users: HashMap<String, SignerRef>,
    funded: Arc<AtomicBool>,
    used: Arc<AtomicUsize>,
    event: Arc<Event>,
}

impl fmt::Debug for Users {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let pubkeys = self
            .users
            .iter()
            .map(|(name, k)| (name, k.pubkey()))
            .collect::<HashMap<_, _>>();
        f.debug_struct("Users")
            .field("locked_user", &self.locked_user_pubkey)
            .field("users", &pubkeys)
            .finish_non_exhaustive()
    }
}

impl Users {
    fn new<R>(rng: &mut R) -> Self
    where
        R: CryptoRng + RngCore,
    {
        let keypair = Keypair::generate(rng);
        Self {
            locked_user_pubkey: keypair.pubkey(),
            locked_user: Arc::new(Mutex::new(shared_signer(keypair))),
            users: Default::default(),
            funded: Arc::new(AtomicBool::new(false)),
            used: Arc::new(AtomicUsize::new(0)),
            event: Arc::new(Event::new()),
        }
    }

    fn add_user<R>(&mut self, name: &str, rng: &mut R) -> eyre::Result<bool>
    where
        R: CryptoRng + RngCore,
    {
        let env = format!("GMSOL_{}", name.to_uppercase());
        match std::env::var(env) {
            Ok(path) => {
                let path = shellexpand::full(&path)?;
                let keypair = Keypair::read_from_file(&*path)
                    .map_err(|err| eyre::Error::msg(err.to_string()))?;
                Ok(self.add_user_with_keypair(name, keypair))
            }
            Err(_) => {
                let keypair = Keypair::generate(rng);
                Ok(self.add_user_with_keypair(name, keypair))
            }
        }
    }

    fn add_user_with_keypair(&mut self, name: &str, keypair: Keypair) -> bool {
        let Entry::Vacant(entry) = self.users.entry(name.to_string()) else {
            return false;
        };
        tracing::info!(%name, pubkey=%keypair.pubkey(), "added a new user");
        entry.insert(shared_signer(keypair));
        true
    }

    fn use_accounts(&self) -> Guard {
        self.used.fetch_add(1, Ordering::SeqCst);
        self.event.notify(usize::MAX);
        Guard {
            used: self.used.clone(),
            event: self.event.clone(),
        }
    }

    fn wait_until_not_in_use(&self) -> impl Future<Output = ()> {
        let used = self.used.clone();
        let event = self.event.clone();

        async move {
            loop {
                if used.load(Ordering::SeqCst) == 0 {
                    break;
                }

                let listener = event.listen();

                if used.load(Ordering::SeqCst) == 0 {
                    break;
                }

                listener.await;
            }
        }
    }

    fn user(&self, name: &str) -> Option<Pubkey> {
        self.users.get(name).map(|k| k.pubkey())
    }

    fn pubkeys(&self) -> impl IntoIterator<Item = Pubkey> + '_ {
        self.users
            .values()
            .map(|k| k.pubkey())
            .chain(Some(self.locked_user_pubkey))
    }

    async fn keypairs(&self) -> impl IntoIterator<Item = SignerRef> + '_ {
        let locked = self.locked_user_signer().await;
        self.users
            .values()
            .cloned()
            .chain(Some(shared_signer(locked)))
    }

    async fn locked_user_signer(&self) -> Arc<LockedSigner> {
        let locked = self.locked_user.clone().lock_owned().await;
        Arc::new(LockedSigner { locked })
    }
}

pub(crate) struct LockedSigner {
    locked: OwnedMutexGuard<SignerRef>,
}

impl Signer for LockedSigner {
    fn try_pubkey(&self) -> Result<Pubkey, solana_sdk::signer::SignerError> {
        self.locked.try_pubkey()
    }

    fn try_sign_message(
        &self,
        message: &[u8],
    ) -> Result<solana_sdk::signature::Signature, solana_sdk::signer::SignerError> {
        self.locked.try_sign_message(message)
    }

    fn is_interactive(&self) -> bool {
        self.locked.is_interactive()
    }

    fn pubkey(&self) -> Pubkey {
        self.locked.pubkey()
    }

    fn sign_message(&self, message: &[u8]) -> solana_sdk::signature::Signature {
        self.locked.sign_message(message)
    }
}

#[must_use]
pub(crate) struct Guard {
    used: Arc<AtomicUsize>,
    event: Arc<Event>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.used.fetch_sub(1, Ordering::SeqCst);
        self.event.notify(usize::MAX);
    }
}

#[derive(Debug)]
pub(crate) struct Token {
    pub(crate) address: Pubkey,
    pub(crate) config: TokenConfig,
}

#[derive(Debug)]
pub(crate) struct TokenConfig {
    pub(crate) provider: PriceProviderKind,
    pub(crate) decimals: u8,
    pub(crate) feed_id: Pubkey,
    pub(crate) precision: u8,
    pub(crate) max_deviation_factor: Option<u128>,
}

/// Get current deployment.
pub async fn current_deployment() -> eyre::Result<&'static Deployment> {
    static DEPLOYMENT: OnceCell<Deployment> = OnceCell::const_new();
    DEPLOYMENT.get_or_try_init(Deployment::init).await
}

#[tokio::test]
async fn teardown() -> eyre::Result<()> {
    use std::io::Write;

    let span = tracing::info_span!("teardown");
    let _enter = span.enter();

    let wait = std::env::var(ENV_GMSOL_REFUND_WAIT)
        .ok()
        .and_then(|wait| wait.parse().ok())
        .unwrap_or(DEFAULT_REFUND_WAIT_SECS);
    let deployment = current_deployment().await?;

    deployment
        .refund_payer_when_not_in_use(Duration::from_secs(wait))
        .await?;

    let client = &deployment.client;
    let store = &deployment.store;
    let stream = client
        .historical_store_cpi_events(store, Some(CommitmentConfig::confirmed()))
        .await?;

    futures_util::pin_mut!(stream);

    let mut file = if std::env::var(ENV_GMSOL_WRITE_OUTPUT).is_ok() {
        let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path = fs::canonicalize(&path).await?;
        path.push("target");
        path.push("gmsol-output");
        fs::create_dir_all(&path).await?;
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        path.push(format!("log-{now}.txt"));
        let file = fs::File::create(&path)
            .await?
            .try_into_std()
            .map_err(|_| eyre::eyre!("failed to convert into a std `File`"))?;
        Some(file)
    } else {
        None
    };

    while let Some(events) = stream.next().await {
        let events = events?;
        let slot = events.slot();
        let events = events.value();
        if let Some(file) = file.as_mut() {
            writeln!(file, "[{slot}]")?;
            for event in events {
                writeln!(file, "{event:#?}")?;
            }
        }
    }

    Ok(())
}

/// Takes the proxy address as given so a test can pass a mismatched pair.
pub(super) fn create_proxy_instruction(
    client: &Client<SignerRef>,
    proxy: Pubkey,
    evm_address: [u8; gmsol_evm_proxy::EVM_ADDRESS_LEN],
) -> Instruction {
    let program = client.evm_proxy_program_for_builders();
    program
        .anchor_instruction(proxy_args::CreateProxyIdempotent { evm_address })
        .anchor_accounts(
            proxy_accounts::CreateProxyIdempotent {
                payer: client.payer(),
                proxy,
                system_program: system_program::ID,
                event_authority: program.find_event_authority_address(),
                program: *program.id,
            },
            false,
        )
        .build()
}

/// Validate the proxy bootstrap contract, then initialize its singleton.
async fn initialize_evm_proxy_config(deployment: &Deployment) -> eyre::Result<()> {
    use gmsol_evm_proxy as evm_proxy;
    use gmsol_sdk::client::ops::evm_proxy::ConfigInitialization;
    use solana_sdk::{
        bpf_loader_upgradeable,
        signature::{EncodableKey, Keypair, Signer},
    };

    let client = &deployment.client;
    let other = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let program_data = bpf_loader_upgradeable::get_program_data_address(&evm_proxy::ID);
    let config = gmsol_sdk::pda::find_proxy_config_address(&evm_proxy::ID).0;
    let genesis_hash = client.rpc().get_genesis_hash().await?.to_bytes();
    let invalid_cases = [
        (
            "wrong upgrade authority",
            &other,
            client.payer(),
            program_data,
            deployment.store,
            config,
            evm_proxy::ProxyError::NotUpgradeAuthority.into(),
        ),
        (
            "zero first admin",
            client,
            solana_sdk::pubkey::Pubkey::default(),
            program_data,
            deployment.store,
            config,
            evm_proxy::ProxyError::InvalidAdmin.into(),
        ),
        (
            "unrelated ProgramData",
            client,
            client.payer(),
            bpf_loader_upgradeable::get_program_data_address(&gmsol_store::ID),
            deployment.store,
            config,
            evm_proxy::ProxyError::InvalidProgramData.into(),
        ),
    ];
    for (reason, sender, first_admin, program_data, store, config_address, expected) in
        invalid_cases
    {
        let error = sender
            .store_transaction()
            .program(evm_proxy::ID)
            .anchor_args(evm_proxy::instruction::CreateConfig { genesis_hash })
            .anchor_accounts(evm_proxy::accounts::CreateConfig {
                payer: sender.payer(),
                upgrade_authority: sender.payer(),
                config: config_address,
                proxy_program: evm_proxy::ID,
                program_data,
                store,
                first_admin,
                system_program: system_program::ID,
                event_authority: gmsol_sdk::builders::evm_proxy::EvmProxyProgram::from(
                    evm_proxy::ID,
                )
                .find_event_authority_address(),
                program: evm_proxy::ID,
            })
            .send()
            .await
            .expect_err(reason);
        eyre::ensure!(
            gmsol_sdk::Error::from(error).anchor_error_code() == Some(expected),
            "bootstrap rejection differs: {reason}"
        );
        for address in [config] {
            assert!(
                client
                    .rpc()
                    .get_account_with_commitment(&address, CommitmentConfig::processed())
                    .await?
                    .value
                    .is_none(),
                "{reason} created an account"
            );
        }
    }
    let wallet = std::env::var(ENV_ANCHOR_WALLET)?;
    let authority = Keypair::read_from_file(&wallet)
        .map_err(|error| eyre::eyre!("upgrade authority wallet unavailable: {error}"))?;
    assert_eq!(authority.pubkey(), client.payer());
    let mut wrong_genesis = genesis_hash;
    wrong_genesis[0] ^= 1;
    let mismatch = client
        .initialize_proxy_config(deployment.store, wrong_genesis, client.payer(), &authority)
        .await
        .expect_err("RPC genesis mismatch");
    assert!(
        matches!(mismatch, gmsol_sdk::Error::Custom(ref message) if message == "supplied genesis hash differs from RPC")
    );
    assert!(client
        .rpc()
        .get_account_with_commitment(&config, CommitmentConfig::processed())
        .await?
        .value
        .is_none());
    match client
        .initialize_proxy_config(deployment.store, genesis_hash, client.payer(), &authority)
        .await?
    {
        ConfigInitialization::ImmutableFieldsVerified {
            signature,
            current_admin,
        } => {
            assert_eq!(current_admin, client.payer());
            tracing::info!(%signature, "initialized evm-proxy Config");
            Ok(())
        }
        ConfigInitialization::VerificationIncomplete { reason, .. } => {
            eyre::bail!("confirmed Config creation failed readback: {reason}")
        }
    }
}
