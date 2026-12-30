use eyre::OptionExt;
use gmsol_sdk::{
    client::order_change::{OrderChangeError, OrderChangeRequest},
    constants::MARKET_DECIMALS,
    core::order::OrderKind,
    ops::ExchangeOps,
    programs::{
        anchor_lang::prelude::Pubkey,
        gmsol_store::{accounts::Order, types::UpdateOrderParams},
    },
    utils::{Amount, Value},
};

use super::{
    super::{CommandClient, Context},
    get_token_amount_with_token_map, price_to_min_output_amount, to_unix_timestamp, unit_price,
};

mod guidance;
pub(super) use guidance::direct_failure;
#[cfg(feature = "execute")]
pub(super) use guidance::execution_failure;
use guidance::{failure, print_update_timing, send_request};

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
    RequestCancelOrder {
        order: Pubkey,
        /// Market account expected by the signer. Use together with --expected-order-id.
        #[arg(long, requires = "expected_order_id")]
        expected_market: Option<Pubkey>,
        /// Full order ID expected by the signer. Use together with --expected-market.
        #[arg(long, requires = "expected_market")]
        expected_order_id: Option<u64>,
    },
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
            Self::RequestCancelOrder {
                order: address,
                expected_market,
                expected_order_id,
            } => {
                let order = client.order(address).await?;
                require_order_store(store, &order)?;
                let expected = expected_market.zip(*expected_order_id);
                require_cancel_identity(&order, expected)?;
                println!(
                    "Cancel order {address} in Store {}, market {}, order ID {}.",
                    order.header.store, order.header.market, order.header.id
                );
                if client.sends_directly()
                    && expected.is_none()
                    && !dialoguer::Confirm::new()
                        .with_prompt("Request cancellation for this order identity?")
                        .default(false)
                        .interact()
                        .map_err(|err| eyre::eyre!("{err}. For automation, supply --expected-market and --expected-order-id"))?
                {
                    return Ok(());
                }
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
                require_order_store(store, &order)?;
                let params = update
                    .params(client, store, &order, "request-update-swap")
                    .await?;
                (&update.address, order, params, "update-order")
            }
            Self::RequestUpdateSwap { update } => {
                let order = client.order(&update.address).await?;
                require_order_store(store, &order)?;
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
                        failure(client, &error)
                            .await
                            .and_then(|failure| failure.kind),
                        Some(OrderChangeError::Pending | OrderChangeError::PermissionDenied)
                    ) {
                        if let Ok(Some(update)) = client.order_update(order_update).await {
                            eprintln!(
                                "{}",
                                print_update_timing(client, &update.store, update.effective_at)
                                    .await
                            );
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
                    if failure(client, &error)
                        .await
                        .and_then(|failure| failure.kind)
                        == Some(OrderChangeError::Pending)
                    {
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

fn require_order_store(store: &Pubkey, order: &Order) -> eyre::Result<()> {
    eyre::ensure!(
        order.header.store == *store,
        "Order belongs to Store {}, but the selected Store is {store}",
        order.header.store
    );
    Ok(())
}

fn require_cancel_identity(order: &Order, expected: Option<(Pubkey, u64)>) -> eyre::Result<()> {
    eyre::ensure!(
        expected.is_none_or(|identity| identity == (order.header.market, order.header.id)),
        "Order identity changed. Current market {}, order ID {}. Review it before signing.",
        order.header.market,
        order.header.id
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    fn parse(
        args: impl IntoIterator<Item = &'static str>,
    ) -> Result<OrderChangeCommand, clap::Error> {
        use super::super::Command;
        use crate::commands::Commands;

        let parsed = crate::Inner::try_parse_from(["gmsol", "exchange"].into_iter().chain(args))?;
        let Commands::Exchange(exchange) = parsed.command else {
            panic!("expected exchange command");
        };
        let Command::OrderChange(command) = exchange.command else {
            panic!("expected delayed order command");
        };
        Ok(command)
    }

    #[test]
    fn applying_an_order_update_claims_a_fee_only_when_requested() {
        let args = ["apply-order-update", "11111111111111111111111111111111"];
        assert!(matches!(
            parse(args).unwrap(),
            OrderChangeCommand::ApplyOrderUpdate {
                execution_fee_lamports: 0,
                ..
            }
        ));
        assert!(matches!(
            parse(args.into_iter().chain(["--execution-fee-lamports", "35"])).unwrap(),
            OrderChangeCommand::ApplyOrderUpdate {
                execution_fee_lamports: 35,
                ..
            }
        ));
    }

    #[test]
    fn request_commands_distinguish_position_updates_and_limit_swaps() {
        let address = "11111111111111111111111111111111";
        assert!(matches!(
            parse(["request-update-order", address, "--size", "2"]).unwrap(),
            OrderChangeCommand::RequestUpdateOrder { update } if update.size.is_some()
        ));
        assert!(parse(["request-update-swap", address, "--size", "2"]).is_err());
        assert!(matches!(
            parse(["request-update-swap", address, "--price", "2"]).unwrap(),
            OrderChangeCommand::RequestUpdateSwap { update } if update.price.is_some()
        ));
    }

    #[test]
    fn cancel_requires_both_expected_identity_fields() {
        let address = "11111111111111111111111111111111";
        assert!(parse([
            "request-cancel-order",
            address,
            "--expected-market",
            address
        ])
        .is_err());
        assert!(parse(["request-cancel-order", address, "--expected-order-id", "42"]).is_err());
        assert!(parse([
            "request-cancel-order",
            address,
            "--expected-market",
            address,
            "--expected-order-id",
            "42",
        ])
        .is_ok());
    }

    #[test]
    fn cancel_rejects_a_changed_market_or_full_id() {
        use gmsol_sdk::programs::bytemuck::Zeroable;

        let mut order = Order::zeroed();
        let market = Pubkey::new_unique();
        let id = (1_u64 << 32) + 42;
        order.header.market = market;
        order.header.id = id;
        assert!(require_cancel_identity(&order, Some((market, id))).is_ok());
        assert!(require_cancel_identity(&order, Some((market, 42))).is_err());
        assert!(require_cancel_identity(&order, Some((Pubkey::new_unique(), id))).is_err());
    }

    #[test]
    fn delayed_requests_reject_a_different_store_before_conversion() {
        use gmsol_sdk::programs::bytemuck::Zeroable;

        let mut order = Order::zeroed();
        order.header.store = Pubkey::new_unique();
        assert!(require_order_store(&order.header.store, &order).is_ok());
        assert!(require_order_store(&Pubkey::new_unique(), &order).is_err());
    }
}
