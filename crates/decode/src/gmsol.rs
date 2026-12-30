/// Implement [`Decode`](crate::Decode) for types defined in [`gmsol-programs`].
#[cfg(feature = "gmsol-programs")]
pub mod programs {
    use crate::{impl_decode_for_cpi_event, impl_decode_for_zero_copy};
    use crate::{untagged, value::UnknownOwnedData};
    use gmsol_programs::gmsol_store::{
        accounts::{
            Deposit, Glv, GlvDeposit, GlvShift, GlvWithdrawal, Market, Order, OrderUpdate,
            Position, Shift, Store, UserHeader, VirtualInventory, Withdrawal,
        },
        events::{
            BorrowingFeesUpdated, BuilderFeeCharged, BuilderFeeClaimed, BuilderFeeFactorSet,
            BuilderFeeSet, BuilderFeeSettled, DepositExecuted, DepositRemoved, GlvDepositRemoved,
            GlvPricing, GlvTokenValue, GlvWithdrawalRemoved, GtAllowanceConsumed, GtBuyback,
            GtDelegationUpdated, GtUpdated, InsufficientFundingFeePayment, MarketFeesUpdated,
            MarketStateUpdated, MarketTokenValue, OrderCancelRequested, OrderRemoved,
            OrderUpdateClosed, OrderUpdateRequested, OrderUpdated, PositionDecreased,
            PositionIncreased, ShiftRemoved, SwapExecuted, TradeEvent, WithdrawalExecuted,
            WithdrawalRemoved,
        },
    };

    impl_decode_for_zero_copy!(Store);
    impl_decode_for_zero_copy!(Position);
    impl_decode_for_zero_copy!(Market);
    impl_decode_for_zero_copy!(VirtualInventory);
    impl_decode_for_zero_copy!(Deposit);
    impl_decode_for_zero_copy!(Withdrawal);
    impl_decode_for_zero_copy!(Shift);
    impl_decode_for_zero_copy!(Order);
    impl_decode_for_zero_copy!(GlvDeposit);
    impl_decode_for_zero_copy!(GlvWithdrawal);
    impl_decode_for_zero_copy!(GlvShift);
    impl_decode_for_zero_copy!(Glv);
    impl_decode_for_zero_copy!(UserHeader);
    impl_decode_for_zero_copy!(OrderUpdate);

    impl_decode_for_cpi_event!(DepositRemoved);
    impl_decode_for_cpi_event!(DepositExecuted);
    impl_decode_for_cpi_event!(WithdrawalRemoved);
    impl_decode_for_cpi_event!(WithdrawalExecuted);
    impl_decode_for_cpi_event!(ShiftRemoved);
    impl_decode_for_cpi_event!(GlvDepositRemoved);
    impl_decode_for_cpi_event!(GlvWithdrawalRemoved);
    impl_decode_for_cpi_event!(GlvPricing);
    impl_decode_for_cpi_event!(OrderUpdated);
    impl_decode_for_cpi_event!(PositionIncreased);
    impl_decode_for_cpi_event!(PositionDecreased);
    impl_decode_for_cpi_event!(InsufficientFundingFeePayment);
    impl_decode_for_cpi_event!(OrderRemoved);
    impl_decode_for_cpi_event!(TradeEvent);
    impl_decode_for_cpi_event!(MarketFeesUpdated);
    impl_decode_for_cpi_event!(BorrowingFeesUpdated);
    impl_decode_for_cpi_event!(MarketStateUpdated);
    impl_decode_for_cpi_event!(SwapExecuted);
    impl_decode_for_cpi_event!(GtUpdated);
    impl_decode_for_cpi_event!(GtBuyback);
    impl_decode_for_cpi_event!(MarketTokenValue);
    impl_decode_for_cpi_event!(GlvTokenValue);
    impl_decode_for_cpi_event!(BuilderFeeCharged);
    impl_decode_for_cpi_event!(BuilderFeeFactorSet);
    impl_decode_for_cpi_event!(GtDelegationUpdated);
    impl_decode_for_cpi_event!(GtAllowanceConsumed);
    impl_decode_for_cpi_event!(BuilderFeeSet);
    impl_decode_for_cpi_event!(BuilderFeeSettled);
    impl_decode_for_cpi_event!(BuilderFeeClaimed);
    impl_decode_for_cpi_event!(OrderCancelRequested);
    impl_decode_for_cpi_event!(OrderUpdateRequested);
    impl_decode_for_cpi_event!(OrderUpdateClosed);

    untagged!(
        GMSOLAccountData,
        [
            Deposit,
            Withdrawal,
            Shift,
            Order,
            GlvDeposit,
            GlvWithdrawal,
            GlvShift,
            Glv,
            Store,
            Market,
            VirtualInventory,
            Position,
            UserHeader,
            OrderUpdate,
            UnknownOwnedData
        ]
    );

    type Account = crate::value::Account<GMSOLAccountData>;

    untagged!(
        GMSOLCPIEvent,
        [
            DepositExecuted,
            DepositRemoved,
            WithdrawalExecuted,
            WithdrawalRemoved,
            ShiftRemoved,
            GlvDepositRemoved,
            GlvWithdrawalRemoved,
            GlvPricing,
            OrderUpdated,
            PositionIncreased,
            PositionDecreased,
            InsufficientFundingFeePayment,
            OrderRemoved,
            TradeEvent,
            MarketFeesUpdated,
            BorrowingFeesUpdated,
            MarketStateUpdated,
            SwapExecuted,
            GtUpdated,
            GtBuyback,
            MarketTokenValue,
            GlvTokenValue,
            BuilderFeeCharged,
            BuilderFeeFactorSet,
            GtDelegationUpdated,
            GtAllowanceConsumed,
            BuilderFeeSet,
            BuilderFeeSettled,
            BuilderFeeClaimed,
            OrderCancelRequested,
            OrderUpdateRequested,
            OrderUpdateClosed,
            UnknownOwnedData
        ]
    );

    type CPIEvents = crate::value::AnchorCPIEvents<GMSOLCPIEvent>;

    untagged!(GMSOLData, [Account, CPIEvents]);

    #[cfg(test)]
    mod tests {
        use anchor_lang::{event::EVENT_IX_TAG_LE, Event};
        use gmsol_programs::gmsol_store::{types::UpdateOrderParams, ID};

        use super::{GMSOLCPIEvent, OrderUpdateRequested};
        use crate::{value::OwnedDataDecoder, Decode};

        #[test]
        fn order_update_request_decodes_full_width_slot_and_deposit() {
            const ABOVE_JS_SAFE_INTEGER: u64 = (1 << 53) + 1;
            const REQUEST_DISCRIMINATOR: [u8; 8] = [96, 63, 191, 224, 183, 231, 172, 241];

            for (slot, deposit) in [
                (ABOVE_JS_SAFE_INTEGER, u64::MAX),
                (u64::MAX, ABOVE_JS_SAFE_INTEGER),
                (0, 0),
            ] {
                let event = OrderUpdateRequested {
                    store: Default::default(),
                    order: Default::default(),
                    id: 1,
                    market_token: Default::default(),
                    owner: Default::default(),
                    order_update: Default::default(),
                    next_id: 2,
                    params: UpdateOrderParams {
                        trigger_price: Some(50),
                        ..Default::default()
                    },
                    requested_at: 10,
                    effective_at: 20,
                    requested_at_slot: slot,
                    max_execution_lamports: deposit,
                };

                let event_data = event.data();
                let suffix_start = event_data.len() - 16;
                assert_eq!(event_data[..8], REQUEST_DISCRIMINATOR);
                assert_eq!(
                    event_data[suffix_start..suffix_start + 8],
                    slot.to_le_bytes()
                );
                assert_eq!(event_data[suffix_start + 8..], deposit.to_le_bytes());

                let mut instruction_data = EVENT_IX_TAG_LE.to_vec();
                instruction_data.extend_from_slice(&event_data);
                let decoder = OwnedDataDecoder::new(&ID, &instruction_data);
                let GMSOLCPIEvent::OrderUpdateRequested(decoded) =
                    GMSOLCPIEvent::decode(decoder).expect("decode the typed request event")
                else {
                    panic!("expected OrderUpdateRequested");
                };

                assert_eq!(decoded.requested_at_slot, slot);
                assert_eq!(decoded.max_execution_lamports, deposit);
            }
        }
    }

    /// Implement [`Decode`](crate::Decode) for EVM proxy types.
    #[cfg(feature = "evm-proxy")]
    pub mod evm_proxy {
        use crate::impl_decode_for_cpi_event;
        use crate::{untagged, value::UnknownOwnedData};
        use gmsol_programs::gmsol_evm_proxy::events::{
            ConfigAddressChanged, ConfigAdminAccepted, ConfigAdminProposalCancelled,
            ConfigAdminProposed, ConfigChainAllowedChanged, ConfigCreated, ConfigPauseChanged,
            GtBuybackRequested, IntentConsumed, ProxyCreated, ReferralCodeSet, Withdrawn,
        };

        impl_decode_for_cpi_event!(ConfigCreated);
        impl_decode_for_cpi_event!(ConfigChainAllowedChanged);
        impl_decode_for_cpi_event!(ConfigPauseChanged);
        impl_decode_for_cpi_event!(ConfigAdminProposed);
        impl_decode_for_cpi_event!(ConfigAdminProposalCancelled);
        impl_decode_for_cpi_event!(ConfigAdminAccepted);
        impl_decode_for_cpi_event!(ConfigAddressChanged);
        impl_decode_for_cpi_event!(ProxyCreated);
        impl_decode_for_cpi_event!(IntentConsumed);
        impl_decode_for_cpi_event!(Withdrawn);
        impl_decode_for_cpi_event!(ReferralCodeSet);
        impl_decode_for_cpi_event!(GtBuybackRequested);

        untagged!(
            EvmProxyCPIEvent,
            [
                ConfigCreated,
                ConfigChainAllowedChanged,
                ConfigPauseChanged,
                ConfigAdminProposed,
                ConfigAdminProposalCancelled,
                ConfigAdminAccepted,
                ConfigAddressChanged,
                ProxyCreated,
                IntentConsumed,
                Withdrawn,
                ReferralCodeSet,
                GtBuybackRequested,
                UnknownOwnedData
            ]
        );
    }
}
