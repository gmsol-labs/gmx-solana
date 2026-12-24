IDL_OUT_DIR := "idl-out"
PROGRAMS_IDL_DIR := "crates/programs/idls"
FEATURES := "u128"
DEVNET_FEATURES := "devnet,test-only,migration"
INTEGRATION_TEST_FEATURES := "integration-test"
CLI_FEATURES := "execute,squads,chaoslabs-risk-oracle"
SCRIPTS := "./scripts"
TARGET := "./target"

RESOURCES := SCRIPTS / "resources"
CONFIGS := RESOURCES / "config"

GEYSER_PLUGIN_PATH := RESOURCES / "geyser/plugin.geyser"
START_LOCALNET_SCRIPT := SCRIPTS / "start_localnet.sh"
SETUP_LOCALNET_SCRIPT := SCRIPTS / "setup_localnet.sh"

export GMSOL_TOKENS := CONFIGS / "tokens.toml"
export GMSOL_MARKETS := CONFIGS / "markets.toml"
export GMSOL_MARKET_CONFIGS := CONFIGS / "market_configs.toml"
LOCALNET_USDG_KEYPAIR := RESOURCES / "keypair" / "usdg.json"
LOCALNET_BTC_KEYPAIR := RESOURCES / "keypair" / "btc.json"

VERIFIABLE := TARGET / "verifiable"
STORE_PROGRAM := VERIFIABLE / "gmsol_store.so"
TREASURY_PROGRAM := VERIFIABLE / "gmsol_treasury.so"
TIMELOCK_PROGRAM := VERIFIABLE / "gmsol_timelock.so"
MOCK_CHAINLINK_PROGRAM := VERIFIABLE / "mock_chainlink_verifier.so"

default: lint test-crates test-programs test-programs-request-change

lint: && build-docs
  cargo fmt --check
  cargo clippy --features {{FEATURES}}

test: test-crates test-programs test-programs-request-change

test-crates:
  cargo test --features {{FEATURES}}

check-guardian-set:
  cargo xtask guardian-set check

rotate-guardian-set:
  cargo xtask guardian-set rotate

# Live smoke check of the Pyth post path (needs PYTH_API_KEY and a funded wallet on CLUSTER, default devnet).
pyth-post:
  cargo run -p gmsol-examples --example pyth-post

build-test-programs:
  anchor build -- --features mock --features {{DEVNET_FEATURES}}

test-programs *ARGS: check-guardian-set
  GMSOL_TEST_TARGET=anchor anchor test {{ARGS}} -- --features mock --features {{DEVNET_FEATURES}}

test-programs-debug *ARGS: check-guardian-set
  GMSOL_TEST_TARGET=anchor anchor test {{ARGS}} -- --features mock,debug-msg --features {{DEVNET_FEATURES}}

# The request change set runs on its own validator: it initializes the same store as the main set.
# Its tests take the accounts in use before they queue on a lock, so its teardown needs no long wait.
test-programs-request-change *ARGS: check-guardian-set
  GMSOL_REFUND_WAIT=${GMSOL_REFUND_WAIT:-1} GMSOL_TEST_TARGET=request_change anchor test {{ARGS}} -- --features mock --features {{DEVNET_FEATURES}}

it config="scripts/resources/config/integration_test.toml":
  GMSOL_IT={{absolute_path(config)}} \
  cargo test --test integration --features devnet --features {{INTEGRATION_TEST_FEATURES}}

build-docs *ARGS:
  cargo doc --features doc {{ARGS}}

build-idls:
  rm -rf {{IDL_OUT_DIR}}
  mkdir -p {{IDL_OUT_DIR}}
  anchor idl build -p gmsol_store -t {{IDL_OUT_DIR}}/gmsol_store.ts -o {{IDL_OUT_DIR}}/gmsol_store.json
  anchor idl build -p gmsol_treasury -t {{IDL_OUT_DIR}}/gmsol_treasury.ts -o {{IDL_OUT_DIR}}/gmsol_treasury.json
  anchor idl build -p gmsol_timelock -t {{IDL_OUT_DIR}}/gmsol_timelock.ts -o {{IDL_OUT_DIR}}/gmsol_timelock.json
  anchor idl build -p gmsol_competition -t {{IDL_OUT_DIR}}/gmsol_competition.ts -o {{IDL_OUT_DIR}}/gmsol_competition.json
  anchor idl build -p gmsol_liquidity_provider -t {{IDL_OUT_DIR}}/gmsol_liquidity_provider.ts -o {{IDL_OUT_DIR}}/gmsol_liquidity_provider.json
  anchor idl build -p gmsol_gt_incentive -t {{IDL_OUT_DIR}}/gmsol_gt_incentive.ts -o {{IDL_OUT_DIR}}/gmsol_gt_incentive.json
  anchor idl build -p gmsol_evm_proxy -t {{IDL_OUT_DIR}}/gmsol_evm_proxy.ts -o {{IDL_OUT_DIR}}/gmsol_evm_proxy.json

update-idls: build-idls
  cp {{IDL_OUT_DIR}}/*.json {{PROGRAMS_IDL_DIR}}

check-idls: build-idls
  @status=0; \
  for name in $(basename -a {{PROGRAMS_IDL_DIR}}/*.json {{IDL_OUT_DIR}}/*.json | sort -u); do \
    diff -u {{PROGRAMS_IDL_DIR}}/"$name" {{IDL_OUT_DIR}}/"$name" || status=1; \
  done; \
  if [ "$status" -ne 0 ]; then \
    echo "IDLs are out of date. Run 'just update-idls' and commit the changes."; \
    exit 1; \
  else \
    echo "IDLs are up to date."; \
  fi

check-verifiable:
  @if [ -f {{STORE_PROGRAM}} ] && [ -f {{TREASURY_PROGRAM}} ] && [ -f {{TIMELOCK_PROGRAM}} ] && [ -f {{MOCK_CHAINLINK_PROGRAM}} ]; then \
    echo "Verifiable programs found."; \
  else \
    echo "Verifiable programs not found. Please build them."; \
    exit 1; \
  fi

build-verifiable *ARGS:
  anchor build -v -- --features {{DEVNET_FEATURES}} {{ARGS}}

build-verifiable-mainnet *ARGS:
  anchor build -v -- {{ARGS}}

build-verifiable-with-mock *ARGS:
  anchor build -v -- --features mock --features {{DEVNET_FEATURES}} {{ARGS}}

check-geyser:
  @if [ -f "{{GEYSER_PLUGIN_PATH}}" ]; then \
    echo "Geyser plugin found: {{GEYSER_PLUGIN_PATH}}"; \
  else \
    echo "Geyser plugin not found. Please build the plugin."; \
    exit 1; \
  fi

start-localnet: check-geyser check-verifiable
  sh {{START_LOCALNET_SCRIPT}}

setup-localnet keeper oracle="42" time_window="600":
  @GMSOL_KEEPER={{absolute_path(keeper)}} \
  GMSOL_ORACLE_SEED={{oracle}} \
  LOCALNET_USDG_KEYPAIR={{absolute_path(LOCALNET_USDG_KEYPAIR)}} \
  LOCALNET_BTC_KEYPAIR={{absolute_path(LOCALNET_BTC_KEYPAIR)}} \
  GMSOL_TIME_WINDOW={{time_window}} \
  sh {{SETUP_LOCALNET_SCRIPT}}

cli *ARGS:
  cargo run -p gmsol-cli --features {{CLI_FEATURES}} -- {{ARGS}}

cli-nightly *ARGS:
  cargo run -p gmsol-cli --features nightly,{{CLI_FEATURES}} -- {{ARGS}}

cli-devnet *ARGS:
  cargo run -p gmsol-cli --features devnet,nightly,{{CLI_FEATURES}} -- {{ARGS}}

install-cli *ARGS:
  cargo install --path crates/cli --features {{CLI_FEATURES}} --locked {{ARGS}}

install-cli-nightly *ARGS:
  cargo install --path crates/cli --features nightly,{{CLI_FEATURES}} --locked {{ARGS}}
