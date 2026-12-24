//! Not in 0.12.0: how many connections there may be, and for how long one may say nothing.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// What one client can take up.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// A connection on which nothing arrives for this long, while something is waited for,
    /// counts as closed by the client.
    pub silence: Duration,
    /// Open connections from one address. More are closed at once.
    pub per_address: usize,
    /// Open connections in all.
    pub in_all: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            silence: Duration::from_secs(60),
            per_address: 64,
            in_all: 256,
        }
    }
}

/// Counts the open connections of each address.
#[derive(Debug, Clone, Default)]
pub(crate) struct Seats(Arc<Mutex<HashMap<Option<IpAddr>, usize>>>);

impl Seats {
    fn lock(&self) -> MutexGuard<'_, HashMap<Option<IpAddr>, usize>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// None when there are enough already.
    pub(crate) fn take(&self, from: Option<IpAddr>, limits: &Limits) -> Option<Arc<Seat>> {
        let mut taken = self.lock();
        if taken.values().sum::<usize>() >= limits.in_all
            || taken.get(&from).copied().unwrap_or(0) >= limits.per_address
        {
            return None;
        }
        *taken.entry(from).or_insert(0) += 1;
        Some(Arc::new(Seat {
            seats: self.clone(),
            from,
        }))
    }
}

/// One open connection; free again once both its halves are gone.
#[derive(Debug)]
pub(crate) struct Seat {
    seats: Seats,
    from: Option<IpAddr>,
}

impl Drop for Seat {
    fn drop(&mut self) {
        let mut taken = self.seats.lock();
        if let Some(n) = taken.get_mut(&self.from) {
            *n -= 1;
            if *n == 0 {
                taken.remove(&self.from);
            }
        }
    }
}
