use crate::polled::PolledStream;
use crate::vmproto::GuestMemory;
use anyhow::{anyhow, Result};
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::sync::{mpsc, Mutex};
use std::time::Duration;

const MIB: u64 = 1 << 20;
const HEADROOM: u64 = 1024 * MIB;
const LOW_HEADROOM: u64 = HEADROOM / 4 * 3;
const WORTH_RESTARTING: u64 = 512 * MIB;
pub const SAMPLE_INTERVAL: Duration = Duration::from_millis(250);
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);

pub struct Allowance {
    memory: u64,
    withheld: Option<u64>,
    first_withheld: u64,
}

impl Allowance {
    pub fn new(memory: u64) -> Self {
        Allowance { memory, withheld: None, first_withheld: 0 }
    }

    pub fn worth_restarting(&self) -> bool {
        self.withheld.is_some_and(|withheld| self.first_withheld - withheld >= WORTH_RESTARTING)
    }

    fn observe(&mut self, guest: GuestMemory) -> Option<u64> {
        let withheld = match self.withheld {
            None => {
                self.first_withheld = guest.available.saturating_sub(HEADROOM) / MIB * MIB;
                self.first_withheld
            }
            Some(withheld) => {
                let coming_back = guest.ballooned.saturating_sub(withheld);
                let available = guest.available + coming_back;
                if withheld == 0 || available >= LOW_HEADROOM {
                    return None;
                }
                withheld.min(guest.ballooned).saturating_sub(HEADROOM - available) / MIB * MIB
            }
        };
        self.withheld = Some(withheld);
        Some(self.memory - withheld)
    }

    pub fn grant_everything(&mut self) -> u64 {
        self.withheld = Some(0);
        self.memory
    }
}

pub struct Guest {
    requests: PolledStream,
    replies: mpsc::Receiver<Result<GuestMemory>>,
}

impl Guest {
    pub fn new(requests: PolledStream) -> Result<Self> {
        let replies = requests.try_clone()?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(replies).lines() {
                let sample = line.map_err(Into::into).and_then(|l| Ok(serde_json::from_str(&l)?));
                if tx.send(sample).is_err() {
                    return;
                }
            }
        });
        Ok(Guest { requests, replies: rx })
    }

    fn sample(&mut self) -> Result<GuestMemory> {
        self.requests.write_all(b"\n")?;
        self.replies.recv_timeout(REPLY_TIMEOUT).map_err(|e| anyhow!("guest memory: {e}"))?
    }

    pub fn next_target(&mut self, allowance: &Mutex<Allowance>) -> Result<Option<u64>> {
        let sample = self.sample()?;
        Ok(allowance.lock().unwrap().observe(sample))
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        let _ = self.requests.shutdown(Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::UnixStream;

    const GIB: u64 = 1 << 30;

    fn guest(available: u64, ballooned: u64) -> GuestMemory {
        GuestMemory { available, ballooned }
    }

    fn started() -> Allowance {
        let mut allowance = Allowance::new(8 * GIB);
        assert_eq!(allowance.observe(guest(7 * GIB, 0)), Some(2 * GIB));
        allowance
    }

    #[test]
    fn a_new_guest_gets_what_it_uses_plus_the_headroom() {
        let mut allowance = started();
        assert_eq!(allowance.observe(guest(4 * GIB, 3 * GIB)), None);
        assert_eq!(allowance.observe(guest(GIB, 6 * GIB)), None);
        assert!(!allowance.worth_restarting());
    }

    #[test]
    fn growing_use_restores_the_headroom_once_per_shortage() {
        let mut allowance = started();
        assert_eq!(allowance.observe(guest(LOW_HEADROOM, 6 * GIB)), None);
        assert_eq!(allowance.observe(guest(GIB / 2, 6 * GIB)), Some(2 * GIB + GIB / 2));
        assert_eq!(allowance.observe(guest(GIB / 2, 6 * GIB)), None);
        assert_eq!(allowance.observe(guest(GIB, 5 * GIB + GIB / 2)), None);
        assert!(allowance.worth_restarting());
    }

    #[test]
    fn pages_the_guest_took_back_by_itself_are_not_taken_again() {
        let mut allowance = started();
        assert_eq!(allowance.observe(guest(GIB / 2, 3 * GIB)), Some(8 * GIB - (3 * GIB - GIB / 2)));
    }

    #[test]
    fn a_guest_can_grow_to_all_of_its_memory() {
        let mut allowance = started();
        let mut target = 0;
        for left in (0..6).rev() {
            target = allowance.observe(guest(0, (left + 1) * GIB)).unwrap();
        }
        assert_eq!(target, 8 * GIB);
        assert_eq!(allowance.observe(guest(0, 0)), None);
    }

    #[test]
    fn a_small_machine_is_never_restricted() {
        let mut allowance = Allowance::new(GIB);
        assert_eq!(allowance.observe(guest(900 * MIB, 0)), Some(GIB));
        assert_eq!(allowance.observe(guest(10 * MIB, 0)), None);
        assert!(!allowance.worth_restarting());
    }

    #[test]
    fn a_guest_that_stops_answering_is_an_error_and_loses_its_connection() {
        let (host, mut silent_guest) = UnixStream::pair().unwrap();
        silent_guest.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        assert!(Guest::new(host.into()).unwrap().next_target(&Mutex::new(started())).is_err());
        let mut requests = Vec::new();
        silent_guest.read_to_end(&mut requests).unwrap();
        assert_eq!(requests, b"\n");
    }
}
