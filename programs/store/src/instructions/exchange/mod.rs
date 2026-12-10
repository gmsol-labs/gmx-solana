/// Deposit creation and cancellation.
pub mod deposit;

/// Withdrawal creation and cancellation.
pub mod withdrawal;

/// Order creation and cancellation.
pub mod order;

/// Owner-requested cancels and updates of orders.
pub mod order_change;

/// Execute Deposit.
pub mod execute_deposit;

/// Execute Withdrawal.
pub mod execute_withdrawal;

/// Execute Order.
pub mod execute_order;

/// Update ADL state.
pub mod update_adl;

/// Position cut.
pub mod position_cut;

/// Creation and cancellation for shift.
pub mod shift;

/// Execute shift.
pub mod execute_shift;

/// Update closed state.
pub mod update_closed;

/// Update fees state.
pub mod update_fees;

pub use deposit::*;
pub use execute_deposit::*;
pub use execute_order::*;
pub use execute_shift::*;
pub use execute_withdrawal::*;
pub use order::*;
pub use order_change::*;
pub use position_cut::*;
pub use shift::*;
pub use update_adl::*;
pub use update_closed::*;
pub use update_fees::*;
pub use withdrawal::*;

use crate::CoreError;

pub(crate) struct ModelError(gmsol_model::Error);

impl From<gmsol_model::Error> for ModelError {
    fn from(err: gmsol_model::Error) -> Self {
        Self(err)
    }
}

impl From<ModelError> for anchor_lang::prelude::Error {
    fn from(err: ModelError) -> Self {
        match err.0 {
            gmsol_model::Error::EmptyDeposit => CoreError::EmptyDeposit.into(),
            gmsol_model::Error::Solana(err) => err,
            core_error => {
                crate::msg!("A model error occurred. Error Message: {}", core_error);
                CoreError::Model.into()
            }
        }
    }
}
