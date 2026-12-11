use anchor_lang::{prelude::*, ZeroCopy};
use gmsol_callback::{cpi::on_updated, interface::ActionKind};
use gmsol_utils::{
    action::{ActionCallbackKind, ActionError, MAX_ACTION_FLAGS},
    InitSpace,
};

use crate::{
    events::Event,
    states::{callback::CallbackAuthority, NonceBytes, Seed},
    utils::pubkey::optional_address,
    CoreError,
};

pub use gmsol_utils::action::{ActionFlag, ActionState, PendingChange};

/// Action Header.
#[zero_copy]
#[cfg_attr(feature = "debug", derive(Debug))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ActionHeader {
    version: u8,
    /// Action State.
    action_state: u8,
    /// The bump seed.
    pub(crate) bump: u8,
    flags: ActionFlagContainer,
    callback_kind: u8,
    callback_version: u8,
    padding_0: [u8; 2],
    /// Action id.
    pub id: u64,
    /// Store.
    pub store: Pubkey,
    /// Market.
    pub market: Pubkey,
    /// Owner.
    pub owner: Pubkey,
    /// Nonce bytes.
    pub nonce: [u8; 32],
    /// Max execution lamports.
    pub(crate) max_execution_lamports: u64,
    /// Last updated timestamp.
    pub(crate) updated_at: i64,
    /// Last updated slot.
    pub(crate) updated_at_slot: u64,
    /// Creator.
    pub(crate) creator: Pubkey,
    /// Rent receiver.
    rent_receiver: Pubkey,
    /// The output funds receiver.
    receiver: Pubkey,
    /// Callback program ID.
    pub callback_program_id: Pubkey,
    /// The account holding shared data for callback use.
    pub callback_shared_data: Pubkey,
    /// The account holding partitioned data for callback use.
    pub callback_partitioned_data: Pubkey,
    /// The cancel or update the owner has requested: `0` none, `1` cancel,
    /// `2` update (the representation of [`PendingChange`]).
    pending_change: u8,
    padding_1: [u8; 7],
    /// The time the pending change takes effect. Fixed when it is requested.
    pending_effective_at: i64,
    #[cfg_attr(feature = "serde", serde(with = "serde_bytes"))]
    reserved: [u8; 144],
}

impl Default for ActionHeader {
    fn default() -> Self {
        bytemuck::Zeroable::zeroed()
    }
}

gmsol_utils::flags!(ActionFlag, MAX_ACTION_FLAGS, u8);

impl ActionHeader {
    /// Get action state.
    pub fn action_state(&self) -> Result<ActionState> {
        ActionState::try_from(self.action_state).map_err(|_| error!(CoreError::UnknownActionState))
    }

    fn set_action_state(&mut self, new_state: ActionState) {
        self.action_state = new_state.into();
    }

    /// Get callback kind.
    pub fn callback_kind(&self) -> Result<ActionCallbackKind> {
        ActionCallbackKind::try_from(self.callback_kind).map_err(|_| error!(CoreError::Internal))
    }

    /// Set general callback.
    pub(crate) fn set_general_callback(
        &mut self,
        program_id: &Pubkey,
        callback_version: u8,
        shared_data: &Pubkey,
        partitioned_data: &Pubkey,
    ) -> Result<()> {
        require_eq!(
            self.callback_kind()?,
            ActionCallbackKind::Disabled,
            CoreError::PreconditionsAreNotMet
        );
        self.callback_version = callback_version;
        self.callback_kind = ActionCallbackKind::General.into();
        self.callback_program_id = *program_id;
        self.callback_shared_data = *shared_data;
        self.callback_partitioned_data = *partitioned_data;
        Ok(())
    }

    /// Validate the callback parameters.
    pub(crate) fn validate_general_callback(
        &self,
        program_id: &Pubkey,
        shared_data: &Pubkey,
        partitioned_data: &Pubkey,
    ) -> Result<()> {
        require_eq!(
            self.callback_kind()?,
            ActionCallbackKind::General,
            CoreError::InvalidArgument
        );
        require_keys_eq!(
            *program_id,
            self.callback_program_id,
            CoreError::InvalidArgument
        );
        require_keys_eq!(
            *shared_data,
            self.callback_shared_data,
            CoreError::InvalidArgument
        );
        require_keys_eq!(
            *partitioned_data,
            self.callback_partitioned_data,
            CoreError::InvalidArgument
        );

        // Recursion into this program is prohibited.
        require_keys_neq!(*program_id, crate::ID, CoreError::InvalidArgument);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn invoke_general_callback<'info>(
        &self,
        kind: On,
        authority: &Account<'info, CallbackAuthority>,
        program: &AccountInfo<'info>,
        shared_data: &AccountInfo<'info>,
        partitioned_data: &AccountInfo<'info>,
        owner: &AccountInfo<'info>,
        action: &AccountInfo<'info>,
        remaining_accounts: &[AccountInfo<'info>],
    ) -> Result<()> {
        use gmsol_callback::interface::{on_closed, on_created, on_executed, OnCallback};

        let callback_version = self.callback_version;
        self.validate_general_callback(program.key, shared_data.key, partitioned_data.key)?;

        let ctx = CpiContext::new(
            program.clone(),
            OnCallback {
                authority: authority.to_account_info(),
                shared_data: shared_data.clone(),
                partitioned_data: partitioned_data.clone(),
                owner: owner.clone(),
                action: action.clone(),
            },
        )
        .with_remaining_accounts(remaining_accounts.to_vec());

        let authority_bump = authority.bump();
        let extra_account_count = remaining_accounts
            .len()
            .try_into()
            .map_err(|_| error!(CoreError::Internal))?;

        let signer_seeds = authority.signer_seeds();
        match kind {
            On::Created(kind) => on_created(
                ctx.with_signer(&[&signer_seeds]),
                authority_bump,
                kind.into(),
                callback_version,
                extra_account_count,
            ),
            On::Updated(kind) => on_updated(
                ctx.with_signer(&[&signer_seeds]),
                authority_bump,
                kind.into(),
                callback_version,
                extra_account_count,
            ),
            On::Executed(kind, success) => on_executed(
                ctx.with_signer(&[&signer_seeds]),
                authority_bump,
                kind.into(),
                callback_version,
                success,
                extra_account_count,
            ),
            On::Closed(kind) => on_closed(
                ctx.with_signer(&[&signer_seeds]),
                authority_bump,
                kind.into(),
                callback_version,
                extra_account_count,
            ),
        }
    }

    /// Transition to Completed state.
    ///
    /// A pending change is dropped with the transition.
    pub(crate) fn completed(&mut self) -> Result<()> {
        self.set_action_state(
            self.action_state()?
                .completed()
                .map_err(CoreError::from)
                .map_err(|err| error!(err))?,
        );
        self.clear_pending_change();
        Ok(())
    }

    /// Transition to Cancelled state.
    ///
    /// A pending change is dropped with the transition.
    pub(crate) fn cancelled(&mut self) -> Result<()> {
        self.set_action_state(
            self.action_state()?
                .cancelled()
                .map_err(CoreError::from)
                .map_err(|err| error!(err))?,
        );
        self.clear_pending_change();
        Ok(())
    }

    /// Get the pending change.
    pub fn pending_change(&self) -> Result<PendingChange> {
        PendingChange::try_from(self.pending_change).map_err(|_| error!(CoreError::Internal))
    }

    /// Get the time the pending change takes effect if it is `change`.
    pub fn pending_effective_at(&self, change: PendingChange) -> Result<Option<i64>> {
        Ok(
            (change != PendingChange::None && self.pending_change()? == change)
                .then_some(self.pending_effective_at),
        )
    }

    /// Record a cancel or update requested by the owner.
    ///
    /// The effective time is fixed here and nothing changes it afterwards: a
    /// pending change cannot be withdrawn or replaced, and another one cannot
    /// be requested until it is completed. With no `delay` the owner changes
    /// the order directly instead. Returns the effective time.
    pub(crate) fn request_change(
        &mut self,
        change: PendingChange,
        delay: u64,
        clock: &Clock,
    ) -> Result<i64> {
        require!(
            self.action_state()?.is_pending(),
            CoreError::PreconditionsAreNotMet
        );
        require!(change != PendingChange::None, CoreError::Internal);
        require!(
            self.pending_change()? == PendingChange::None,
            CoreError::RequestChangePending
        );
        require_neq!(delay, 0, CoreError::RequestChangeNotDelayed);
        let effective_at = clock
            .unix_timestamp
            .checked_add_unsigned(delay)
            .ok_or_else(|| error!(CoreError::ValueOverflow))?;
        self.pending_change = change.into();
        self.pending_effective_at = effective_at;
        Ok(effective_at)
    }

    /// Take the pending `change`, which must have taken effect at `now`.
    /// Returns its effective time.
    pub(crate) fn take_change(&mut self, change: PendingChange, now: i64) -> Result<i64> {
        let effective_at = self
            .pending_effective_at(change)?
            .ok_or_else(|| error!(CoreError::PreconditionsAreNotMet))?;
        require_gte!(now, effective_at, CoreError::RequestChangePending);
        self.clear_pending_change();
        Ok(effective_at)
    }

    /// Drop the pending change, if any, as the owner changes the action
    /// directly while the request change delay is zero.
    pub(crate) fn drop_pending_change(&mut self) {
        self.clear_pending_change();
    }

    fn clear_pending_change(&mut self) {
        self.pending_change = PendingChange::None.into();
        self.pending_effective_at = 0;
    }

    /// Get action signer.
    pub(crate) fn signer(&self, seed: &'static [u8]) -> ActionSigner {
        ActionSigner::new(seed, self.store, *self.creator(), self.nonce, self.bump)
    }

    /// Get the owner.
    pub fn owner(&self) -> &Pubkey {
        &self.owner
    }

    /// Get the receiver.
    pub fn receiver(&self) -> Pubkey {
        *optional_address(&self.receiver).unwrap_or_else(|| self.owner())
    }

    // Get the action id.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Get the store.
    pub fn store(&self) -> &Pubkey {
        &self.store
    }

    /// Get the market.
    pub fn market(&self) -> &Pubkey {
        &self.market
    }

    /// Get the nonce.
    pub fn nonce(&self) -> &[u8; 32] {
        &self.nonce
    }

    /// Get max execution lamports.
    pub fn max_execution_lamports(&self) -> u64 {
        self.max_execution_lamports
    }

    /// Get last updated timestamp.
    pub fn updated_at(&self) -> i64 {
        self.updated_at
    }

    /// Get last updated slot.
    pub fn updated_at_slot(&self) -> u64 {
        self.updated_at_slot
    }

    /// Get the bump.
    pub fn bump(&self) -> u8 {
        self.bump
    }

    /// Get the creator.
    /// We assume that the action account's address is derived from that address.
    pub fn creator(&self) -> &Pubkey {
        &self.creator
    }

    /// Get the rent receiver.
    pub fn rent_receiver(&self) -> &Pubkey {
        &self.rent_receiver
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn init(
        &mut self,
        id: u64,
        store: Pubkey,
        market: Pubkey,
        owner: Pubkey,
        receiver: Pubkey,
        nonce: [u8; 32],
        bump: u8,
        execution_lamports: u64,
        should_unwrap_native_token: bool,
    ) -> Result<()> {
        let clock = Clock::get()?;
        self.id = id;
        self.store = store;
        self.market = market;
        self.owner = owner;

        // Receiver must not be the `None` address.
        require!(
            optional_address(&receiver).is_some(),
            CoreError::InvalidArgument
        );

        self.receiver = receiver;
        self.nonce = nonce;
        self.max_execution_lamports = execution_lamports;
        self.updated_at = clock.unix_timestamp;
        self.updated_at_slot = clock.slot;
        self.bump = bump;
        // The creator defaults to the `owner`.
        self.creator = owner;
        // The rent receiver defaults to the `owner`.
        self.rent_receiver = owner;

        self.set_should_unwrap_native_token(should_unwrap_native_token);

        Ok(())
    }

    /// Set the creator.
    ///
    /// # CHECK
    /// - The address of this action account must be derived from this address.
    pub(crate) fn unchecked_set_creator(&mut self, creator: Pubkey) {
        self.creator = creator;
    }

    /// Set the rent receiver.
    pub(crate) fn set_rent_receiver(&mut self, rent_receiver: Pubkey) {
        self.rent_receiver = rent_receiver;
    }

    pub(crate) fn updated(&mut self) -> Result<()> {
        let clock = Clock::get()?;
        self.updated_at = clock.unix_timestamp;
        self.updated_at_slot = clock.slot;

        Ok(())
    }

    /// Returns whether the native token should be unwrapped.
    pub fn should_unwrap_native_token(&self) -> bool {
        self.flags.get_flag(ActionFlag::ShouldUnwrapNativeToken)
    }

    /// Set whether the native token should be unwrapped.
    ///
    /// Returns the previous value.
    fn set_should_unwrap_native_token(&mut self, should_unwrap: bool) -> bool {
        self.flags
            .set_flag(ActionFlag::ShouldUnwrapNativeToken, should_unwrap)
    }
}

/// Action Signer.
pub struct ActionSigner {
    seed: &'static [u8],
    store: Pubkey,
    owner: Pubkey,
    nonce: NonceBytes,
    bump_bytes: [u8; 1],
}

impl ActionSigner {
    /// Create a new action signer.
    pub fn new(
        seed: &'static [u8],
        store: Pubkey,
        owner: Pubkey,
        nonce: NonceBytes,
        bump: u8,
    ) -> Self {
        Self {
            seed,
            store,
            owner,
            nonce,
            bump_bytes: [bump],
        }
    }

    /// As signer seeds.
    pub fn as_seeds(&self) -> [&[u8]; 5] {
        [
            self.seed,
            self.store.as_ref(),
            self.owner.as_ref(),
            &self.nonce,
            &self.bump_bytes,
        ]
    }
}

/// Action.
pub trait Action {
    /// Min execution lamports.
    const MIN_EXECUTION_LAMPORTS: u64;

    /// Get the header.
    fn header(&self) -> &ActionHeader;
}

/// Extension trait for [`Action`].
pub trait ActionExt: Action {
    /// Action signer.
    fn signer(&self) -> ActionSigner
    where
        Self: Seed,
    {
        self.header().signer(Self::SEED)
    }

    /// Execution lamports.
    fn execution_lamports(&self, execution_lamports: u64) -> u64 {
        execution_lamports.min(self.header().max_execution_lamports)
    }

    /// Validate balance.
    fn validate_balance(account: &AccountLoader<Self>, execution_lamports: u64) -> Result<()>
    where
        Self: ZeroCopy + Owner + InitSpace,
    {
        require_gte!(
            execution_lamports,
            Self::MIN_EXECUTION_LAMPORTS,
            CoreError::NotEnoughExecutionFee
        );
        let balance = account.get_lamports().saturating_sub(execution_lamports);
        let rent = Rent::get()?;
        require!(
            rent.is_exempt(balance, 8 + Self::INIT_SPACE),
            CoreError::NotEnoughExecutionFee
        );
        Ok(())
    }
}

impl<T: Action> ActionExt for T {}

/// Action Parameters.
pub trait ActionParams {
    /// Get max allowed execution fee in lamports.
    fn execution_lamports(&self) -> u64;
}

/// Closable Action.
pub trait Closable {
    /// Closed Event.
    type ClosedEvent: Event + InitSpace;

    /// To closed event.
    fn to_closed_event(&self, address: &Pubkey, reason: &str) -> Result<Self::ClosedEvent>;
}

impl From<ActionError> for CoreError {
    fn from(err: ActionError) -> Self {
        msg!("Action error: {}", err);
        match err {
            ActionError::PreconditionsAreNotMet(_) => Self::PreconditionsAreNotMet,
        }
    }
}

pub(crate) enum On {
    Created(ActionKind),
    Updated(ActionKind),
    Executed(ActionKind, bool),
    Closed(ActionKind),
}

#[cfg(test)]
mod tests {
    use super::*;

    // The `ActionHeader` byte layout. These must never change.
    const EXPECTED_ACTION_HEADER_SIZE: usize = 520;
    const CALLBACK_PARTITIONED_DATA_OFFSET: usize = 328;
    const PENDING_CHANGE_OFFSET: usize = 360;
    const PENDING_EFFECTIVE_AT_OFFSET: usize = 368;

    const EFFECTIVE_AT: i64 = 1_030;
    const REQUEST_TS: i64 = 1_000;
    const DELAY: u64 = 30;

    fn request_clock() -> Clock {
        Clock {
            unix_timestamp: REQUEST_TS,
            ..Clock::default()
        }
    }

    #[test]
    fn action_header_layout() {
        assert_eq!(
            std::mem::size_of::<ActionHeader>(),
            EXPECTED_ACTION_HEADER_SIZE
        );
        assert_eq!(
            std::mem::offset_of!(ActionHeader, callback_partitioned_data),
            CALLBACK_PARTITIONED_DATA_OFFSET
        );
        assert_eq!(
            std::mem::offset_of!(ActionHeader, pending_change),
            PENDING_CHANGE_OFFSET
        );
        assert_eq!(
            std::mem::offset_of!(ActionHeader, pending_effective_at),
            PENDING_EFFECTIVE_AT_OFFSET
        );
    }

    #[test]
    fn existing_zeroed_headers_read_as_no_pending_change() {
        let header = ActionHeader::default();
        assert!(header.pending_change().unwrap() == PendingChange::None);
        for change in [
            PendingChange::None,
            PendingChange::Cancel,
            PendingChange::Update,
        ] {
            assert!(header.pending_effective_at(change).unwrap().is_none());
        }
    }

    #[test]
    fn pending_change_values() {
        assert_eq!(u8::from(PendingChange::None), 0);
        assert_eq!(u8::from(PendingChange::Cancel), 1);
        assert_eq!(u8::from(PendingChange::Update), 2);
    }

    #[test]
    fn completion_and_cancellation_drop_a_pending_change() {
        type Transition = fn(&mut ActionHeader) -> Result<()>;
        let transitions: [(Transition, ActionState); 2] = [
            (ActionHeader::completed, ActionState::Completed),
            (ActionHeader::cancelled, ActionState::Cancelled),
        ];
        for (transition, state) in transitions {
            let mut header = ActionHeader {
                pending_change: PendingChange::Cancel.into(),
                pending_effective_at: EFFECTIVE_AT,
                ..Default::default()
            };
            assert_eq!(
                header.pending_effective_at(PendingChange::Cancel).unwrap(),
                Some(EFFECTIVE_AT)
            );

            transition(&mut header).unwrap();
            assert!(header.action_state().unwrap() == state);
            assert!(header.pending_change().unwrap() == PendingChange::None);
            assert_eq!(header.pending_effective_at, 0);
        }
    }

    #[test]
    fn a_requested_change_takes_effect_after_the_delay() {
        let mut header = ActionHeader::default();
        let effective_at = header
            .request_change(PendingChange::Cancel, DELAY, &request_clock())
            .unwrap();
        assert_eq!(effective_at, REQUEST_TS + DELAY as i64);
        assert_eq!(
            header.pending_effective_at(PendingChange::Cancel).unwrap(),
            Some(effective_at)
        );
        assert!(header
            .pending_effective_at(PendingChange::Update)
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_change_needs_a_delay() {
        let mut header = ActionHeader::default();
        for change in [PendingChange::Cancel, PendingChange::Update] {
            assert_eq!(
                header
                    .request_change(change, 0, &request_clock())
                    .unwrap_err(),
                error!(CoreError::RequestChangeNotDelayed)
            );
        }
        assert!(header.pending_change().unwrap() == PendingChange::None);
    }

    #[test]
    fn a_pending_change_cannot_be_replaced() {
        let mut header = ActionHeader::default();
        header
            .request_change(PendingChange::Update, DELAY, &request_clock())
            .unwrap();
        for change in [PendingChange::Cancel, PendingChange::Update] {
            assert_eq!(
                header
                    .request_change(change, 0, &request_clock())
                    .unwrap_err(),
                error!(CoreError::RequestChangePending)
            );
        }
        assert_eq!(
            header.pending_effective_at(PendingChange::Update).unwrap(),
            Some(REQUEST_TS + DELAY as i64)
        );
    }

    #[test]
    fn a_change_cannot_be_requested_on_a_finished_action() {
        let mut header = ActionHeader::default();
        header.cancelled().unwrap();
        assert_eq!(
            header
                .request_change(PendingChange::Cancel, DELAY, &request_clock())
                .unwrap_err(),
            error!(CoreError::PreconditionsAreNotMet)
        );
    }

    #[test]
    fn a_change_is_taken_only_from_its_fixed_time() {
        let mut header = ActionHeader::default();
        let effective_at = header
            .request_change(PendingChange::Update, DELAY, &request_clock())
            .unwrap();

        assert_eq!(
            header
                .take_change(PendingChange::Update, effective_at - 1)
                .unwrap_err(),
            error!(CoreError::RequestChangePending)
        );
        assert_eq!(
            header
                .take_change(PendingChange::Cancel, effective_at)
                .unwrap_err(),
            error!(CoreError::PreconditionsAreNotMet)
        );
        assert!(header.pending_change().unwrap() == PendingChange::Update);

        assert_eq!(
            header
                .take_change(PendingChange::Update, effective_at)
                .unwrap(),
            effective_at
        );
        assert!(header.pending_change().unwrap() == PendingChange::None);
        assert!(header.action_state().unwrap().is_pending());
    }
}
