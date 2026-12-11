//! The UDP ports ICE is allowed to bind (#18).
//!
//! Not an optimisation and not tidiness. `crates/app/src/surface.rs` generates
//! `nix/network-surface.json`, the NixOS module derives the firewall from it, and
//! `clippy.toml` denies raw bind calls outside registered sites — so a socket outside the
//! declared range is one the deployed box silently drops. The connection would negotiate
//! perfectly and then carry nothing, which is the worst shape a networking bug can have.
//!
//! Handing webrtc-rs an explicit address per peer is also what keeps the bind inside a
//! range we named: the crate binds it, but it binds what it is told.

use std::collections::HashSet;
use std::sync::Mutex;

/// The ports `[remote.ice_ports]` allows, and which are in use.
#[derive(Debug)]
pub struct PortPool {
    first: u16,
    last: u16,
    taken: Mutex<HashSet<u16>>,
}

impl PortPool {
    /// A pool over the inclusive range `first..=last`.
    ///
    /// A reversed range is empty rather than an error: it comes from an operator's config
    /// file, and the honest failure is "no port is free" at the moment a peer tries,
    /// which says so in the log, rather than a panic at startup.
    #[must_use]
    pub fn new(first: u16, last: u16) -> Self {
        Self {
            first,
            last,
            taken: Mutex::new(HashSet::new()),
        }
    }

    /// Claim the lowest free port, or `None` if every one is in use.
    ///
    /// Lowest-free-first, like `[media_ports]`: a predictable allocation makes a packet
    /// capture readable, and there is nothing to gain from spreading peers over the range.
    pub fn take(&self) -> Option<u16> {
        let mut taken = self.taken.lock().ok()?;
        let port = (self.first..=self.last).find(|port| !taken.contains(port))?;
        taken.insert(port);
        Some(port)
    }

    /// Return a port to the pool.
    ///
    /// Returning one that was never taken is a no-op rather than a panic: the release
    /// path is reached from a peer's state machine and from its media pump ending, and
    /// which of the two arrives first is not ours to decide.
    pub fn give_back(&self, port: u16) {
        if let Ok(mut taken) = self.taken.lock() {
            taken.remove(&port);
        }
    }

    /// How many are in use.
    #[must_use]
    pub fn in_use(&self) -> usize {
        self.taken.lock().map_or(0, |taken| taken.len())
    }

    /// Run `attempt` on free ports until one of them binds, and keep that one.
    ///
    /// This, not the order a closing session hands its port back in, is what makes a port
    /// safe to reuse. The pool can only know that a port is *unclaimed*. Whether the OS
    /// will bind it is a separate fact. webrtc-rs's `close()` resolves as soon as it has
    /// aborted the connection's driver task, and that task, which owns the UDP socket,
    /// is dropped later on some other worker. Closing first and giving the port back
    /// afterwards narrows the window but cannot close it. A trace of the refusal showed
    /// the old socket shut 0.5 ms after the next session's bind had failed on it, in
    /// about one run in thirty.
    ///
    /// So a port the OS refuses ([`Attempt::PortBusy`]) is set aside while the next
    /// free one is tried. It goes back to the pool when this call returns: whoever holds
    /// it is about to let go, and the next claim can have it. Any other failure
    /// ([`Attempt::Failed`]) returns its port at once and ends the claim, because a
    /// malformed offer is not going to be fixed by a different port.
    ///
    /// # Errors
    /// [`ClaimError::Exhausted`] if every port is claimed or refused;
    /// [`ClaimError::Failed`] with the first error that was not a refused bind.
    pub async fn claim<T, E, F>(
        &self,
        mut attempt: impl FnMut(u16) -> F,
    ) -> Result<(u16, T), ClaimError<E>>
    where
        // A plain closure returning a future, not an `AsyncFnMut`: an async closure's
        // future borrows the closure, and rustc cannot yet prove that `Send` for every
        // lifetime, which the `MirrorBackend` trait's futures have to be.
        F: std::future::Future<Output = Result<T, Attempt<E>>>,
    {
        // Held by a guard rather than a local `Vec`, so that a caller dropping this future
        // part-way (a timed-out answer, say) does not leak the ports it was holding.
        let mut held = Held {
            pool: self,
            ports: Vec::new(),
        };
        loop {
            let Some(port) = self.take() else {
                return Err(ClaimError::Exhausted);
            };
            held.ports.push(port);
            match attempt(port).await {
                Ok(value) => {
                    held.ports.retain(|&p| p != port);
                    return Ok((port, value));
                }
                // Left in `held`: returned when the guard drops, not before, so this loop
                // cannot take it again.
                Err(Attempt::PortBusy) => {}
                Err(Attempt::Failed(e)) => return Err(ClaimError::Failed(e)),
            }
        }
    }
}

/// Ports a [`PortPool::claim`] is holding but not keeping. Returned when it drops.
struct Held<'a> {
    pool: &'a PortPool,
    ports: Vec<u16>,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        for &port in &self.ports {
            self.pool.give_back(port);
        }
    }
}

/// How one [`PortPool::claim`] attempt on one port went wrong.
#[derive(Debug)]
pub enum Attempt<E> {
    /// The OS would not bind the port (`EADDRINUSE`). Try another one.
    PortBusy,
    /// Anything else. Another port would not help.
    Failed(E),
}

impl<E> From<E> for Attempt<E> {
    fn from(e: E) -> Self {
        Self::Failed(e)
    }
}

/// Why a [`PortPool::claim`] produced nothing.
#[derive(Debug)]
pub enum ClaimError<E> {
    /// No port was free, or every free one was refused by the OS.
    Exhausted,
    /// An attempt failed for a reason other than its port.
    Failed(E),
}

/// Sort a `PeerConnectionBuilder::build` failure. A refused bind is the only one a
/// different port can fix.
#[cfg(feature = "remote")]
pub(crate) fn build_failure(e: webrtc::error::Error) -> Attempt<crate::error::PipelineError> {
    match e {
        webrtc::error::Error::Io(ref io) if io.0.kind() == std::io::ErrorKind::AddrInUse => {
            Attempt::PortBusy
        }
        other => Attempt::Failed(crate::error::PipelineError::Remote(format!(
            "peer connection: {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn ports_come_out_lowest_first_and_go_back() {
        let pool = PortPool::new(41032, 41034);
        assert_eq!(pool.take(), Some(41032));
        assert_eq!(pool.take(), Some(41033));
        assert_eq!(pool.in_use(), 2);
        pool.give_back(41032);
        assert_eq!(pool.take(), Some(41032), "the freed one is reused");
    }

    #[test]
    fn an_exhausted_pool_says_so_rather_than_wrapping() {
        // Handing out a port already in use would bind a second socket onto a live peer's
        // — or fail the bind deep inside webrtc-rs, which is a much worse place to learn.
        let pool = PortPool::new(41032, 41033);
        assert!(pool.take().is_some());
        assert!(pool.take().is_some());
        assert_eq!(pool.take(), None);
    }

    #[test]
    fn returning_a_port_twice_is_harmless() {
        // The release path is reached from the connection state machine and from the
        // media pump ending, in either order.
        let pool = PortPool::new(41032, 41033);
        let port = pool.take().unwrap();
        pool.give_back(port);
        pool.give_back(port);
        assert_eq!(pool.in_use(), 0);
        assert_eq!(pool.take(), Some(port));
    }

    #[test]
    fn returning_a_port_that_was_never_taken_is_harmless() {
        let pool = PortPool::new(41032, 41033);
        pool.give_back(9999);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn a_reversed_range_is_empty_rather_than_a_panic() {
        // It comes from an operator's config file.
        let pool = PortPool::new(41063, 41032);
        assert_eq!(pool.take(), None);
    }

    #[tokio::test]
    async fn a_refused_port_is_passed_over_and_given_back_afterwards() {
        let pool = PortPool::new(41032, 41034);
        let mut tried = Vec::new();
        let claimed = pool
            .claim(|port| {
                tried.push(port);
                std::future::ready(if port == 41032 {
                    Err(Attempt::<()>::PortBusy)
                } else {
                    Ok(port)
                })
            })
            .await
            .unwrap();
        assert_eq!(claimed, (41033, 41033));
        assert_eq!(tried, [41032, 41033], "the refused port is not retried");
        assert_eq!(pool.in_use(), 1, "only the bound port is kept");
        assert_eq!(pool.take(), Some(41032), "the refused one went back");
    }

    #[tokio::test]
    async fn every_port_refused_is_exhaustion_and_leaks_nothing() {
        let pool = PortPool::new(41032, 41034);
        let outcome = pool
            .claim(|_| std::future::ready(Err::<(), _>(Attempt::<()>::PortBusy)))
            .await;
        assert!(matches!(outcome, Err(ClaimError::Exhausted)));
        assert_eq!(pool.in_use(), 0);
    }

    #[tokio::test]
    async fn any_other_failure_ends_the_claim_and_returns_the_port() {
        let pool = PortPool::new(41032, 41034);
        let mut attempts = 0;
        let outcome = pool
            .claim(|_| {
                attempts += 1;
                std::future::ready(Err::<(), _>(Attempt::Failed("bad offer")))
            })
            .await;
        assert!(matches!(outcome, Err(ClaimError::Failed("bad offer"))));
        assert_eq!(attempts, 1, "a different port does not fix a bad offer");
        assert_eq!(pool.in_use(), 0);
    }

    #[tokio::test]
    async fn a_claim_dropped_part_way_returns_what_it_held() {
        let pool = PortPool::new(41032, 41034);
        let pending = pool.claim(|port| async move {
            if port == 41032 {
                return Err(Attempt::<()>::PortBusy);
            }
            std::future::pending::<()>().await;
            Ok(())
        });
        assert!(tokio::time::timeout(std::time::Duration::ZERO, pending)
            .await
            .is_err());
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn a_single_port_range_holds_one_peer() {
        let pool = PortPool::new(41032, 41032);
        assert_eq!(pool.take(), Some(41032));
        assert_eq!(pool.take(), None);
    }
}
