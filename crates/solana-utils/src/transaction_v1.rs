//! SIMD-0385 v1 compilation, signing and wire serialization using Solana 2.1 types.
//!
//! Accounts are inline; address lookup tables are not supported. The serialized
//! message starts with `0x81`, and signatures cover that entire message. Wire
//! transactions append the signatures without a signature-count prefix.

use solana_sdk::{
    hash::Hash,
    instruction::{CompiledInstruction, Instruction},
    message::{Message as LegacyMessage, MessageHeader},
    pubkey::Pubkey,
    signature::Signature,
    signer::Signer,
};

#[cfg(client)]
mod client;

/// Maximum signed v1 wire size in bytes.
pub const MAX_TRANSACTION_SIZE: usize = 4096;
/// Maximum unique inline accounts, including payer and program accounts.
pub const MAX_ACCOUNTS: usize = 64;
/// Maximum top-level instructions.
pub const MAX_INSTRUCTIONS: usize = 64;
/// Maximum required signatures.
pub const MAX_SIGNERS: usize = 12;

/// Overrides for v1 execution limits and fees derived from a compute budget.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TransactionOptions {
    /// Compute unit price in micro-lamports; otherwise use the compute budget price.
    pub compute_unit_price_micro_lamports: Option<u64>,
    /// Minimum total priority fee; otherwise use the compute budget minimum.
    pub compute_unit_min_priority_lamports: Option<u64>,
    /// Explicit total priority fee in lamports, overriding price and minimum.
    pub priority_fee_lamports: Option<u64>,
    /// Loaded account data limit in bytes; defaults to 64 MiB.
    pub loaded_accounts_data_size_limit: Option<u32>,
    /// Optional heap size in bytes.
    pub heap_size: Option<u32>,
}

/// Explicit inline execution limits and total priority fee for a v1 transaction.
///
/// Defaults request 200,000 compute units and 64 MiB of loaded account data,
/// with zero priority fee and no heap override. These are fixed choices, not
/// simulation estimates; choose limits suitable for the supplied instructions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransactionConfig {
    /// Total priority fee in lamports, not a price per compute unit.
    pub priority_fee_lamports: u64,
    /// Requested compute units, in `1..=1_400_000`.
    pub compute_unit_limit: u32,
    /// Loaded account data limit in bytes, in `1..=64 * 1024 * 1024`.
    pub loaded_accounts_data_size_limit: u32,
    /// Optional heap size: 32–256 KiB, in multiples of 1024 bytes.
    pub heap_size: Option<u32>,
}

impl Default for TransactionConfig {
    fn default() -> Self {
        Self {
            priority_fee_lamports: 0,
            compute_unit_limit: 200_000,
            loaded_accounts_data_size_limit: 64 * 1024 * 1024,
            heap_size: None,
        }
    }
}

impl TransactionConfig {
    pub(crate) fn validate(&self) -> crate::Result<()> {
        if !(1..=1_400_000).contains(&self.compute_unit_limit) {
            return Err(crate::Error::custom(
                "v1 compute unit limit must be in 1..=1400000",
            ));
        }
        if !(1..=64 * 1024 * 1024).contains(&self.loaded_accounts_data_size_limit) {
            return Err(crate::Error::custom(
                "v1 loaded account data limit must be in 1..=67108864",
            ));
        }
        if let Some(heap) = self.heap_size {
            if !(32 * 1024..=256 * 1024).contains(&heap) || heap % 1024 != 0 {
                return Err(crate::Error::custom(
                    "v1 heap must be 32..=256 KiB in 1024-byte increments",
                ));
            }
        }
        Ok(())
    }
}

/// Validated v1 message with canonical Solana account deduplication and ordering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    header: MessageHeader,
    account_keys: Vec<Pubkey>,
    instructions: Vec<CompiledInstruction>,
    recent_blockhash: Hash,
    config: TransactionConfig,
}

impl Message {
    /// Compile inline accounts and validate the complete transaction size,
    /// including all required signatures, before requesting any signatures.
    ///
    /// Compute Budget instructions are rejected; set their limits in `config`.
    pub fn try_compile(
        payer: &Pubkey,
        instructions: &[Instruction],
        recent_blockhash: Hash,
        config: TransactionConfig,
    ) -> crate::Result<Self> {
        config.validate()?;
        if instructions.len() > MAX_INSTRUCTIONS {
            return Err(crate::Error::custom("v1 supports at most 64 instructions"));
        }
        // Bound the unique keys before invoking the legacy compiler, which can
        // panic on an overflowing u8 header. Promotion/order remain its job.
        let mut keys = vec![*payer];
        for ix in instructions {
            if ix.program_id == solana_sdk::compute_budget::id() {
                return Err(crate::Error::custom(
                    "v1 requires inline config instead of Compute Budget instructions",
                ));
            }
            if ix.accounts.len() > u8::MAX as usize || ix.data.len() > u16::MAX as usize {
                return Err(crate::Error::custom(
                    "v1 instruction exceeds account-reference or data length limit",
                ));
            }
            for key in
                std::iter::once(&ix.program_id).chain(ix.accounts.iter().map(|meta| &meta.pubkey))
            {
                if !keys.contains(key) {
                    keys.push(*key);
                    if keys.len() > MAX_ACCOUNTS {
                        return Err(crate::Error::custom("v1 supports at most 64 accounts"));
                    }
                }
            }
        }
        let compiled =
            LegacyMessage::new_with_blockhash(instructions, Some(payer), &recent_blockhash);
        if usize::from(compiled.header.num_required_signatures) > MAX_SIGNERS {
            return Err(crate::Error::custom("v1 supports at most 12 signers"));
        }
        if compiled
            .instructions
            .iter()
            .any(|ix| ix.program_id_index == 0)
        {
            return Err(crate::Error::custom(
                "v1 program account cannot be the payer",
            ));
        }
        let message = Self {
            header: compiled.header,
            account_keys: compiled.account_keys,
            instructions: compiled.instructions,
            recent_blockhash,
            config,
        };
        if message.serialized_size() > MAX_TRANSACTION_SIZE {
            return Err(crate::Error::custom(
                "v1 transaction exceeds 4096 bytes including signatures",
            ));
        }
        Ok(message)
    }

    /// Signed wire size, including all required signatures.
    pub fn serialized_size(&self) -> usize {
        self.serialize().len() + usize::from(self.header.num_required_signatures) * 64
    }

    /// Signer and read-only account counts.
    pub fn header(&self) -> &MessageHeader {
        &self.header
    }
    /// Inline account keys in canonical wire order.
    pub fn account_keys(&self) -> &[Pubkey] {
        &self.account_keys
    }
    /// Compiled top-level instructions in execution order.
    pub fn instructions(&self) -> &[CompiledInstruction] {
        &self.instructions
    }
    /// Recent blockhash used as the transaction lifetime specifier.
    pub fn recent_blockhash(&self) -> &Hash {
        &self.recent_blockhash
    }
    /// Inline transaction configuration.
    pub fn config(&self) -> &TransactionConfig {
        &self.config
    }

    /// Serialize exactly the signed message, including its `0x81` prefix.
    pub fn serialize(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&[
            0x81,
            self.header.num_required_signatures,
            self.header.num_readonly_signed_accounts,
            self.header.num_readonly_unsigned_accounts,
        ]);
        // Priority fee occupies two mask bits. All three required config fields
        // are always present, including an explicitly zero priority fee.
        let mask = 0x0fu32
            | if self.config.heap_size.is_some() {
                0x10
            } else {
                0
            };
        out.extend_from_slice(&mask.to_le_bytes());
        out.extend_from_slice(self.recent_blockhash.as_ref());
        out.extend_from_slice(&[self.instructions.len() as u8, self.account_keys.len() as u8]);
        for key in &self.account_keys {
            out.extend_from_slice(key.as_ref());
        }
        out.extend_from_slice(&self.config.priority_fee_lamports.to_le_bytes());
        out.extend_from_slice(&self.config.compute_unit_limit.to_le_bytes());
        out.extend_from_slice(&self.config.loaded_accounts_data_size_limit.to_le_bytes());
        if let Some(heap) = self.config.heap_size {
            out.extend_from_slice(&heap.to_le_bytes());
        }
        // V1 stores every instruction header before any instruction payload.
        for ix in &self.instructions {
            out.extend_from_slice(&[ix.program_id_index, ix.accounts.len() as u8]);
            out.extend_from_slice(&(ix.data.len() as u16).to_le_bytes());
        }
        for ix in &self.instructions {
            out.extend_from_slice(&ix.accounts);
            out.extend_from_slice(&ix.data);
        }
        out
    }

    /// Obtain and verify every required signature in account order.
    ///
    /// Additional distinct signers are allowed but not asked to sign. Duplicate
    /// signer keys, missing signers and invalid returned signatures are errors.
    pub fn try_sign(&self, signers: &[&dyn Signer]) -> crate::Result<Transaction> {
        let mut supplied = Vec::with_capacity(signers.len());
        for signer in signers {
            let key = signer.try_pubkey()?;
            if supplied.iter().any(|(existing, _)| *existing == key) {
                return Err(crate::Error::custom("v1 duplicate signer key"));
            }
            supplied.push((key, *signer));
        }
        let required = &self.account_keys[..usize::from(self.header.num_required_signatures)];
        // Check completeness before invoking any potentially interactive signer.
        let ordered = required
            .iter()
            .map(|key| {
                supplied
                    .iter()
                    .find(|(candidate, _)| candidate == key)
                    .map(|(_, signer)| *signer)
                    .ok_or_else(|| crate::Error::custom(format!("v1 missing signer {key}")))
            })
            .collect::<crate::Result<Vec<_>>>()?;
        let bytes = self.serialize();
        let signatures = required
            .iter()
            .zip(ordered)
            .map(|(key, signer)| {
                let signature = signer.try_sign_message(&bytes)?;
                if !signature.verify(key.as_ref(), &bytes) {
                    return Err(crate::Error::custom(
                        "v1 signer returned an invalid signature",
                    ));
                }
                Ok(signature)
            })
            .collect::<crate::Result<Vec<_>>>()?;
        Ok(Transaction {
            message: self.clone(),
            signatures,
        })
    }
}

/// Fully signed v1 transaction, suitable for raw-wire RPC submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transaction {
    message: Message,
    signatures: Vec<Signature>,
}

impl Transaction {
    /// Signed message.
    pub fn message(&self) -> &Message {
        &self.message
    }
    /// Verified signatures in signer-account order.
    pub fn signatures(&self) -> &[Signature] {
        &self.signatures
    }
    /// Payer signature, which identifies this transaction.
    pub fn signature(&self) -> &Signature {
        &self.signatures[0]
    }
    /// Serialize the message followed by its signatures, without a count prefix.
    pub fn serialize(&self) -> Vec<u8> {
        let mut out = self.message.serialize();
        for signature in &self.signatures {
            out.extend_from_slice(signature.as_ref());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use solana_sdk::{
        instruction::AccountMeta, signature::Keypair, signer::null_signer::NullSigner,
    };

    fn compile(payer: &Pubkey, instructions: &[Instruction]) -> crate::Result<Message> {
        Message::try_compile(
            payer,
            instructions,
            Hash::new_from_array([8; 32]),
            TransactionConfig::default(),
        )
    }
    fn instruction(data_len: usize) -> Instruction {
        Instruction {
            program_id: Pubkey::new_unique(),
            accounts: vec![],
            data: vec![7; data_len],
        }
    }

    #[test]
    fn official_all_fields_wire_fixture() {
        use base64::Engine;
        // Official Anza message 4.4.0 / transaction 4.1.5 fixture config-15,
        // copied from decode/decoder/decoder_impl/fixtures/v1-reference.json.
        // The synthetic signatures exercise layout only, not authentication.
        let message = Message {
            header: MessageHeader {
                num_required_signatures: 3,
                num_readonly_signed_accounts: 1,
                num_readonly_unsigned_accounts: 1,
            },
            account_keys: (1..=6)
                .map(|byte| Pubkey::new_from_array([byte; 32]))
                .collect(),
            instructions: vec![
                CompiledInstruction {
                    program_id_index: 5,
                    accounts: vec![0, 1, 2, 3],
                    data: vec![1, 2, 3],
                },
                CompiledInstruction {
                    program_id_index: 4,
                    accounts: vec![],
                    data: vec![0x55; 17],
                },
            ],
            recent_blockhash: Hash::new_from_array([8; 32]),
            config: TransactionConfig {
                priority_fee_lamports: 50_000,
                compute_unit_limit: 200_000,
                loaded_accounts_data_size_limit: 65_536,
                heap_size: Some(65_536),
            },
        };
        let transaction = Transaction {
            message,
            signatures: (10..=12).map(|byte| Signature::from([byte; 64])).collect(),
        };
        let expected = base64::engine::general_purpose::STANDARD
            .decode(include_str!("../fixtures/transaction_v1_reference.b64").trim())
            .unwrap();
        assert_eq!(transaction.serialize(), expected);
        assert_eq!(
            transaction.message.serialize(),
            expected[..expected.len() - 3 * 64]
        );
    }

    #[test]
    fn canonical_deduplication_and_promotion() {
        let payer = Pubkey::new_unique();
        let signer = Pubkey::new_unique();
        let account = Pubkey::new_unique();
        let mut ix = instruction(0);
        ix.accounts = vec![
            AccountMeta::new_readonly(account, false),
            AccountMeta::new_readonly(signer, true),
            AccountMeta::new(account, false),
            AccountMeta::new(payer, false),
            AccountMeta::new(signer, true),
        ];
        let msg = compile(&payer, &[ix]).unwrap();
        assert_eq!(msg.header.num_required_signatures, 2);
        assert_eq!(msg.header.num_readonly_signed_accounts, 0);
        assert_eq!(
            msg.account_keys,
            vec![payer, signer, account, msg.account_keys[3]]
        );
        assert_eq!(msg.instructions[0].accounts, vec![2, 1, 2, 0, 1]);
    }

    #[test]
    fn signatures_cover_prefix_and_follow_message() {
        let payer = Keypair::new();
        let second = Keypair::new();
        let mut ix = instruction(3);
        ix.accounts
            .push(AccountMeta::new_readonly(second.pubkey(), true));
        let msg = compile(&payer.pubkey(), &[ix]).unwrap();
        let tx = msg.try_sign(&[&second, &payer]).unwrap();
        let bytes = msg.serialize();
        assert_eq!(bytes[0], 0x81);
        assert!(tx.signature().verify(payer.pubkey().as_ref(), &bytes));
        assert!(!tx.signature().verify(payer.pubkey().as_ref(), &bytes[1..]));
        assert!(tx.signatures()[1].verify(second.pubkey().as_ref(), &bytes));
        assert_eq!(
            &tx.serialize()[bytes.len()..bytes.len() + 64],
            tx.signature().as_ref()
        );
        assert!(msg.try_sign(&[&payer]).is_err());
        assert!(msg.try_sign(&[&payer, &payer, &second]).is_err());
        assert!(msg
            .try_sign(&[&NullSigner::new(&payer.pubkey()), &second])
            .is_err());
    }

    #[test]
    fn validates_config_boundaries() {
        let payer = Pubkey::new_unique();
        for config in [
            TransactionConfig {
                compute_unit_limit: 0,
                ..Default::default()
            },
            TransactionConfig {
                compute_unit_limit: 1_400_001,
                ..Default::default()
            },
            TransactionConfig {
                loaded_accounts_data_size_limit: 0,
                ..Default::default()
            },
            TransactionConfig {
                loaded_accounts_data_size_limit: 64 * 1024 * 1024 + 1,
                ..Default::default()
            },
            TransactionConfig {
                heap_size: Some(31 * 1024),
                ..Default::default()
            },
            TransactionConfig {
                heap_size: Some(256 * 1024 + 1024),
                ..Default::default()
            },
            TransactionConfig {
                heap_size: Some(32 * 1024 + 1),
                ..Default::default()
            },
        ] {
            assert!(Message::try_compile(&payer, &[], Hash::default(), config).is_err());
        }
        for heap in [None, Some(32 * 1024), Some(256 * 1024)] {
            for (cu, data) in [(1, 1), (1_400_000, 64 * 1024 * 1024)] {
                assert!(Message::try_compile(
                    &payer,
                    &[],
                    Hash::default(),
                    TransactionConfig {
                        priority_fee_lamports: u64::MAX,
                        compute_unit_limit: cu,
                        loaded_accounts_data_size_limit: data,
                        heap_size: heap
                    }
                )
                .is_ok());
            }
        }
    }

    #[test]
    fn count_and_instruction_limits() {
        let payer = Pubkey::new_unique();
        let ix = instruction(0);
        assert!(compile(&payer, &vec![ix.clone(); 64]).is_ok());
        assert!(compile(&payer, &vec![ix.clone(); 65]).is_err());
        let mut refs = ix.clone();
        refs.accounts = vec![AccountMeta::new_readonly(payer, false); 255];
        assert!(compile(&payer, &[refs.clone()]).is_ok());
        refs.accounts.push(AccountMeta::new_readonly(payer, false));
        assert!(compile(&payer, &[refs]).is_err());
        assert!(compile(&payer, &[instruction(65_536)]).is_err());
        let mut accounts = ix.clone();
        accounts.accounts = (0..62)
            .map(|_| AccountMeta::new(Pubkey::new_unique(), false))
            .collect();
        assert_eq!(
            compile(&payer, &[accounts.clone()])
                .unwrap()
                .account_keys
                .len(),
            64
        );
        accounts
            .accounts
            .push(AccountMeta::new(Pubkey::new_unique(), false));
        assert!(compile(&payer, &[accounts]).is_err());
        let mut signers = ix;
        signers.accounts = (0..11)
            .map(|_| AccountMeta::new(Pubkey::new_unique(), true))
            .collect();
        assert_eq!(
            compile(&payer, &[signers.clone()])
                .unwrap()
                .header
                .num_required_signatures,
            12
        );
        signers
            .accounts
            .push(AccountMeta::new(Pubkey::new_unique(), true));
        assert!(compile(&payer, &[signers]).is_err());
    }

    #[test]
    fn exact_signed_size_boundary_and_program_rejections() {
        let payer = Keypair::new();
        let empty = instruction(0);
        let overhead = compile(&payer.pubkey(), &[empty.clone()])
            .unwrap()
            .serialize()
            .len()
            + 64;
        let mut ix = empty;
        ix.data.resize(4096 - overhead, 42);
        let tx = compile(&payer.pubkey(), &[ix.clone()])
            .unwrap()
            .try_sign(&[&payer])
            .unwrap();
        assert_eq!(tx.serialize().len(), 4096);
        ix.data.push(42);
        assert!(compile(&payer.pubkey(), &[ix]).is_err());
        assert!(compile(
            &payer.pubkey(),
            &[Instruction {
                program_id: payer.pubkey(),
                accounts: vec![],
                data: vec![]
            }]
        )
        .is_err());
        assert!(compile(
            &payer.pubkey(),
            &[
                solana_sdk::compute_budget::ComputeBudgetInstruction::set_compute_unit_limit(
                    200_000
                )
            ]
        )
        .is_err());
    }
}
