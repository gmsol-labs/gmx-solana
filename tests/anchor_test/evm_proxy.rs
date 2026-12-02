use std::ops::Deref;

use crate::anchor_test::setup::{current_deployment, Deployment, GT_EXCHANGE_WINDOW_LOCK};
use anchor_spl::{token::spl_token::error::TokenError, token_2022::spl_token_2022};
use eyre::OptionExt;
use futures_util::{stream, StreamExt};
use gmsol_evm_proxy as evm_proxy;
use gmsol_programs::{
    anchor_lang::{error::ErrorCode, AccountDeserialize, Discriminator},
    gmsol_evm_proxy::types::{ConfigAddressKind, IntentKind},
    gmsol_store::accounts::{GtExchange, GtExchangeVault, ReferralCodeV2},
};
use gmsol_sdk::{
    builders::evm_proxy::RequestGtBuybackHint,
    client::{
        ops::{
            evm_proxy::create_config_instruction, gt::current_time_window_index, EvmProxyOps,
            GtOps, SystemProgramOps, UserOps,
        },
        transaction_history::extract_cpi_events,
    },
    decode::{gmsol::programs::evm_proxy::EvmProxyCPIEvent, Decode},
    evm_proxy_intent::{
        digest, evm_address, Cancel, ChainId, Domain, EvmAddress, Intent, RequestGtBuyback,
        SetReferralCode, Withdraw, REFERRAL_CODE_LEN,
    },
    utils::zero_copy::ZeroCopy,
    Client,
};
use gmsol_solana_utils::{
    signer::{shared_signer, SignerRef},
    transaction_builder::{default_before_sign, TransactionBuilder},
    utils::WithSlot,
};
use gmsol_store::{constants::DEFAULT_GT_VAULT_TIME_WINDOW, CoreError};
use gmsol_utils::InitSpace;
use libsecp256k1::{Message, PublicKey, SecretKey};
use solana_client::rpc_client::GetConfirmedSignaturesForAddress2Config;
use solana_sdk::{
    account::Account,
    commitment_config::CommitmentConfig,
    pubkey::Pubkey,
    signature::{Keypair, Signature, Signer},
    system_program,
};

type PolicyClient = Client<SignerRef>;

const NOMINEE_FUNDING_LAMPORTS: u64 = 10_000_000;
const INTENT_VALIDITY_SECONDS: u64 = 120;
const BALANCE: u64 = 1_000_000;
const AMOUNT: u64 = 400_000;
const REFERRAL_FUNDING_LAMPORTS: u64 = 15_000_000;
const PARTIAL_PREFUND_LAMPORTS: u64 = 1_000_000;
const REGISTERED_CODE: [u8; REFERRAL_CODE_LEN] = *b"evmproxA";
const PREFUNDED_CODE: [u8; REFERRAL_CODE_LEN] = *b"evmproxB";
const STORE_USER_CODE: [u8; REFERRAL_CODE_LEN] = *b"evmproxC";
const SECOND_CODE: [u8; REFERRAL_CODE_LEN] = *b"evmproxD";
const SIGNED_CODE: [u8; REFERRAL_CODE_LEN] = *b"evmproxE";
const SUBMITTED_CODE: [u8; REFERRAL_CODE_LEN] = *b"evmproxF";
const VAULT_GT: u64 = 1_000;
const ALLOWANCE: u64 = 600;
const FIRST_AMOUNT: u64 = 100;
const SECOND_AMOUNT: u64 = 50;
const SEASON_ID: &str = "season-3";
const NON_ASCII_SEASON_ID: &str = "season-3-é";
const OTHER_SEASON_ID: &str = "season-4";

async fn read_config(
    client: &PolicyClient,
    address: &Pubkey,
) -> eyre::Result<(Account, evm_proxy::Config)> {
    let account = client.rpc().get_account(address).await?;
    let state = evm_proxy::Config::try_deserialize(&mut account.data.as_slice())?;
    Ok((account, state))
}

async fn send(transaction: TransactionBuilder<'_, SignerRef>) -> eyre::Result<WithSlot<Signature>> {
    Ok(transaction
        .send_with_options(false, None, None, Default::default(), default_before_sign)
        .await?)
}

async fn events(
    client: &PolicyClient,
    signature: WithSlot<Signature>,
) -> eyre::Result<Vec<EvmProxyCPIEvent>> {
    let program = client.evm_proxy_program_for_builders();
    let events = extract_cpi_events(
        stream::iter([Ok::<_, gmsol_sdk::Error>(signature)]),
        client.rpc(),
        &program.id,
        &program.find_event_authority_address(),
        CommitmentConfig::confirmed(),
        Some(0),
    );
    futures_util::pin_mut!(events);
    let transaction = events
        .next()
        .await
        .ok_or_eyre("no events in the proxy transaction")??;
    Ok(transaction
        .value()
        .events
        .iter()
        .map(EvmProxyCPIEvent::decode)
        .collect::<Result<Vec<_>, _>>()?)
}

async fn event(
    client: &PolicyClient,
    signature: WithSlot<Signature>,
) -> eyre::Result<EvmProxyCPIEvent> {
    let mut events = events(client, signature).await?;
    eyre::ensure!(
        events.len() == 1,
        "expected one proxy CPI event, got {}",
        events.len()
    );
    Ok(events.remove(0))
}

fn assert_anchor_error(error: gmsol_solana_utils::Error, expected: u32) {
    assert_eq!(
        gmsol_sdk::Error::from(error).anchor_error_code(),
        Some(expected)
    );
}

fn assert_custom_error(error: gmsol_solana_utils::Error, expected: u32) {
    assert!(
        matches!(
            error,
            gmsol_solana_utils::Error::Client(ref error) if matches!(
                error.get_transaction_error(),
                Some(solana_sdk::transaction::TransactionError::InstructionError(
                    _, solana_sdk::instruction::InstructionError::Custom(code)
                )) if code == expected
            )
        ),
        "expected custom error {expected}, got {error:?}"
    );
}

fn chain_id(high: u8, low: u8) -> ChainId {
    let mut id = [0; 32];
    id[0] = high;
    id[id.len() - 1] = low;
    id
}

async fn funded_nominee(client: &PolicyClient) -> eyre::Result<PolicyClient> {
    let nominee = Keypair::new();
    client
        .transfer(&nominee.pubkey(), NOMINEE_FUNDING_LAMPORTS)?
        .send()
        .await?;
    Ok(client.try_clone_with_payer(shared_signer(nominee))?)
}

#[tokio::test]
async fn proxy_account_creation_records_evm_address() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let client = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let evm_address = [0x23; evm_proxy::EVM_ADDRESS_LEN];
    let (proxy_address, bump) = solana_sdk::pubkey::Pubkey::find_program_address(
        &[evm_proxy::PROXY_SEED, &evm_address],
        &evm_proxy::ID,
    );

    client
        .store_transaction()
        .program(evm_proxy::ID)
        .anchor_args(evm_proxy::instruction::CreateProxyIdempotent { evm_address })
        .anchor_accounts(evm_proxy::accounts::CreateProxyIdempotent {
            payer: client.payer(),
            proxy: proxy_address,
            system_program: system_program::ID,
        })
        .send()
        .await?;

    let account = client.rpc().get_account(&proxy_address).await?;
    assert_eq!(account.owner, evm_proxy::ID);
    assert_eq!(account.data.len(), 8 + evm_proxy::Proxy::INIT_SPACE);
    assert!(account.data.starts_with(evm_proxy::Proxy::DISCRIMINATOR));
    let proxy = evm_proxy::Proxy::try_deserialize(&mut account.data.as_slice())?;
    assert_eq!(proxy.version, evm_proxy::PROXY_VERSION);
    assert_eq!(proxy.bump, bump);
    assert_eq!(proxy.evm_address, evm_address);
    assert_eq!(proxy.next_nonce, 0);
    assert_eq!(proxy.gt_quota_spent, 0);
    assert!(proxy.reserved.iter().all(|byte| *byte == 0));
    let sdk_proxy = gmsol_programs::gmsol_evm_proxy::accounts::Proxy::try_deserialize(
        &mut account.data.as_slice(),
    )?;
    assert_eq!(sdk_proxy.next_nonce, 0);
    assert_eq!(sdk_proxy.gt_quota_spent, 0);
    assert_eq!(sdk_proxy.evm_address, evm_address);
    Ok(())
}

#[tokio::test]
async fn proxy_second_payer_preserves_existing_account() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let first_payer = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let second_payer = &deployment.client;
    assert_ne!(first_payer.payer(), second_payer.payer());
    let evm_address = [0x34; evm_proxy::EVM_ADDRESS_LEN];
    let proxy = Deployment::create_evm_proxy(&first_payer, evm_address).await?;
    let before = first_payer.rpc().get_account(&proxy).await?;
    second_payer
        .store_transaction()
        .program(evm_proxy::ID)
        .anchor_args(evm_proxy::instruction::CreateProxyIdempotent { evm_address })
        .anchor_accounts(evm_proxy::accounts::CreateProxyIdempotent {
            payer: second_payer.payer(),
            proxy,
            system_program: system_program::ID,
        })
        .send()
        .await?;
    assert_eq!(second_payer.rpc().get_account(&proxy).await?, before);
    Ok(())
}

#[tokio::test]
async fn proxy_creation_rejects_mismatched_address() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let client = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let evm_address = [0x56; evm_proxy::EVM_ADDRESS_LEN];
    let mismatched_address = [0x78; evm_proxy::EVM_ADDRESS_LEN];
    let proxy = gmsol_sdk::pda::find_proxy_address(&evm_address, &evm_proxy::ID).0;
    let mismatched_proxy =
        gmsol_sdk::pda::find_proxy_address(&mismatched_address, &evm_proxy::ID).0;
    let error = client
        .store_transaction()
        .program(evm_proxy::ID)
        .anchor_args(evm_proxy::instruction::CreateProxyIdempotent {
            evm_address: mismatched_address,
        })
        .anchor_accounts(evm_proxy::accounts::CreateProxyIdempotent {
            payer: client.payer(),
            proxy,
            system_program: system_program::ID,
        })
        .send()
        .await
        .expect_err("a mismatched EVM address must fail seed validation");
    assert_eq!(
        gmsol_sdk::Error::from(error).anchor_error_code(),
        Some(ErrorCode::ConstraintSeeds.into())
    );
    for address in [proxy, mismatched_proxy] {
        assert!(client
            .rpc()
            .get_account_with_commitment(&address, CommitmentConfig::processed())
            .await?
            .value
            .is_none());
    }
    Ok(())
}

#[tokio::test]
async fn config_creation_records_immutable_policy() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    let client = &deployment.client;
    let config = gmsol_sdk::pda::find_proxy_config_address(&evm_proxy::ID).0;
    deployment
        .with_evm_proxy_config(&[], async {
            let (account, state) = read_config(client, &config).await?;
            assert_eq!(account.data.len(), 8 + evm_proxy::Config::INIT_SPACE);
            assert_eq!(state.version, evm_proxy::CONFIG_VERSION);
            assert_eq!(state.gt_verifier(), None);
            assert_eq!(state.sr_verifier(), None);
            assert_eq!(state.vault(), None);
            assert!(state.reserved.iter().all(|byte| *byte == 0));
            let history = client
                .rpc()
                .get_signatures_for_address_with_config(
                    &config,
                    GetConfirmedSignaturesForAddress2Config {
                        commitment: Some(CommitmentConfig::confirmed()),
                        ..Default::default()
                    },
                )
                .await?;
            let creation = history
                .iter()
                .rev()
                .find(|transaction| transaction.err.is_none())
                .ok_or_eyre("Config creation history missing")?;
            let signature = WithSlot::new(creation.slot, creation.signature.parse()?);
            let EvmProxyCPIEvent::ConfigCreated(event) = event(client, signature).await? else {
                eyre::bail!("expected ConfigCreated CPI event");
            };
            assert_eq!(event.config, config);
            assert_eq!(event.store, deployment.store);
            assert_eq!(event.genesis_hash, state.genesis_hash);
            assert_eq!(event.admin, client.payer());
            assert!(event.paused);
            assert!(event.allowed_chain_ids.is_empty());
            Ok(())
        })
        .await
}

#[tokio::test]
async fn config_cannot_be_initialized_twice() -> eyre::Result<()> {
    use solana_sdk::{
        instruction::InstructionError, system_instruction::SystemError,
        transaction::TransactionError,
    };

    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    let client = &deployment.client;
    let config = gmsol_sdk::pda::find_proxy_config_address(&evm_proxy::ID).0;
    deployment
        .with_evm_proxy_config(&[], async {
            let (before, state) = read_config(client, &config).await?;
            let error = client
                .store_transaction()
                .pre_instruction(
                    create_config_instruction(
                        client.evm_proxy_program_for_builders(),
                        client.payer(),
                        client.payer(),
                        deployment.store,
                        state.genesis_hash,
                        client.payer(),
                    ),
                    false,
                )
                .send()
                .await
                .expect_err("one-time Config initialization");
            let transaction_error = match &error {
                gmsol_solana_utils::Error::Client(error) => error.get_transaction_error(),
                _ => panic!("unexpected duplicate initialization error: {error:?}"),
            };
            assert!(
                matches!(transaction_error, Some(TransactionError::InstructionError(_, InstructionError::Custom(code))) if code == SystemError::AccountAlreadyInUse as u32)
            );
            assert_eq!(client.rpc().get_account(&config).await?, before);
            Ok(())
        })
        .await
}

#[tokio::test]
async fn allowlist_enforces_authority_capacity_and_noops() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    let client = &deployment.client;
    let other_client = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let config = gmsol_sdk::pda::find_proxy_config_address(&evm_proxy::ID).0;
    deployment
        .with_evm_proxy_config(&[], async {
            let first = chain_id(0x80, 1);
            let (before, _) = read_config(client, &config).await?;
            assert_anchor_error(
                other_client
                    .set_proxy_chain_allowed(first, true)
                    .send()
                    .await
                    .expect_err("non-admin chain change"),
                evm_proxy::ProxyError::NotConfigAdmin.into(),
            );
            assert_eq!(read_config(client, &config).await?.0, before);

            let signature = send(client.set_proxy_chain_allowed(first, true)).await?;
            let EvmProxyCPIEvent::ConfigChainAllowedChanged(changed) =
                event(client, signature).await?
            else {
                eyre::bail!("expected ConfigChainAllowedChanged CPI event");
            };
            assert_eq!(
                (changed.config, changed.chain_id, changed.allowed),
                (config, first, true)
            );
            let (before, state) = read_config(client, &config).await?;
            assert_eq!(state.allowed_chain_ids(), vec![first]);
            assert_anchor_error(
                client
                    .set_proxy_chain_allowed(first, true)
                    .send()
                    .await
                    .expect_err("duplicate chain add"),
                evm_proxy::ProxyError::NoConfigChange.into(),
            );
            assert_eq!(read_config(client, &config).await?.0, before);

            let capacity = evm_proxy::MAX_ALLOWED_CHAINS;
            for low in 2..=capacity {
                client
                    .set_proxy_chain_allowed(chain_id(0x80, low), true)
                    .send()
                    .await?;
            }
            let (before, state) = read_config(client, &config).await?;
            let chains = state.allowed_chain_ids();
            assert_eq!(chains.len(), usize::from(evm_proxy::MAX_ALLOWED_CHAINS));
            assert_eq!(chains[0], first);
            assert_eq!(
                chains[usize::from(evm_proxy::MAX_ALLOWED_CHAINS) - 1],
                chain_id(0x80, capacity)
            );
            assert_anchor_error(
                client
                    .set_proxy_chain_allowed(chain_id(0x80, capacity + 1), true)
                    .send()
                    .await
                    .expect_err("chain capacity"),
                evm_proxy::ProxyError::AllowedChainsFull.into(),
            );
            assert_eq!(read_config(client, &config).await?.0, before);
            let signature = send(client.set_proxy_chain_allowed(first, false)).await?;
            let EvmProxyCPIEvent::ConfigChainAllowedChanged(removed) =
                event(client, signature).await?
            else {
                eyre::bail!("expected ConfigChainAllowedChanged CPI event");
            };
            assert_eq!(
                (removed.config, removed.chain_id, removed.allowed),
                (config, first, false)
            );
            let (before, state) = read_config(client, &config).await?;
            assert_eq!(
                state.allowed_chain_ids().len(),
                usize::from(evm_proxy::MAX_ALLOWED_CHAINS) - 1
            );
            assert_anchor_error(
                client
                    .set_proxy_chain_allowed(first, false)
                    .send()
                    .await
                    .expect_err("duplicate chain removal"),
                evm_proxy::ProxyError::NoConfigChange.into(),
            );
            assert_eq!(read_config(client, &config).await?.0, before);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn pause_changes_require_admin_and_reject_noops() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    let client = &deployment.client;
    let other_client = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let config = gmsol_sdk::pda::find_proxy_config_address(&evm_proxy::ID).0;
    deployment
        .with_evm_proxy_config(&[], async {
            let (before, _) = read_config(client, &config).await?;
            assert_anchor_error(
                other_client
                    .set_proxy_paused(false)
                    .send()
                    .await
                    .expect_err("non-admin pause change"),
                evm_proxy::ProxyError::NotConfigAdmin.into(),
            );
            assert_eq!(read_config(client, &config).await?.0, before);
            for (previous, paused) in [(true, false), (false, true)] {
                let signature = send(client.set_proxy_paused(paused)).await?;
                let EvmProxyCPIEvent::ConfigPauseChanged(changed) =
                    event(client, signature).await?
                else {
                    eyre::bail!("expected ConfigPauseChanged CPI event");
                };
                assert_eq!(
                    (changed.config, changed.previous_paused, changed.paused),
                    (config, previous, paused)
                );
                assert_eq!(read_config(client, &config).await?.1.is_paused(), paused);
            }
            let (before, _) = read_config(client, &config).await?;
            assert_anchor_error(
                client
                    .set_proxy_paused(true)
                    .send()
                    .await
                    .expect_err("pause no-op"),
                evm_proxy::ProxyError::NoConfigChange.into(),
            );
            assert_eq!(read_config(client, &config).await?.0, before);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn handover_requires_latest_nominee_and_revokes_previous_admin() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    let client = &deployment.client;
    let other_client = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let config = gmsol_sdk::pda::find_proxy_config_address(&evm_proxy::ID).0;
    let first_client = funded_nominee(client).await?;
    let first_nominee_address = first_client.payer();
    let second_client = funded_nominee(client).await?;
    let second_nominee_address = second_client.payer();
    deployment
        .with_evm_proxy_config(&[&first_client, &second_client], async {
            let genesis_hash = read_config(client, &config).await?.1.genesis_hash;
            let signature = send(client.transfer_proxy_admin(first_nominee_address)).await?;
            let EvmProxyCPIEvent::ConfigAdminProposed(proposal) = event(client, signature).await?
            else {
                eyre::bail!("expected ConfigAdminProposed CPI event");
            };
            assert_eq!(proposal.config, config);
            assert_eq!(proposal.admin, client.payer());
            assert_eq!(proposal.previous_next_admin, None);
            assert_eq!(proposal.next_admin, first_nominee_address);
            let (before, state) = read_config(client, &config).await?;
            assert_eq!(state.admin, client.payer());
            assert_eq!(state.next_admin(), Some(&first_nominee_address));
            assert_anchor_error(
                client
                    .transfer_proxy_admin(first_nominee_address)
                    .send()
                    .await
                    .expect_err("same nomination"),
                evm_proxy::ProxyError::NoConfigChange.into(),
            );
            assert_anchor_error(
                client
                    .transfer_proxy_admin(Pubkey::default())
                    .send()
                    .await
                    .expect_err("zero nominee"),
                evm_proxy::ProxyError::InvalidAdmin.into(),
            );
            assert_anchor_error(
                first_client
                    .set_proxy_paused(false)
                    .send()
                    .await
                    .expect_err("pending admin has no authority"),
                evm_proxy::ProxyError::NotConfigAdmin.into(),
            );
            assert_eq!(read_config(client, &config).await?.0, before);
            let signature = send(client.set_proxy_paused(false)).await?;
            let EvmProxyCPIEvent::ConfigPauseChanged(old_admin_change) =
                event(client, signature).await?
            else {
                eyre::bail!("expected ConfigPauseChanged CPI event");
            };
            assert_eq!(
                (old_admin_change.previous_paused, old_admin_change.paused),
                (true, false)
            );

            let signature = send(client.transfer_proxy_admin(second_nominee_address)).await?;
            let EvmProxyCPIEvent::ConfigAdminProposed(replacement) =
                event(client, signature).await?
            else {
                eyre::bail!("expected ConfigAdminProposed CPI event");
            };
            assert_eq!(replacement.previous_next_admin, Some(first_nominee_address));
            assert_eq!(replacement.next_admin, second_nominee_address);
            let (before, _) = read_config(client, &config).await?;
            assert_anchor_error(
                first_client
                    .accept_proxy_admin()
                    .send()
                    .await
                    .expect_err("superseded nominee cannot accept"),
                evm_proxy::ProxyError::NotPendingAdmin.into(),
            );
            assert_anchor_error(
                other_client
                    .accept_proxy_admin()
                    .send()
                    .await
                    .expect_err("unrelated signer cannot accept"),
                evm_proxy::ProxyError::NotPendingAdmin.into(),
            );
            assert_eq!(read_config(client, &config).await?.0, before);

            let signature = send(second_client.accept_proxy_admin()).await?;
            let EvmProxyCPIEvent::ConfigAdminAccepted(accepted) = event(client, signature).await?
            else {
                eyre::bail!("expected ConfigAdminAccepted CPI event");
            };
            assert_eq!(accepted.config, config);
            assert_eq!(accepted.previous_admin, client.payer());
            assert_eq!(accepted.admin, second_nominee_address);
            assert_eq!(accepted.next_admin, None);
            let (before, state) = read_config(client, &config).await?;
            assert_eq!(state.admin, second_nominee_address);
            assert_eq!(state.next_admin(), None);
            assert_eq!(state.store, deployment.store);
            assert_eq!(state.genesis_hash, genesis_hash);
            assert_anchor_error(
                client
                    .set_proxy_paused(true)
                    .send()
                    .await
                    .expect_err("former admin lost authority"),
                evm_proxy::ProxyError::NotConfigAdmin.into(),
            );
            assert_anchor_error(
                second_client
                    .accept_proxy_admin()
                    .send()
                    .await
                    .expect_err("handover cannot be repeated"),
                evm_proxy::ProxyError::NotPendingAdmin.into(),
            );
            assert_eq!(read_config(client, &config).await?.0, before);
            let signature = send(second_client.set_proxy_paused(true)).await?;
            let EvmProxyCPIEvent::ConfigPauseChanged(changed) = event(client, signature).await?
            else {
                eyre::bail!("expected ConfigPauseChanged CPI event");
            };
            assert_eq!((changed.previous_paused, changed.paused), (false, true));
            let (_, state) = read_config(client, &config).await?;
            assert_eq!(state.store, deployment.store);
            assert_eq!(state.genesis_hash, genesis_hash);
            assert_eq!(state.admin, second_nominee_address);
            assert!(state.is_paused());
            Ok(())
        })
        .await
}

#[tokio::test]
async fn admin_transfer_requires_current_admin() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    let client = &deployment.client;
    let other_client = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let config = gmsol_sdk::pda::find_proxy_config_address(&evm_proxy::ID).0;
    let nominee = funded_nominee(client).await?;
    deployment
        .with_evm_proxy_config(&[&nominee], async {
            let (before, _) = read_config(client, &config).await?;
            assert_anchor_error(
                other_client
                    .transfer_proxy_admin(other_client.payer())
                    .send()
                    .await
                    .expect_err("non-admin nomination"),
                evm_proxy::ProxyError::NotConfigAdmin.into(),
            );
            assert_eq!(read_config(client, &config).await?.0, before);

            client.transfer_proxy_admin(nominee.payer()).send().await?;
            let (before, _) = read_config(client, &config).await?;
            assert_anchor_error(
                nominee
                    .transfer_proxy_admin(other_client.payer())
                    .send()
                    .await
                    .expect_err("pending admin cannot nominate"),
                evm_proxy::ProxyError::NotConfigAdmin.into(),
            );
            assert_eq!(read_config(client, &config).await?.0, before);

            nominee.accept_proxy_admin().send().await?;
            let (before, _) = read_config(client, &config).await?;
            assert_anchor_error(
                client
                    .transfer_proxy_admin(other_client.payer())
                    .send()
                    .await
                    .expect_err("former admin cannot nominate"),
                evm_proxy::ProxyError::NotConfigAdmin.into(),
            );
            assert_eq!(read_config(client, &config).await?.0, before);
            Ok(())
        })
        .await
}

#[tokio::test]
async fn admin_withdraws_pending_nomination() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    let client = &deployment.client;
    let other_client = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let config = gmsol_sdk::pda::find_proxy_config_address(&evm_proxy::ID).0;
    let nominee = funded_nominee(client).await?;
    deployment
        .with_evm_proxy_config(&[], async {
            let (before, _) = read_config(client, &config).await?;
            assert_anchor_error(
                client
                    .transfer_proxy_admin(client.payer())
                    .send()
                    .await
                    .expect_err("no nomination to withdraw"),
                evm_proxy::ProxyError::NoConfigChange.into(),
            );
            assert_eq!(read_config(client, &config).await?.0, before);

            client.transfer_proxy_admin(nominee.payer()).send().await?;
            let (before, _) = read_config(client, &config).await?;
            for (signer, reason) in [
                (&nominee, "pending admin cannot withdraw"),
                (&other_client, "non-admin cannot withdraw"),
            ] {
                assert_anchor_error(
                    signer
                        .transfer_proxy_admin(client.payer())
                        .send()
                        .await
                        .expect_err(reason),
                    evm_proxy::ProxyError::NotConfigAdmin.into(),
                );
            }
            assert_eq!(read_config(client, &config).await?.0, before);

            let signature = send(client.transfer_proxy_admin(client.payer())).await?;
            let EvmProxyCPIEvent::ConfigAdminProposalCancelled(cancelled) =
                event(client, signature).await?
            else {
                eyre::bail!("expected ConfigAdminProposalCancelled CPI event");
            };
            assert_eq!(
                (
                    cancelled.config,
                    cancelled.admin,
                    cancelled.previous_next_admin
                ),
                (config, client.payer(), nominee.payer())
            );
            let (before, state) = read_config(client, &config).await?;
            assert_eq!(state.admin, client.payer());
            assert_eq!(state.next_admin(), None);
            assert_anchor_error(
                nominee
                    .accept_proxy_admin()
                    .send()
                    .await
                    .expect_err("withdrawn nominee cannot accept"),
                evm_proxy::ProxyError::NotPendingAdmin.into(),
            );
            assert_anchor_error(
                client
                    .transfer_proxy_admin(client.payer())
                    .send()
                    .await
                    .expect_err("withdrawal cannot be repeated"),
                evm_proxy::ProxyError::NoConfigChange.into(),
            );
            assert_eq!(read_config(client, &config).await?.0, before);
            Ok(())
        })
        .await
}

const CONFIG_ADDRESS_KINDS: [ConfigAddressKind; 3] = [
    ConfigAddressKind::GtVerifier,
    ConfigAddressKind::SrVerifier,
    ConfigAddressKind::Vault,
];

fn same_kind(left: ConfigAddressKind, right: ConfigAddressKind) -> bool {
    matches!(
        (left, right),
        (ConfigAddressKind::GtVerifier, ConfigAddressKind::GtVerifier)
            | (ConfigAddressKind::SrVerifier, ConfigAddressKind::SrVerifier)
            | (ConfigAddressKind::Vault, ConfigAddressKind::Vault)
    )
}

fn recorded_address(state: &evm_proxy::Config, kind: ConfigAddressKind) -> Option<Pubkey> {
    match kind {
        ConfigAddressKind::GtVerifier => state.gt_verifier(),
        ConfigAddressKind::SrVerifier => state.sr_verifier(),
        ConfigAddressKind::Vault => state.vault(),
    }
    .copied()
}

/// Set `kind` to `address`, or clear it when `address` is `None`.
fn change_config_address(
    client: &PolicyClient,
    kind: ConfigAddressKind,
    address: Option<Pubkey>,
) -> TransactionBuilder<'_, SignerRef> {
    match address {
        Some(address) => client.set_proxy_config_address(kind, address),
        None => client.clear_proxy_config_address(kind),
    }
}

/// Change the address at `index` of [`CONFIG_ADDRESS_KINDS`], check its event,
/// and check that Config holds `recorded` with only that address changed.
async fn assert_config_address_change(
    client: &PolicyClient,
    config: &Pubkey,
    recorded: &mut [Option<Pubkey>; CONFIG_ADDRESS_KINDS.len()],
    index: usize,
    address: Option<Pubkey>,
) -> eyre::Result<()> {
    let kind = CONFIG_ADDRESS_KINDS[index];
    let signature = send(change_config_address(client, kind, address)).await?;
    let EvmProxyCPIEvent::ConfigAddressChanged(changed) = event(client, signature).await? else {
        eyre::bail!("expected ConfigAddressChanged CPI event");
    };
    assert!(same_kind(changed.kind, kind));
    assert_eq!(
        (changed.config, changed.previous_address, changed.address),
        (*config, recorded[index], address)
    );
    recorded[index] = address;
    let (_, state) = read_config(client, config).await?;
    for (kind, address) in CONFIG_ADDRESS_KINDS.into_iter().zip(*recorded) {
        assert_eq!(recorded_address(&state, kind), address);
    }
    Ok(())
}

#[tokio::test]
async fn config_addresses_change_one_at_a_time_and_emit_events() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    let client = &deployment.client;
    let config = gmsol_sdk::pda::find_proxy_config_address(&evm_proxy::ID).0;
    deployment
        .with_evm_proxy_config(&[], async {
            let firsts: [Pubkey; CONFIG_ADDRESS_KINDS.len()] =
                std::array::from_fn(|_| Pubkey::new_unique());
            let seconds: [Pubkey; CONFIG_ADDRESS_KINDS.len()] =
                std::array::from_fn(|_| Pubkey::new_unique());
            let mut recorded = [None; CONFIG_ADDRESS_KINDS.len()];
            for (index, first) in firsts.into_iter().enumerate() {
                assert_config_address_change(client, &config, &mut recorded, index, Some(first))
                    .await?;
            }
            send(client.set_proxy_paused(false)).await?;
            for (index, second) in seconds.into_iter().enumerate() {
                assert_config_address_change(client, &config, &mut recorded, index, Some(second))
                    .await?;
            }
            for index in 0..CONFIG_ADDRESS_KINDS.len() {
                assert_config_address_change(client, &config, &mut recorded, index, None).await?;
            }
            Ok(())
        })
        .await
}

#[tokio::test]
async fn config_address_changes_require_the_admin() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    let client = &deployment.client;
    let other_client = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let config = gmsol_sdk::pda::find_proxy_config_address(&evm_proxy::ID).0;
    deployment
        .with_evm_proxy_config(&[], async {
            for kind in CONFIG_ADDRESS_KINDS {
                send(client.set_proxy_config_address(kind, Pubkey::new_unique())).await?;
            }
            for kind in CONFIG_ADDRESS_KINDS {
                for address in [Some(Pubkey::new_unique()), None] {
                    let (before, _) = read_config(client, &config).await?;
                    assert_anchor_error(
                        change_config_address(&other_client, kind, address)
                            .send()
                            .await
                            .expect_err("non-admin config address change"),
                        evm_proxy::ProxyError::NotConfigAdmin.into(),
                    );
                    assert_eq!(read_config(client, &config).await?.0, before);
                }
            }
            Ok(())
        })
        .await
}

#[tokio::test]
async fn config_address_changes_reject_zero_noops_and_shared_verifiers() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    let client = &deployment.client;
    let config = gmsol_sdk::pda::find_proxy_config_address(&evm_proxy::ID).0;
    deployment
        .with_evm_proxy_config(&[], async {
            let gt_verifier = Pubkey::new_unique();
            let sr_verifier = Pubkey::new_unique();
            send(client.set_proxy_config_address(ConfigAddressKind::GtVerifier, gt_verifier))
                .await?;
            send(client.set_proxy_config_address(ConfigAddressKind::SrVerifier, sr_verifier))
                .await?;
            let (before, _) = read_config(client, &config).await?;
            for (kind, address, expected) in [
                (
                    ConfigAddressKind::GtVerifier,
                    Some(Pubkey::default()),
                    evm_proxy::ProxyError::InvalidConfigAddress,
                ),
                (
                    ConfigAddressKind::GtVerifier,
                    Some(gt_verifier),
                    evm_proxy::ProxyError::NoConfigChange,
                ),
                (
                    ConfigAddressKind::Vault,
                    None,
                    evm_proxy::ProxyError::NoConfigChange,
                ),
                (
                    ConfigAddressKind::SrVerifier,
                    Some(gt_verifier),
                    evm_proxy::ProxyError::VerifiersNotDistinct,
                ),
                (
                    ConfigAddressKind::GtVerifier,
                    Some(sr_verifier),
                    evm_proxy::ProxyError::VerifiersNotDistinct,
                ),
            ] {
                assert_anchor_error(
                    change_config_address(client, kind, address)
                        .send()
                        .await
                        .expect_err("rejected config address change"),
                    expected.into(),
                );
                assert_eq!(read_config(client, &config).await?.0, before);
            }
            Ok(())
        })
        .await
}

fn signing_key() -> SecretKey {
    loop {
        if let Ok(key) = SecretKey::parse(&rand::random()) {
            return key;
        }
    }
}

fn owner_address(key: &SecretKey) -> EvmAddress {
    let public_key = PublicKey::from_secret_key(key).serialize();
    evm_address(public_key[1..].try_into().expect("64-byte public key"))
}

fn sign(domain: &Domain, intent: &impl Intent, key: &SecretKey) -> ([u8; 64], u8) {
    let (signature, recovery_id) =
        libsecp256k1::sign(&Message::parse(&digest(domain, intent)), key);
    (signature.serialize(), recovery_id.serialize())
}

/// A funded submitter and a proxy owned by a fresh EVM key, with the
/// deployment's signing domain.
struct IntentFixture {
    submitter: PolicyClient,
    owner: SecretKey,
    proxy: Pubkey,
    domain: Domain,
}

impl IntentFixture {
    async fn new(deployment: &Deployment) -> eyre::Result<Self> {
        let client = &deployment.client;
        let submitter = funded_nominee(client).await?;
        let owner = signing_key();
        let proxy = Deployment::create_evm_proxy(&submitter, owner_address(&owner)).await?;
        let domain = Domain {
            program: evm_proxy::ID,
            store: deployment.store,
            genesis_hash: client.proxy_config_account().await?.genesis_hash,
            chain_id: chain_id(0, 1),
        };
        Ok(Self {
            submitter,
            owner,
            proxy,
            domain,
        })
    }

    async fn deadline(&self) -> eyre::Result<u64> {
        let now = u64::try_from(Deployment::clock_timestamp(&self.submitter).await?)?;
        Ok(now + INTENT_VALIDITY_SECONDS)
    }

    fn sign(&self, intent: &impl Intent) -> ([u8; 64], u8) {
        sign(&self.domain, intent, &self.owner)
    }
}

/// An [`IntentFixture`] that submits Cancel intents.
struct CancelFixture {
    fixture: IntentFixture,
}

impl Deref for CancelFixture {
    type Target = IntentFixture;

    fn deref(&self) -> &IntentFixture {
        &self.fixture
    }
}

impl CancelFixture {
    async fn new(deployment: &Deployment) -> eyre::Result<Self> {
        Ok(Self {
            fixture: IntentFixture::new(deployment).await?,
        })
    }

    async fn intent(&self, nonce: u64) -> eyre::Result<Cancel> {
        Ok(Cancel {
            proxy_account: self.proxy,
            nonce,
            deadline: self.deadline().await?,
        })
    }

    fn submit(
        &self,
        intent: Cancel,
        (signature, recovery_id): ([u8; 64], u8),
    ) -> eyre::Result<TransactionBuilder<'_, SignerRef>> {
        Ok(self.submitter.cancel_proxy_intent(
            self.domain.chain_id,
            intent,
            signature,
            recovery_id,
        )?)
    }

    fn submit_signed(&self, intent: Cancel) -> eyre::Result<TransactionBuilder<'_, SignerRef>> {
        self.submit(intent, self.sign(&intent))
    }

    /// Submit `intent`, check its event and that only the proxy's
    /// `next_nonce` advances, and return the proxy account after it.
    async fn consume(&self, intent: Cancel) -> eyre::Result<Account> {
        let rpc = self.submitter.rpc();
        let mut expected = rpc.get_account(&self.proxy).await?;
        let signature = send(self.submit_signed(intent)?).await?;
        let EvmProxyCPIEvent::IntentConsumed(consumed) = event(&self.submitter, signature).await?
        else {
            eyre::bail!("expected IntentConsumed CPI event");
        };
        assert_eq!((consumed.proxy, consumed.nonce), (self.proxy, intent.nonce));
        assert!(matches!(consumed.kind, IntentKind::Cancel));
        let next_nonce = evm_proxy::Proxy::DISCRIMINATOR.len()
            + std::mem::offset_of!(evm_proxy::Proxy, next_nonce);
        expected.data[next_nonce..next_nonce + std::mem::size_of::<u64>()]
            .copy_from_slice(&(intent.nonce + 1).to_le_bytes());
        let account = rpc.get_account(&self.proxy).await?;
        assert_eq!(account, expected);
        Ok(account)
    }
}

#[tokio::test]
async fn cancel_requires_unpaused_config_and_allowed_chain() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    let client = &deployment.client;
    deployment
        .with_evm_proxy_config(&[], async {
            let cancel = CancelFixture::new(deployment).await?;
            let intent = cancel.intent(0).await?;
            assert_anchor_error(
                cancel
                    .submit_signed(intent)?
                    .send()
                    .await
                    .expect_err("Config starts paused"),
                evm_proxy::ProxyError::Paused.into(),
            );
            client.set_proxy_paused(false).send().await?;
            assert_anchor_error(
                cancel
                    .submit_signed(intent)?
                    .send()
                    .await
                    .expect_err("chain is not allowed"),
                evm_proxy::ProxyError::ChainNotAllowed.into(),
            );
            Ok(())
        })
        .await
}

#[tokio::test]
async fn cancel_binds_signer_proxy_deadline_and_domain() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    let client = &deployment.client;
    deployment
        .with_evm_proxy_config(&[], async {
            let cancel = CancelFixture::new(deployment).await?;
            client.set_proxy_paused(false).send().await?;
            client
                .set_proxy_chain_allowed(cancel.domain.chain_id, true)
                .send()
                .await?;
            let other_proxy =
                Deployment::create_evm_proxy(&cancel.submitter, owner_address(&signing_key()))
                    .await?;
            let intent = cancel.intent(0).await?;
            let expired = Cancel {
                deadline: intent.deadline - INTENT_VALIDITY_SECONDS - 1,
                ..intent
            };
            let (domain, owner, other) = (cancel.domain, &cancel.owner, Pubkey::new_unique());
            for (reason, transaction, expected) in [
                (
                    "wrong signer",
                    cancel.submit(intent, sign(&domain, &intent, &signing_key()))?,
                    evm_proxy::ProxyError::InvalidSignature,
                ),
                (
                    "substituted proxy",
                    cancel.submit(
                        Cancel {
                            proxy_account: other_proxy,
                            ..intent
                        },
                        sign(&domain, &intent, owner),
                    )?,
                    evm_proxy::ProxyError::InvalidSignature,
                ),
                (
                    "expired deadline",
                    cancel.submit_signed(expired)?,
                    evm_proxy::ProxyError::InvalidDeadline,
                ),
                (
                    "another Store",
                    cancel.submit(
                        intent,
                        sign(
                            &Domain {
                                store: other,
                                ..domain
                            },
                            &intent,
                            owner,
                        ),
                    )?,
                    evm_proxy::ProxyError::InvalidSignature,
                ),
                (
                    "another cluster",
                    cancel.submit(
                        intent,
                        sign(
                            &Domain {
                                genesis_hash: other.to_bytes(),
                                ..domain
                            },
                            &intent,
                            owner,
                        ),
                    )?,
                    evm_proxy::ProxyError::InvalidSignature,
                ),
                (
                    "another program ID",
                    cancel.submit(
                        intent,
                        sign(
                            &Domain {
                                program: other,
                                ..domain
                            },
                            &intent,
                            owner,
                        ),
                    )?,
                    evm_proxy::ProxyError::InvalidSignature,
                ),
            ] {
                assert_anchor_error(transaction.send().await.expect_err(reason), expected.into());
            }
            Ok(())
        })
        .await
}

#[tokio::test]
async fn cancel_consumes_only_the_next_nonce() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    let client = &deployment.client;
    deployment
        .with_evm_proxy_config(&[], async {
            let cancel = CancelFixture::new(deployment).await?;
            client.set_proxy_paused(false).send().await?;
            client
                .set_proxy_chain_allowed(cancel.domain.chain_id, true)
                .send()
                .await?;
            assert_anchor_error(
                cancel
                    .submit_signed(cancel.intent(1).await?)?
                    .send()
                    .await
                    .expect_err("future nonce"),
                evm_proxy::ProxyError::InvalidIntentNonce.into(),
            );

            let first = cancel.intent(0).await?;
            let consumed = cancel.consume(first).await?;
            Deployment::create_evm_proxy(client, owner_address(&cancel.owner)).await?;
            assert_eq!(
                client.rpc().get_account(&cancel.proxy).await?,
                consumed,
                "recreation keeps the consumed nonce"
            );
            for (reason, intent) in [
                ("replay", first),
                (
                    "another message at the consumed nonce",
                    Cancel {
                        deadline: first.deadline + 1,
                        ..first
                    },
                ),
            ] {
                assert_anchor_error(
                    cancel
                        .submit_signed(intent)?
                        .send()
                        .await
                        .expect_err(reason),
                    evm_proxy::ProxyError::InvalidIntentNonce.into(),
                );
            }

            cancel.consume(cancel.intent(1).await?).await?;
            Ok(())
        })
        .await
}

/// An [`IntentFixture`] whose proxy holds [`BALANCE`] of a fresh SPL Token
/// mint, and a recipient with an empty token account for it.
struct WithdrawFixture {
    fixture: IntentFixture,
    mint: Pubkey,
    recipient: Pubkey,
    source: Pubkey,
    destination: Pubkey,
}

impl Deref for WithdrawFixture {
    type Target = IntentFixture;

    fn deref(&self) -> &IntentFixture {
        &self.fixture
    }
}

impl WithdrawFixture {
    async fn new(deployment: &Deployment) -> eyre::Result<Self> {
        let fixture = IntentFixture::new(deployment).await?;
        let (mint, source) = deployment.create_unregistered_mint(&fixture.proxy).await?;
        deployment
            .mint_unregistered(&mint, &source, BALANCE)
            .await?;
        let recipient = Pubkey::new_unique();
        let destination = deployment.create_ata(&recipient, &mint).await?;
        Ok(Self {
            fixture,
            mint,
            recipient,
            source,
            destination,
        })
    }

    async fn intent(&self, nonce: u64, amount: u64) -> eyre::Result<Withdraw> {
        Ok(Withdraw {
            proxy_account: self.proxy,
            mint: self.mint,
            amount,
            decimals: Deployment::UNREGISTERED_MINT_DECIMALS,
            recipient: self.recipient,
            nonce,
            deadline: self.deadline().await?,
        })
    }

    fn submit(
        &self,
        intent: Withdraw,
        (signature, recovery_id): ([u8; 64], u8),
    ) -> eyre::Result<TransactionBuilder<'_, SignerRef>> {
        Ok(self.submitter.withdraw_from_proxy(
            self.domain.chain_id,
            intent,
            signature,
            recovery_id,
        )?)
    }

    fn submit_signed(&self, intent: Withdraw) -> eyre::Result<TransactionBuilder<'_, SignerRef>> {
        self.submit(intent, self.sign(&intent))
    }

    /// The proxy, source and destination accounts.
    async fn snapshot(&self) -> eyre::Result<Vec<Option<Account>>> {
        Ok(self
            .submitter
            .rpc()
            .get_multiple_accounts(&[self.proxy, self.source, self.destination])
            .await?)
    }
}

#[tokio::test]
async fn withdraw_transfers_the_signed_amount_to_the_recipient() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    let client = &deployment.client;
    deployment
        .with_evm_proxy_config(&[], async {
            let withdraw = WithdrawFixture::new(deployment).await?;
            client.set_proxy_paused(false).send().await?;
            client
                .set_proxy_chain_allowed(withdraw.domain.chain_id, true)
                .send()
                .await?;

            let intent = withdraw.intent(0, AMOUNT).await?;
            let signature = send(withdraw.submit_signed(intent)?).await?;
            assert_eq!(
                deployment
                    .get_token_account_amount(&withdraw.source)
                    .await?,
                Some(BALANCE - AMOUNT)
            );
            assert_eq!(
                deployment
                    .get_token_account_amount(&withdraw.destination)
                    .await?,
                Some(AMOUNT)
            );
            let emitted = events(&withdraw.submitter, signature).await?;
            let [EvmProxyCPIEvent::IntentConsumed(consumed), EvmProxyCPIEvent::Withdrawn(withdrawn)] =
                emitted.as_slice()
            else {
                eyre::bail!("expected IntentConsumed and Withdrawn CPI events, got {emitted:?}");
            };
            assert_eq!(
                (consumed.proxy, consumed.nonce),
                (withdraw.proxy, intent.nonce)
            );
            assert!(matches!(consumed.kind, IntentKind::Withdraw));
            assert_eq!(
                (
                    withdrawn.proxy,
                    withdrawn.nonce,
                    withdrawn.mint,
                    withdrawn.amount,
                    withdrawn.recipient
                ),
                (
                    withdraw.proxy,
                    intent.nonce,
                    withdraw.mint,
                    AMOUNT,
                    withdraw.recipient
                )
            );
            let proxy = client.rpc().get_account(&withdraw.proxy).await?;
            assert_eq!(
                evm_proxy::Proxy::try_deserialize(&mut proxy.data.as_slice())?.next_nonce,
                intent.nonce + 1
            );

            let intent = withdraw.intent(1, AMOUNT).await?;
            let signed = withdraw.sign(&intent);
            let cancel = Cancel {
                proxy_account: withdraw.proxy,
                nonce: intent.nonce,
                deadline: withdraw.deadline().await?,
            };
            let (signature, recovery_id) = withdraw.sign(&cancel);
            withdraw
                .submitter
                .cancel_proxy_intent(withdraw.domain.chain_id, cancel, signature, recovery_id)?
                .send()
                .await?;
            let before = withdraw.snapshot().await?;
            assert_anchor_error(
                withdraw
                    .submit(intent, signed)?
                    .send()
                    .await
                    .expect_err("a Cancel consumed the signed nonce"),
                evm_proxy::ProxyError::InvalidIntentNonce.into(),
            );
            assert_eq!(withdraw.snapshot().await?, before);
            Ok(())
        })
        .await
}

#[tokio::test]
async fn withdraw_binds_signed_fields_and_shared_checks() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    let client = &deployment.client;
    deployment
        .with_evm_proxy_config(&[], async {
            let withdraw = WithdrawFixture::new(deployment).await?;
            client.set_proxy_paused(false).send().await?;
            client
                .set_proxy_chain_allowed(withdraw.domain.chain_id, true)
                .send()
                .await?;
            let submitter_destination = deployment
                .create_ata(&withdraw.submitter.payer(), &withdraw.mint)
                .await?;
            let intent = withdraw.intent(0, AMOUNT).await?;
            let before = withdraw.snapshot().await?;
            let other = Pubkey::new_unique();
            for (reason, signed) in [
                (
                    "signed for another mint",
                    Withdraw {
                        mint: other,
                        ..intent
                    },
                ),
                (
                    "signed for another recipient",
                    Withdraw {
                        recipient: other,
                        ..intent
                    },
                ),
                (
                    "signed for another amount",
                    Withdraw {
                        amount: AMOUNT + 1,
                        ..intent
                    },
                ),
                (
                    "signed with other decimals",
                    Withdraw {
                        decimals: Deployment::UNREGISTERED_MINT_DECIMALS + 1,
                        ..intent
                    },
                ),
            ] {
                assert_anchor_error(
                    withdraw
                        .submit(intent, withdraw.sign(&signed))?
                        .send()
                        .await
                        .expect_err(reason),
                    evm_proxy::ProxyError::InvalidSignature.into(),
                );
                assert_eq!(withdraw.snapshot().await?, before, "{reason}");
            }

            let mut instruction = withdraw
                .submit_signed(intent)?
                .instructions_with_options(true, None, None)
                .into_iter()
                .find(|instruction| instruction.program_id == evm_proxy::ID)
                .ok_or_eyre("Withdraw instruction missing")?;
            instruction
                .accounts
                .iter_mut()
                .find(|account| account.pubkey == withdraw.destination)
                .ok_or_eyre("destination account missing")?
                .pubkey = submitter_destination;
            assert_anchor_error(
                withdraw
                    .submitter
                    .store_transaction()
                    .pre_instruction(instruction, true)
                    .send()
                    .await
                    .expect_err("destination owned by the submitter"),
                ErrorCode::ConstraintTokenOwner.into(),
            );
            assert_eq!(withdraw.snapshot().await?, before);

            client.set_proxy_paused(true).send().await?;
            assert_anchor_error(
                withdraw
                    .submit_signed(intent)?
                    .send()
                    .await
                    .expect_err("Config paused"),
                evm_proxy::ProxyError::Paused.into(),
            );
            assert_eq!(withdraw.snapshot().await?, before);
            Ok(())
        })
        .await
}

#[tokio::test]
async fn withdraw_rejects_transfers_that_cannot_happen() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    let client = &deployment.client;
    deployment
        .with_evm_proxy_config(&[], async {
            let withdraw = WithdrawFixture::new(deployment).await?;
            client.set_proxy_paused(false).send().await?;
            client
                .set_proxy_chain_allowed(withdraw.domain.chain_id, true)
                .send()
                .await?;
            let (token_2022_mint, _) = deployment
                .create_unregistered_mint_with_program(&withdraw.proxy, &spl_token_2022::ID)
                .await?;
            let valid = withdraw.intent(0, AMOUNT).await?;
            let before = withdraw.snapshot().await?;
            for (reason, intent, expected) in [
                (
                    "amount above the balance",
                    Withdraw {
                        amount: BALANCE + 1,
                        ..valid
                    },
                    TokenError::InsufficientFunds,
                ),
                (
                    "decimals other than the mint's",
                    Withdraw {
                        decimals: Deployment::UNREGISTERED_MINT_DECIMALS + 1,
                        ..valid
                    },
                    TokenError::MintDecimalsMismatch,
                ),
            ] {
                assert_custom_error(
                    withdraw
                        .submit_signed(intent)?
                        .send()
                        .await
                        .expect_err(reason),
                    expected as u32,
                );
                assert_eq!(withdraw.snapshot().await?, before, "{reason}");
            }
            for (reason, intent, expected) in [
                (
                    "zero amount",
                    Withdraw { amount: 0, ..valid },
                    evm_proxy::ProxyError::EmptyWithdrawal.into(),
                ),
                (
                    "recipient is the proxy",
                    Withdraw {
                        recipient: withdraw.proxy,
                        ..valid
                    },
                    evm_proxy::ProxyError::EmptyWithdrawal.into(),
                ),
                (
                    "recipient without a token account",
                    Withdraw {
                        recipient: Pubkey::new_unique(),
                        ..valid
                    },
                    ErrorCode::AccountNotInitialized.into(),
                ),
                (
                    "Token-2022 mint",
                    Withdraw {
                        mint: token_2022_mint,
                        ..valid
                    },
                    ErrorCode::AccountOwnedByWrongProgram.into(),
                ),
            ] {
                assert_anchor_error(
                    withdraw
                        .submit_signed(intent)?
                        .send()
                        .await
                        .expect_err(reason),
                    expected,
                );
                assert_eq!(withdraw.snapshot().await?, before, "{reason}");
            }
            Ok(())
        })
        .await
}

/// An [`IntentFixture`] whose submitter also holds
/// [`REFERRAL_FUNDING_LAMPORTS`] for the Store accounts of two
/// registrations.
struct SetReferralCodeFixture {
    fixture: IntentFixture,
}

impl Deref for SetReferralCodeFixture {
    type Target = IntentFixture;

    fn deref(&self) -> &IntentFixture {
        &self.fixture
    }
}

impl SetReferralCodeFixture {
    async fn new(deployment: &Deployment) -> eyre::Result<Self> {
        let fixture = IntentFixture::new(deployment).await?;
        deployment
            .client
            .transfer(&fixture.submitter.payer(), REFERRAL_FUNDING_LAMPORTS)?
            .send()
            .await?;
        Ok(Self { fixture })
    }

    async fn intent(
        &self,
        nonce: u64,
        code: [u8; REFERRAL_CODE_LEN],
    ) -> eyre::Result<SetReferralCode> {
        Ok(SetReferralCode {
            proxy_account: self.proxy,
            code,
            nonce,
            deadline: self.deadline().await?,
        })
    }

    fn submit(
        &self,
        intent: SetReferralCode,
        (signature, recovery_id): ([u8; 64], u8),
    ) -> eyre::Result<TransactionBuilder<'_, SignerRef>> {
        Ok(self.submitter.set_proxy_referral_code(
            &self.domain.store,
            self.domain.chain_id,
            intent,
            signature,
            recovery_id,
        )?)
    }

    fn submit_signed(
        &self,
        intent: SetReferralCode,
    ) -> eyre::Result<TransactionBuilder<'_, SignerRef>> {
        self.submit(intent, self.sign(&intent))
    }

    fn user(&self) -> Pubkey {
        self.submitter
            .find_user_address(&self.domain.store, &self.proxy)
    }

    fn referral_code(&self, code: [u8; REFERRAL_CODE_LEN]) -> Pubkey {
        self.submitter
            .find_referral_code_address(&self.domain.store, code)
    }

    /// The proxy, User and `code` accounts.
    async fn snapshot(&self, code: [u8; REFERRAL_CODE_LEN]) -> eyre::Result<Vec<Option<Account>>> {
        Ok(self
            .submitter
            .rpc()
            .get_multiple_accounts(&[self.proxy, self.user(), self.referral_code(code)])
            .await?)
    }
}

#[tokio::test]
async fn set_referral_code_registers_the_signed_code() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    let client = &deployment.client;
    deployment
        .with_evm_proxy_config(&[], async {
            let registration = SetReferralCodeFixture::new(deployment).await?;
            client.set_proxy_paused(false).send().await?;
            client
                .set_proxy_chain_allowed(registration.domain.chain_id, true)
                .send()
                .await?;

            let proxy_lamports = client.rpc().get_balance(&registration.proxy).await?;
            let intent = registration.intent(0, REGISTERED_CODE).await?;
            let signature = send(registration.submit_signed(intent)?).await?;
            let code_address = registration.referral_code(REGISTERED_CODE);
            let user = client.user(&registration.user()).await?;
            assert_eq!(user.referral.code, code_address);
            let code = client
                .account::<ZeroCopy<ReferralCodeV2>>(&code_address)
                .await?
                .ok_or_eyre("referral code account missing")?
                .0;
            assert_eq!((code.owner, code.code), (registration.proxy, REGISTERED_CODE));
            let emitted = events(&registration.submitter, signature).await?;
            let [EvmProxyCPIEvent::IntentConsumed(consumed), EvmProxyCPIEvent::ReferralCodeSet(set)] =
                emitted.as_slice()
            else {
                eyre::bail!(
                    "expected IntentConsumed and ReferralCodeSet CPI events, got {emitted:?}"
                );
            };
            assert_eq!(
                (consumed.proxy, consumed.nonce),
                (registration.proxy, intent.nonce)
            );
            assert!(matches!(consumed.kind, IntentKind::SetReferralCode));
            assert_eq!(
                (set.proxy, set.nonce, set.code),
                (registration.proxy, intent.nonce, REGISTERED_CODE)
            );
            let proxy = client.rpc().get_account(&registration.proxy).await?;
            assert_eq!(
                evm_proxy::Proxy::try_deserialize(&mut proxy.data.as_slice())?.next_nonce,
                intent.nonce + 1
            );
            assert_eq!(proxy.lamports, proxy_lamports);

            let prefunded = SetReferralCodeFixture::new(deployment).await?;
            let code_address = prefunded.referral_code(PREFUNDED_CODE);
            let minimum = client
                .rpc()
                .get_minimum_balance_for_rent_exemption(evm_proxy::STORE_REFERRAL_CODE_SPACE)
                .await?;
            assert!(PARTIAL_PREFUND_LAMPORTS < minimum);
            client
                .transfer(&code_address, PARTIAL_PREFUND_LAMPORTS)?
                .send()
                .await?;
            let proxy_lamports = client.rpc().get_balance(&prefunded.proxy).await?;
            prefunded
                .submit_signed(prefunded.intent(0, PREFUNDED_CODE).await?)?
                .send()
                .await?;
            assert_eq!(client.rpc().get_balance(&code_address).await?, minimum);
            assert_eq!(
                client.rpc().get_balance(&prefunded.proxy).await?,
                proxy_lamports
            );
            Ok(())
        })
        .await
}

#[tokio::test]
async fn set_referral_code_rejects_used_codes_and_bad_requests() -> eyre::Result<()> {
    use solana_sdk::system_instruction::SystemError;

    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    let client = &deployment.client;
    deployment
        .with_evm_proxy_config(&[], async {
            let registration = SetReferralCodeFixture::new(deployment).await?;
            client.set_proxy_paused(false).send().await?;
            client
                .set_proxy_chain_allowed(registration.domain.chain_id, true)
                .send()
                .await?;

            let store_user = deployment.funded_client().await?;
            store_user.prepare_user(&deployment.store)?.send().await?;
            store_user
                .initialize_referral_code(&deployment.store, STORE_USER_CODE)?
                .send()
                .await?;
            let before = registration.snapshot(STORE_USER_CODE).await?;
            assert_custom_error(
                registration
                    .submit_signed(registration.intent(0, STORE_USER_CODE).await?)?
                    .send()
                    .await
                    .expect_err("code registered by a Store user"),
                SystemError::AccountAlreadyInUse as u32,
            );
            assert_eq!(registration.snapshot(STORE_USER_CODE).await?, before);

            let intent = registration.intent(0, SUBMITTED_CODE).await?;
            let before = registration.snapshot(SUBMITTED_CODE).await?;
            assert_anchor_error(
                registration
                    .submit(
                        intent,
                        registration.sign(&SetReferralCode {
                            code: SIGNED_CODE,
                            ..intent
                        }),
                    )?
                    .send()
                    .await
                    .expect_err("signed for another code"),
                evm_proxy::ProxyError::InvalidSignature.into(),
            );
            assert_eq!(registration.snapshot(SUBMITTED_CODE).await?, before);

            client.set_proxy_paused(true).send().await?;
            assert_anchor_error(
                registration
                    .submit_signed(intent)?
                    .send()
                    .await
                    .expect_err("Config paused"),
                evm_proxy::ProxyError::Paused.into(),
            );
            assert_eq!(registration.snapshot(SUBMITTED_CODE).await?, before);

            client.set_proxy_paused(false).send().await?;
            registration.submit_signed(intent)?.send().await?;
            let before = registration.snapshot(SECOND_CODE).await?;
            assert_anchor_error(
                registration
                    .submit_signed(registration.intent(1, SECOND_CODE).await?)?
                    .send()
                    .await
                    .expect_err("proxy already has a code"),
                CoreError::ReferralCodeHasBeenSet.into(),
            );
            assert_eq!(registration.snapshot(SECOND_CODE).await?, before);
            Ok(())
        })
        .await
}

/// An [`IntentFixture`] whose proxy spends the Vault's GT in the default GT
/// exchange window. The GT Verifier is funded and pays by default, and the
/// Vault holds [`VAULT_GT`] with the spender PDA as its GT delegate for
/// [`ALLOWANCE`]. Config records both Verifiers and the Vault, is unpaused and
/// allows the fixture chain.
struct GtBuybackFixture {
    fixture: IntentFixture,
    gt_verifier: SignerRef,
    gt_verifier_client: PolicyClient,
    sr_verifier: Keypair,
    vault: PolicyClient,
    spender: Pubkey,
    time_window_index: i64,
}

/// Signers, payer, Vault, window and Verifier-filled fields of one
/// RequestGtBuyback submission.
#[derive(Clone, Copy)]
struct Submission<'a> {
    gt_verifier: &'a dyn Signer,
    sr_verifier: &'a dyn Signer,
    vault: Pubkey,
    payer: &'a PolicyClient,
    sr_sequence: u64,
    quota_reference_slot: u64,
    time_window_index: i64,
    prepare_exchange_vault: bool,
}

impl Deref for GtBuybackFixture {
    type Target = IntentFixture;

    fn deref(&self) -> &IntentFixture {
        &self.fixture
    }
}

impl GtBuybackFixture {
    async fn new(deployment: &Deployment) -> eyre::Result<Self> {
        let fixture = IntentFixture::new(deployment).await?;
        let client = &deployment.client;
        let store = &deployment.store;
        let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
        keeper
            .gt_set_exchange_time_window(store, DEFAULT_GT_VAULT_TIME_WINDOW)
            .send()
            .await?;
        let gt_verifier = shared_signer(Keypair::new());
        client
            .transfer(&gt_verifier.pubkey(), NOMINEE_FUNDING_LAMPORTS)?
            .send()
            .await?;
        let gt_verifier_client = client.try_clone_with_payer(gt_verifier.clone())?;
        let vault = deployment.funded_client().await?;
        let spender = gmsol_sdk::pda::find_gt_spender_address(&evm_proxy::ID).0;
        vault.prepare_user(store)?.send().await?;
        keeper
            .mint_gt_reward(store, &vault.payer(), VAULT_GT)?
            .send()
            .await?;
        vault
            .set_gt_delegate(store, &spender, ALLOWANCE)?
            .send()
            .await?;
        let buyback = Self {
            fixture,
            gt_verifier,
            gt_verifier_client,
            sr_verifier: Keypair::new(),
            vault,
            spender,
            time_window_index: current_time_window_index(DEFAULT_GT_VAULT_TIME_WINDOW)?,
        };
        for (kind, address) in CONFIG_ADDRESS_KINDS
            .into_iter()
            .zip(buyback.config_addresses())
        {
            client
                .set_proxy_config_address(kind, address)
                .send()
                .await?;
        }
        client.set_proxy_paused(false).send().await?;
        client
            .set_proxy_chain_allowed(buyback.domain.chain_id, true)
            .send()
            .await?;
        Ok(buyback)
    }

    /// The GT Verifier, SR Verifier and Vault, in [`CONFIG_ADDRESS_KINDS`] order.
    fn config_addresses(&self) -> [Pubkey; CONFIG_ADDRESS_KINDS.len()] {
        [
            self.gt_verifier.pubkey(),
            self.sr_verifier.pubkey(),
            self.vault.payer(),
        ]
    }

    async fn intent(
        &self,
        nonce: u64,
        amount: u64,
        season_id: &str,
    ) -> eyre::Result<RequestGtBuyback> {
        Ok(RequestGtBuyback {
            proxy_account: self.proxy,
            amount,
            decimals: Deployment::GT_DECIMALS,
            season_id: season_id.to_owned(),
            nonce,
            deadline: self.deadline().await?,
        })
    }

    /// The fixture's Verifiers, Vault and window, with the GT Verifier paying.
    fn submission(&self) -> Submission<'_> {
        Submission {
            gt_verifier: &*self.gt_verifier,
            sr_verifier: &self.sr_verifier,
            vault: self.vault.payer(),
            payer: &self.gt_verifier_client,
            sr_sequence: 0,
            quota_reference_slot: 0,
            time_window_index: self.time_window_index,
            prepare_exchange_vault: false,
        }
    }

    /// Submit `intent` as `submission` describes, signed by its payer and
    /// each distinct Verifier.
    async fn submit<'a>(
        &self,
        intent: RequestGtBuyback,
        (signature, recovery_id): ([u8; 64], u8),
        submission: Submission<'a>,
    ) -> eyre::Result<TransactionBuilder<'a, SignerRef>> {
        let hint = RequestGtBuybackHint::builder()
            .gt_verifier(submission.gt_verifier.pubkey())
            .sr_verifier(submission.sr_verifier.pubkey())
            .vault(submission.vault)
            .time_window_index(submission.time_window_index)
            .time_window(DEFAULT_GT_VAULT_TIME_WINDOW)
            .build();
        let mut transaction = submission
            .payer
            .request_proxy_gt_buyback(
                &self.domain.store,
                self.domain.chain_id,
                intent,
                signature,
                recovery_id,
                submission.sr_sequence,
                submission.quota_reference_slot,
                submission.prepare_exchange_vault,
                Some(hint),
            )
            .await?;
        let mut signers = vec![submission.payer.payer()];
        for signer in [submission.gt_verifier, submission.sr_verifier] {
            if !signers.contains(&signer.pubkey()) {
                signers.push(signer.pubkey());
                transaction = transaction.signer(signer);
            }
        }
        Ok(transaction)
    }

    async fn submit_signed<'a>(
        &self,
        intent: RequestGtBuyback,
        submission: Submission<'a>,
    ) -> eyre::Result<TransactionBuilder<'a, SignerRef>> {
        let signature = self.sign(&intent);
        self.submit(intent, signature, submission).await
    }

    fn vault_user(&self) -> Pubkey {
        self.vault
            .find_user_address(&self.domain.store, &self.vault.payer())
    }

    fn exchange_vault(&self) -> Pubkey {
        self.vault.find_gt_exchange_vault_address(
            &self.domain.store,
            self.time_window_index,
            DEFAULT_GT_VAULT_TIME_WINDOW,
        )
    }

    fn exchange(&self) -> Pubkey {
        self.vault
            .find_gt_exchange_address(&self.exchange_vault(), &self.vault.payer())
    }

    /// The GT in the window's GtExchangeVault, zero before Store prepares it.
    async fn exchange_vault_amount(&self) -> eyre::Result<u64> {
        Ok(self
            .vault
            .account::<ZeroCopy<GtExchangeVault>>(&self.exchange_vault())
            .await?
            .map_or(0, |vault| vault.0.amount))
    }

    async fn read_exchange(&self) -> eyre::Result<GtExchange> {
        Ok(self
            .vault
            .account::<ZeroCopy<GtExchange>>(&self.exchange())
            .await?
            .ok_or_eyre("GtExchange missing")?
            .0)
    }

    /// The proxy, Vault User, GtExchangeVault and GtExchange accounts.
    async fn snapshot(&self) -> eyre::Result<Vec<Option<Account>>> {
        Ok(self
            .submitter
            .rpc()
            .get_multiple_accounts(&[
                self.proxy,
                self.vault_user(),
                self.exchange_vault(),
                self.exchange(),
            ])
            .await?)
    }

    /// Check that `signature` emitted exactly the IntentConsumed and
    /// GtBuybackRequested events of `intent` submitted as `submission`.
    async fn assert_requested(
        &self,
        signature: WithSlot<Signature>,
        intent: &RequestGtBuyback,
        submission: Submission<'_>,
    ) -> eyre::Result<()> {
        let emitted = events(&self.submitter, signature).await?;
        let [EvmProxyCPIEvent::IntentConsumed(consumed), EvmProxyCPIEvent::GtBuybackRequested(requested)] =
            emitted.as_slice()
        else {
            eyre::bail!(
                "expected IntentConsumed and GtBuybackRequested CPI events, got {emitted:?}"
            );
        };
        assert_eq!((consumed.proxy, consumed.nonce), (self.proxy, intent.nonce));
        assert!(matches!(consumed.kind, IntentKind::RequestGtBuyback));
        assert_eq!(
            (
                requested.proxy,
                requested.evm_address,
                requested.nonce,
                requested.amount,
                requested.season_id.as_str(),
                requested.sr_sequence,
                requested.quota_reference_slot,
            ),
            (
                self.proxy,
                owner_address(&self.owner),
                intent.nonce,
                intent.amount,
                intent.season_id.as_str(),
                submission.sr_sequence,
                submission.quota_reference_slot,
            )
        );
        assert_eq!(
            (
                requested.exchange_vault,
                requested.gt_verifier,
                requested.sr_verifier
            ),
            (
                self.exchange_vault(),
                submission.gt_verifier.pubkey(),
                submission.sr_verifier.pubkey()
            )
        );
        Ok(())
    }
}

/// `proxy` with its `next_nonce` and `gt_quota_spent` replaced.
fn with_proxy_counters(mut proxy: Account, next_nonce: u64, gt_quota_spent: u64) -> Account {
    for (offset, value) in [
        (
            std::mem::offset_of!(evm_proxy::Proxy, next_nonce),
            next_nonce,
        ),
        (
            std::mem::offset_of!(evm_proxy::Proxy, gt_quota_spent),
            gt_quota_spent,
        ),
    ] {
        let start = evm_proxy::Proxy::DISCRIMINATOR.len() + offset;
        proxy.data[start..start + std::mem::size_of::<u64>()].copy_from_slice(&value.to_le_bytes());
    }
    proxy
}

#[tokio::test]
async fn gt_buyback_spends_the_signed_amount_into_the_window_exchange() -> eyre::Result<()> {
    let _window_guard = GT_EXCHANGE_WINDOW_LOCK.lock().await;
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    deployment
        .with_evm_proxy_config(&[], async {
            let buyback = GtBuybackFixture::new(deployment).await?;
            let rpc = buyback.submitter.rpc();
            let payer = &buyback.submitter;
            let proxy = rpc.get_account(&buyback.proxy).await?;
            let exchange_vault_amount = buyback.exchange_vault_amount().await?;
            assert!(rpc
                .get_account_with_commitment(&buyback.exchange(), CommitmentConfig::processed())
                .await?
                .value
                .is_none());
            let payer_lamports = rpc.get_balance(&payer.payer()).await?;

            let first = buyback.intent(0, FIRST_AMOUNT, NON_ASCII_SEASON_ID).await?;
            let submission = Submission {
                payer,
                sr_sequence: u64::MAX,
                quota_reference_slot: 0,
                prepare_exchange_vault: true,
                ..buyback.submission()
            };
            let signature = send(buyback.submit_signed(first.clone(), submission).await?).await?;
            let user = buyback.vault.user(&buyback.vault_user()).await?;
            assert_eq!(
                (user.gt.amount, user.gt.allowance),
                (VAULT_GT - FIRST_AMOUNT, ALLOWANCE - FIRST_AMOUNT)
            );
            let exchange = buyback.read_exchange().await?;
            assert_eq!(exchange.amount, FIRST_AMOUNT);
            assert_eq!(
                buyback.exchange_vault_amount().await?,
                exchange_vault_amount + FIRST_AMOUNT
            );
            assert_eq!(exchange.rent_receiver, payer.payer());
            let exchange_lamports = rpc.get_balance(&buyback.exchange()).await?;
            assert!(payer_lamports - rpc.get_balance(&payer.payer()).await? >= exchange_lamports);
            let proxy = with_proxy_counters(proxy, first.nonce + 1, FIRST_AMOUNT);
            assert_eq!(rpc.get_account(&buyback.proxy).await?, proxy);
            buyback
                .assert_requested(signature, &first, submission)
                .await?;

            let second = buyback.intent(1, SECOND_AMOUNT, "").await?;
            let submission = Submission {
                sr_sequence: 0,
                quota_reference_slot: u64::MAX,
                ..buyback.submission()
            };
            let signature = send(buyback.submit_signed(second.clone(), submission).await?).await?;
            let exchange = buyback.read_exchange().await?;
            assert_eq!(
                (exchange.amount, exchange.rent_receiver),
                (FIRST_AMOUNT + SECOND_AMOUNT, payer.payer())
            );
            assert_eq!(
                rpc.get_balance(&buyback.exchange()).await?,
                exchange_lamports
            );
            assert_eq!(
                rpc.get_account(&buyback.proxy).await?,
                with_proxy_counters(proxy, second.nonce + 1, FIRST_AMOUNT + SECOND_AMOUNT)
            );
            buyback
                .assert_requested(signature, &second, submission)
                .await?;
            Ok(())
        })
        .await
}

#[tokio::test]
async fn gt_buyback_reads_the_hint_from_the_chain() -> eyre::Result<()> {
    let _window_guard = GT_EXCHANGE_WINDOW_LOCK.lock().await;
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    deployment
        .with_evm_proxy_config(&[], async {
            let buyback = GtBuybackFixture::new(deployment).await?;
            let intent = buyback.intent(0, FIRST_AMOUNT, SEASON_ID).await?;
            let (signature, recovery_id) = buyback.sign(&intent);
            let submission = Submission {
                prepare_exchange_vault: true,
                ..buyback.submission()
            };
            let transaction = submission
                .payer
                .request_proxy_gt_buyback(
                    &buyback.domain.store,
                    buyback.domain.chain_id,
                    intent.clone(),
                    signature,
                    recovery_id,
                    submission.sr_sequence,
                    submission.quota_reference_slot,
                    submission.prepare_exchange_vault,
                    None,
                )
                .await?
                .signer(submission.sr_verifier);
            let signature = send(transaction).await?;
            buyback
                .assert_requested(signature, &intent, submission)
                .await?;
            Ok(())
        })
        .await
}

#[tokio::test]
async fn gt_buyback_requires_the_recorded_verifiers_and_vault() -> eyre::Result<()> {
    let _window_guard = GT_EXCHANGE_WINDOW_LOCK.lock().await;
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    deployment
        .with_evm_proxy_config(&[], async {
            let buyback = GtBuybackFixture::new(deployment).await?;
            let store = &deployment.store;
            let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
            let other_owner = deployment.funded_client().await?;
            other_owner.prepare_user(store)?.send().await?;
            keeper
                .mint_gt_reward(store, &other_owner.payer(), VAULT_GT)?
                .send()
                .await?;
            other_owner
                .set_gt_delegate(store, &buyback.spender, ALLOWANCE)?
                .send()
                .await?;
            let fresh = Keypair::new();
            let intent = buyback.intent(0, FIRST_AMOUNT, SEASON_ID).await?;
            let before = buyback.snapshot().await?;
            let recorded = buyback.submission();
            for (reason, submission, expected) in [
                (
                    "fresh GT Verifier",
                    Submission {
                        gt_verifier: &fresh,
                        ..recorded
                    },
                    evm_proxy::ProxyError::NotGtVerifier,
                ),
                (
                    "fresh SR Verifier",
                    Submission {
                        sr_verifier: &fresh,
                        ..recorded
                    },
                    evm_proxy::ProxyError::NotSrVerifier,
                ),
                (
                    "swapped Verifiers",
                    Submission {
                        gt_verifier: recorded.sr_verifier,
                        sr_verifier: recorded.gt_verifier,
                        ..recorded
                    },
                    evm_proxy::ProxyError::NotGtVerifier,
                ),
                (
                    "another owner as the Vault",
                    Submission {
                        vault: other_owner.payer(),
                        ..recorded
                    },
                    evm_proxy::ProxyError::VaultMismatch,
                ),
            ] {
                assert_anchor_error(
                    buyback
                        .submit_signed(intent.clone(), submission)
                        .await?
                        .send()
                        .await
                        .expect_err(reason),
                    expected.into(),
                );
                assert_eq!(buyback.snapshot().await?, before, "{reason}");
            }
            Ok(())
        })
        .await
}

#[tokio::test]
async fn gt_buyback_fails_until_config_records_all_three() -> eyre::Result<()> {
    let _window_guard = GT_EXCHANGE_WINDOW_LOCK.lock().await;
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    let client = &deployment.client;
    deployment
        .with_evm_proxy_config(&[], async {
            let buyback = GtBuybackFixture::new(deployment).await?;
            let intent = buyback.intent(0, FIRST_AMOUNT, SEASON_ID).await?;
            let before = buyback.snapshot().await?;
            for (kind, address) in CONFIG_ADDRESS_KINDS
                .into_iter()
                .zip(buyback.config_addresses())
            {
                client.clear_proxy_config_address(kind).send().await?;
                assert_anchor_error(
                    buyback
                        .submit_signed(intent.clone(), buyback.submission())
                        .await?
                        .send()
                        .await
                        .expect_err("Config lacks a GT buyback address"),
                    evm_proxy::ProxyError::GtBuybackNotConfigured.into(),
                );
                assert_eq!(buyback.snapshot().await?, before, "{kind:?}");
                client
                    .set_proxy_config_address(kind, address)
                    .send()
                    .await?;
            }
            Ok(())
        })
        .await
}

#[tokio::test]
async fn gt_buyback_rejects_zero_disallowed_and_unprepared_spends() -> eyre::Result<()> {
    let _window_guard = GT_EXCHANGE_WINDOW_LOCK.lock().await;
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    deployment
        .with_evm_proxy_config(&[], async {
            let buyback = GtBuybackFixture::new(deployment).await?;
            let store = &deployment.store;
            deployment
                .user_client(Deployment::DEFAULT_KEEPER)?
                .prepare_gt_exchange_vault_with_time_window_index(
                    store,
                    buyback.time_window_index,
                    DEFAULT_GT_VAULT_TIME_WINDOW,
                )
                .send()
                .await?;
            let before = buyback.snapshot().await?;
            for (reason, amount, expected) in [
                (
                    "zero amount",
                    0,
                    evm_proxy::ProxyError::EmptyGtBuyback.into(),
                ),
                (
                    "amount above the allowance",
                    ALLOWANCE + 1,
                    CoreError::InvalidArgument.into(),
                ),
            ] {
                assert_anchor_error(
                    buyback
                        .submit_signed(
                            buyback.intent(0, amount, SEASON_ID).await?,
                            buyback.submission(),
                        )
                        .await?
                        .send()
                        .await
                        .expect_err(reason),
                    expected,
                );
                assert_eq!(buyback.snapshot().await?, before, "{reason}");
            }

            let intent = buyback.intent(0, FIRST_AMOUNT, SEASON_ID).await?;
            let previous_index = buyback.time_window_index - 1;
            let previous_exchange_vault = buyback.vault.find_gt_exchange_vault_address(
                store,
                previous_index,
                DEFAULT_GT_VAULT_TIME_WINDOW,
            );
            assert!(buyback
                .submitter
                .rpc()
                .get_account_with_commitment(
                    &previous_exchange_vault,
                    CommitmentConfig::processed()
                )
                .await?
                .value
                .is_none());
            assert_anchor_error(
                buyback
                    .submit_signed(
                        intent.clone(),
                        Submission {
                            time_window_index: previous_index,
                            ..buyback.submission()
                        },
                    )
                    .await?
                    .send()
                    .await
                    .expect_err("window without a GtExchangeVault"),
                ErrorCode::AccountOwnedByWrongProgram.into(),
            );
            assert_eq!(buyback.snapshot().await?, before);

            for (reason, delegate, allowance) in [
                ("delegate cleared", Pubkey::default(), 0),
                ("another delegate", Pubkey::new_unique(), ALLOWANCE),
            ] {
                buyback
                    .vault
                    .set_gt_delegate(store, &delegate, allowance)?
                    .send()
                    .await?;
                let before = buyback.snapshot().await?;
                assert_anchor_error(
                    buyback
                        .submit_signed(intent.clone(), buyback.submission())
                        .await?
                        .send()
                        .await
                        .expect_err(reason),
                    CoreError::PermissionDenied.into(),
                );
                assert_eq!(buyback.snapshot().await?, before, "{reason}");
            }
            Ok(())
        })
        .await
}

#[tokio::test]
async fn gt_buyback_binds_signed_fields_and_shared_checks() -> eyre::Result<()> {
    let _window_guard = GT_EXCHANGE_WINDOW_LOCK.lock().await;
    let deployment = current_deployment().await?;
    let _accounts = deployment.use_accounts().await?;
    let client = &deployment.client;
    deployment
        .with_evm_proxy_config(&[], async {
            let buyback = GtBuybackFixture::new(deployment).await?;
            let chain_id = buyback.domain.chain_id;
            let intent = buyback.intent(0, FIRST_AMOUNT, SEASON_ID).await?;
            let before = buyback.snapshot().await?;

            client.set_proxy_paused(true).send().await?;
            assert_anchor_error(
                buyback
                    .submit_signed(intent.clone(), buyback.submission())
                    .await?
                    .send()
                    .await
                    .expect_err("Config paused"),
                evm_proxy::ProxyError::Paused.into(),
            );
            assert_eq!(buyback.snapshot().await?, before);
            client.set_proxy_paused(false).send().await?;

            client
                .set_proxy_chain_allowed(chain_id, false)
                .send()
                .await?;
            assert_anchor_error(
                buyback
                    .submit_signed(intent.clone(), buyback.submission())
                    .await?
                    .send()
                    .await
                    .expect_err("chain is not allowed"),
                evm_proxy::ProxyError::ChainNotAllowed.into(),
            );
            assert_eq!(buyback.snapshot().await?, before);
            client
                .set_proxy_chain_allowed(chain_id, true)
                .send()
                .await?;

            let expired = RequestGtBuyback {
                deadline: intent.deadline - INTENT_VALIDITY_SECONDS - 1,
                ..intent.clone()
            };
            let future = buyback.intent(1, FIRST_AMOUNT, SEASON_ID).await?;
            let other_decimals = RequestGtBuyback {
                decimals: Deployment::GT_DECIMALS + 1,
                ..intent.clone()
            };
            for (reason, submitted, signed, expected) in [
                (
                    "expired deadline",
                    expired.clone(),
                    expired,
                    evm_proxy::ProxyError::InvalidDeadline,
                ),
                (
                    "signed and submitted decimals other than Store's",
                    other_decimals.clone(),
                    other_decimals.clone(),
                    evm_proxy::ProxyError::GtDecimalsMismatch,
                ),
                (
                    "submitted decimals other than Store's",
                    other_decimals.clone(),
                    intent.clone(),
                    evm_proxy::ProxyError::GtDecimalsMismatch,
                ),
                (
                    "signed decimals other than Store's",
                    intent.clone(),
                    other_decimals,
                    evm_proxy::ProxyError::InvalidSignature,
                ),
                (
                    "submitted another amount",
                    RequestGtBuyback {
                        amount: SECOND_AMOUNT,
                        ..intent.clone()
                    },
                    intent.clone(),
                    evm_proxy::ProxyError::InvalidSignature,
                ),
                (
                    "submitted another season id",
                    RequestGtBuyback {
                        season_id: OTHER_SEASON_ID.to_owned(),
                        ..intent.clone()
                    },
                    intent.clone(),
                    evm_proxy::ProxyError::InvalidSignature,
                ),
                (
                    "future nonce",
                    future.clone(),
                    future,
                    evm_proxy::ProxyError::InvalidIntentNonce,
                ),
            ] {
                assert_anchor_error(
                    buyback
                        .submit(submitted, buyback.sign(&signed), buyback.submission())
                        .await?
                        .send()
                        .await
                        .expect_err(reason),
                    expected.into(),
                );
                assert_eq!(buyback.snapshot().await?, before, "{reason}");
            }
            Ok(())
        })
        .await
}
