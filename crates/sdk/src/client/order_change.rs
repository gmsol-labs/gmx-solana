//! Client helpers for delayed changes to limit-type orders.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Deref,
};

use gmsol_programs::{
    anchor_lang::{AccountDeserialize, Discriminator},
    bytemuck,
    gmsol_store::accounts::{Order, OrderUpdate},
};
use gmsol_solana_utils::utils::WithSlot;
use gmsol_utils::action::PendingChange;
use solana_account_decoder::{UiAccount, UiAccountEncoding};
use solana_client::{
    rpc_config::RpcAccountInfoConfig,
    rpc_filter::{Memcmp, RpcFilterType},
    rpc_request::{RpcRequest, MAX_MULTIPLE_ACCOUNTS},
    rpc_response::Response,
};
use solana_sdk::{account::Account, pubkey::Pubkey, signer::Signer};

use crate::{
    client::{accounts::ProgramAccountsConfig, StoreFilter, DISC_OFFSET},
    utils::zero_copy::ZeroCopy,
    Client,
};

/// The kind of change and the Unix timestamp when it takes effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingOrderChange {
    /// Kind of pending change.
    pub kind: PendingChange,
    /// Effective Unix timestamp in seconds, recorded by the Store.
    pub effective_at: i64,
}

impl PendingOrderChange {
    /// Read the current change from a decoded order. Orders without a change return `None`.
    pub fn from_order(order: &Order) -> crate::Result<Option<Self>> {
        let kind = PendingChange::try_from(order.header.pending_change)
            .map_err(|_| crate::Error::custom("invalid order pending change"))?;
        Ok((kind != PendingChange::None).then_some(Self {
            kind,
            effective_at: order.header.pending_effective_at,
        }))
    }
}

/// An update and whether the referenced order still needs it at the time of the lookup.
pub struct OrderUpdateStatus {
    /// The decoded update.
    pub update: OrderUpdate,
    /// Whether the Store allows reclaiming this update's balance.
    pub closable: bool,
}

impl<C: Deref<Target = impl Signer> + Clone> Client<C> {
    /// Derive the update address for the captured order identity.
    pub fn find_order_update_address(
        &self,
        order: &Pubkey,
        market: &Pubkey,
        order_id: u64,
    ) -> Pubkey {
        crate::pda::find_order_update_address(order, market, order_id, self.store_program_id()).0
    }

    /// Fetch an update account at its address, if it exists.
    pub async fn order_update(&self, address: &Pubkey) -> crate::Result<Option<OrderUpdate>> {
        let account = self
            .raw_account_with_config(
                address,
                RpcAccountInfoConfig {
                    encoding: Some(UiAccountEncoding::Base64),
                    commitment: Some(self.commitment()),
                    ..Default::default()
                },
            )
            .await?
            .into_value();
        account
            .map(|account| {
                if account.owner != *self.store_program_id() {
                    return Err(crate::Error::custom(
                        "order update is not owned by the Store program",
                    ));
                }
                let update =
                    ZeroCopy::<OrderUpdate>::try_deserialize(&mut account.data.as_slice())?.0;
                if self.find_order_update_address(&update.order, &update.market, update.order_id)
                    != *address
                {
                    return Err(crate::Error::custom(
                        "order update address does not match its stored identity",
                    ));
                }
                Ok(update)
            })
            .transpose()
    }

    /// List updates for a store and optionally one owner, with their observed cleanup status.
    /// The Store checks that status again when a close is submitted.
    pub async fn order_updates(
        &self,
        store: &Pubkey,
        owner: Option<&Pubkey>,
    ) -> crate::Result<WithSlot<BTreeMap<Pubkey, OrderUpdateStatus>>> {
        let commitment = Some(self.commitment());
        let owner_filter = owner.map(|owner| {
            RpcFilterType::Memcmp(Memcmp::new_base58_encoded(
                bytemuck::offset_of!(OrderUpdate, owner) + DISC_OFFSET,
                owner.as_ref(),
            ))
        });
        let updates = self
            .store_accounts_with_config::<ZeroCopy<OrderUpdate>>(
                Some(StoreFilter::new(
                    store,
                    bytemuck::offset_of!(OrderUpdate, store),
                )),
                owner_filter,
                ProgramAccountsConfig {
                    commitment,
                    ..Default::default()
                },
            )
            .await?;
        let slot = updates.slot();
        let updates = updates.into_value();
        let addresses = updates
            .iter()
            .map(|(_, update)| update.0.order)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let config = RpcAccountInfoConfig {
            encoding: Some(UiAccountEncoding::Base64),
            commitment,
            min_context_slot: Some(slot),
            ..Default::default()
        };
        let mut orders = BTreeMap::new();
        for addresses in addresses.chunks(MAX_MULTIPLE_ACCOUNTS) {
            let keys = addresses
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            let response = self
                .rpc()
                .send::<Response<Vec<Option<UiAccount>>>>(
                    RpcRequest::GetMultipleAccounts,
                    serde_json::json!([keys, config]),
                )
                .await
                .map_err(crate::Error::custom)?;
            if addresses.len() != response.value.len() || response.context.slot < slot {
                return Err(crate::Error::custom(
                    "incomplete order lookup for pending updates",
                ));
            }
            for (address, account) in addresses.iter().zip(response.value) {
                let account = account
                    .map(|account| {
                        account.decode().ok_or_else(|| {
                            crate::Error::custom(format!(
                                "could not decode referenced order {address}"
                            ))
                        })
                    })
                    .transpose()?;
                orders.insert(
                    *address,
                    decode_order(account.as_ref(), self.store_program_id())?,
                );
            }
        }

        let statuses = updates
            .into_iter()
            .map(|(address, ZeroCopy(update))| {
                let order = orders.get(&update.order).and_then(Option::as_ref);
                let closable = !order_waits_for_update(order, &update)?;
                Ok((address, OrderUpdateStatus { update, closable }))
            })
            .collect::<crate::Result<_>>()?;
        Ok(WithSlot::new(slot, statuses))
    }
}

fn decode_order(account: Option<&Account>, program: &Pubkey) -> crate::Result<Option<Order>> {
    let Some(account) = account.filter(|account| {
        account.owner == *program && account.data.starts_with(Order::DISCRIMINATOR)
    }) else {
        return Ok(None);
    };
    Ok(Some(
        ZeroCopy::<Order>::try_deserialize(&mut account.data.as_slice())?.0,
    ))
}

fn order_waits_for_update(order: Option<&Order>, update: &OrderUpdate) -> crate::Result<bool> {
    let Some(order) = order
        .filter(|order| order.header.id == update.order_id && order.header.market == update.market)
    else {
        return Ok(false);
    };
    Ok(PendingOrderChange::from_order(order)?
        .is_some_and(|pending| pending.kind == PendingChange::Update))
}

/// Delayed-change errors reported by the Store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderChangeError {
    /// A requested cancel or update is still pending.
    Pending,
    /// Execution requires applying the pending update first.
    UpdateNotApplied,
    /// Use a delayed request before trying the direct operation.
    Delayed,
    /// The Store currently uses the direct operation.
    NotDelayed,
    /// The submitted order ID no longer matches.
    OrderIdMismatched,
    /// The submitted market no longer matches.
    MarketMismatched,
    /// The caller is not permitted to apply yet.
    PermissionDenied,
    /// The oracle timestamps exceed the order's allowed upper bound.
    OracleTimestampsTooNew,
}

impl OrderChangeError {
    /// Classify a custom code after the caller has established that it came from the Store.
    pub fn from_store_code(code: u32) -> Option<Self> {
        // These are the published code allocations in the Store IDL.
        Some(match code {
            6139 => Self::Pending,
            6140 => Self::UpdateNotApplied,
            6141 => Self::Delayed,
            6142 => Self::NotDelayed,
            6146 => Self::OrderIdMismatched,
            6024 => Self::MarketMismatched,
            6004 => Self::PermissionDenied,
            6045 => Self::OracleTimestampsTooNew,
            _ => return None,
        })
    }

    /// Classify an Anchor preflight failure only when the emitting program is the Store.
    pub fn from_preflight(error: &crate::Error, store_program: &Pubkey) -> Option<Self> {
        let crate::Error::Anchor(error) = error else {
            return None;
        };
        Self::from_logs(&error.logs, error.error_code_number, store_program)
    }

    /// Classify a failed confirmed transaction whose logs identify the Store as the source.
    pub fn from_confirmed(
        meta: &solana_transaction_status::UiTransactionStatusMeta,
        store_program: &Pubkey,
    ) -> Option<Self> {
        use solana_sdk::{instruction::InstructionError, transaction::TransactionError};
        use solana_transaction_status::option_serializer::OptionSerializer;

        let Some(TransactionError::InstructionError(_, InstructionError::Custom(code))) = &meta.err
        else {
            return None;
        };
        let OptionSerializer::Some(logs) = &meta.log_messages else {
            return None;
        };
        Self::from_logs(logs, *code, store_program)
    }

    fn from_logs(logs: &[String], code: u32, store_program: &Pubkey) -> Option<Self> {
        let store = store_program.to_string();
        let mut programs = Vec::new();
        for log in logs {
            if let Some(message) = log.strip_prefix("Program ") {
                if let Some((program, _)) = message.split_once(" invoke [") {
                    programs.push(program);
                } else if let Some((program, _)) = message
                    .split_once(" failed:")
                    .or_else(|| message.split_once(" success"))
                {
                    if programs.pop() != Some(program) {
                        return None;
                    }
                }
            }
            if let Some(message) = log.strip_prefix("Program log: AnchorError ") {
                let (_, details) = message.split_once("Error Number: ")?;
                let (number, _) = details.split_once('.')?;
                if number.parse::<u32>().ok() == Some(code)
                    && programs.last() == Some(&store.as_str())
                {
                    return Self::from_store_code(code);
                }
                return None;
            }
        }
        None
    }
}

/// Logs and Store-attributed error for a rejected order change or execution.
pub struct OrderChangeFailure {
    /// Store error when the transaction status and logs support attribution.
    pub kind: Option<OrderChangeError>,
    /// Preflight or confirmed transaction logs.
    pub logs: Vec<String>,
}

impl<C: Deref<Target = impl Signer> + Clone> Client<C> {
    /// Read diagnostics for a preflight rejection or the exact failed signature.
    ///
    /// Returns no diagnostics when the outcome is unresolved or confirmed metadata is unavailable.
    pub async fn order_change_failure(&self, error: &crate::Error) -> Option<OrderChangeFailure> {
        use gmsol_solana_utils::Error as UtilsError;
        use solana_client::{
            client_error::ClientErrorKind,
            rpc_config::RpcTransactionConfig,
            rpc_request::{RpcError, RpcResponseErrorData},
        };
        use solana_sdk::commitment_config::CommitmentConfig;
        use solana_transaction_status::{
            option_serializer::OptionSerializer, UiTransactionEncoding,
        };

        let store = self.store_program_id();
        match error {
            crate::Error::Anchor(anchor) => Some(OrderChangeFailure {
                kind: OrderChangeError::from_preflight(error, store),
                logs: anchor.logs.clone(),
            }),
            crate::Error::SolanaUtils(UtilsError::Client(error)) => {
                let ClientErrorKind::RpcError(RpcError::RpcResponseError {
                    data: RpcResponseErrorData::SendTransactionPreflightFailure(simulation),
                    ..
                }) = error.kind()
                else {
                    return None;
                };
                Some(OrderChangeFailure {
                    kind: None,
                    logs: simulation.logs.clone()?,
                })
            }
            crate::Error::SolanaUtils(UtilsError::TransactionFailed { signature, source }) => {
                let transaction = self
                    .rpc()
                    .get_transaction_with_config(
                        signature,
                        RpcTransactionConfig {
                            encoding: Some(UiTransactionEncoding::Base64),
                            commitment: Some(CommitmentConfig::confirmed()),
                            max_supported_transaction_version: Some(0),
                        },
                    )
                    .await
                    .ok()?;
                let meta = transaction.transaction.meta?;
                if meta.err.as_ref() != Some(source) {
                    return None;
                }
                let kind = OrderChangeError::from_confirmed(&meta, store);
                let OptionSerializer::Some(logs) = meta.log_messages else {
                    return None;
                };
                Some(OrderChangeFailure { kind, logs })
            }
            _ => None,
        }
    }
}

/// Identify the expected request when reading a confirmed receipt.
#[derive(Debug, Clone, Copy)]
pub enum OrderChangeRequest {
    /// A cancel request.
    Cancel,
    /// An update request for the specified update account.
    Update(Pubkey),
}

#[cfg(feature = "decode")]
impl<C: Deref<Target = impl Signer> + Clone> Client<C> {
    /// Read the effective time of the request in the specified confirmed transaction.
    /// The order snapshot identifies the store, owner and order ID shown for approval.
    pub async fn order_change_receipt(
        &self,
        signature: &solana_sdk::signature::Signature,
        address: &Pubkey,
        order: &Order,
        request: OrderChangeRequest,
    ) -> crate::Result<PendingOrderChange> {
        use futures_util::TryStreamExt;
        use gmsol_decode::{gmsol::programs::GMSOLCPIEvent, Decode};
        use solana_sdk::commitment_config::CommitmentConfig;

        let signatures = futures_util::stream::iter([Ok(WithSlot::new(0, *signature))]);
        let events = crate::client::transaction_history::extract_cpi_events(
            signatures,
            self.rpc(),
            self.store_program_id(),
            &self.store_event_authority(),
            CommitmentConfig::confirmed(),
            Some(1),
        );
        futures_util::pin_mut!(events);
        if let Some(events) = events.try_next().await? {
            for event in &events.value().events {
                let (store, event_order, owner, market_token, id, effective_at, kind) =
                    match (request, GMSOLCPIEvent::decode(event)?) {
                        (OrderChangeRequest::Cancel, GMSOLCPIEvent::OrderCancelRequested(e)) => (
                            e.store,
                            e.order,
                            e.owner,
                            e.market_token,
                            e.id,
                            e.effective_at,
                            PendingChange::Cancel,
                        ),
                        (
                            OrderChangeRequest::Update(pda),
                            GMSOLCPIEvent::OrderUpdateRequested(e),
                        ) if e.order_update == pda => (
                            e.store,
                            e.order,
                            e.owner,
                            e.market_token,
                            e.id,
                            e.effective_at,
                            PendingChange::Update,
                        ),
                        _ => continue,
                    };
                if store == order.header.store
                    && event_order == *address
                    && owner == order.header.owner
                    && market_token == order.market_token
                    && id == order.header.id
                {
                    return Ok(PendingOrderChange { kind, effective_at });
                }
            }
        }
        Err(crate::Error::NotFound)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gmsol_programs::bytemuck::Zeroable;
    use gmsol_solana_utils::cluster::Cluster;
    use solana_sdk::signature::Keypair;

    use super::*;
    use crate::client::{ops::ExchangeOps, ClientOptions};

    #[test]
    fn cancel_request_contains_the_captured_market_and_full_order_id() -> crate::Result<()> {
        let program = Pubkey::new_unique();
        let client = Client::new_with_options(
            Cluster::Localnet,
            Arc::new(Keypair::new()),
            ClientOptions::builder()
                .store_program_id(Some(program))
                .build(),
        )?;
        let address = Pubkey::new_unique();
        let mut order = Order::zeroed();
        order.header.store = Pubkey::new_unique();
        order.header.market = Pubkey::new_unique();
        order.header.id = (1 << 44) + 17;
        let instruction = client
            .request_cancel_order(&address, &order)
            .take_instruction()
            .unwrap();
        assert_eq!(instruction.program_id, program);
        assert_eq!(&instruction.data[8..], &order.header.id.to_le_bytes());
        assert_eq!(
            instruction
                .accounts
                .iter()
                .map(|meta| meta.pubkey)
                .collect::<Vec<_>>(),
            [
                client.payer(),
                order.header.store,
                order.header.market,
                address,
                client.store_event_authority(),
                program
            ]
        );
        assert!(instruction.accounts[0].is_signer);
        assert!(!instruction.accounts[2].is_writable);
        assert!(instruction.accounts[3].is_writable);
        Ok(())
    }

    #[test]
    fn only_the_same_order_waiting_for_an_update_blocks_cleanup() -> crate::Result<()> {
        let mut update = OrderUpdate::zeroed();
        update.market = Pubkey::new_unique();
        update.order_id = 19;
        let mut order = Order::zeroed();
        order.header.market = update.market;
        order.header.id = update.order_id;
        order.header.pending_change = PendingChange::Update as u8;
        order.header.pending_effective_at = -1;
        assert!(order_waits_for_update(Some(&order), &update)?);
        assert!(!order_waits_for_update(None, &update)?);
        order.header.market = Pubkey::new_unique();
        assert!(!order_waits_for_update(Some(&order), &update)?);
        order.header.market = update.market;
        order.header.id += 1;
        assert!(!order_waits_for_update(Some(&order), &update)?);
        order.header.id = update.order_id;
        order.header.pending_change = PendingChange::None as u8;
        assert!(!order_waits_for_update(Some(&order), &update)?);
        order.header.pending_change = u8::MAX;
        assert!(order_waits_for_update(Some(&order), &update).is_err());
        Ok(())
    }

    #[test]
    fn only_store_preflight_errors_provide_delayed_order_guidance() {
        let store = Pubkey::new_unique();
        let callback = Pubkey::new_unique();
        let log = "Program log: AnchorError occurred. Error Code: OrderUpdateNotApplied. Error Number: 6140. Error Message: pending.";
        let error = |engine| {
            crate::Error::Anchor(crate::error::AnchorError {
                error_code_number: 6140,
                logs: vec![format!("Program {engine} invoke [1]"), log.into()],
                ..Default::default()
            })
        };
        assert_eq!(
            OrderChangeError::from_preflight(&error(store), &store),
            Some(OrderChangeError::UpdateNotApplied)
        );
        assert_eq!(
            OrderChangeError::from_preflight(&error(callback), &store),
            None
        );
    }

    #[test]
    fn confirmed_change_error_needs_both_store_logs_and_the_custom_error() {
        use solana_sdk::{instruction::InstructionError, transaction::TransactionError};
        use solana_transaction_status::{TransactionStatusMeta, UiTransactionStatusMeta};

        let store = Pubkey::new_unique();
        let logs = vec![
            format!("Program {store} invoke [1]"),
            "Program log: AnchorError occurred. Error Code: RequestChangePending. Error Number: 6139. Error Message: pending.".into(),
        ];
        let meta = |status| {
            UiTransactionStatusMeta::from(TransactionStatusMeta {
                status,
                log_messages: Some(logs.clone()),
                ..Default::default()
            })
        };
        let failure = |code| {
            Err(TransactionError::InstructionError(
                0,
                InstructionError::Custom(code),
            ))
        };
        assert_eq!(
            OrderChangeError::from_confirmed(&meta(failure(6139)), &store),
            Some(OrderChangeError::Pending)
        );
        assert_eq!(
            OrderChangeError::from_confirmed(&meta(failure(6139)), &Pubkey::new_unique()),
            None
        );
        let no_logs = UiTransactionStatusMeta::from(TransactionStatusMeta {
            status: failure(6139),
            ..Default::default()
        });
        assert_eq!(OrderChangeError::from_confirmed(&no_logs, &store), None);
        assert_eq!(
            OrderChangeError::from_confirmed(&meta(failure(6140)), &store),
            None
        );
        assert_eq!(
            OrderChangeError::from_confirmed(&meta(Ok(())), &store),
            None
        );
    }
}
