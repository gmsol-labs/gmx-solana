use gmsol_sdk::{
    client::order_change::{
        OrderChangeError, OrderChangeFailure, OrderChangeRequest, PendingOrderChange,
    },
    core::action::PendingChange,
    programs::{anchor_lang::prelude::Pubkey, gmsol_store::accounts::Order},
    solana_utils::{bundle_builder::BundleBuilder, signer::LocalSignerRef},
};

use super::super::super::{display_signatures, CommandClient};

pub(in super::super) async fn failure(
    client: &CommandClient,
    error: &gmsol_sdk::Error,
) -> Option<OrderChangeFailure> {
    if client.sends_directly() {
        client.order_change_failure(error).await
    } else {
        None
    }
}

pub(super) async fn send_request(
    client: &CommandClient,
    bundle: BundleBuilder<'_, LocalSignerRef>,
    address: &Pubkey,
    order: &Order,
    request: OrderChangeRequest,
    direct_command: &str,
) -> eyre::Result<()> {
    if let OrderChangeRequest::Update(update) = request {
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
            .order_change_receipt(&signature, address, order, request)
            .await
        {
            Ok(receipt) => {
                let time = format_effective_time(receipt.effective_at);
                println!("Effective at {time}");
                let settings = change_settings(client, &order.header.store).await;
                match request {
                    OrderChangeRequest::Cancel => println!(
                        "{}",
                        owner_close_guidance(address, receipt.effective_at, settings)
                    ),
                    OrderChangeRequest::Update(update) => println!(
                        "{}",
                        apply_guidance(&update, receipt.effective_at, settings)
                    ),
                }
            }
            Err(error) => {
                eprintln!("Request transaction {signature}. Confirmed effective time unavailable: {error}.");
                eprintln!("Check the signature's status before retrying.");
                if let Ok(current) = client.order(address).await {
                    eprintln!(
                        "Current order {address}, market {}, ID {}:",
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
    let Some(failure) = failure(client, error).await else {
        return;
    };
    match failure.kind {
        Some(OrderChangeError::NotDelayed) => {
            let flags = if matches!(request, OrderChangeRequest::Update(_)) {
                " with the same update flags"
            } else {
                ""
            };
            eprintln!("Use the direct operation: `exchange {direct_command} {address}`{flags}.");
        }
        Some(OrderChangeError::OrderIdMismatched | OrderChangeError::MarketMismatched)
            if matches!(request, OrderChangeRequest::Cancel) =>
        {
            eprintln!("The order identity differs from the signed request. Review the current order before signing again.");
        }
        Some(OrderChangeError::Pending) => {
            print_current_pending(client, address).await;
        }
        None => {
            let OrderChangeRequest::Update(update) = request else {
                return;
            };
            if !duplicate_allocation(&failure.logs, &update) {
                return;
            }
            let Ok(order) = client.order(address).await else {
                return;
            };
            let Some(pending) =
                matching_update(client.store_program_id(), address, &order, &update)
            else {
                return;
            };
            if client
                .order_update(&update)
                .await
                .is_ok_and(|current| current.is_some())
            {
                eprintln!(
                    "{}",
                    pending_guidance(client, address, &order, pending).await
                );
            }
        }
        _ => {}
    }
}

fn matching_update(
    store_program: &Pubkey,
    address: &Pubkey,
    order: &Order,
    attempted: &Pubkey,
) -> Option<PendingOrderChange> {
    let pending = PendingOrderChange::from_order(order).ok()??;
    let (current, _) = gmsol_sdk::pda::find_order_update_address(
        address,
        &order.header.market,
        order.header.id,
        store_program,
    );
    (pending.kind == PendingChange::Update && current == *attempted).then_some(pending)
}

fn duplicate_allocation(logs: &[String], address: &Pubkey) -> bool {
    const SYSTEM_INVOKE: &str = "Program 11111111111111111111111111111111 invoke [";
    const SYSTEM_ALREADY_IN_USE: &str =
        "Program 11111111111111111111111111111111 failed: custom program error: 0x0";
    let expected =
        format!("Allocate: account Address {{ address: {address}, base: None }} already in use");
    logs.windows(3).any(|lines| {
        lines[0].starts_with(SYSTEM_INVOKE)
            && lines[1].strip_prefix("Program log: ").unwrap_or(&lines[1]) == expected
            && lines[2] == SYSTEM_ALREADY_IN_USE
    })
}

pub(in super::super) async fn direct_failure(
    client: &CommandClient,
    address: &Pubkey,
    error: &gmsol_sdk::Error,
    request: &str,
) {
    let Some(kind @ (OrderChangeError::Delayed | OrderChangeError::Pending)) =
        failure(client, error)
            .await
            .and_then(|failure| failure.kind)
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
        Ok(None) if kind == OrderChangeError::Delayed => {
            eprintln!("{}", delayed_request_guidance(address, request));
        }
        _ => eprintln!("Check the current order before requesting another change."),
    }
}

fn delayed_request_guidance(address: &Pubkey, request: &str) -> String {
    let flags = if request == "request-cancel-order" {
        ""
    } else {
        " with the same update flags"
    };
    format!("Use the delayed request: `exchange {request} {address}`{flags}.")
}

#[cfg(feature = "execute")]
pub(in super::super) async fn execution_failure(
    client: &CommandClient,
    address: &Pubkey,
    attempted: &Order,
    error: &gmsol_sdk::Error,
) {
    let Some(failure) = failure(client, error).await else {
        return;
    };
    if !matches!(
        failure.kind,
        Some(OrderChangeError::UpdateNotApplied | OrderChangeError::OracleTimestampsTooNew)
    ) {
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
    let Ok(Some(pending)) = PendingOrderChange::from_order(&order) else {
        return;
    };
    match failure.kind {
        Some(OrderChangeError::UpdateNotApplied) if pending.kind == PendingChange::Update => {
            eprintln!(
                "{}",
                pending_guidance(client, address, &order, pending).await
            );
            eprintln!("Rebuild and retry execution after the update lands.");
        }
        Some(OrderChangeError::OracleTimestampsTooNew)
            if cancel_limits_prices(&order, pending, &failure.logs) =>
        {
            eprintln!("These oracle prices cannot execute the order because its requested cancel is effective.");
            eprintln!(
                "{}",
                pending_guidance(client, address, &order, pending).await
            );
        }
        _ => {}
    }
}

#[cfg(feature = "execute")]
fn cancel_limits_prices(order: &Order, pending: PendingOrderChange, logs: &[String]) -> bool {
    use gmsol_sdk::core::order::OrderKind;
    if pending.kind != PendingChange::Cancel
        || !matches!(
            order.params.kind(),
            Ok(OrderKind::LimitSwap
                | OrderKind::LimitIncrease
                | OrderKind::LimitDecrease
                | OrderKind::StopLossDecrease)
        )
    {
        return false;
    }
    logs.windows(2).any(|lines| {
        if !lines[1].starts_with("Program log: AnchorError ")
            || !lines[1].contains("Error Number: 6045.")
        {
            return false;
        }
        let Some((price, bound)) = lines[0]
            .strip_prefix("Program log: oracle = ")
            .and_then(|line| line.split_once(", require <= "))
        else {
            return false;
        };
        let (Ok(price), Ok(bound)) = (price.parse::<i64>(), bound.parse::<i64>()) else {
            return false;
        };
        bound == pending.effective_at.saturating_sub(1) && price > bound
    })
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
        None => format!("A keeper can apply from {effective}. Eligibility time for other signers is unavailable."),
    }
}

pub(super) async fn print_update_timing(
    client: &CommandClient,
    store: &Pubkey,
    effective_at: i64,
) -> String {
    update_timing(effective_at, change_settings(client, store).await)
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
    use gmsol_sdk::programs::bytemuck::Zeroable;

    use super::*;

    #[test]
    fn duplicate_diagnosis_requires_the_attempted_account_and_system_failure() {
        let address = Pubkey::new_unique();
        let logs = vec![
            "Program 11111111111111111111111111111111 invoke [2]".to_string(),
            format!(
                "Allocate: account Address {{ address: {address}, base: None }} already in use"
            ),
            "Program 11111111111111111111111111111111 failed: custom program error: 0x0".into(),
        ];
        assert!(duplicate_allocation(&logs, &address));
        assert!(!duplicate_allocation(&logs, &Pubkey::new_unique()));
        assert!(!duplicate_allocation(&logs[..2], &address));
    }

    #[test]
    fn obsolete_update_and_pending_cancel_do_not_get_duplicate_update_guidance() {
        let store_program = Pubkey::new_unique();
        let address = Pubkey::new_unique();
        let mut order = Order::zeroed();
        order.header.market = Pubkey::new_unique();
        order.header.id = 41;
        order.header.pending_change = PendingChange::Update.into();
        let (update, _) = gmsol_sdk::pda::find_order_update_address(
            &address,
            &order.header.market,
            order.header.id,
            &store_program,
        );
        assert!(matching_update(&store_program, &address, &order, &update).is_some());
        order.header.id += 1;
        assert!(matching_update(&store_program, &address, &order, &update).is_none());
        order.header.id -= 1;
        order.header.pending_change = PendingChange::Cancel.into();
        assert!(matching_update(&store_program, &address, &order, &update).is_none());
    }

    #[test]
    fn clearing_the_delay_opens_close_immediately_but_does_not_move_apply_time() {
        let address = Pubkey::new_unique();
        let settings = Some(ChangeSettings {
            delay: 0,
            max_age: 30,
        });
        let cancel = owner_close_guidance(&address, 115, settings);
        assert!(cancel.contains("now"));
        assert!(!cancel.contains("115"));
        let apply = apply_guidance(&address, 115, settings);
        assert!(apply.contains("115"));
        assert!(!apply.contains("close-order"));
        assert!(!apply.contains("request-cancel-order"));

        let settings = Some(ChangeSettings {
            delay: 15,
            max_age: 30,
        });
        assert!(owner_close_guidance(&address, 115, settings).contains("145"));
        assert!(apply_guidance(&address, 115, settings).contains("145"));
        assert!(delayed_request_guidance(&address, "request-update-order")
            .contains("same update flags"));
        assert!(owner_close_guidance(&address, i64::MAX, settings).contains("unavailable"));
        assert!(update_timing(115, None).contains("unavailable"));
    }

    #[cfg(feature = "execute")]
    #[test]
    fn only_a_matching_limit_cancel_explains_the_price_ceiling() {
        use gmsol_sdk::core::order::OrderKind;

        let mut order = Order::zeroed();
        order.params.kind = OrderKind::LimitSwap.into();
        let pending = PendingOrderChange {
            kind: PendingChange::Cancel,
            effective_at: 115,
        };
        let mut logs = vec![
            "Program log: oracle = 115, require <= 114".into(),
            "Program log: AnchorError occurred. Error Code: OracleTimestampsAreLargerThanRequired. Error Number: 6045. Error Message: too new.".into(),
        ];
        assert!(cancel_limits_prices(&order, pending, &logs));
        order.params.kind = OrderKind::MarketSwap.into();
        assert!(!cancel_limits_prices(&order, pending, &logs));
        order.params.kind = OrderKind::LimitSwap.into();
        logs[0] = "Program log: oracle = 115, require <= 113".into();
        assert!(!cancel_limits_prices(&order, pending, &logs));
    }
}
