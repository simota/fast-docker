//! Past-bug properties of the memory the macOS machine's guest is allowed
//! (tests/bug_pbt/bugs/G-73.json), checked against a simulated guest.

use super::*;
use proptest::prelude::*;

const TOTAL: u64 = 8 << 10;

/// A guest of `TOTAL` MiB: `used` cannot be reclaimed, the balloon holds what
/// the host withholds as far as free memory allows.
struct Simulated {
    used: u64,
    ballooned: u64,
}

impl Simulated {
    fn apply(&mut self, allowed: u64) {
        self.ballooned = (TOTAL - allowed / MIB).min(TOTAL - self.used);
    }

    fn use_memory(&mut self, used: u64) {
        self.used = used;
        self.ballooned = self.ballooned.min(TOTAL - used);
    }

    fn sample(&self) -> GuestMemory {
        GuestMemory { available: (TOTAL - self.used - self.ballooned) * MIB, ballooned: self.ballooned * MIB }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// G-73: the guest is never allowed more than its memory, the allowance only
    /// grows, a booted guest gets what it uses plus the headroom, and after each
    /// adjustment it has the headroom again or all of its memory.
    #[test]
    fn g73_prop_allowance_follows_the_use_of_the_guest(start in 64u64..2048, steps in proptest::collection::vec(0u64..TOTAL, 1..24)) {
        let mut allowance = Allowance::new(TOTAL * MIB);
        let mut guest = Simulated { used: start, ballooned: 0 };
        let mut allowed = allowance.observe(guest.sample()).unwrap();
        prop_assert_eq!(allowed, (start + 1024).min(TOTAL) * MIB);
        prop_assert!(!allowance.worth_restarting());
        let first = allowed;
        guest.apply(allowed);
        for used in steps {
            guest.use_memory(used);
            if let Some(next) = allowance.observe(guest.sample()) {
                prop_assert!(next <= TOTAL * MIB);
                prop_assert!(next >= allowed, "{} MiB taken back while the guest runs", (allowed - next.min(allowed)) / MIB);
                allowed = next;
                guest.apply(allowed);
            }
            let free = TOTAL - guest.used - guest.ballooned;
            prop_assert!(free >= 768 || guest.ballooned == 0, "{} MiB free with {} withheld", free, guest.ballooned);
            prop_assert_eq!(allowance.worth_restarting(), allowed - first >= 512 * MIB);
        }
        prop_assert_eq!(allowance.grant_everything(), TOTAL * MIB);
        prop_assert_eq!(allowance.observe(GuestMemory { available: 0, ballooned: 0 }), None);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 3, failure_persistence: None, ..ProptestConfig::default() })]

    /// G-75: after any number of answers a guest that falls silent is an error, and
    /// giving it up closes its connection, which ends the thread reading from it.
    #[test]
    fn g75_prop_a_silent_guest_loses_its_connection(answers in 0usize..4) {
        use std::io::{Read, Write};
        let (host, mut guest) = std::os::unix::net::UnixStream::pair().unwrap();
        guest.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let guest = std::thread::spawn(move || {
            let mut request = [0u8; 1];
            for _ in 0..answers {
                guest.read_exact(&mut request).unwrap();
                writeln!(guest, "{}", serde_json::to_string(&GuestMemory { available: 2048 * MIB, ballooned: 0 }).unwrap()).unwrap();
            }
            let mut rest = Vec::new();
            guest.read_to_end(&mut rest).map(|_| rest)
        });
        let allowance = Mutex::new(Allowance::new(TOTAL * MIB));
        let mut connection = Guest::new(host.into()).unwrap();
        for _ in 0..answers {
            prop_assert!(connection.next_target(&allowance).is_ok());
        }
        prop_assert!(connection.next_target(&allowance).is_err());
        drop(connection);
        prop_assert_eq!(guest.join().unwrap().ok(), Some(b"\n".to_vec()));
    }
}
