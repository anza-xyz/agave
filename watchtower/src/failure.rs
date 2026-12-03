use solana_pubkey::Pubkey;

pub(crate) struct Failure {
    pub(crate) check: &'static str,
    pub(crate) message: String,
    balance_condition: Option<(Pubkey, u64)>,
}

impl Failure {
    pub(crate) fn new(check: &'static str, message: String) -> Self {
        Self {
            check,
            message,
            balance_condition: None,
        }
    }

    pub(crate) fn low_balance(
        check: &'static str,
        account: Pubkey,
        minimum: u64,
        message: String,
    ) -> Self {
        Self {
            check,
            message,
            balance_condition: Some((account, minimum)),
        }
    }

    fn same_notification(&self, other: &Self) -> bool {
        self.check == other.check
            && match (&self.balance_condition, &other.balance_condition) {
                (Some(a), Some(b)) => a == b,
                (None, None) => self.message == other.message,
                _ => false,
            }
    }

    /// Remember only notifications that have reached the unhealthy poll threshold.
    pub(crate) fn record_notification(self, previous: &mut Option<Self>) -> bool {
        if previous
            .as_ref()
            .is_some_and(|last| self.same_notification(last))
        {
            return false;
        }
        *previous = Some(self);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_balance_notifies_again_after_recovery() {
        let account = Pubkey::new_from_array([1; 32]);
        let low =
            |balance| Failure::low_balance("balance", account, 100, format!("balance: {balance}"));
        let mut previous = None;
        assert!(low(99).record_notification(&mut previous));
        assert!(!low(98).record_notification(&mut previous));
        assert!(previous.take().is_some()); // Healthy poll resolves the incident.
        assert!(low(98).record_notification(&mut previous));
    }

    #[test]
    fn different_accounts_checks_and_thresholds_are_reported() {
        let a = Pubkey::new_from_array([1; 32]);
        let b = Pubkey::new_from_array([2; 32]);
        let low =
            |check, account, minimum| Failure::low_balance(check, account, minimum, "low".into());
        let mut previous = None;
        assert!(low("balance", a, 100).record_notification(&mut previous));
        assert!(low("balance", b, 100).record_notification(&mut previous));
        assert!(low("vote-account-balance", b, 100).record_notification(&mut previous));
        assert!(low("vote-account-balance", b, 200).record_notification(&mut previous));
        assert!(low("vat-vote-account-balance", b, 200).record_notification(&mut previous));
    }

    #[test]
    fn other_failures_still_compare_the_full_message() {
        let mut previous = None;
        let failure = |reason: &str| Failure::new("watchtower-reliability", reason.into());
        assert!(failure("1 of 4 reachable").record_notification(&mut previous));
        assert!(!failure("1 of 4 reachable").record_notification(&mut previous));
        assert!(failure("0 of 4 reachable").record_notification(&mut previous));
    }
}
