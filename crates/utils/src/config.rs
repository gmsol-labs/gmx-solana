use crate::order::OrderKind;

/// Config error.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// Unsupported domain.
    #[error("unsupported domain")]
    UnsupportedDomain,
}

/// Domain Disabled Flag.
#[derive(Clone, Copy, strum::EnumString, strum::Display)]
#[repr(u8)]
#[non_exhaustive]
#[strum(serialize_all = "kebab-case")]
#[cfg_attr(feature = "debug", derive(Debug))]
#[cfg_attr(feature = "enum-iter", derive(strum::EnumIter))]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[cfg_attr(feature = "clap", clap(rename_all = "kebab-case"))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "kebab-case"))]
pub enum DomainDisabledFlag {
    /// Market Swap Order.
    MarketSwap = 0,
    /// Market Increase Order.
    MarketIncrease = 1,
    /// Market Decrease Order.
    MarketDecrease = 2,
    /// Liquidation Order.
    Liquidation = 3,
    /// Auto-deleveraging Order.
    AutoDeleveraging = 4,
    /// Limit Swap Order.
    LimitSwap = 5,
    /// Limit Increase Order.
    LimitIncrease = 6,
    /// Limit Decrease Order.
    LimitDecrease = 7,
    /// Stop-loss Decrease Order.
    StopLossDecrease = 8,
    /// Deposit.
    Deposit = 9,
    /// Withdrawal.
    Withdrawal = 10,
    /// Shift.
    Shift = 11,
    /// GLV deposit.
    GlvDeposit = 12,
    /// GLV withdrawal.
    GlvWithdrawal = 13,
    /// GLV shift.
    GlvShift = 14,
    /// Builder fee.
    ///
    /// An unset flag means the builder fee mechanism is enabled.
    BuilderFee = 15,
}

impl TryFrom<OrderKind> for DomainDisabledFlag {
    type Error = ConfigError;

    fn try_from(kind: OrderKind) -> Result<Self, Self::Error> {
        match kind {
            OrderKind::MarketSwap => Ok(Self::MarketSwap),
            OrderKind::MarketIncrease => Ok(Self::MarketIncrease),
            OrderKind::MarketDecrease => Ok(Self::MarketDecrease),
            OrderKind::Liquidation => Ok(Self::Liquidation),
            OrderKind::AutoDeleveraging => Ok(Self::AutoDeleveraging),
            OrderKind::LimitSwap => Ok(Self::LimitSwap),
            OrderKind::LimitIncrease => Ok(Self::LimitIncrease),
            OrderKind::LimitDecrease => Ok(Self::LimitDecrease),
            OrderKind::StopLossDecrease => Ok(Self::StopLossDecrease),
        }
    }
}

/// Action Disabled Flag.
#[derive(Clone, Copy, Default, strum::EnumString, strum::Display)]
#[repr(u8)]
#[non_exhaustive]
#[strum(serialize_all = "kebab-case")]
#[cfg_attr(feature = "debug", derive(Debug))]
#[cfg_attr(feature = "enum-iter", derive(strum::EnumIter))]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[cfg_attr(feature = "clap", clap(rename_all = "kebab-case"))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "kebab-case"))]
pub enum ActionDisabledFlag {
    /// Default Action.
    #[default]
    Default = 0,
    /// Create.
    Create = 1,
    /// Update.
    Update = 2,
    /// Execute.
    Execute = 3,
    /// Cancel.
    Cancel = 4,
}

/// Display feature.
pub fn display_feature(domain: DomainDisabledFlag, action: ActionDisabledFlag) -> String {
    let action = match action {
        ActionDisabledFlag::Default => String::new(),
        action => format!(":{action}"),
    };
    format!("{domain}{action}")
}

/// Amount keys.
#[derive(strum::EnumString, strum::Display, Clone, Copy)]
#[strum(serialize_all = "snake_case")]
#[non_exhaustive]
#[cfg_attr(feature = "debug", derive(Debug))]
#[cfg_attr(feature = "enum-iter", derive(strum::EnumIter))]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[cfg_attr(feature = "clap", clap(rename_all = "snake_case"))]
pub enum AmountKey {
    /// Claimable time window (seconds).
    ClaimableTimeWindow,
    /// Recent time window (seconds).
    RecentTimeWindow,
    /// Request expiration (seconds).
    RequestExpiration,
    /// Oracle max age (seconds).
    OracleMaxAge,
    /// Oracle max timestamp range (seconds).
    OracleMaxTimestampRange,
    /// Max timestamp excess for oracle timestamp (seconds).
    OracleMaxFutureTimestampExcess,
    /// Max ADL prices staleness (seconds).
    AdlPricesMaxStaleness,
    /// Minimum position age required for manual closure (in seconds).
    MinPositionAgeForManualClose,
    /// Maximum prices staleness allowed when the market is closed (in seconds).
    MarketClosedPricesMaxStaleness,
    /// Delay before an owner's cancel or update of a pending limit-type order
    /// takes effect (seconds, at most one hour). Executions priced from the
    /// effective time on see the change. An ORDER_KEEPER applies a requested
    /// update from the effective time. The owner completes a requested cancel,
    /// and anyone applies an update, once `OracleMaxAge` has passed since
    /// then. While it is not zero, owners also cannot cancel pending market
    /// orders, deposits, withdrawals, shifts, GLV deposits and GLV withdrawals
    /// before they expire, or close empty position accounts. While the delay
    /// is not zero, a full close keeps the position account. Unless the closing
    /// order sets `should_keep_position_account`, a full close records the market's last
    /// order id in `invalidated_decrease_order_id`. Decrease orders whose
    /// current ids are at or below it cannot execute. A liquidation or
    /// auto-deleveraging that empties the position also pays the position cut
    /// rent out and invalidates all increase orders until the cut rent is
    /// restored. Once it is restored, increase orders whose current ids are
    /// at or below `invalidated_increase_order_id` remain invalid.
    /// Setting the delay to `0` allows direct owner closes and updates. Full
    /// closes stop recording new invalidation ids. Existing invalidation ids,
    /// released position cut rent and pending changes still affect execution.
    RequestChangeDelay,
}

/// Factor keys.
#[derive(strum::EnumString, strum::Display, Clone, Copy)]
#[strum(serialize_all = "snake_case")]
#[non_exhaustive]
#[cfg_attr(feature = "debug", derive(Debug))]
#[cfg_attr(feature = "enum-iter", derive(strum::EnumIter))]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[cfg_attr(feature = "clap", clap(rename_all = "snake_case"))]
pub enum FactorKey {
    /// Oracle Ref Price Deviation.
    OracleRefPriceDeviation,
    /// Order fee discount for referred user.
    OrderFeeDiscountForReferredUser,
    /// Max builder fee factor.
    MaxBuilderFeeFactor,
}

/// Address keys.
#[derive(strum::EnumString, strum::Display, Clone, Copy)]
#[strum(serialize_all = "snake_case")]
#[non_exhaustive]
#[cfg_attr(feature = "debug", derive(Debug))]
#[cfg_attr(feature = "enum-iter", derive(strum::EnumIter))]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[cfg_attr(feature = "clap", clap(rename_all = "snake_case"))]
pub enum AddressKey {
    /// Holding.
    Holding,
}
