use {
    crate::vote_state_view::VoteStateViewError,
    solana_vote_interface::state::vote_state_v5::VoteStateV5,
};

#[derive(Debug)]
pub(super) enum V5View<'account> {
    Borrowed(&'account mut VoteStateV5),
    Owned {
        state: Box<VoteStateV5>,
        data: &'account mut [u8],
    },
}

impl<'account> V5View<'account> {
    pub(super) fn try_new(data: &'account mut [u8]) -> Result<Self, VoteStateViewError> {
        #[cfg(target_endian = "little")]
        {
            if VoteStateV5::from_account_data_ref(data).is_ok() {
                let state = VoteStateV5::from_account_data_mut(data)?;
                Ok(Self::Borrowed(state))
            } else {
                let state = Box::new(VoteStateV5::from_account_data_unaligned(data)?);
                Ok(Self::Owned { state, data })
            }
        }
        #[cfg(not(target_endian = "little"))]
        {
            let state = Box::new(VoteStateV5::from_account_data_unaligned(data)?);
            Ok(Self::Owned { state, data })
        }
    }

    pub(super) fn state(&self) -> &VoteStateV5 {
        match &self {
            Self::Borrowed(state) => state,
            Self::Owned { state, .. } => state,
        }
    }

    pub(super) fn update<R>(&mut self, update_state: impl FnOnce(&mut VoteStateV5) -> R) -> R {
        match self {
            Self::Borrowed(state) => update_state(state),
            Self::Owned { state, data } => {
                let ret = update_state(state);
                state
                    .write_account_data(data)
                    .expect("V5 account data length was validated in try_new");
                ret
            }
        }
    }

    #[cfg(test)]
    pub(super) fn is_owned(&self) -> bool {
        matches!(self, Self::Owned { .. })
    }
}
