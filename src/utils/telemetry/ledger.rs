//! What the senders gave to the writer thread, and what its queue refused, for each server of this
//! process. A sender only counts. Reading the setting of the user is left to the writer thread and
//! to the end of the process, because a reply must not wait for a file.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::config::Consent;

/// Goes with an event until it is stored, refused by the user or counted as lost. A drop settles it,
/// so a panic does too.
pub(super) type Ticket = Arc<()>;

struct Account {
    consent: Consent,
    refused: u64,
    ticket: Ticket,
}

impl Account {
    fn has_open_tickets(&self) -> bool {
        Arc::strong_count(&self.ticket) > 1
    }
}

pub(super) struct Ledger(Mutex<Vec<Account>>);

impl Ledger {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    fn accounts(&self) -> MutexGuard<'_, Vec<Account>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn with_account<T>(&self, consent: &Consent, act: impl FnOnce(&mut Account) -> T) -> T {
        let mut accounts = self.accounts();
        let known = accounts
            .iter()
            .position(|account| account.consent.is_same(consent));
        if let Some(account) = known.and_then(|at| accounts.get_mut(at)) {
            return act(account);
        }
        let mut account = Account {
            consent: consent.clone(),
            refused: 0,
            ticket: Ticket::default(),
        };
        let result = act(&mut account);
        accounts.push(account);
        result
    }

    pub(super) fn open(&self, consent: &Consent) -> Ticket {
        self.with_account(consent, |account| Arc::clone(&account.ticket))
    }

    pub(super) fn refuse(&self, consent: &Consent) {
        self.with_account(consent, |account| account.refused += 1);
    }

    /// Gives `report` the count of the refused events that are a loss, because the user allows
    /// telemetry. They stay unsettled until it returns, so a process that ends before then still
    /// warns. The writer thread calls this.
    pub(super) fn settle_lost(&self, report: impl FnOnce(u64)) {
        let mut refused = Vec::new();
        self.accounts().retain_mut(|account| {
            if account.refused > 0 {
                refused.push((
                    account.consent.clone(),
                    std::mem::take(&mut account.refused),
                    Arc::clone(&account.ticket),
                ));
            }
            account.has_open_tickets()
        });
        let lost = refused
            .iter()
            .filter(|(consent, ..)| consent.is_granted())
            .map(|(_, count, _)| count)
            .sum();
        report(lost);
    }

    /// Whether an event that the user allows is not settled yet.
    pub(super) fn has_unsettled(&self) -> bool {
        let is_open = |account: &Account| account.refused > 0 || account.has_open_tickets();
        let open: Vec<Consent> = self
            .accounts()
            .iter()
            .filter(|account| is_open(account))
            .map(|account| account.consent.clone())
            .collect();
        open.iter().any(Consent::is_granted)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    /// A server whose saved setting is `is_on`.
    fn server(is_on: bool) -> Consent {
        let value = if is_on { "1" } else { "0" };
        let env = HashMap::from([("AGY_FAST_TELEMETRY".to_owned(), value.to_owned())]);
        Consent::Saved(Some(Arc::new(env)))
    }

    #[test]
    fn only_events_that_the_user_allows_count() {
        let ledger = Ledger::new();
        let (on, off) = (server(true), server(false));
        for consent in [&on, &off, &on] {
            ledger.refuse(consent);
        }
        assert!(ledger.has_unsettled());
        ledger.settle_lost(|lost| {
            assert_eq!(lost, 2);
            assert!(ledger.has_unsettled(), "nobody was told yet");
        });
        assert!(!ledger.has_unsettled());
        ledger.settle_lost(|lost| assert_eq!(lost, 0));
        assert!(!ledger.has_unsettled());

        let denied = ledger.open(&off);
        assert!(!ledger.has_unsettled(), "the user turned it off");
        let first = ledger.open(&on);
        let second = ledger.open(&on);
        drop(first);
        assert!(ledger.has_unsettled(), "one is still on its way");
        ledger.settle_lost(|lost| assert_eq!(lost, 0));
        assert!(ledger.has_unsettled(), "the writer keeps open accounts");
        drop((second, denied));
        assert!(!ledger.has_unsettled());
        ledger.settle_lost(|lost| assert_eq!(lost, 0));
        assert!(ledger.accounts().is_empty(), "no server is kept for good");
    }
}
