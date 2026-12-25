// SPDX-License-Identifier: GPL-3.0-or-later
//! The pairing code: both devices contribute a random nonce, and the device with the lower ID
//! commits to its nonce before it sees the other one (docs/protocol.md). Someone in the middle
//! runs one exchange with each device and must fix its own inputs to both before it can know
//! either code, so it cannot search for inputs that make the two codes equal.
use anyhow::{Result, ensure};
use lava_protocol as proto;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

const SIZE: usize = 32;
/// Someone in the middle has one chance in a million for each pair of codes, one from either
/// device, that it can compare. Without a limit it could connect again and again until two match
/// by luck. Only one pairing of an unknown device is open at a time (`Actor::accept_pairing`), so
/// the pairs grow with the number of requests and not with its square.
const MAX_REQUESTS: usize = 8;
/// How long a pairing can stay open; see `Actor::tick`.
pub(super) const TIMEOUT: Duration = Duration::from_secs(120);
/// How long the devices have to exchange the nonces. Until then the user sees no code and cannot
/// cancel, so a silent device must not hold the place of unknown devices for longer.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(10);

/// One pairing attempt with one peer.
pub(super) struct Pairing {
    /// Value of the TLS session both ends share.
    binding: [u8; SIZE],
    local: String,
    remote: String,
    nonce: [u8; SIZE],
    remote_commitment: Option<Vec<u8>>,
    code: Option<String>,
    pub(super) local_confirm: bool,
    pub(super) remote_confirm: bool,
    pub(super) started: Instant,
    /// Asked for by a device that is neither trusted nor expected.
    pub(super) unknown: bool,
    /// The user of this device asked for it.
    pub(super) started_here: bool,
}

impl Pairing {
    pub(super) fn new(binding: [u8; SIZE], local: &str, remote: &str) -> Self {
        Self {
            binding,
            local: local.into(),
            remote: remote.into(),
            nonce: rand::random(),
            remote_commitment: None,
            code: None,
            local_confirm: false,
            remote_confirm: false,
            started: Instant::now(),
            unknown: false,
            started_here: false,
        }
    }
    pub(super) fn expired(&self) -> bool {
        let limit = if self.code.is_some() {
            TIMEOUT
        } else {
            EXCHANGE_TIMEOUT
        };
        self.started.elapsed() > limit
    }
    /// The code to show, once both nonces are known.
    pub(super) fn code(&self) -> Option<&str> {
        self.code.as_deref()
    }
    /// Both devices know both IDs, so they agree on this without negotiating.
    pub(super) fn commits(&self) -> bool {
        self.local < self.remote
    }
    /// This device's request. The committing device always sends one, also in answer to a
    /// request from the peer, because it carries the commitment.
    pub(super) fn request(&self) -> proto::PairRequest {
        proto::PairRequest {
            commitment: if self.commits() {
                self.commitment(&self.local, &self.nonce)
            } else {
                Vec::new()
            },
        }
    }
    /// Handles the peer's request; returns the nonce to answer with, if it is this device's turn.
    pub(super) fn peer_request(
        &mut self,
        request: proto::PairRequest,
    ) -> Result<Option<proto::PairNonce>> {
        if self.commits() {
            ensure!(
                request.commitment.is_empty(),
                "unexpected pairing commitment"
            );
            return Ok(None);
        }
        ensure!(
            request.commitment.len() == SIZE,
            "invalid pairing commitment"
        );
        // Accepting another one after answering would let the peer choose with our nonce known.
        ensure!(
            self.remote_commitment.is_none(),
            "repeated pairing commitment"
        );
        self.remote_commitment = Some(request.commitment);
        Ok(Some(self.reveal()))
    }
    /// Handles the peer's nonce, which completes the code; returns the nonce to answer with, if
    /// this device has not revealed its own yet.
    pub(super) fn peer_nonce(
        &mut self,
        message: proto::PairNonce,
    ) -> Result<Option<proto::PairNonce>> {
        ensure!(self.code.is_none(), "repeated pairing nonce");
        ensure!(message.nonce.len() == SIZE, "invalid pairing nonce");
        if self.commits() {
            self.code = Some(self.derive(&self.nonce, &message.nonce));
            return Ok(Some(self.reveal()));
        }
        ensure!(
            self.remote_commitment.as_deref()
                == Some(&self.commitment(&self.remote, &message.nonce)[..]),
            "pairing nonce does not match its commitment"
        );
        self.code = Some(self.derive(&message.nonce, &self.nonce));
        Ok(None)
    }
    fn reveal(&self) -> proto::PairNonce {
        proto::PairNonce {
            nonce: self.nonce.to_vec(),
        }
    }
    /// Bound to the session and the committing device, so it is useless in another exchange.
    fn commitment(&self, id: &str, nonce: &[u8]) -> Vec<u8> {
        let mut digest = Sha256::new();
        digest.update(b"lava-connect pairing commitment v2");
        digest.update(self.binding);
        digest.update(id);
        digest.update(nonce);
        digest.finalize().to_vec()
    }
    /// Every input has a fixed length, so the concatenation is unambiguous.
    fn derive(&self, committed: &[u8], answered: &[u8]) -> String {
        let mut ids = [&self.local, &self.remote];
        ids.sort();
        let mut digest = Sha256::new();
        digest.update(b"lava-connect pairing code v2");
        digest.update(self.binding);
        for id in ids {
            digest.update(id);
        }
        digest.update(committed);
        digest.update(answered);
        let hash = digest.finalize();
        let number = u32::from_be_bytes([hash[0], hash[1], hash[2], hash[3]]) % 1_000_000;
        format!("{:03} {:03}", number / 1000, number % 1000)
    }
}

/// What other devices may do to this one by asking to pair.
#[derive(Default)]
pub(super) struct Requests {
    admitted: VecDeque<Instant>,
    /// When each message was last shown.
    reported: HashMap<&'static str, Instant>,
    /// Devices the user asked to pair with here. Each may ask back once whatever the limit, so
    /// that pairing from both sides works while someone else uses the limit up. Only once: the
    /// device the user picked may itself be someone in the middle.
    expected: HashMap<String, Instant>,
}

impl Requests {
    pub(super) fn expect(&mut self, id: &str, now: Instant) {
        self.expected
            .retain(|_, at| now.duration_since(*at) < TIMEOUT);
        self.expected.insert(id.into(), now);
    }
    pub(super) fn take_expected(&mut self, id: &str, now: Instant) -> bool {
        self.expected
            .remove(id)
            .is_some_and(|at| now.duration_since(at) < TIMEOUT)
    }
    /// The user changed their mind, or the pairing is done.
    pub(super) fn forget(&mut self, id: &str) {
        self.expected.remove(id);
    }
    /// Whether to tell the user about a refusal: anyone can cause them, so not every time.
    pub(super) fn report(&mut self, message: &'static str, now: Instant) -> bool {
        let due = self
            .reported
            .get(message)
            .is_none_or(|at| now.duration_since(*at) >= TIMEOUT);
        if due {
            self.reported.insert(message, now);
        }
        due
    }
    pub(super) fn admit(&mut self, now: Instant) -> bool {
        while self
            .admitted
            .front()
            .is_some_and(|at| now.duration_since(*at) >= TIMEOUT)
        {
            self.admitted.pop_front();
        }
        if self.admitted.len() >= MAX_REQUESTS {
            return false;
        }
        self.admitted.push_back(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOW: &str = "0a";
    const HIGH: &str = "0b";

    fn pair() -> (Pairing, Pairing) {
        (
            Pairing::new([7; SIZE], LOW, HIGH),
            Pairing::new([7; SIZE], HIGH, LOW),
        )
    }

    #[test]
    fn both_devices_derive_the_same_code_and_a_new_one_each_time() {
        let mut codes = std::collections::HashSet::new();
        for _ in 0..5 {
            let (mut low, mut high) = pair();
            // Both users may have asked: the request without a commitment changes nothing.
            assert!(low.peer_request(high.request()).unwrap().is_none());
            let answer = high.peer_request(low.request()).unwrap().unwrap();
            assert!(high.code().is_none() && low.code().is_none());
            let reveal = low.peer_nonce(answer).unwrap().unwrap();
            assert!(high.peer_nonce(reveal).unwrap().is_none());
            assert_eq!(low.code(), high.code());
            assert_eq!(low.code().unwrap().len(), 7);
            codes.insert(low.code().unwrap().to_owned());
        }
        assert!(codes.len() > 1, "the nonces must reach the code");
    }

    #[test]
    fn a_nonce_other_than_the_committed_one_is_rejected() {
        let (low, mut high) = pair();
        high.peer_request(low.request()).unwrap();
        let other = proto::PairNonce {
            nonce: vec![9; SIZE],
        };
        assert!(high.peer_nonce(other).is_err());
        assert!(high.code().is_none());
        // Without any commitment too.
        let (low, mut high) = pair();
        assert!(high.peer_nonce(low.reveal()).is_err());
    }

    #[test]
    fn a_commitment_does_not_carry_over_to_another_session_or_device() {
        let (low, _) = pair();
        for mut other in [
            Pairing::new([8; SIZE], HIGH, LOW),
            Pairing::new([7; SIZE], HIGH, "09"),
        ] {
            other.peer_request(low.request()).unwrap();
            assert!(other.peer_nonce(low.reveal()).is_err());
        }
    }

    #[test]
    fn nothing_can_be_replaced_once_sent() {
        let (mut low, mut high) = pair();
        let answer = high.peer_request(low.request()).unwrap().unwrap();
        assert!(high.peer_request(low.request()).is_err());
        let reveal = low.peer_nonce(answer.clone()).unwrap().unwrap();
        let code = low.code().unwrap().to_owned();
        assert!(low.peer_nonce(answer).is_err());
        high.peer_nonce(reveal.clone()).unwrap();
        assert!(high.peer_nonce(reveal).is_err());
        assert_eq!(low.code(), Some(code.as_str()));
        assert_eq!(high.code(), Some(code.as_str()));
    }

    #[test]
    fn malformed_messages_are_rejected() {
        let (mut low, mut high) = pair();
        for commitment in [vec![], vec![1; SIZE - 1], vec![1; SIZE + 1]] {
            assert!(
                high.peer_request(proto::PairRequest { commitment })
                    .is_err()
            );
        }
        // Only the device with the lower ID commits.
        assert!(
            low.peer_request(proto::PairRequest {
                commitment: vec![1; SIZE]
            })
            .is_err()
        );
        assert!(
            low.peer_nonce(proto::PairNonce { nonce: vec![1; 4] })
                .is_err()
        );
    }

    #[test]
    fn requests_are_limited_within_the_time_a_pairing_stays_open() {
        let mut limit = Requests::default();
        let start = Instant::now();
        for _ in 0..MAX_REQUESTS {
            assert!(limit.admit(start));
        }
        assert!(!limit.admit(start + TIMEOUT - Duration::from_millis(1)));
        assert!(limit.admit(start + TIMEOUT));
    }

    #[test]
    fn an_expected_device_may_ask_once_and_refusals_are_reported_once() {
        let mut requests = Requests::default();
        let start = Instant::now();
        requests.expect(LOW, start);
        assert!(!requests.take_expected(HIGH, start));
        assert!(requests.take_expected(LOW, start));
        assert!(!requests.take_expected(LOW, start));
        requests.expect(LOW, start);
        assert!(!requests.take_expected(LOW, start + TIMEOUT));

        requests.expect(LOW, start);
        requests.forget(LOW);
        assert!(!requests.take_expected(LOW, start));

        assert!(requests.report("busy", start));
        assert!(!requests.report("busy", start + TIMEOUT / 2));
        // One message does not hide the other.
        assert!(requests.report("old", start + TIMEOUT / 2));
        assert!(requests.report("busy", start + TIMEOUT));
    }
}
