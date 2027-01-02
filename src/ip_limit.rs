//! Per-client-address concurrency limits (#124), so that a single host can't
//! use up a global limit (open connections, `git http-backend` processes).

use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::net::IpAddr;
use std::net::Ipv6Addr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

/// Counts the slots in use per client address and refuses more than `max`.
///
/// Only addresses that currently hold a slot are stored, so memory use is
/// bounded by the global limit this is combined with.
#[derive(Debug)]
pub(crate) struct IpLimiter {
    /// Maximum number of slots per address; 0 means no limit.
    max: usize,
    in_use: Mutex<HashMap<IpAddr, usize>>,
}

impl IpLimiter {
    /// Allow `max` concurrent slots per address, or any number if it is 0.
    pub(crate) fn new(max: usize) -> Arc<Self> {
        Arc::new(Self {
            max,
            in_use: Mutex::default(),
        })
    }

    /// Take a slot for `ip`, held until the returned guard is dropped.
    /// `None` if the address already holds the maximum.
    pub(crate) fn try_acquire(self: &Arc<Self>, ip: IpAddr) -> Option<IpSlot> {
        if self.max == 0 {
            return Some(IpSlot { held: None });
        }
        let key = client_key(ip);
        let mut in_use = self.lock();
        let count = in_use.entry(key).or_insert(0);
        // `max` is at least 1, so a new entry is never left behind at 0.
        if *count >= self.max {
            return None;
        }
        *count += 1;
        Some(IpSlot {
            held: Some((self.clone(), key)),
        })
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<IpAddr, usize>> {
        // The map is consistent at every point that could panic.
        self.in_use.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A slot of an [`IpLimiter`], released on drop.
#[derive(Debug)]
pub(crate) struct IpSlot {
    /// `None` if the limit is disabled.
    held: Option<(Arc<IpLimiter>, IpAddr)>,
}

impl Drop for IpSlot {
    fn drop(&mut self) {
        let Some((limiter, key)) = self.held.take() else {
            return;
        };
        let mut in_use = limiter.lock();
        if let Entry::Occupied(mut entry) = in_use.entry(key) {
            *entry.get_mut() -= 1;
            if *entry.get() == 0 {
                entry.remove();
            }
        }
    }
}

/// The address a client is counted under: IPv4 addresses as they are (also
/// when mapped into IPv6 by a dual-stack listener), IPv6 addresses by their
/// /64 prefix, since a single host usually has a whole /64 to pick from.
fn client_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(ip) => IpAddr::V6(Ipv6Addr::from_bits(ip.to_bits() & !u128::from(u64::MAX))),
        ip => ip,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(ip: &str) -> IpAddr {
        ip.parse().unwrap()
    }

    #[test]
    fn slots_are_counted_per_address_and_released() {
        let limiter = IpLimiter::new(2);
        let first = limiter.try_acquire(ip("192.0.2.1")).unwrap();
        let _second = limiter.try_acquire(ip("192.0.2.1")).unwrap();
        assert!(limiter.try_acquire(ip("192.0.2.1")).is_none());
        // Another address has its own slots.
        let other = limiter.try_acquire(ip("192.0.2.2")).unwrap();

        drop(first);
        let _third = limiter.try_acquire(ip("192.0.2.1")).unwrap();
        assert!(limiter.try_acquire(ip("192.0.2.1")).is_none());

        // Addresses without slots are forgotten.
        drop(other);
        assert_eq!(limiter.lock().len(), 1);
    }

    #[test]
    fn zero_disables_the_limit() {
        let limiter = IpLimiter::new(0);
        let slots: Vec<_> = (0..100)
            .map(|_| limiter.try_acquire(ip("192.0.2.1")).unwrap())
            .collect();
        assert!(limiter.lock().is_empty());
        drop(slots);
    }

    #[test]
    fn ipv6_is_counted_per_64_and_mapped_ipv4_as_ipv4() {
        let limiter = IpLimiter::new(1);
        let _v6 = limiter.try_acquire(ip("2001:db8:0:1::1")).unwrap();
        assert!(limiter.try_acquire(ip("2001:db8:0:1:ffff::2")).is_none());
        let _other_v6 = limiter.try_acquire(ip("2001:db8:0:2::1")).unwrap();

        let _v4 = limiter.try_acquire(ip("::ffff:192.0.2.1")).unwrap();
        assert!(limiter.try_acquire(ip("192.0.2.1")).is_none());
        let _other_v4 = limiter.try_acquire(ip("::ffff:192.0.2.2")).unwrap();
    }
}
