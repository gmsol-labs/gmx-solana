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
    /// Derive the update address for the order address, market and current id.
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
        Ok(self.order_update_with_slot(address).await?.into_value())
    }

    async fn order_update_with_slot(
        &self,
        address: &Pubkey,
    ) -> crate::Result<WithSlot<Option<OrderUpdate>>> {
        let config = RpcAccountInfoConfig {
            encoding: Some(UiAccountEncoding::Base64),
            commitment: Some(self.commitment()),
            ..Default::default()
        };
        // Preserve the distinction between a missing account and malformed RPC data.
        let response = self
            .rpc()
            .send::<Response<Option<UiAccount>>>(
                RpcRequest::GetAccountInfo,
                serde_json::json!([address.to_string(), config]),
            )
            .await
            .map_err(crate::Error::custom)?;
        let account = decode_rpc_account(response.value, address)?;
        let update = account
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
                        "order update address does not match its order, market and id",
                    ));
                }
                Ok(update)
            })
            .transpose()?;
        Ok(WithSlot::new(response.context.slot, update))
    }

    /// Read one update and whether its order still needs it, at the client's commitment.
    /// Returns `None` if the update account is absent.
    pub async fn order_update_status(
        &self,
        address: &Pubkey,
    ) -> crate::Result<Option<OrderUpdateStatus>> {
        Ok(self
            .order_update_and_waiting_order(address)
            .await?
            .map(|(update, order)| OrderUpdateStatus {
                update,
                closable: order.is_none(),
            }))
    }

    pub(crate) async fn order_update_and_waiting_order(
        &self,
        address: &Pubkey,
    ) -> crate::Result<Option<(OrderUpdate, Option<Order>)>> {
        let snapshot = self.order_update_with_slot(address).await?;
        let slot = snapshot.slot();
        let Some(update) = snapshot.into_value() else {
            return Ok(None);
        };
        let order = self
            .orders_for_updates(&[update.order], slot.max(update.requested_at_slot))
            .await?
            .pop()
            .flatten();
        let waiting = order_waits_for_update(order.as_ref(), &update)?;
        Ok(Some((update, order.filter(|_| waiting))))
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
        let mut orders = BTreeMap::new();
        for addresses in addresses.chunks(MAX_MULTIPLE_ACCOUNTS) {
            let batch = self.orders_for_updates(addresses, slot).await?;
            orders.extend(addresses.iter().copied().zip(batch));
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

    async fn orders_for_updates(
        &self,
        addresses: &[Pubkey],
        min_context_slot: u64,
    ) -> crate::Result<Vec<Option<Order>>> {
        let keys = addresses
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let config = RpcAccountInfoConfig {
            encoding: Some(UiAccountEncoding::Base64),
            commitment: Some(self.commitment()),
            min_context_slot: Some(min_context_slot),
            ..Default::default()
        };
        // The RPC client method maps undecodable accounts to absence, which would advise cleanup.
        let response = self
            .rpc()
            .send::<Response<Vec<Option<UiAccount>>>>(
                RpcRequest::GetMultipleAccounts,
                serde_json::json!([keys, config]),
            )
            .await
            .map_err(crate::Error::custom)?;
        if addresses.len() != response.value.len() || response.context.slot < min_context_slot {
            return Err(crate::Error::custom(
                "incomplete order lookup for pending updates",
            ));
        }
        addresses
            .iter()
            .zip(response.value)
            .map(|(address, account)| {
                let account = decode_rpc_account(account, address)?;
                decode_order(account.as_ref(), self.store_program_id())
            })
            .collect()
    }
}

fn decode_rpc_account(
    account: Option<UiAccount>,
    address: &Pubkey,
) -> crate::Result<Option<Account>> {
    account
        .map(|account| {
            account
                .decode()
                .ok_or_else(|| crate::Error::custom(format!("could not decode account {address}")))
        })
        .transpose()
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

// Store error codes checked against the checked-in Store IDL.
const PERMISSION_DENIED: u32 = 6004;
const REQUEST_CHANGE_PENDING: u32 = 6139;
const ORDER_UPDATE_NOT_APPLIED: u32 = 6140;
const REQUEST_CHANGE_DELAYED: u32 = 6141;
const REQUEST_CHANGE_NOT_DELAYED: u32 = 6142;

/// Store errors used by delayed order commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OrderChangeError {
    /// Store returned `PermissionDenied`.
    PermissionDenied,
    /// Store returned `RequestChangePending`.
    RequestChangePending,
    /// Store returned `OrderUpdateNotApplied`.
    OrderUpdateNotApplied,
    /// Store returned `RequestChangeDelayed`.
    RequestChangeDelayed,
    /// Store returned `RequestChangeNotDelayed`.
    RequestChangeNotDelayed,
}

impl OrderChangeError {
    /// Classify a custom error code that the caller has attributed to the Store.
    pub fn from_store_code(code: u32) -> Option<Self> {
        Some(match code {
            PERMISSION_DENIED => Self::PermissionDenied,
            REQUEST_CHANGE_PENDING => Self::RequestChangePending,
            ORDER_UPDATE_NOT_APPLIED => Self::OrderUpdateNotApplied,
            REQUEST_CHANGE_DELAYED => Self::RequestChangeDelayed,
            REQUEST_CHANGE_NOT_DELAYED => Self::RequestChangeNotDelayed,
            _ => return None,
        })
    }

    /// Classify a preflight rejection when the runtime identifies the Store as its source.
    ///
    /// Returns `None` without a custom error and matching runtime invocation records.
    /// Confirmed failures are not inspected.
    pub fn from_preflight(error: &crate::Error, store_program: &Pubkey) -> Option<Self> {
        use gmsol_solana_utils::Error as UtilsError;
        use solana_client::{
            client_error::ClientErrorKind,
            rpc_request::{RpcError, RpcResponseErrorData},
        };
        use solana_sdk::{instruction::InstructionError, transaction::TransactionError};

        let (code, logs) = match error {
            crate::Error::Anchor(error) => (error.error_code_number, &error.logs),
            crate::Error::SolanaUtils(UtilsError::Client(error)) => {
                let ClientErrorKind::RpcError(RpcError::RpcResponseError {
                    data: RpcResponseErrorData::SendTransactionPreflightFailure(simulation),
                    ..
                }) = error.kind()
                else {
                    return None;
                };
                let Some(TransactionError::InstructionError(_, InstructionError::Custom(code))) =
                    &simulation.err
                else {
                    return None;
                };
                (*code, simulation.logs.as_ref()?)
            }
            _ => return None,
        };
        let (program, runtime_code) = failed_program(logs)?;
        (program == *store_program && code == runtime_code)
            .then(|| Self::from_store_code(code))
            .flatten()
    }
}

/// Attribute the outer failure to the first program that returned its code in that call chain.
fn failed_program(logs: &[String]) -> Option<(Pubkey, u32)> {
    let mut frames = Vec::<(Pubkey, Option<(Pubkey, u32)>)>::new();
    let mut failure = None;
    for log in logs {
        // Only the runtime emits "Program <pubkey> ...". Program log/data lines contain no
        // pubkey in that position, even if their payload includes a complete runtime record.
        let Some((program, event)) = log
            .strip_prefix("Program ")
            .and_then(|line| line.split_once(' '))
        else {
            continue;
        };
        let Ok(program) = program.parse::<Pubkey>() else {
            continue;
        };

        if let Some(depth) = event
            .strip_prefix("invoke [")
            .and_then(|depth| depth.strip_suffix(']'))
        {
            if depth.parse::<usize>().ok()? != frames.len() + 1 {
                return None;
            }
            frames.push((program, None));
        } else if event == "success" {
            if frames.pop()?.0 != program {
                return None;
            }
        } else if let Some(error) = event.strip_prefix("failed: ") {
            let (active, inner_failure) = frames.pop()?;
            if active != program {
                return None;
            }
            let custom = error
                .strip_prefix("custom program error: 0x")
                .and_then(|code| u32::from_str_radix(code, 16).ok());
            let origin = custom.map(|code| {
                inner_failure
                    .filter(|(_, inner_code)| *inner_code == code)
                    .unwrap_or((program, code))
            });
            match frames.last_mut() {
                Some((_, child)) => *child = origin,
                None => failure = origin,
            }
        }
    }
    frames.is_empty().then_some(failure).flatten()
}

/// The kind of order change expected in a confirmed transaction.
#[derive(Debug, Clone, Copy)]
pub enum OrderChangeRequest {
    /// A cancel request.
    Cancel,
    /// An update request.
    Update,
}

#[cfg(feature = "decode")]
impl<C: Deref<Target = impl Signer> + Clone> Client<C> {
    /// Read the effective time of the request in the specified confirmed transaction.
    /// The event must match the order address, Store, owner, market token, and id
    /// shown for approval, and the derived update address for an update request.
    ///
    /// Returns [`crate::Error::NotFound`] if the transaction has no matching committed
    /// event, including a failed transaction or an unrecognized event payload.
    /// RPC and transaction decoding errors, including unavailable history, are returned.
    pub async fn confirmed_order_change(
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
            self.store_program().rpc(),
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
                        (OrderChangeRequest::Update, GMSOLCPIEvent::OrderUpdateRequested(e))
                            if e.order_update
                                == self.find_order_update_address(
                                    address,
                                    &order.header.market,
                                    order.header.id,
                                ) =>
                        {
                            (
                                e.store,
                                e.order,
                                e.owner,
                                e.market_token,
                                e.id,
                                e.effective_at,
                                PendingChange::Update,
                            )
                        }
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
    fn cancel_request_uses_the_order_market_and_current_id() -> crate::Result<()> {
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
        order.header.pending_change = PendingChange::Cancel as u8;
        assert!(!order_waits_for_update(Some(&order), &update)?);
        order.header.pending_change = PendingChange::Update as u8;
        order.header.id += 1;
        assert!(!order_waits_for_update(Some(&order), &update)?);
        order.header.id = update.order_id;
        order.header.pending_change = PendingChange::None as u8;
        assert!(!order_waits_for_update(Some(&order), &update)?);
        order.header.pending_change = u8::MAX;
        assert!(order_waits_for_update(Some(&order), &update).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn update_status_ignores_stale_reads_and_distinguishes_a_closed_order(
    ) -> crate::Result<()> {
        use serde_json::json;
        use solana_account_decoder::encode_ui_account;
        use solana_client::nonblocking::rpc_client::RpcClient;

        let mut client = Client::new(Cluster::Localnet, Arc::new(Keypair::new()))?;
        let program = *client.store_program_id();
        let mut update = OrderUpdate::zeroed();
        update.order = Pubkey::new_unique();
        update.market = Pubkey::new_unique();
        update.order_id = 19;
        update.requested_at_slot = 25;
        let address =
            client.find_order_update_address(&update.order, &update.market, update.order_id);
        let account = |key: &Pubkey, disc: &[u8], bytes: &[u8]| {
            encode_ui_account(
                key,
                &Account {
                    owner: program,
                    data: [disc, bytes].concat(),
                    ..Default::default()
                },
                UiAccountEncoding::Base64,
                None,
                None,
            )
        };
        let update_account = json!(account(
            &address,
            OrderUpdate::DISCRIMINATOR,
            bytemuck::bytes_of(&update)
        ));
        let mut order = Order::zeroed();
        order.header.market = update.market;
        order.header.id = update.order_id;
        let old_order = account(
            &update.order,
            Order::DISCRIMINATOR,
            bytemuck::bytes_of(&order),
        );
        order.header.pending_change = PendingChange::Update as u8;
        let pending_order = account(
            &update.order,
            Order::DISCRIMINATOR,
            bytemuck::bytes_of(&order),
        );

        let set_rpc = |client: &mut Client<Arc<Keypair>>, update_json, order_slot, order_json| {
            let _ = client.rpc.take();
            let mocks = [
                (
                    RpcRequest::GetAccountInfo,
                    json!({"context": {"slot": 25}, "value": update_json}),
                ),
                (
                    RpcRequest::GetMultipleAccounts,
                    json!({"context": {"slot": order_slot}, "value": [order_json]}),
                ),
            ]
            .into();
            assert!(client
                .rpc
                .set(Arc::new(RpcClient::new_mock_with_mocks(
                    "succeeds".into(),
                    mocks
                )))
                .is_ok());
        };
        let stale = json!(old_order);
        set_rpc(&mut client, update_account.clone(), 24, stale.clone());
        assert!(client.apply_order_update(&address, 0).await.is_err());
        set_rpc(&mut client, update_account.clone(), 24, stale);
        assert!(client.order_update_status(&address).await.is_err());
        set_rpc(
            &mut client,
            serde_json::Value::Null,
            24,
            serde_json::Value::Null,
        );
        assert!(matches!(
            client.apply_order_update(&address, 0).await,
            Err(crate::Error::NotFound)
        ));
        let pending = json!(pending_order);
        set_rpc(&mut client, update_account.clone(), 25, pending.clone());
        assert!(
            !client
                .order_update_status(&address)
                .await?
                .unwrap()
                .closable
        );
        let mut malformed = pending;
        malformed["data"] = json!(["!", "base64"]);
        set_rpc(&mut client, update_account.clone(), 26, malformed);
        assert!(client.order_update_status(&address).await.is_err());
        set_rpc(&mut client, update_account, 26, serde_json::Value::Null);
        assert!(
            client
                .order_update_status(&address)
                .await?
                .unwrap()
                .closable
        );
        Ok(())
    }

    #[test]
    fn store_error_codes_match_the_idl() {
        let idl: serde_json::Value =
            serde_json::from_str(include_str!("../../../programs/idls/gmsol_store.json")).unwrap();
        for kind in [
            OrderChangeError::PermissionDenied,
            OrderChangeError::RequestChangePending,
            OrderChangeError::OrderUpdateNotApplied,
            OrderChangeError::RequestChangeDelayed,
            OrderChangeError::RequestChangeNotDelayed,
        ] {
            let code = idl["errors"]
                .as_array()
                .unwrap()
                .iter()
                .find(|error| error["name"] == format!("{kind:?}"))
                .unwrap()["code"]
                .as_u64()
                .unwrap();
            assert_eq!(
                OrderChangeError::from_store_code(code.try_into().unwrap()),
                Some(kind)
            );
        }
    }

    #[test]
    fn preflight_uses_runtime_frames_to_attribute_the_store_error() {
        let store = Pubkey::new_from_array([1; 32]);
        let callback = Pubkey::new_from_array([2; 32]);
        let fail = |program| {
            format!("Program {program} failed: custom program error: 0x{REQUEST_CHANGE_PENDING:x}")
        };
        let error = |logs| {
            crate::Error::Anchor(crate::error::AnchorError {
                error_code_number: REQUEST_CHANGE_PENDING,
                logs,
                ..Default::default()
            })
        };
        assert_eq!(OrderChangeError::from_preflight(&error(vec![
            format!("Program {store} invoke [1]"),
            format!("Program {callback} invoke [2]"),
            format!("Program log: Program {callback} failed: custom program error: 0x{REQUEST_CHANGE_PENDING:x}"),
            format!("Program {callback} success"),
            fail(store),
        ]), &store), Some(OrderChangeError::RequestChangePending));
        assert_eq!(
            OrderChangeError::from_preflight(
                &error(vec![
                    format!("Program {store} invoke [1]"),
                    format!("Program {callback} invoke [2]"),
                    fail(callback),
                    fail(store),
                ]),
                &store
            ),
            None
        );
    }
}
