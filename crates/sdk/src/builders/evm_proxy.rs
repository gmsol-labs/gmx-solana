use anchor_spl::associated_token::get_associated_token_address_with_program_id;
use gmsol_evm_proxy_intent::ChainId;
use gmsol_programs::gmsol_evm_proxy::client::{accounts, args};
use gmsol_solana_utils::{
    client_traits::FromRpcClientWith, AtomicGroup, IntoAtomicGroup, Program, ProgramExt,
};
use solana_sdk::{pubkey::Pubkey, system_program};
use typed_builder::TypedBuilder;

use crate::{builders::StoreProgram, serde::StringPubkey};

/// EVM proxy deployment used by instruction builders.
#[cfg_attr(js, derive(tsify_next::Tsify))]
#[cfg_attr(js, tsify(from_wasm_abi, into_wasm_abi))]
#[cfg_attr(serde, derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, TypedBuilder)]
pub struct EvmProxyProgram {
    /// Selected deployment's program ID.
    #[builder(setter(into))]
    pub id: StringPubkey,
}

impl EvmProxyProgram {
    /// Find the canonical CPI event authority for this deployment.
    pub fn find_event_authority_address(&self) -> Pubkey {
        crate::pda::find_event_authority_address(&self.id).0
    }
}

impl Default for EvmProxyProgram {
    fn default() -> Self {
        gmsol_programs::gmsol_evm_proxy::ID.into()
    }
}

impl From<Pubkey> for EvmProxyProgram {
    fn from(id: Pubkey) -> Self {
        Self { id: id.into() }
    }
}

impl gmsol_programs::anchor_lang::Id for EvmProxyProgram {
    fn id() -> Pubkey {
        gmsol_programs::gmsol_evm_proxy::ID
    }
}

impl Program for EvmProxyProgram {
    fn id(&self) -> &Pubkey {
        &self.id
    }
}

/// Builder for a signed Cancel.
#[derive(Debug, Clone, TypedBuilder)]
pub struct Cancel {
    /// Deployment selected for the signed domain.
    #[builder(default)]
    pub program: EvmProxyProgram,
    /// Transaction fee payer and submitter.
    #[builder(setter(into))]
    pub payer: StringPubkey,
    /// EVM chain the intent is signed for.
    pub chain_id: ChainId,
    /// Signed Cancel fields.
    pub intent: gmsol_evm_proxy_intent::Cancel,
    /// Compact ECDSA `r || s` signature.
    pub signature: [u8; 64],
    /// Recovery ID of the signature.
    pub recovery_id: u8,
}

impl IntoAtomicGroup for Cancel {
    type Hint = ();

    fn into_atomic_group(self, _hint: &Self::Hint) -> gmsol_solana_utils::Result<AtomicGroup> {
        let payer = self.payer.0;
        let program_id = *self.program.id;
        let instruction = self
            .program
            .anchor_instruction(args::Cancel {
                chain_id: self.chain_id,
                nonce: self.intent.nonce,
                deadline: self.intent.deadline,
                signature: self.signature,
                recovery_id: self.recovery_id,
            })
            .anchor_accounts(
                accounts::Cancel {
                    submitter: payer,
                    config: crate::pda::find_proxy_config_address(&program_id).0,
                    proxy: self.intent.proxy_account,
                    event_authority: self.program.find_event_authority_address(),
                    program: program_id,
                },
                false,
            )
            .build();
        Ok(AtomicGroup::with_instructions(&payer, Some(instruction)))
    }
}

/// Builder for a signed Withdraw of an SPL Token mint.
#[derive(Debug, Clone, TypedBuilder)]
pub struct Withdraw {
    /// Deployment selected for the signed domain.
    #[builder(default)]
    pub program: EvmProxyProgram,
    /// Transaction fee payer and submitter.
    #[builder(setter(into))]
    pub payer: StringPubkey,
    /// EVM chain the intent is signed for.
    pub chain_id: ChainId,
    /// Signed Withdraw fields.
    pub intent: gmsol_evm_proxy_intent::Withdraw,
    /// Compact ECDSA `r || s` signature.
    pub signature: [u8; 64],
    /// Recovery ID of the signature.
    pub recovery_id: u8,
}

impl IntoAtomicGroup for Withdraw {
    type Hint = ();

    fn into_atomic_group(self, _hint: &Self::Hint) -> gmsol_solana_utils::Result<AtomicGroup> {
        let payer = self.payer.0;
        let program_id = *self.program.id;
        let intent = self.intent;
        let token_program = anchor_spl::token::ID;
        let instruction = self
            .program
            .anchor_instruction(args::Withdraw {
                chain_id: self.chain_id,
                amount: intent.amount,
                decimals: intent.decimals,
                nonce: intent.nonce,
                deadline: intent.deadline,
                signature: self.signature,
                recovery_id: self.recovery_id,
            })
            .anchor_accounts(
                accounts::Withdraw {
                    submitter: payer,
                    config: crate::pda::find_proxy_config_address(&program_id).0,
                    proxy: intent.proxy_account,
                    mint: intent.mint,
                    recipient: intent.recipient,
                    source: get_associated_token_address_with_program_id(
                        &intent.proxy_account,
                        &intent.mint,
                        &token_program,
                    ),
                    destination: get_associated_token_address_with_program_id(
                        &intent.recipient,
                        &intent.mint,
                        &token_program,
                    ),
                    token_program,
                    event_authority: self.program.find_event_authority_address(),
                    program: program_id,
                },
                false,
            )
            .build();
        Ok(AtomicGroup::with_instructions(&payer, Some(instruction)))
    }
}

/// Builder for a signed SetReferralCode.
#[derive(Debug, Clone, TypedBuilder)]
pub struct SetReferralCode {
    /// Deployment selected for the signed domain.
    #[builder(default)]
    pub program: EvmProxyProgram,
    /// Store program and Store the code is registered in.
    pub store_program: StoreProgram,
    /// Transaction fee payer and submitter.
    #[builder(setter(into))]
    pub payer: StringPubkey,
    /// EVM chain the intent is signed for.
    pub chain_id: ChainId,
    /// Signed SetReferralCode fields.
    pub intent: gmsol_evm_proxy_intent::SetReferralCode,
    /// Compact ECDSA `r || s` signature.
    pub signature: [u8; 64],
    /// Recovery ID of the signature.
    pub recovery_id: u8,
}

impl IntoAtomicGroup for SetReferralCode {
    type Hint = ();

    fn into_atomic_group(self, _hint: &Self::Hint) -> gmsol_solana_utils::Result<AtomicGroup> {
        let payer = self.payer.0;
        let program_id = *self.program.id;
        let intent = self.intent;
        let store = self.store_program.store.0;
        let store_program_id = self.store_program.id.0;
        let instruction = self
            .program
            .anchor_instruction(args::SetReferralCode {
                chain_id: self.chain_id,
                code: intent.code,
                nonce: intent.nonce,
                deadline: intent.deadline,
                signature: self.signature,
                recovery_id: self.recovery_id,
            })
            .anchor_accounts(
                accounts::SetReferralCode {
                    submitter: payer,
                    config: crate::pda::find_proxy_config_address(&program_id).0,
                    proxy: intent.proxy_account,
                    store,
                    user: crate::pda::find_user_address(
                        &store,
                        &intent.proxy_account,
                        &store_program_id,
                    )
                    .0,
                    referral_code: crate::pda::find_referral_code_address(
                        &store,
                        intent.code,
                        &store_program_id,
                    )
                    .0,
                    store_program: store_program_id,
                    system_program: system_program::ID,
                    event_authority: self.program.find_event_authority_address(),
                    program: program_id,
                },
                false,
            )
            .build();
        Ok(AtomicGroup::with_instructions(&payer, Some(instruction)))
    }
}

/// Builder for a signed RequestGtBuyback co-signed by the GT Verifier and the
/// SR Verifier.
#[derive(Debug, Clone, TypedBuilder)]
pub struct RequestGtBuyback {
    /// Deployment selected for the signed domain.
    #[builder(default)]
    pub program: EvmProxyProgram,
    /// Store program and Store the GT is spent in.
    pub store_program: StoreProgram,
    /// Transaction fee payer and rent payer of a GtExchange the request creates.
    #[builder(setter(into))]
    pub payer: StringPubkey,
    /// EVM chain the intent is signed for.
    pub chain_id: ChainId,
    /// Signed RequestGtBuyback fields.
    pub intent: gmsol_evm_proxy_intent::RequestGtBuyback,
    /// Compact ECDSA `r || s` signature.
    pub signature: [u8; 64],
    /// Recovery ID of the signature.
    pub recovery_id: u8,
    /// SR sequence the SR Verifier attests to.
    pub sr_sequence: u64,
    /// Slot the quota was computed at.
    pub quota_reference_slot: u64,
    /// Prepend Store's `prepare_gt_exchange_vault` for the window.
    #[builder(default)]
    pub prepare_exchange_vault: bool,
}

/// Hint for [`RequestGtBuyback`].
#[cfg_attr(js, derive(tsify_next::Tsify))]
#[cfg_attr(js, tsify(from_wasm_abi))]
#[cfg_attr(serde, derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, TypedBuilder)]
pub struct RequestGtBuybackHint {
    /// GT Verifier recorded in Config.
    #[builder(setter(into))]
    pub gt_verifier: StringPubkey,
    /// SR Verifier recorded in Config.
    #[builder(setter(into))]
    pub sr_verifier: StringPubkey,
    /// The Vault, the GT owner Config records.
    #[builder(setter(into))]
    pub vault: StringPubkey,
    /// Index of the GT exchange time window.
    pub time_window_index: i64,
    /// Length of the GT exchange time window in seconds.
    pub time_window: u32,
}

impl IntoAtomicGroup for RequestGtBuyback {
    type Hint = RequestGtBuybackHint;

    fn into_atomic_group(self, hint: &Self::Hint) -> gmsol_solana_utils::Result<AtomicGroup> {
        use gmsol_programs::gmsol_store::client::{accounts as store_accounts, args as store_args};

        let payer = self.payer.0;
        let gt_verifier = hint.gt_verifier.0;
        let sr_verifier = hint.sr_verifier.0;
        let vault = hint.vault.0;
        let program_id = *self.program.id;
        let intent = self.intent;
        let store = self.store_program.store.0;
        let store_program_id = self.store_program.id.0;
        let exchange_vault = crate::pda::find_gt_exchange_vault_address(
            &store,
            hint.time_window_index,
            hint.time_window,
            &store_program_id,
        )
        .0;
        let prepare = self.prepare_exchange_vault.then(|| {
            self.store_program
                .anchor_instruction(store_args::PrepareGtExchangeVault {
                    time_window_index: hint.time_window_index,
                })
                .anchor_accounts(
                    store_accounts::PrepareGtExchangeVault {
                        payer,
                        store,
                        vault: exchange_vault,
                        system_program: system_program::ID,
                    },
                    false,
                )
                .build()
        });
        let request = self
            .program
            .anchor_instruction(args::RequestGtBuyback {
                chain_id: self.chain_id,
                amount: intent.amount,
                decimals: intent.decimals,
                season_id: intent.season_id,
                nonce: intent.nonce,
                deadline: intent.deadline,
                signature: self.signature,
                recovery_id: self.recovery_id,
                sr_sequence: self.sr_sequence,
                quota_reference_slot: self.quota_reference_slot,
            })
            .anchor_accounts(
                accounts::RequestGtBuyback {
                    gt_verifier,
                    sr_verifier,
                    payer,
                    config: crate::pda::find_proxy_config_address(&program_id).0,
                    proxy: intent.proxy_account,
                    gt_spender: crate::pda::find_gt_spender_address(&program_id).0,
                    vault,
                    store,
                    vault_user: crate::pda::find_user_address(&store, &vault, &store_program_id).0,
                    exchange_vault,
                    exchange: crate::pda::find_gt_exchange_address(
                        &exchange_vault,
                        &vault,
                        &store_program_id,
                    )
                    .0,
                    store_program: store_program_id,
                    store_event_authority: crate::pda::find_event_authority_address(
                        &store_program_id,
                    )
                    .0,
                    system_program: system_program::ID,
                    event_authority: self.program.find_event_authority_address(),
                    program: program_id,
                },
                false,
            )
            .build();
        let mut group =
            AtomicGroup::with_instructions(&payer, prepare.into_iter().chain(Some(request)));
        group.add_signer(&gt_verifier).add_signer(&sr_verifier);
        Ok(group)
    }
}

impl FromRpcClientWith<RequestGtBuyback> for RequestGtBuybackHint {
    async fn from_rpc_client_with<'a>(
        builder: &'a RequestGtBuyback,
        client: &'a impl gmsol_solana_utils::client_traits::RpcClient,
    ) -> gmsol_solana_utils::Result<Self> {
        use crate::{
            programs::{gmsol_evm_proxy::accounts::Config, gmsol_store::accounts::Store},
            utils::zero_copy::ZeroCopy,
        };
        use gmsol_solana_utils::{client_traits::RpcClientExt, Error};
        use solana_sdk::{account::from_account, clock::Clock, sysvar};

        let config = client
            .get_anchor_account::<ZeroCopy<Config>>(
                &crate::pda::find_proxy_config_address(&builder.program.id).0,
                Default::default(),
            )
            .await?
            .0;
        let recorded = |address: Option<&Pubkey>, name: &str| {
            address
                .copied()
                .ok_or_else(|| Error::custom(format!("Config records no {name}")))
        };
        let store = client
            .get_anchor_account::<ZeroCopy<Store>>(&builder.store_program.store, Default::default())
            .await?
            .0;
        let time_window = store.gt.exchange_time_window;
        if time_window == 0 {
            return Err(Error::custom("Store's GT exchange time window is zero"));
        }
        let clock = client
            .get_optional_account_with_slot(&sysvar::clock::ID, Default::default())
            .await?
            .into_value()
            .and_then(|account| from_account::<Clock, _>(&account))
            .ok_or_else(|| Error::custom("cannot read the Clock sysvar"))?;
        Ok(Self {
            gt_verifier: recorded(config.gt_verifier(), "GT Verifier")?.into(),
            sr_verifier: recorded(config.sr_verifier(), "SR Verifier")?.into(),
            vault: recorded(config.vault(), "Vault")?.into(),
            time_window_index: gmsol_utils::gt::get_time_window_index(
                clock.unix_timestamp,
                time_window.into(),
            ),
            time_window,
        })
    }
}
