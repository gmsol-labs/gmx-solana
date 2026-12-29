use eyre::OptionExt;
use gmsol_sdk::{
    client::order_change::{OrderChangeError, OrderChangeRequest, PendingOrderChange},
    constants::MARKET_DECIMALS,
    core::{action::PendingChange, order::OrderKind},
    ops::ExchangeOps,
    programs::{
        anchor_lang::prelude::Pubkey,
        gmsol_store::{accounts::Order, types::UpdateOrderParams},
    },
    solana_utils::{bundle_builder::BundleBuilder, signer::LocalSignerRef},
    utils::{Amount, Value},
};

use super::{
    super::{display_signatures, CommandClient, Context},
    get_token_amount_with_token_map, price_to_min_output_amount, to_unix_timestamp, unit_price,
};

#[derive(Debug, clap::Args)]
pub(super) struct OrderUpdateArgs {
    /// Address of the order to update.
    pub(super) address: Pubkey,
    /// New trigger price.
    #[arg(long)]
    price: Option<Value>,
    /// New acceptable price.
    #[arg(long)]
    acceptable_price: Option<Value>,
    /// Minimum output amount or value.
    #[arg(long)]
    min_output: Option<Amount>,
    /// New size.
    #[arg(long)]
    size: Option<Value>,
    /// New valid-from time.
    #[arg(long)]
    valid_from_ts: Option<humantime::Timestamp>,
}

#[derive(Debug, clap::Args)]
pub(super) struct SwapUpdateArgs {
    /// Address of the limit-swap order to update.
    pub(super) address: Pubkey,
    /// New limit price from input token to output token.
    #[arg(long)]
    price: Option<Value>,
    /// New valid-from time.
    #[arg(long)]
    valid_from_ts: Option<humantime::Timestamp>,
}

#[derive(Debug, clap::Subcommand)]
pub(super) enum OrderChangeCommand {
    /// Request delayed cancellation of an order.
    RequestCancelOrder { order: Pubkey },
    /// Request a delayed update to a limit or stop-loss order.
    RequestUpdateOrder {
        #[command(flatten)]
        update: OrderUpdateArgs,
    },
    /// Request a delayed update to a limit-swap order.
    RequestUpdateSwap {
        #[command(flatten)]
        update: SwapUpdateArgs,
    },
    /// Apply a requested update after it becomes eligible.
    ApplyOrderUpdate {
        order_update: Pubkey,
        /// Fee to claim as a keeper, in lamports. The Store caps it at the deposit.
        #[arg(long, default_value_t)]
        execution_fee_lamports: u64,
    },
    /// List obsolete order updates for the configured store.
    ListOrderUpdates {
        /// Owner to list updates for. Defaults to the payer.
        #[arg(long, conflicts_with = "all")]
        owner: Option<Pubkey>,
        /// List updates for every owner.
        #[arg(long)]
        all: bool,
        /// Also list updates that are still needed.
        #[arg(long)]
        include_pending: bool,
    },
    /// Close an obsolete update and refund its owner.
    CloseOrderUpdate { order_update: Pubkey },
}

impl OrderUpdateArgs {
    pub(super) async fn params(
        &self,
        client: &CommandClient,
        store: &Pubkey,
        order: &Order,
        swap_command: &str,
    ) -> eyre::Result<UpdateOrderParams> {
        let kind = order.params.kind()?;
        let token_map = if self.price.is_some()
            || self.acceptable_price.is_some()
            || matches!(kind, OrderKind::LimitIncrease) && self.min_output.is_some()
        {
            Some(client.authorized_token_map(store).await?)
        } else {
            None
        };
        let min_output = match kind {
            OrderKind::LimitDecrease | OrderKind::StopLossDecrease => self
                .min_output
                .as_ref()
                .map(|value| value.to_u128(MARKET_DECIMALS))
                .transpose()?,
            OrderKind::LimitIncrease => self
                .min_output
                .as_ref()
                .map(|amount| {
                    get_token_amount_with_token_map(
                        amount,
                        &order.params.collateral_token,
                        token_map.as_ref().ok_or_eyre("missing token map")?,
                    )
                    .map(Into::into)
                })
                .transpose()?,
            OrderKind::LimitSwap => eyre::bail!("Use `exchange {swap_command}` for limit swaps"),
            _ => eyre::bail!("{kind:?} is not updatable"),
        };
        let (trigger_price, acceptable_price) =
            if self.price.is_some() || self.acceptable_price.is_some() {
                let market = client.market(&order.header.market).await?;
                let token_map = token_map.as_ref().ok_or_eyre("missing token map")?;
                (
                    self.price
                        .as_ref()
                        .map(|price| unit_price(price, token_map, &market))
                        .transpose()?,
                    self.acceptable_price
                        .as_ref()
                        .map(|price| unit_price(price, token_map, &market))
                        .transpose()?,
                )
            } else {
                (None, None)
            };

        Ok(UpdateOrderParams {
            size_delta_value: self.size.as_ref().map(|size| size.to_u128()).transpose()?,
            acceptable_price,
            trigger_price,
            min_output,
            valid_from_ts: self
                .valid_from_ts
                .as_ref()
                .map(to_unix_timestamp)
                .transpose()?,
        })
    }
}

impl SwapUpdateArgs {
    pub(super) async fn params(
        &self,
        client: &CommandClient,
        store: &Pubkey,
        order: &Order,
    ) -> eyre::Result<UpdateOrderParams> {
        eyre::ensure!(
            matches!(order.params.kind()?, OrderKind::LimitSwap),
            "the given order is not a limit-swap order"
        );
        let min_output = if let Some(price) = self.price {
            let token_map = client.authorized_token_map(store).await?;
            Some(
                price_to_min_output_amount(
                    &token_map,
                    &order
                        .tokens
                        .initial_collateral
                        .token()
                        .ok_or_eyre("missing swap in token")?,
                    order.params.initial_collateral_delta_amount,
                    &order
                        .tokens
                        .final_output_token
                        .token()
                        .ok_or_eyre("missing swap out token")?,
                    price,
                )
                .ok_or_eyre("invalid price")?
                .into(),
            )
        } else {
            None
        };
        Ok(UpdateOrderParams {
            size_delta_value: None,
            acceptable_price: None,
            trigger_price: None,
            min_output,
            valid_from_ts: self
                .valid_from_ts
                .as_ref()
                .map(to_unix_timestamp)
                .transpose()?,
        })
    }
}

impl OrderChangeCommand {
    pub(super) async fn execute(&self, ctx: Context<'_>) -> eyre::Result<()> {
        let client = ctx.client()?;
        let store = ctx.store();
        let options = ctx.bundle_options();
        let (address, order, params, direct_command) = match self {
            Self::RequestCancelOrder { order: address } => {
                let order = client.order(address).await?;
                let bundle = client
                    .request_cancel_order(address, &order)
                    .into_bundle_with_options(options)?;
                return send_request(
                    client,
                    bundle,
                    address,
                    &order,
                    OrderChangeRequest::Cancel,
                    "close-order",
                )
                .await;
            }
            Self::RequestUpdateOrder { update } => {
                let order = client.order(&update.address).await?;
                let params = update
                    .params(client, store, &order, "request-update-swap")
                    .await?;
                (&update.address, order, params, "update-order")
            }
            Self::RequestUpdateSwap { update } => {
                let order = client.order(&update.address).await?;
                let params = update.params(client, store, &order).await?;
                (&update.address, order, params, "update-swap")
            }
            Self::ListOrderUpdates {
                owner,
                all,
                include_pending,
            } => {
                let owner = (!all).then(|| owner.unwrap_or_else(|| client.payer()));
                let updates = client
                    .order_updates(store, owner.as_ref())
                    .await?
                    .into_value();
                let rows = updates
                    .into_iter()
                    .filter(|(_, status)| *include_pending || status.closable)
                    .map(|(address, status)| {
                        (
                            address,
                            serde_json::json!({
                                "order": status.update.order.to_string(),
                                "owner": status.update.owner.to_string(),
                                "market": status.update.market.to_string(),
                                "order_id": status.update.order_id,
                                "effective_at": status.update.effective_at,
                                "closable": status.closable,
                            }),
                        )
                    });
                println!(
                    "{}",
                    ctx.config()
                        .output()
                        .display_keyed_accounts(rows, Default::default())?
                );
                return Ok(());
            }
            Self::ApplyOrderUpdate {
                order_update,
                execution_fee_lamports,
            } => {
                let bundle = client
                    .apply_order_update(order_update, *execution_fee_lamports)
                    .await?
                    .into_bundle_with_options(options)?;
                if let Err(error) = client.send_or_serialize(bundle).await {
                    if matches!(
                        classify(client, &error),
                        Some(OrderChangeError::Pending | OrderChangeError::PermissionDenied)
                    ) {
                        if let Ok(Some(update)) = client.order_update(order_update).await {
                            let effective = format_effective_time(update.effective_at);
                            eprintln!("A keeper can apply from {effective}.");
                            if let Some(open_at) =
                                completion_time(client, &update.store, update.effective_at).await
                            {
                                eprintln!(
                                    "Other signers can apply from {}.",
                                    format_effective_time(open_at)
                                );
                            }
                        }
                    }
                    return Err(error.into());
                }
                return Ok(());
            }
            Self::CloseOrderUpdate { order_update } => {
                let bundle = client
                    .close_order_update(order_update)
                    .await?
                    .into_bundle_with_options(options)?;
                if let Err(error) = client.send_or_serialize(bundle).await {
                    if classify(client, &error) == Some(OrderChangeError::Pending) {
                        eprintln!("This update is still needed. Apply it or wait until it becomes obsolete.");
                    }
                    return Err(error.into());
                }
                return Ok(());
            }
        };

        eyre::ensure!(!params.is_empty(), "Provide at least one update parameter");
        let update =
            client.find_order_update_address(address, &order.header.market, order.header.id);
        let bundle = client
            .request_update_order(address, &order, params)
            .into_bundle_with_options(options)?;
        send_request(
            client,
            bundle,
            address,
            &order,
            OrderChangeRequest::Update(update),
            direct_command,
        )
        .await
    }
}

async fn send_request(
    client: &CommandClient,
    bundle: BundleBuilder<'_, LocalSignerRef>,
    address: &Pubkey,
    order: &Order,
    request: OrderChangeRequest,
    direct_command: &str,
) -> eyre::Result<()> {
    println!("Order: {address}");
    if let OrderChangeRequest::Update(update) = request {
        println!("Order update: {update}");
    }
    let mut signature = None;
    let result = client
        .send_or_serialize_with_callback(bundle, |signatures, error, steps| {
            signature = signatures.first().map(|signature| *signature.value());
            display_signatures(signatures, error, steps)
        })
        .await;
    if let Err(error) = result {
        match classify(client, &error) {
            Some(OrderChangeError::NotDelayed) => {
                eprintln!("Use the direct operation: `exchange {direct_command} {address}`.");
            }
            Some(OrderChangeError::OrderIdMismatched | OrderChangeError::MarketMismatched)
                if matches!(request, OrderChangeRequest::Cancel) =>
            {
                eprintln!("The order identity differs from the signed request. Review the current order before signing again.");
            }
            Some(OrderChangeError::Pending) => {
                print_pending(client, address).await;
            }
            None => {
                if let OrderChangeRequest::Update(update) = request {
                    if update_address_in_use(&error, &update)
                        && client
                            .order_update(&update)
                            .await
                            .is_ok_and(|account| account.is_some())
                    {
                        print_pending(client, address).await;
                    }
                }
            }
            _ => {}
        }
        return Err(error.into());
    }
    if let Some(signature) = signature {
        match client.order_change_receipt(&signature, address, order, request).await {
            Ok(receipt) => {
                println!("Effective at {}", format_effective_time(receipt.effective_at));
                if let Some(open_at) = completion_time(client, &order.header.store, receipt.effective_at).await {
                    let operation = match request {
                        OrderChangeRequest::Cancel => "Owner can close from",
                        OrderChangeRequest::Update(_) => "Non-keepers can apply from",
                    };
                    println!("{operation} {}", format_effective_time(open_at));
                }
            }
            Err(error) => eprintln!("Effective time unavailable for confirmed transaction {signature}: {error}. Check the transaction or the current order before retrying."),
        }
    }
    Ok(())
}

fn update_address_in_use(error: &gmsol_sdk::Error, address: &Pubkey) -> bool {
    use gmsol_sdk::solana_utils::solana_client::{
        client_error::ClientErrorKind,
        rpc_request::{RpcError, RpcResponseErrorData},
    };

    let gmsol_sdk::Error::SolanaUtils(gmsol_sdk::SolanaUtilsError::Client(error)) = error else {
        return false;
    };
    let ClientErrorKind::RpcError(RpcError::RpcResponseError {
        data: RpcResponseErrorData::SendTransactionPreflightFailure(simulation),
        ..
    }) = error.kind()
    else {
        return false;
    };
    let address = address.to_string();
    simulation.logs.iter().flatten().any(|log| {
        log.starts_with("Program log: Allocate:")
            && log.contains(address.as_str())
            && log.ends_with("already in use")
    })
}

fn classify(client: &CommandClient, error: &gmsol_sdk::Error) -> Option<OrderChangeError> {
    OrderChangeError::from_preflight(error, client.store_program_id())
}

pub(super) async fn direct_failure(
    client: &CommandClient,
    address: &Pubkey,
    error: &gmsol_sdk::Error,
    request: &str,
) {
    match classify(client, error) {
        Some(OrderChangeError::Delayed) => {
            eprintln!("Use the delayed request: `exchange {request} {address}`.");
            print_pending(client, address).await;
        }
        Some(OrderChangeError::Pending) => {
            print_pending(client, address).await;
        }
        _ => {}
    }
}

#[cfg(feature = "execute")]
pub(super) async fn execution_failure(
    client: &CommandClient,
    address: &Pubkey,
    error: &gmsol_sdk::Error,
) {
    if classify(client, error) == Some(OrderChangeError::UpdateNotApplied) {
        eprintln!("Apply the pending update with `exchange apply-order-update <ORDER_UPDATE>` before rebuilding and retrying execution.");
        print_pending(client, address).await;
    }
}

async fn print_pending(client: &CommandClient, address: &Pubkey) {
    let Ok(order) = client.order(address).await else {
        return;
    };
    let Ok(Some(pending)) = PendingOrderChange::from_order(&order) else {
        return;
    };
    let effective = format_effective_time(pending.effective_at);
    match pending.kind {
        PendingChange::Cancel => {
            eprintln!("Pending cancel effective at {effective}.");
            if let Some(time) =
                completion_time(client, &order.header.store, pending.effective_at).await
            {
                eprintln!(
                    "Close with `exchange close-order {address}` from {}.",
                    format_effective_time(time)
                );
            }
        }
        PendingChange::Update => {
            let update =
                client.find_order_update_address(address, &order.header.market, order.header.id);
            eprintln!("Pending update effective at {effective}. Use `exchange apply-order-update {update}` once eligible.");
        }
        _ => {}
    }
}

async fn completion_time(client: &CommandClient, store: &Pubkey, effective_at: i64) -> Option<i64> {
    let store = client.store(store).await.ok()?;
    let delay = if store.amount.request_change_delay == 0 {
        0
    } else {
        store.amount.oracle_max_age
    };
    effective_at.checked_add_unsigned(delay)
}

fn format_effective_time(timestamp: i64) -> String {
    use time::{format_description::well_known::Rfc3339, OffsetDateTime};
    OffsetDateTime::from_unix_timestamp(timestamp)
        .ok()
        .and_then(|time| time.format(&Rfc3339).ok())
        .map_or_else(
            || format!("{timestamp} (Unix seconds)"),
            |utc| format!("{utc} ({timestamp})"),
        )
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Arguments {
        #[command(subcommand)]
        command: OrderChangeCommand,
    }

    #[test]
    fn applying_an_order_update_claims_a_fee_only_when_requested() {
        let address = Pubkey::new_unique().to_string();
        let args = ["gmsol", "apply-order-update", &address];
        assert!(matches!(
            Arguments::try_parse_from(args).unwrap().command,
            OrderChangeCommand::ApplyOrderUpdate {
                execution_fee_lamports: 0,
                ..
            }
        ));
        assert!(matches!(
            Arguments::try_parse_from(args.into_iter().chain(["--execution-fee-lamports", "35"]))
                .unwrap()
                .command,
            OrderChangeCommand::ApplyOrderUpdate {
                execution_fee_lamports: 35,
                ..
            }
        ));
    }

    #[test]
    fn request_commands_distinguish_position_updates_and_limit_swaps() {
        let address = Pubkey::new_unique().to_string();
        assert!(Arguments::try_parse_from([
            "gmsol",
            "request-update-order",
            &address,
            "--size",
            "2"
        ])
        .is_ok());
        assert!(Arguments::try_parse_from([
            "gmsol",
            "request-update-swap",
            &address,
            "--size",
            "2"
        ])
        .is_err());
        assert!(Arguments::try_parse_from([
            "gmsol",
            "request-update-swap",
            &address,
            "--price",
            "2"
        ])
        .is_ok());
    }
}
