//! EVM proxy Config operations and immutable initialization verification.

use std::{future::Future, ops::Deref};

use gmsol_evm_proxy_intent::{ChainId, GenesisHash};
use gmsol_programs::gmsol_evm_proxy::{
    accounts::Config,
    client::{accounts, args},
    types::ConfigAddressKind,
};
use gmsol_solana_utils::{
    client_traits::FromRpcClientWith, transaction_builder::TransactionBuilder, IntoAtomicGroup,
    ProgramExt,
};
use solana_sdk::{
    bpf_loader_upgradeable, instruction::Instruction, pubkey::Pubkey, signature::Signature,
    signer::Signer, system_program,
};

use crate::{
    builders::evm_proxy::{
        Cancel, EvmProxyProgram, RequestGtBuyback, RequestGtBuybackHint, SetReferralCode, Withdraw,
    },
    pda::find_proxy_config_address,
    Client,
};

/// Build the one-time Config initialization instruction.
pub fn create_config_instruction(
    program: &EvmProxyProgram,
    payer: Pubkey,
    upgrade_authority: Pubkey,
    store: Pubkey,
    genesis_hash: GenesisHash,
    first_admin: Pubkey,
) -> Instruction {
    let program_id = *program.id;
    program
        .anchor_instruction(args::CreateConfig { genesis_hash })
        .anchor_accounts(
            accounts::CreateConfig {
                payer,
                upgrade_authority,
                config: find_proxy_config_address(&program_id).0,
                proxy_program: program_id,
                program_data: bpf_loader_upgradeable::get_program_data_address(&program_id),
                store,
                first_admin,
                system_program: system_program::ID,
                event_authority: program.find_event_authority_address(),
                program: program_id,
            },
            false,
        )
        .build()
}

/// Build one current-admin chain allowlist mutation.
pub fn set_chain_allowed_instruction(
    program: &EvmProxyProgram,
    admin: Pubkey,
    chain_id: ChainId,
    allowed: bool,
) -> Instruction {
    let program_id = *program.id;
    program
        .anchor_instruction(args::SetChainAllowed { chain_id, allowed })
        .anchor_accounts(
            accounts::SetChainAllowed {
                admin,
                config: find_proxy_config_address(&program_id).0,
                event_authority: program.find_event_authority_address(),
                program: program_id,
            },
            false,
        )
        .build()
}

/// Build one current-admin pause mutation.
pub fn set_paused_instruction(
    program: &EvmProxyProgram,
    admin: Pubkey,
    paused: bool,
) -> Instruction {
    let program_id = *program.id;
    program
        .anchor_instruction(args::SetPaused { paused })
        .anchor_accounts(
            accounts::SetPaused {
                admin,
                config: find_proxy_config_address(&program_id).0,
                event_authority: program.find_event_authority_address(),
                program: program_id,
            },
            false,
        )
        .build()
}

/// Build a current-admin handover proposal or replacement, or a withdrawal
/// when `next_admin` is the current admin.
pub fn transfer_admin_instruction(
    program: &EvmProxyProgram,
    admin: Pubkey,
    next_admin: Pubkey,
) -> Instruction {
    let program_id = *program.id;
    program
        .anchor_instruction(args::TransferAdmin {})
        .anchor_accounts(
            accounts::TransferAdmin {
                admin,
                config: find_proxy_config_address(&program_id).0,
                next_admin,
                event_authority: program.find_event_authority_address(),
                program: program_id,
            },
            false,
        )
        .build()
}

/// Build pending-admin acceptance; the nominee must sign.
pub fn accept_admin_instruction(program: &EvmProxyProgram, next_admin: Pubkey) -> Instruction {
    let program_id = *program.id;
    program
        .anchor_instruction(args::AcceptAdmin {})
        .anchor_accounts(
            accounts::AcceptAdmin {
                next_admin,
                config: find_proxy_config_address(&program_id).0,
                event_authority: program.find_event_authority_address(),
                program: program_id,
            },
            false,
        )
        .build()
}

/// Build a current-admin record or replacement of the GT Verifier, the SR
/// Verifier or the Vault.
pub fn set_config_address_instruction(
    program: &EvmProxyProgram,
    admin: Pubkey,
    kind: ConfigAddressKind,
    address: Pubkey,
) -> Instruction {
    let program_id = *program.id;
    program
        .anchor_instruction(args::SetConfigAddress { kind })
        .anchor_accounts(
            accounts::SetConfigAddress {
                admin,
                config: find_proxy_config_address(&program_id).0,
                address,
                event_authority: program.find_event_authority_address(),
                program: program_id,
            },
            false,
        )
        .build()
}

/// Build a current-admin clear of the GT Verifier, the SR Verifier or the
/// Vault.
pub fn clear_config_address_instruction(
    program: &EvmProxyProgram,
    admin: Pubkey,
    kind: ConfigAddressKind,
) -> Instruction {
    let program_id = *program.id;
    program
        .anchor_instruction(args::ClearConfigAddress { kind })
        .anchor_accounts(
            accounts::ClearConfigAddress {
                admin,
                config: find_proxy_config_address(&program_id).0,
                event_authority: program.find_event_authority_address(),
                program: program_id,
            },
            false,
        )
        .build()
}

/// Config fields read after initialization confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigReadback {
    /// Immutable bound Store.
    pub store: Pubkey,
    /// Immutable supplied genesis hash.
    pub genesis_hash: GenesisHash,
    /// Admin observed at readback time; no handover history is verified.
    pub current_admin: Pubkey,
}

/// Confirmed initialization and its separate immutable-field verification.
#[derive(Debug)]
pub enum ConfigInitialization {
    /// Store and genesis hash matched; this does not verify admin handover history.
    ImmutableFieldsVerified {
        /// Confirmed creation signature.
        signature: Signature,
        /// Current admin observed at readback time.
        current_admin: Pubkey,
    },
    /// Creation was confirmed but immutable-field readback failed or mismatched.
    VerificationIncomplete {
        /// Confirmed signature to inspect before any further action.
        signature: Signature,
        /// Readback failure or mismatch.
        reason: String,
    },
}

fn verify_readback(
    signature: Signature,
    store: Pubkey,
    genesis_hash: GenesisHash,
    readback: crate::Result<ConfigReadback>,
) -> ConfigInitialization {
    let verified = readback.and_then(|account| {
        if account.store != store || account.genesis_hash != genesis_hash {
            Err(crate::Error::custom(
                "Config immutable fields differ from initialization",
            ))
        } else {
            Ok(account.current_admin)
        }
    });
    match verified {
        Ok(current_admin) => ConfigInitialization::ImmutableFieldsVerified {
            signature,
            current_admin,
        },
        Err(error) => ConfigInitialization::VerificationIncomplete {
            signature,
            reason: error.to_string(),
        },
    }
}

/// Client operations for this client's EVM proxy deployment.
pub trait EvmProxyOps<C> {
    /// Submit a signed Cancel as this client's payer.
    fn cancel_proxy_intent(
        &self,
        chain_id: ChainId,
        intent: gmsol_evm_proxy_intent::Cancel,
        signature: [u8; 64],
        recovery_id: u8,
    ) -> crate::Result<TransactionBuilder<'_, C>>;

    /// Submit a signed Withdraw as this client's payer.
    fn withdraw_from_proxy(
        &self,
        chain_id: ChainId,
        intent: gmsol_evm_proxy_intent::Withdraw,
        signature: [u8; 64],
        recovery_id: u8,
    ) -> crate::Result<TransactionBuilder<'_, C>>;

    /// Submit a signed SetReferralCode for `store` as this client's payer.
    fn set_proxy_referral_code(
        &self,
        store: &Pubkey,
        chain_id: ChainId,
        intent: gmsol_evm_proxy_intent::SetReferralCode,
        signature: [u8; 64],
        recovery_id: u8,
    ) -> crate::Result<TransactionBuilder<'_, C>>;

    /// Submit a Verifier-signed RequestGtBuyback for `store` with this client's
    /// payer as fee and rent payer; the caller adds the Verifiers' signers.
    /// Without `hint`, it is read from the chain.
    #[allow(clippy::too_many_arguments)]
    fn request_proxy_gt_buyback(
        &self,
        store: &Pubkey,
        chain_id: ChainId,
        intent: gmsol_evm_proxy_intent::RequestGtBuyback,
        signature: [u8; 64],
        recovery_id: u8,
        sr_sequence: u64,
        quota_reference_slot: u64,
        prepare_exchange_vault: bool,
        hint: Option<RequestGtBuybackHint>,
    ) -> impl Future<Output = crate::Result<TransactionBuilder<'_, C>>>;

    /// Change allowlist membership as this client's payer.
    fn set_proxy_chain_allowed(
        &self,
        chain_id: ChainId,
        allowed: bool,
    ) -> TransactionBuilder<'_, C>;

    /// Change the pause flag as this client's payer.
    fn set_proxy_paused(&self, paused: bool) -> TransactionBuilder<'_, C>;

    /// Nominate the next admin as this client's payer; nominating the payer
    /// withdraws the pending nomination.
    fn transfer_proxy_admin(&self, next_admin: Pubkey) -> TransactionBuilder<'_, C>;

    /// Accept a nomination with this client's payer as the nominee.
    fn accept_proxy_admin(&self) -> TransactionBuilder<'_, C>;

    /// Record or replace the GT Verifier, the SR Verifier or the Vault as
    /// this client's payer.
    fn set_proxy_config_address(
        &self,
        kind: ConfigAddressKind,
        address: Pubkey,
    ) -> TransactionBuilder<'_, C>;

    /// Clear the GT Verifier, the SR Verifier or the Vault as this client's
    /// payer.
    fn clear_proxy_config_address(&self, kind: ConfigAddressKind) -> TransactionBuilder<'_, C>;

    /// Decode the singleton Config.
    fn proxy_config_account(
        &self,
    ) -> impl Future<Output = crate::Result<gmsol_programs::gmsol_evm_proxy::accounts::Config>>;

    /// Read immutable Config fields and the currently observed admin.
    fn proxy_config(&self) -> impl Future<Output = crate::Result<ConfigReadback>>;

    /// Initialize once after a same-endpoint genesis check, then verify immutable fields.
    /// A readback failure retains the confirmed signature and never resends creation.
    fn initialize_proxy_config(
        &self,
        store: Pubkey,
        genesis_hash: GenesisHash,
        first_admin: Pubkey,
        upgrade_authority: &dyn Signer,
    ) -> impl Future<Output = crate::Result<ConfigInitialization>>;
}

fn evm_proxy_transaction<C: Deref<Target = impl Signer> + Clone>(
    client: &Client<C>,
    ix: Instruction,
) -> TransactionBuilder<'_, C> {
    client
        .program(ix.program_id)
        .transaction()
        .accounts(ix.accounts)
        .args(ix.data)
}

fn create_config_transaction<'a, C: Deref<Target = impl Signer> + Clone>(
    client: &'a Client<C>,
    store: Pubkey,
    genesis_hash: GenesisHash,
    first_admin: Pubkey,
    upgrade_authority: &'a dyn Signer,
) -> TransactionBuilder<'a, C> {
    let ix = create_config_instruction(
        client.evm_proxy_program_for_builders(),
        client.payer(),
        upgrade_authority.pubkey(),
        store,
        genesis_hash,
        first_admin,
    );
    let builder = evm_proxy_transaction(client, ix);
    if upgrade_authority.pubkey() == client.payer() {
        builder
    } else {
        builder.signer(upgrade_authority)
    }
}

impl<C: Deref<Target = impl Signer> + Clone> EvmProxyOps<C> for Client<C> {
    fn cancel_proxy_intent(
        &self,
        chain_id: ChainId,
        intent: gmsol_evm_proxy_intent::Cancel,
        signature: [u8; 64],
        recovery_id: u8,
    ) -> crate::Result<TransactionBuilder<'_, C>> {
        let ag = Cancel::builder()
            .program(self.evm_proxy_program_for_builders().clone())
            .payer(self.payer())
            .chain_id(chain_id)
            .intent(intent)
            .signature(signature)
            .recovery_id(recovery_id)
            .build()
            .into_atomic_group(&())?;
        Ok(self.store_transaction().pre_atomic_group(ag, true))
    }

    fn withdraw_from_proxy(
        &self,
        chain_id: ChainId,
        intent: gmsol_evm_proxy_intent::Withdraw,
        signature: [u8; 64],
        recovery_id: u8,
    ) -> crate::Result<TransactionBuilder<'_, C>> {
        let ag = Withdraw::builder()
            .program(self.evm_proxy_program_for_builders().clone())
            .payer(self.payer())
            .chain_id(chain_id)
            .intent(intent)
            .signature(signature)
            .recovery_id(recovery_id)
            .build()
            .into_atomic_group(&())?;
        Ok(self.store_transaction().pre_atomic_group(ag, true))
    }

    fn set_proxy_referral_code(
        &self,
        store: &Pubkey,
        chain_id: ChainId,
        intent: gmsol_evm_proxy_intent::SetReferralCode,
        signature: [u8; 64],
        recovery_id: u8,
    ) -> crate::Result<TransactionBuilder<'_, C>> {
        let ag = SetReferralCode::builder()
            .program(self.evm_proxy_program_for_builders().clone())
            .store_program(self.store_program_for_builders(store))
            .payer(self.payer())
            .chain_id(chain_id)
            .intent(intent)
            .signature(signature)
            .recovery_id(recovery_id)
            .build()
            .into_atomic_group(&())?;
        Ok(self.store_transaction().pre_atomic_group(ag, true))
    }

    async fn request_proxy_gt_buyback(
        &self,
        store: &Pubkey,
        chain_id: ChainId,
        intent: gmsol_evm_proxy_intent::RequestGtBuyback,
        signature: [u8; 64],
        recovery_id: u8,
        sr_sequence: u64,
        quota_reference_slot: u64,
        prepare_exchange_vault: bool,
        hint: Option<RequestGtBuybackHint>,
    ) -> crate::Result<TransactionBuilder<'_, C>> {
        let ix = RequestGtBuyback::builder()
            .program(self.evm_proxy_program_for_builders().clone())
            .store_program(self.store_program_for_builders(store))
            .payer(self.payer())
            .chain_id(chain_id)
            .intent(intent)
            .signature(signature)
            .recovery_id(recovery_id)
            .sr_sequence(sr_sequence)
            .quota_reference_slot(quota_reference_slot)
            .prepare_exchange_vault(prepare_exchange_vault)
            .build();
        let hint = match hint {
            Some(hint) => hint,
            None => RequestGtBuybackHint::from_rpc_client_with(&ix, self.rpc()).await?,
        };
        let ag = ix.into_atomic_group(&hint)?;
        Ok(self.store_transaction().pre_atomic_group(ag, true))
    }

    fn set_proxy_chain_allowed(
        &self,
        chain_id: ChainId,
        allowed: bool,
    ) -> TransactionBuilder<'_, C> {
        evm_proxy_transaction(
            self,
            set_chain_allowed_instruction(
                self.evm_proxy_program_for_builders(),
                self.payer(),
                chain_id,
                allowed,
            ),
        )
    }

    fn set_proxy_paused(&self, paused: bool) -> TransactionBuilder<'_, C> {
        evm_proxy_transaction(
            self,
            set_paused_instruction(self.evm_proxy_program_for_builders(), self.payer(), paused),
        )
    }

    fn transfer_proxy_admin(&self, next_admin: Pubkey) -> TransactionBuilder<'_, C> {
        evm_proxy_transaction(
            self,
            transfer_admin_instruction(
                self.evm_proxy_program_for_builders(),
                self.payer(),
                next_admin,
            ),
        )
    }

    fn accept_proxy_admin(&self) -> TransactionBuilder<'_, C> {
        evm_proxy_transaction(
            self,
            accept_admin_instruction(self.evm_proxy_program_for_builders(), self.payer()),
        )
    }

    fn set_proxy_config_address(
        &self,
        kind: ConfigAddressKind,
        address: Pubkey,
    ) -> TransactionBuilder<'_, C> {
        evm_proxy_transaction(
            self,
            set_config_address_instruction(
                self.evm_proxy_program_for_builders(),
                self.payer(),
                kind,
                address,
            ),
        )
    }

    fn clear_proxy_config_address(&self, kind: ConfigAddressKind) -> TransactionBuilder<'_, C> {
        evm_proxy_transaction(
            self,
            clear_config_address_instruction(
                self.evm_proxy_program_for_builders(),
                self.payer(),
                kind,
            ),
        )
    }

    async fn proxy_config_account(
        &self,
    ) -> crate::Result<gmsol_programs::gmsol_evm_proxy::accounts::Config> {
        let program_id = *self.evm_proxy_program_for_builders().id;
        let address = find_proxy_config_address(&program_id).0;
        let account = self
            .rpc()
            .get_account(&address)
            .await
            .map_err(crate::Error::custom)?;
        if account.owner != program_id {
            return Err(crate::Error::custom("Config has the wrong owner"));
        }
        crate::utils::zero_copy::try_deserialize::<Config>(&account.data).map_err(Into::into)
    }

    async fn proxy_config(&self) -> crate::Result<ConfigReadback> {
        let config = self.proxy_config_account().await?;
        Ok(ConfigReadback {
            store: config.store,
            genesis_hash: config.genesis_hash,
            current_admin: config.admin,
        })
    }

    async fn initialize_proxy_config(
        &self,
        store: Pubkey,
        genesis_hash: GenesisHash,
        first_admin: Pubkey,
        upgrade_authority: &dyn Signer,
    ) -> crate::Result<ConfigInitialization> {
        let actual = self
            .rpc()
            .get_genesis_hash()
            .await
            .map_err(crate::Error::custom)?;
        if actual.to_bytes() != genesis_hash {
            return Err(crate::Error::custom(
                "supplied genesis hash differs from RPC",
            ));
        }
        let signature =
            create_config_transaction(self, store, genesis_hash, first_admin, upgrade_authority)
                .send()
                .await?;
        Ok(verify_readback(
            signature,
            store,
            genesis_hash,
            self.proxy_config().await,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gmsol_solana_utils::cluster::Cluster;
    use solana_sdk::{hash::Hash, signature::Keypair};

    use gmsol_programs::gmsol_store::accounts::ReferralCodeV2;

    use super::*;
    use crate::{
        builders::StoreProgram,
        client::ClientOptions,
        pda::{find_event_authority_address, find_proxy_config_address},
    };

    const GENESIS_HASH: GenesisHash = [5; 32];
    const OTHER_GENESIS_HASH: GenesisHash = [7; 32];
    const CHAIN_ID: ChainId = [1; 32];

    #[test]
    fn immutable_verification_reports_observed_admin_without_a_handover_claim() {
        let signature = Signature::new_unique();
        let store = Pubkey::new_unique();
        let genesis_hash = GENESIS_HASH;
        let current_admin = Pubkey::new_unique();
        let result = verify_readback(
            signature,
            store,
            genesis_hash,
            Ok(ConfigReadback {
                store,
                genesis_hash,
                current_admin,
            }),
        );
        assert!(
            matches!(result, ConfigInitialization::ImmutableFieldsVerified {
            signature: actual_signature, current_admin: actual_admin,
        } if actual_signature == signature && actual_admin == current_admin)
        );
    }

    #[test]
    fn immutable_mismatch_preserves_confirmed_signature() {
        let signature = Signature::new_unique();
        let store = Pubkey::new_unique();
        let genesis_hash = GENESIS_HASH;
        let current_admin = Pubkey::new_unique();
        for readback in [
            ConfigReadback {
                store: Pubkey::new_unique(),
                genesis_hash,
                current_admin,
            },
            ConfigReadback {
                store,
                genesis_hash: OTHER_GENESIS_HASH,
                current_admin,
            },
        ] {
            let result = verify_readback(signature, store, genesis_hash, Ok(readback));
            assert!(
                matches!(result, ConfigInitialization::VerificationIncomplete {
                signature: actual_signature, ..
            } if actual_signature == signature)
            );
        }
    }

    #[test]
    fn readback_failure_preserves_confirmed_signature() {
        let signature = Signature::new_unique();
        let result = verify_readback(
            signature,
            Pubkey::new_unique(),
            GENESIS_HASH,
            Err(crate::Error::custom("Config readback unavailable")),
        );
        assert!(
            matches!(result, ConfigInitialization::VerificationIncomplete {
            signature: actual_signature, ..
        } if actual_signature == signature)
        );
    }

    #[test]
    fn config_builders_bind_selected_program_and_cpi_event_accounts() {
        const CREATE_CONFIG_EVENT_AUTHORITY_INDEX: usize = 8;
        const POLICY_EVENT_AUTHORITY_INDEX: usize = 2;
        const TRANSFER_ADMIN_EVENT_AUTHORITY_INDEX: usize = 3;
        const SET_CONFIG_ADDRESS_EVENT_AUTHORITY_INDEX: usize = 3;
        const SET_CONFIG_ADDRESS_ADDRESS_INDEX: usize = 2;
        const CANCEL_EVENT_AUTHORITY_INDEX: usize = 3;
        const WITHDRAW_EVENT_AUTHORITY_INDEX: usize = 8;
        const SET_REFERRAL_CODE_EVENT_AUTHORITY_INDEX: usize = 8;
        const SET_REFERRAL_CODE_USER_INDEX: usize = 4;
        const SET_REFERRAL_CODE_REFERRAL_CODE_INDEX: usize = 5;
        const CREATE_CONFIG_PROXY_PROGRAM_INDEX: usize = 3;
        const EVENT_ACCOUNT_COUNT: usize = 2;
        let program = Pubkey::new_unique();
        let deployment = EvmProxyProgram::from(program);
        let admin = Pubkey::new_unique();
        let first_admin = Pubkey::new_unique();
        let instruction = create_config_instruction(
            &deployment,
            admin,
            admin,
            Pubkey::new_unique(),
            GENESIS_HASH,
            first_admin,
        );
        let config = find_proxy_config_address(&program).0;
        let program_data = bpf_loader_upgradeable::get_program_data_address(&program);
        assert_eq!(instruction.program_id, program);
        for address in [config, program_data, program, first_admin] {
            assert!(instruction
                .accounts
                .iter()
                .any(|meta| meta.pubkey == address));
        }
        assert_eq!(
            instruction.accounts[CREATE_CONFIG_PROXY_PROGRAM_INDEX].pubkey,
            program
        );
        let cancel = Cancel::builder()
            .program(deployment.clone())
            .payer(admin)
            .chain_id(CHAIN_ID)
            .intent(gmsol_evm_proxy_intent::Cancel {
                proxy_account: Pubkey::new_unique(),
                nonce: 0,
                deadline: 0,
            })
            .signature([0; 64])
            .recovery_id(0)
            .build()
            .into_atomic_group(&())
            .unwrap()
            .instructions_with_options(Default::default())
            .find(|instruction| instruction.program_id == program)
            .unwrap()
            .into_owned();
        let withdraw = Withdraw::builder()
            .program(deployment.clone())
            .payer(admin)
            .chain_id(CHAIN_ID)
            .intent(gmsol_evm_proxy_intent::Withdraw {
                proxy_account: Pubkey::new_unique(),
                mint: Pubkey::new_unique(),
                amount: 0,
                decimals: 0,
                recipient: Pubkey::new_unique(),
                nonce: 0,
                deadline: 0,
            })
            .signature([0; 64])
            .recovery_id(0)
            .build()
            .into_atomic_group(&())
            .unwrap()
            .instructions_with_options(Default::default())
            .find(|instruction| instruction.program_id == program)
            .unwrap()
            .into_owned();
        let store_program = StoreProgram::default();
        let referral_proxy = Pubkey::new_unique();
        let referral_code = [0; 8];
        let set_referral_code = SetReferralCode::builder()
            .program(deployment.clone())
            .store_program(store_program.clone())
            .payer(admin)
            .chain_id(CHAIN_ID)
            .intent(gmsol_evm_proxy_intent::SetReferralCode {
                proxy_account: referral_proxy,
                code: referral_code,
                nonce: 0,
                deadline: 0,
            })
            .signature([0; 64])
            .recovery_id(0)
            .build()
            .into_atomic_group(&())
            .unwrap()
            .instructions_with_options(Default::default())
            .find(|instruction| instruction.program_id == program)
            .unwrap()
            .into_owned();
        assert_eq!(
            set_referral_code.accounts[SET_REFERRAL_CODE_USER_INDEX].pubkey,
            crate::pda::find_user_address(
                &store_program.store.0,
                &referral_proxy,
                &store_program.id.0
            )
            .0
        );
        assert_eq!(
            set_referral_code.accounts[SET_REFERRAL_CODE_REFERRAL_CODE_INDEX].pubkey,
            crate::pda::find_referral_code_address(
                &store_program.store.0,
                referral_code,
                &store_program.id.0
            )
            .0
        );
        let vault = Pubkey::new_unique();
        let set_config_address =
            set_config_address_instruction(&deployment, admin, ConfigAddressKind::Vault, vault);
        assert_eq!(
            set_config_address.accounts[SET_CONFIG_ADDRESS_ADDRESS_INDEX].pubkey,
            vault
        );
        let event_authority = find_event_authority_address(&program).0;
        for (instruction, event_index) in [
            (instruction, CREATE_CONFIG_EVENT_AUTHORITY_INDEX),
            (
                set_chain_allowed_instruction(&deployment, admin, CHAIN_ID, true),
                POLICY_EVENT_AUTHORITY_INDEX,
            ),
            (
                set_paused_instruction(&deployment, admin, false),
                POLICY_EVENT_AUTHORITY_INDEX,
            ),
            (
                transfer_admin_instruction(&deployment, admin, first_admin),
                TRANSFER_ADMIN_EVENT_AUTHORITY_INDEX,
            ),
            (
                accept_admin_instruction(&deployment, first_admin),
                POLICY_EVENT_AUTHORITY_INDEX,
            ),
            (set_config_address, SET_CONFIG_ADDRESS_EVENT_AUTHORITY_INDEX),
            (
                clear_config_address_instruction(&deployment, admin, ConfigAddressKind::Vault),
                POLICY_EVENT_AUTHORITY_INDEX,
            ),
            (cancel, CANCEL_EVENT_AUTHORITY_INDEX),
            (withdraw, WITHDRAW_EVENT_AUTHORITY_INDEX),
            (set_referral_code, SET_REFERRAL_CODE_EVENT_AUTHORITY_INDEX),
        ] {
            assert_eq!(instruction.program_id, program);
            assert_eq!(
                instruction.accounts.len(),
                event_index + EVENT_ACCOUNT_COUNT
            );
            assert_eq!(
                instruction.accounts[event_index],
                solana_sdk::instruction::AccountMeta::new_readonly(event_authority, false)
            );
            assert_eq!(
                instruction.accounts[event_index + 1],
                solana_sdk::instruction::AccountMeta::new_readonly(program, false)
            );
        }
    }

    #[test]
    fn request_gt_buyback_builder_binds_accounts_and_fits_a_packet() {
        const SIZE_CHECK_SEASON_ID_LEN: usize = 64;
        const COMPUTE_UNIT_PRICE: u64 = 1;
        const TIME_WINDOW_INDEX: i64 = 7;
        const TIME_WINDOW: u32 = 3_600;
        const GROUP_LEN_WITH_PREPARE: usize = 2;
        const PREPARE_VAULT_INDEX: usize = 2;
        const GT_VERIFIER_INDEX: usize = 0;
        const SR_VERIFIER_INDEX: usize = 1;
        const PAYER_INDEX: usize = 2;
        const GT_SPENDER_INDEX: usize = 5;
        const VAULT_USER_INDEX: usize = 8;
        const EXCHANGE_VAULT_INDEX: usize = 9;
        const EXCHANGE_INDEX: usize = 10;
        const STORE_EVENT_AUTHORITY_INDEX: usize = 12;
        const EVENT_AUTHORITY_INDEX: usize = 14;
        let program = Pubkey::new_unique();
        let store_program_id = Pubkey::new_unique();
        let store = Pubkey::new_unique();
        let store_program = StoreProgram::builder()
            .id(store_program_id)
            .store(store)
            .build();
        let payer = Pubkey::new_unique();
        let gt_verifier = Pubkey::new_unique();
        let sr_verifier = Pubkey::new_unique();
        let vault = Pubkey::new_unique();
        let hint = RequestGtBuybackHint::builder()
            .gt_verifier(gt_verifier)
            .sr_verifier(sr_verifier)
            .vault(vault)
            .time_window_index(TIME_WINDOW_INDEX)
            .time_window(TIME_WINDOW)
            .build();
        let season_id = "s".repeat(SIZE_CHECK_SEASON_ID_LEN);
        let build = |prepare_exchange_vault| {
            RequestGtBuyback::builder()
                .program(EvmProxyProgram::from(program))
                .store_program(store_program.clone())
                .payer(payer)
                .chain_id(CHAIN_ID)
                .intent(gmsol_evm_proxy_intent::RequestGtBuyback {
                    proxy_account: Pubkey::new_unique(),
                    amount: 1,
                    decimals: 0,
                    season_id: season_id.clone(),
                    nonce: 0,
                    deadline: 0,
                })
                .signature([0; 64])
                .recovery_id(0)
                .sr_sequence(0)
                .quota_reference_slot(0)
                .prepare_exchange_vault(prepare_exchange_vault)
                .build()
                .into_atomic_group(&hint)
                .unwrap()
        };
        let group = build(true);
        let instructions = group
            .instructions_with_options(Default::default())
            .map(|instruction| instruction.into_owned())
            .filter(|instruction| [store_program_id, program].contains(&instruction.program_id))
            .collect::<Vec<_>>();
        assert_eq!(instructions.len(), GROUP_LEN_WITH_PREPARE);
        let exchange_vault = crate::pda::find_gt_exchange_vault_address(
            &store,
            TIME_WINDOW_INDEX,
            TIME_WINDOW,
            &store_program_id,
        )
        .0;
        assert_eq!(instructions[0].program_id, store_program_id);
        assert_eq!(
            instructions[0].accounts[PREPARE_VAULT_INDEX].pubkey,
            exchange_vault
        );
        let request = &instructions[1];
        assert_eq!(request.program_id, program);
        let account = |index: usize| request.accounts[index].pubkey;
        assert_eq!(account(GT_VERIFIER_INDEX), gt_verifier);
        assert_eq!(account(SR_VERIFIER_INDEX), sr_verifier);
        assert_eq!(account(PAYER_INDEX), payer);
        for index in [GT_VERIFIER_INDEX, SR_VERIFIER_INDEX, PAYER_INDEX] {
            assert!(request.accounts[index].is_signer);
        }
        assert_eq!(
            account(GT_SPENDER_INDEX),
            crate::pda::find_gt_spender_address(&program).0
        );
        assert_eq!(
            account(VAULT_USER_INDEX),
            crate::pda::find_user_address(&store, &vault, &store_program_id).0
        );
        assert_eq!(account(EXCHANGE_VAULT_INDEX), exchange_vault);
        assert_eq!(
            account(EXCHANGE_INDEX),
            crate::pda::find_gt_exchange_address(&exchange_vault, &vault, &store_program_id).0
        );
        assert_eq!(
            account(STORE_EVENT_AUTHORITY_INDEX),
            find_event_authority_address(&store_program_id).0
        );
        assert_eq!(
            account(EVENT_AUTHORITY_INDEX),
            find_event_authority_address(&program).0
        );
        let signers = group.external_signers().copied().collect::<Vec<_>>();
        for signer in [payer, gt_verifier, sr_verifier] {
            assert!(signers.contains(&signer));
        }
        let mut priced = build(true);
        priced.compute_budget_mut().set_price(COMPUTE_UNIT_PRICE);
        let size = priced.transaction_size(true, None, Default::default());
        assert!(size <= solana_sdk::packet::PACKET_DATA_SIZE);
        assert_eq!(
            build(false)
                .instructions_with_options(Default::default())
                .filter(|instruction| instruction.program_id == program)
                .count(),
            1
        );
        assert_eq!(
            build(false)
                .instructions_with_options(Default::default())
                .filter(|instruction| instruction.program_id == store_program_id)
                .count(),
            0
        );
    }

    #[test]
    fn referral_code_string_matches_the_store_encoding() {
        const CODES: [[u8; 8]; 3] = [[0; 8], [0, 0, 1, 2, 3, 4, 5, 6], [0xff; 8]];
        for code in CODES {
            assert_eq!(
                gmsol_evm_proxy_intent::referral_code_string(&code),
                ReferralCodeV2::encode(&code, true)
            );
        }
    }

    #[test]
    fn payer_as_upgrade_authority_signs_one_slot() {
        let payer = Arc::new(Keypair::new());
        let client = Client::new(Cluster::Localnet, payer.clone()).unwrap();
        let transaction = create_config_transaction(
            &client,
            Pubkey::new_unique(),
            GENESIS_HASH,
            Pubkey::new_unique(),
            &*payer,
        )
        .signed_transaction_with_blockhash_and_options(Hash::new_unique(), true, None, None, |_| {
            Ok(())
        })
        .unwrap();
        assert_eq!(transaction.signatures.len(), 1);
    }

    #[test]
    fn distinct_upgrade_authority_and_payer_both_sign() {
        let payer = Arc::new(Keypair::new());
        let authority = Keypair::new();
        let client = Client::new(Cluster::Localnet, payer).unwrap();
        let transaction = create_config_transaction(
            &client,
            Pubkey::new_unique(),
            GENESIS_HASH,
            Pubkey::new_unique(),
            &authority,
        )
        .signed_transaction_with_blockhash_and_options(Hash::new_unique(), true, None, None, |_| {
            Ok(())
        })
        .unwrap();
        assert_eq!(transaction.signatures.len(), 2);
    }

    #[test]
    fn client_option_selects_proxy_deployment() {
        let program = Pubkey::new_unique();
        let client = Client::new_with_options(
            Cluster::Localnet,
            Arc::new(Keypair::new()),
            ClientOptions::builder()
                .evm_proxy_program_id(Some(program))
                .build(),
        )
        .unwrap();
        let instruction = client.set_proxy_paused(false).take_instruction().unwrap();
        assert_eq!(instruction.program_id, program);
    }
}
