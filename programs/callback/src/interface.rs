use anchor_lang::{prelude::Pubkey, pubkey, Ids};

pub use crate::{
    cpi::{accounts::OnCallback, on_closed, on_created, on_executed},
    types::ActionKind,
    CALLBACK_AUTHORITY_SEED,
};

#[cfg(not(feature = "no-competition"))]
const COMPETITION_ID: Pubkey = pubkey!("2AxuNr6euZPKQbTwNsLBjzFTZFAevA85F4PW9m9Dv8pc");

/// Callback interface for GMX-Solana.
///
/// Only the programs listed in [`ids`](Ids::ids) can be callbacks.
///
/// # Note
/// A failing callback fails the action with it. Before listing a program,
/// check that the owner of an order cannot make its callback fail at a time
/// they pick: that would stop an execution the way a cancel does, without the
/// request change delay.
#[derive(Debug, Clone, Copy, Default)]
pub struct CallbackInterface;

impl Ids for CallbackInterface {
    fn ids() -> &'static [Pubkey] {
        static IDS: &[Pubkey] = &[
            #[cfg(feature = "test-only")]
            crate::ID,
            #[cfg(not(feature = "no-competition"))]
            COMPETITION_ID,
        ];

        IDS
    }
}
