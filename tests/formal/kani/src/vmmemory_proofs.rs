#[cfg(kani)]
mod proofs {
    use super::*;

    fn invariant(a: &Allowance) -> bool {
        a.withheld.is_none_or(|w| w <= a.first_withheld && a.first_withheld <= a.memory)
    }

    fn sample(memory: u64) -> GuestMemory {
        let guest = GuestMemory { available: kani::any(), ballooned: kani::any() };
        kani::assume(guest.available <= memory && guest.ballooned <= memory);
        guest
    }

    /// The step of an induction over the life of the VM: the state before is any state
    /// with the invariant, not one reached by a bounded run.
    #[kani::proof]
    fn vmmemory_step_keeps_the_invariant() {
        let mut a = Allowance { memory: kani::any(), withheld: kani::any(), first_withheld: kani::any() };
        kani::assume(a.memory <= u64::MAX / 2 && invariant(&a));
        let before = a.withheld;
        let target = a.observe(sample(a.memory));
        assert!(invariant(&a));
        if let Some(t) = target {
            assert!(t <= a.memory);
            assert!(before.is_none_or(|w| t >= a.memory - w));
        }
        a.worth_restarting();
        kani::cover!(before.is_some() && target.is_some());
        kani::cover!(before.is_some() && target.is_none());
        assert_eq!(a.grant_everything(), a.memory);
        assert!(invariant(&a));
    }

    #[kani::proof]
    fn vmmemory_initial_state_has_the_invariant() {
        assert!(invariant(&Allowance::new(kani::any())));
    }
}
