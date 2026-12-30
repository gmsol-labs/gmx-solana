use serde::{ser::SerializeTuple, Serialize, Serializer};
use solana_client::{
    nonblocking::rpc_client::RpcClient, rpc_client::SerializableTransaction,
    rpc_config::RpcSendTransactionConfig,
};
use solana_sdk::{
    hash::Hash,
    message::{Message as LegacyMessage, VersionedMessage},
    signature::Signature,
    transaction::VersionedTransaction,
};
use solana_transaction_status::UiTransactionEncoding;

use super::Transaction;
use crate::{client::SendAndConfirm, utils::WithSlot};

// The RPC client uses bincode on this trait. A fixed tuple preserves the V1 wire
// bytes exactly, without the length prefix that serialize_bytes would introduce.
impl Serialize for Transaction {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let bytes = Transaction::serialize(self);
        let mut tuple = serializer.serialize_tuple(bytes.len())?;
        for byte in bytes {
            tuple.serialize_element(&byte)?;
        }
        tuple.end()
    }
}

impl SerializableTransaction for Transaction {
    fn get_signature(&self) -> &Signature {
        self.signature()
    }

    fn get_recent_blockhash(&self) -> &Hash {
        self.message().recent_blockhash()
    }

    fn uses_durable_nonce(&self) -> bool {
        let message = self.message();
        // Reuse the SDK's nonce-instruction detection, preserving instruction
        // order and compiled account indices. This view is never serialized.
        VersionedTransaction {
            signatures: Vec::new(),
            message: VersionedMessage::Legacy(LegacyMessage {
                header: message.header,
                account_keys: message.account_keys.clone(),
                recent_blockhash: message.recent_blockhash,
                instructions: message.instructions.clone(),
            }),
        }
        .uses_durable_nonce()
    }
}

impl Transaction {
    /// Submit the signed V1 wire bytes and confirm at the client's commitment.
    ///
    /// An ambiguous send or confirmation failure returns
    /// [`crate::Error::SendUnresolved`] with the locally signed signature. Check
    /// that signature before retrying. V1 support must be enabled by the cluster.
    /// A node rejection or a confirmed on-chain failure returns [`crate::Error::Client`].
    pub async fn send_and_confirm(
        &self,
        client: &RpcClient,
        mut config: RpcSendTransactionConfig,
    ) -> crate::Result<WithSlot<Signature>> {
        config.encoding = Some(UiTransactionEncoding::Base64);
        config.preflight_commitment = config
            .preflight_commitment
            .or(Some(client.commitment().commitment));
        client
            .send_and_confirm_transaction_detailed(self, config)
            .await
            .map_err(crate::Error::into_legacy_send_error)
    }
}

#[cfg(test)]
mod tests {
    use std::{future::Future, io, pin::Pin};

    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde_json::{json, Value};
    use solana_client::{
        client_error::Result as ClientResult,
        rpc_client::RpcClientConfig,
        rpc_config::RpcSimulateTransactionConfig,
        rpc_request::{RpcError, RpcRequest, RpcResponseErrorData},
        rpc_sender::{RpcSender, RpcTransportStats},
    };
    use solana_sdk::{
        commitment_config::{CommitmentConfig, CommitmentLevel},
        instruction::Instruction,
        pubkey::Pubkey,
        signature::Keypair,
        signer::Signer,
        system_instruction,
    };

    use super::*;
    use crate::transaction_v1::{Message, TransactionConfig};

    fn signed_transaction() -> Transaction {
        let payer = Keypair::new();
        let ix = system_instruction::transfer(&payer.pubkey(), &Pubkey::new_unique(), 1);
        Message::try_compile(
            &payer.pubkey(),
            &[ix],
            Hash::new_unique(),
            TransactionConfig::default(),
        )
        .unwrap()
        .try_sign(&[&payer])
        .unwrap()
    }

    #[derive(Clone, Copy)]
    enum Outcome {
        Confirmed,
        FailedOnChain,
        Timeout,
        MismatchedSignature,
        Rejected,
        ConfirmationFailure,
    }

    struct Sender {
        wire: Vec<u8>,
        signature: Signature,
        outcome: Outcome,
        preflight_commitment: CommitmentLevel,
    }

    impl RpcSender for Sender {
        fn send<'a, 'b>(
            &'a self,
            request: RpcRequest,
            params: Value,
        ) -> Pin<Box<dyn Future<Output = ClientResult<Value>> + Send + 'b>>
        where
            'a: 'b,
            Self: 'b,
        {
            Box::pin(async move {
                match request {
                    RpcRequest::SimulateTransaction => {
                        assert_eq!(params[1]["encoding"], "base64");
                        assert_eq!(params[1]["sigVerify"], true);
                        assert_eq!(params[1]["commitment"], "confirmed");
                        assert_eq!(
                            STANDARD.decode(params[0].as_str().unwrap()).unwrap(),
                            self.wire
                        );
                        Ok(json!({
                            "context": {"slot": 43},
                            "value": {
                                "err": "AccountNotFound",
                                "logs": ["simulation log"],
                                "accounts": null,
                                "unitsConsumed": 1234,
                                "returnData": null,
                                "innerInstructions": null,
                                "replacementBlockhash": null
                            }
                        }))
                    }
                    RpcRequest::SendTransaction => {
                        assert_eq!(params[1]["encoding"], "base64");
                        assert_eq!(
                            params[1]["preflightCommitment"],
                            json!(self.preflight_commitment)
                        );
                        assert_eq!(
                            STANDARD.decode(params[0].as_str().unwrap()).unwrap(),
                            self.wire
                        );
                        match self.outcome {
                            Outcome::Timeout => {
                                Err(io::Error::new(io::ErrorKind::TimedOut, "send timeout").into())
                            }
                            Outcome::MismatchedSignature => {
                                Ok(json!(Signature::new_unique().to_string()))
                            }
                            Outcome::Rejected => Err(RpcError::RpcResponseError {
                                code: -32002,
                                message: "Transaction simulation failed".into(),
                                data: RpcResponseErrorData::Empty,
                            }
                            .into()),
                            _ => Ok(json!(self.signature.to_string())),
                        }
                    }
                    RpcRequest::GetSignatureStatuses => {
                        assert_eq!(params, json!([[self.signature.to_string()]]));
                        if matches!(self.outcome, Outcome::ConfirmationFailure) {
                            return Err(io::Error::new(
                                io::ErrorKind::ConnectionReset,
                                "confirmation disconnected",
                            )
                            .into());
                        }
                        let err = if matches!(self.outcome, Outcome::FailedOnChain) {
                            json!("AccountNotFound")
                        } else {
                            Value::Null
                        };
                        let status = if err.is_null() {
                            json!({"Ok": null})
                        } else {
                            json!({"Err": err})
                        };
                        Ok(json!({
                            "context": {"slot": 42},
                            "value": [{
                                "slot": 42,
                                "confirmations": null,
                                "err": err,
                                "status": status,
                                "confirmationStatus": "finalized"
                            }]
                        }))
                    }
                    _ => panic!("unexpected RPC request: {request:?}"),
                }
            })
        }

        fn get_transport_stats(&self) -> RpcTransportStats {
            RpcTransportStats::default()
        }

        fn url(&self) -> String {
            "mock-v1".into()
        }
    }

    fn client(tx: &Transaction, outcome: Outcome, preflight: CommitmentLevel) -> RpcClient {
        RpcClient::new_sender(
            Sender {
                wire: tx.serialize(),
                signature: *tx.signature(),
                outcome,
                preflight_commitment: preflight,
            },
            RpcClientConfig {
                commitment_config: CommitmentConfig::confirmed(),
                ..Default::default()
            },
        )
    }

    #[test]
    fn bincode_preserves_v1_wire_without_length_prefix() {
        let tx = signed_transaction();
        let wire = tx.serialize();
        assert_eq!(wire[0], 0x81);
        assert_eq!(&wire[wire.len() - 64..], tx.signature().as_ref());
        assert_eq!(bincode::serialize(&tx).unwrap(), wire);
        assert_eq!(bincode::serialized_size(&tx).unwrap(), wire.len() as u64);
    }

    #[tokio::test]
    async fn simulation_submits_exact_base64_wire_and_preserves_result() {
        let tx = signed_transaction();
        let client = client(&tx, Outcome::Confirmed, CommitmentLevel::Confirmed);
        let result = client
            .simulate_transaction_with_config(
                &tx,
                RpcSimulateTransactionConfig {
                    sig_verify: true,
                    encoding: Some(UiTransactionEncoding::Base64),
                    commitment: Some(CommitmentConfig::confirmed()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(result.context.slot, 43);
        assert_eq!(
            result.value.err,
            Some(solana_sdk::transaction::TransactionError::AccountNotFound)
        );
        assert_eq!(result.value.logs, Some(vec!["simulation log".to_string()]));
        assert_eq!(result.value.units_consumed, Some(1234));
        assert!(result.value.accounts.is_none());
        assert!(result.value.return_data.is_none());
        assert!(result.value.inner_instructions.is_none());
        assert!(result.value.replacement_blockhash.is_none());
    }

    #[tokio::test]
    async fn submits_exact_base64_wire_and_confirms_at_client_commitment() {
        let tx = signed_transaction();
        let client = client(&tx, Outcome::Confirmed, CommitmentLevel::Confirmed);
        let result = tx
            .send_and_confirm(
                &client,
                RpcSendTransactionConfig {
                    encoding: Some(UiTransactionEncoding::Base58),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(result.slot(), 42);
        assert_eq!(result.value(), tx.signature());
    }

    #[tokio::test]
    async fn preserves_explicit_preflight_commitment() {
        let tx = signed_transaction();
        let client = client(&tx, Outcome::Confirmed, CommitmentLevel::Processed);
        tx.send_and_confirm(
            &client,
            RpcSendTransactionConfig {
                preflight_commitment: Some(CommitmentLevel::Processed),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn ambiguous_outcomes_keep_local_signature() {
        for outcome in [
            Outcome::Timeout,
            Outcome::MismatchedSignature,
            Outcome::ConfirmationFailure,
        ] {
            let tx = signed_transaction();
            let client = client(&tx, outcome, CommitmentLevel::Confirmed);
            let err = tx
                .send_and_confirm(&client, Default::default())
                .await
                .unwrap_err();
            assert_eq!(err.unresolved_signature(), Some(tx.signature()));
        }
    }

    #[tokio::test]
    async fn rejection_and_on_chain_failure_are_client_errors() {
        for outcome in [Outcome::Rejected, Outcome::FailedOnChain] {
            let tx = signed_transaction();
            let client = client(&tx, outcome, CommitmentLevel::Confirmed);
            let err = tx
                .send_and_confirm(&client, Default::default())
                .await
                .unwrap_err();
            assert!(matches!(err, crate::Error::Client(_)), "{err:?}");
        }
    }

    #[test]
    fn nonce_detection_preserves_instruction_order_and_program_identity() {
        let payer = Keypair::new();
        let nonce =
            system_instruction::advance_nonce_account(&Pubkey::new_unique(), &payer.pubkey());
        let transfer = system_instruction::transfer(&payer.pubkey(), &Pubkey::new_unique(), 1);
        let check = |instructions: &[Instruction]| {
            Message::try_compile(
                &payer.pubkey(),
                instructions,
                Hash::new_unique(),
                Default::default(),
            )
            .unwrap()
            .try_sign(&[&payer])
            .unwrap()
            .uses_durable_nonce()
        };
        assert!(check(&[nonce.clone()]));
        assert!(!check(&[transfer.clone(), nonce.clone()]));
        assert!(!check(&[Instruction {
            program_id: Pubkey::new_unique(),
            ..nonce
        }]));
        assert!(!check(&[transfer]));
    }
}
