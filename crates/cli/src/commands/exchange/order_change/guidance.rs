use gmsol_sdk::{
    client::order_change::{OrderChangeError, OrderChangeRequest, PendingOrderChange},
    core::action::PendingChange,
    programs::{anchor_lang::prelude::Pubkey, gmsol_store::accounts::Order},
    solana_utils::{bundle_builder::BundleBuilder, signer::LocalSignerRef},
};

use super::super::super::{display_signatures, CommandClient};

pub(in super::super) fn preflight_error(
    client: &CommandClient,
    error: &gmsol_sdk::Error,
) -> Option<OrderChangeError> {
    if !client.sends_directly() {
        return None;
    }
    OrderChangeError::from_preflight(error, client.store_program_id())
}

pub(super) async fn reject_pending_change(
    client: &CommandClient,
    address: &Pubkey,
    order: &Order,
) -> eyre::Result<()> {
    if let Some(pending) = PendingOrderChange::from_order(order)? {
        eyre::bail!(
            "{}",
            pending_guidance(client, address, order, pending).await
        );
    }
    Ok(())
}

pub(super) async fn send_request(
    client: &CommandClient,
    bundle: BundleBuilder<'_, LocalSignerRef>,
    address: &Pubkey,
    order: &Order,
    request: OrderChangeRequest,
    direct_command: &str,
) -> eyre::Result<()> {
    if let OrderChangeRequest::Update = request {
        let update =
            client.find_order_update_address(address, &order.header.market, order.header.id);
        println!("Order: {address}");
        println!("Order update: {update}");
    }
    if !client.sends_directly() {
        return Ok(client.send_or_serialize(bundle).await?);
    }

    let mut signature = None;
    let result = client
        .send_or_serialize_with_callback(bundle, |signatures, error, steps| {
            signature = signatures.first().map(|signature| *signature.value());
            display_signatures(signatures, error, steps)
        })
        .await;
    if let Err(error) = result {
        request_failure(client, address, request, direct_command, &error).await;
        return Err(error.into());
    }

    if let Some(signature) = signature {
        match client
            .confirmed_order_change(&signature, address, order, request)
            .await
        {
            Ok(change) => {
                let time = format_effective_time(change.effective_at);
                println!("Effective at {time}");
                let settings = change_settings(client, &order.header.store).await;
                match request {
                    OrderChangeRequest::Cancel => println!(
                        "{}",
                        owner_close_guidance(address, change.effective_at, settings)
                    ),
                    OrderChangeRequest::Update => {
                        let update = client.find_order_update_address(
                            address,
                            &order.header.market,
                            order.header.id,
                        );
                        println!("{}", apply_guidance(&update, change.effective_at, settings));
                    }
                }
            }
            Err(error) => {
                eprintln!("Request transaction {signature}. Confirmed effective time unavailable: {error}.");
                eprintln!("Check the current order before submitting another request.");
                if let Ok(current) = client.order(address).await {
                    eprintln!(
                        "Current order {address}, market {}, id {}:",
                        current.header.market, current.header.id
                    );
                    match PendingOrderChange::from_order(&current) {
                        Ok(Some(pending)) => eprintln!(
                            "{}",
                            pending_guidance(client, address, &current, pending).await
                        ),
                        Ok(None) => eprintln!("No pending change on the current order."),
                        Err(_) => eprintln!("Current pending change is unavailable."),
                    }
                }
            }
        }
    }
    Ok(())
}

async fn request_failure(
    client: &CommandClient,
    address: &Pubkey,
    request: OrderChangeRequest,
    direct_command: &str,
    error: &gmsol_sdk::Error,
) {
    match preflight_error(client, error) {
        Some(OrderChangeError::RequestChangeNotDelayed) => {
            let flags = if matches!(request, OrderChangeRequest::Update) {
                " with the same update flags"
            } else {
                ""
            };
            eprintln!("Use the direct operation: `exchange {direct_command} {address}`{flags}.");
        }
        Some(OrderChangeError::RequestChangePending) => {
            print_current_pending(client, address).await;
        }
        _ => eprintln!(
            "Check the current order and transaction status before requesting another change."
        ),
    }
}

pub(in super::super) async fn direct_failure(
    client: &CommandClient,
    address: &Pubkey,
    error: &gmsol_sdk::Error,
    request: &str,
) {
    let Some(
        kind @ (OrderChangeError::RequestChangeDelayed | OrderChangeError::RequestChangePending),
    ) = preflight_error(client, error)
    else {
        return;
    };
    let Ok(order) = client.order(address).await else {
        eprintln!("Current order unavailable. Check its pending change before requesting another.");
        return;
    };
    match PendingOrderChange::from_order(&order) {
        Ok(Some(pending)) => eprintln!(
            "{}",
            pending_guidance(client, address, &order, pending).await
        ),
        Ok(None) if kind == OrderChangeError::RequestChangeDelayed => {
            eprintln!("{}", delayed_request_guidance(address, request));
        }
        _ => eprintln!("Check the current order before requesting another change."),
    }
}

fn delayed_request_guidance(address: &Pubkey, request: &str) -> String {
    let command = format!("Use `exchange {request} {address}`.");
    match request {
        "request-update-order" => format!(
            "{command} Repeat only `--price`, `--acceptable-price`, `--min-output`, `--size`, or `--valid-from-ts`. Set position retention separately with `exchange update-order {address}` and either `--keep-position` or `--close-position` alone."
        ),
        "request-update-swap" => {
            format!("{command} Repeat only `--price` or `--valid-from-ts`.")
        }
        _ => command,
    }
}

#[cfg(feature = "execute")]
pub(in super::super) async fn execution_failure(
    client: &CommandClient,
    address: &Pubkey,
    attempted: &Order,
    error: &gmsol_sdk::Error,
) {
    if preflight_error(client, error) != Some(OrderChangeError::OrderUpdateNotApplied) {
        return;
    }
    let Ok(order) = client.order(address).await else {
        return;
    };
    if (order.header.store, order.header.market, order.header.id)
        != (
            attempted.header.store,
            attempted.header.market,
            attempted.header.id,
        )
    {
        return;
    }
    if let Ok(Some(pending)) = PendingOrderChange::from_order(&order) {
        if pending.kind == PendingChange::Update {
            eprintln!(
                "{}",
                pending_guidance(client, address, &order, pending).await
            );
            eprintln!("Rebuild and retry execution after the update lands.");
        }
    }
}

async fn print_current_pending(client: &CommandClient, address: &Pubkey) {
    if let Ok(order) = client.order(address).await {
        if let Ok(Some(pending)) = PendingOrderChange::from_order(&order) {
            eprintln!(
                "{}",
                pending_guidance(client, address, &order, pending).await
            );
            return;
        }
    }
    eprintln!("Current pending change unavailable. Check the order before requesting another.");
}

async fn pending_guidance(
    client: &CommandClient,
    address: &Pubkey,
    order: &Order,
    pending: PendingOrderChange,
) -> String {
    let settings = change_settings(client, &order.header.store).await;
    match pending.kind {
        PendingChange::Cancel => format!(
            "Pending cancel effective at {}. {}",
            format_effective_time(pending.effective_at),
            owner_close_guidance(address, pending.effective_at, settings)
        ),
        PendingChange::Update => {
            let update =
                client.find_order_update_address(address, &order.header.market, order.header.id);
            apply_guidance(&update, pending.effective_at, settings)
        }
        _ => "Check the current order before requesting another change.".to_string(),
    }
}

#[derive(Clone, Copy)]
struct ChangeSettings {
    delay: u64,
    max_age: u64,
}

async fn change_settings(client: &CommandClient, store: &Pubkey) -> Option<ChangeSettings> {
    let store = client.store(store).await.ok()?;
    Some(ChangeSettings {
        delay: store.amount.request_change_delay,
        max_age: store.amount.oracle_max_age,
    })
}

fn completion_time(effective_at: i64, settings: Option<ChangeSettings>) -> Option<i64> {
    let settings = settings?;
    effective_at.checked_add_unsigned(if settings.delay == 0 {
        0
    } else {
        settings.max_age
    })
}

fn owner_close_guidance(
    address: &Pubkey,
    effective_at: i64,
    settings: Option<ChangeSettings>,
) -> String {
    if settings.is_some_and(|settings| settings.delay == 0) {
        return format!(
            "The delay is disabled. The owner can use `exchange close-order {address}` now."
        );
    }
    match completion_time(effective_at, settings) {
        Some(time) => format!(
            "The owner can use `exchange close-order {address}` from {}.",
            format_effective_time(time)
        ),
        None => {
            "Owner close time unavailable. Check the Store settings before closing.".to_string()
        }
    }
}

fn apply_guidance(update: &Pubkey, effective_at: i64, settings: Option<ChangeSettings>) -> String {
    format!(
        "Use `exchange apply-order-update {update}`. {}",
        update_timing(effective_at, settings)
    )
}

fn update_timing(effective_at: i64, settings: Option<ChangeSettings>) -> String {
    let effective = format_effective_time(effective_at);
    match completion_time(effective_at, settings) {
        Some(open_at) => format!(
            "A keeper can apply from {effective}. Other signers can apply from {}.",
            format_effective_time(open_at)
        ),
        None if settings.is_some() => format!(
            "The update is effective at {effective}. The Store's completion time overflows, so no signer can apply it with the current settings."
        ),
        None => format!("The update is effective at {effective}. Check the Store settings for apply eligibility."),
    }
}

pub(super) async fn format_update_timing(
    client: &CommandClient,
    store: &Pubkey,
    effective_at: i64,
) -> String {
    update_timing(effective_at, change_settings(client, store).await)
}

pub(super) fn format_effective_time(timestamp: i64) -> String {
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
    use super::*;

    #[test]
    fn delayed_update_guidance_only_repeats_flags_accepted_by_the_request() {
        use clap::Parser;

        let address = Pubkey::new_from_array([1; 32]);
        let address_arg = address.to_string();
        let direct = [
            "gmsol",
            "exchange",
            "update-order",
            &address_arg,
            "--price",
            "2",
            "--keep-position",
        ];
        crate::Inner::try_parse_from(direct).unwrap();
        for request in ["request-update-order", "request-update-swap"] {
            let advice = delayed_request_guidance(&address, request);
            assert!(advice.starts_with(&format!("Use `exchange {request} {address}`.")));
            let repeat = advice
                .split_once("Repeat only ")
                .unwrap()
                .1
                .split('.')
                .next()
                .unwrap();
            let mut args = vec!["gmsol", "exchange", request, &address_arg];
            for flag in repeat.split('`').skip(1).step_by(2) {
                args.extend([
                    flag,
                    if flag == "--valid-from-ts" {
                        "2026-01-01T00:00:00Z"
                    } else {
                        "2"
                    },
                ]);
            }
            assert!(args.contains(&"--price"));
            assert!(!args.contains(&"--keep-position") && !args.contains(&"--close-position"));
            crate::Inner::try_parse_from(args).unwrap();
        }
        assert!(delayed_request_guidance(&address, "request-update-order")
            .contains("Set position retention separately"));
    }

    #[test]
    fn overflowing_completion_time_does_not_promise_apply_to_any_signer() {
        let timing = update_timing(
            115,
            Some(ChangeSettings {
                delay: 60,
                max_age: u64::MAX,
            }),
        );
        assert!(timing.contains(&format_effective_time(115)));
        assert!(timing.contains("no signer can apply"));
    }

    #[test]
    fn clearing_the_delay_opens_close_without_changing_the_saved_update_time() {
        let address = Pubkey::new_from_array([1; 32]);
        let settings = Some(ChangeSettings {
            delay: 0,
            max_age: 30,
        });
        let effective_at = 115;
        let time = format_effective_time(effective_at);
        let close = owner_close_guidance(&address, effective_at, settings);
        assert!(close.ends_with("now."));
        assert_eq!(
            update_timing(effective_at, settings),
            format!("A keeper can apply from {time}. Other signers can apply from {time}.")
        );

        let settings = Some(ChangeSettings {
            delay: 60,
            max_age: 30,
        });
        let open_at = format_effective_time(145);
        assert_eq!(
            update_timing(effective_at, settings),
            format!("A keeper can apply from {time}. Other signers can apply from {open_at}.")
        );
    }
}
