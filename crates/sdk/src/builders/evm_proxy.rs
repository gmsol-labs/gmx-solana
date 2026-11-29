use anchor_spl::associated_token::get_associated_token_address_with_program_id;
use gmsol_evm_proxy_intent::ChainId;
use gmsol_programs::gmsol_evm_proxy::client::{accounts, args};
use gmsol_solana_utils::{AtomicGroup, IntoAtomicGroup, Program, ProgramExt};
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
