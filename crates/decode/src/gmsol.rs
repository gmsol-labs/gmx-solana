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
            OrderUpdateClosed, OrderUpdateRequested, OrderUpdated, PositionCloseRequested,
            PositionDecreased, PositionIncreased, ShiftRemoved, SwapExecuted, TradeEvent,
            WithdrawalExecuted, WithdrawalRemoved,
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
    impl_decode_for_cpi_event!(PositionCloseRequested);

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
            PositionCloseRequested,
            UnknownOwnedData
        ]
    );

    type CPIEvents = crate::value::AnchorCPIEvents<GMSOLCPIEvent>;

    untagged!(GMSOLData, [Account, CPIEvents]);

    /// Implement [`Decode`](crate::Decode) for EVM proxy types.
    #[cfg(feature = "evm-proxy")]
    pub mod evm_proxy {
        use crate::impl_decode_for_cpi_event;
        use crate::{untagged, value::UnknownOwnedData};
        use gmsol_programs::gmsol_evm_proxy::events::{
            ConfigAddressChanged, ConfigAdminAccepted, ConfigAdminProposalCancelled,
            ConfigAdminProposed, ConfigChainAllowedChanged, ConfigCreated, ConfigPauseChanged,
            GtBuybackRequested, IntentConsumed, ReferralCodeSet, Withdrawn,
        };

        impl_decode_for_cpi_event!(ConfigCreated);
        impl_decode_for_cpi_event!(ConfigChainAllowedChanged);
        impl_decode_for_cpi_event!(ConfigPauseChanged);
        impl_decode_for_cpi_event!(ConfigAdminProposed);
        impl_decode_for_cpi_event!(ConfigAdminProposalCancelled);
        impl_decode_for_cpi_event!(ConfigAdminAccepted);
        impl_decode_for_cpi_event!(ConfigAddressChanged);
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
                IntentConsumed,
                Withdrawn,
                ReferralCodeSet,
                GtBuybackRequested,
                UnknownOwnedData
            ]
        );
    }
}
