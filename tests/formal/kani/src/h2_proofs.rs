#[cfg(kani)]
mod proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(12)]
    fn h2_strip_padding() {
        let bytes: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= bytes.len());
        let flags: u8 = kani::any();
        let mut p = bytes[..len].to_vec();
        let r = strip_padding(flags, &mut p);
        if flags & PADDED == 0 {
            assert!(r.is_ok() && p.len() == len);
        } else {
            let pad = bytes[0] as usize;
            assert_eq!(r.is_ok(), len > 0 && pad < len);
            assert!(r.is_err() || p.len() == len - 1 - pad);
        }
        kani::cover!(r.is_ok() && flags & PADDED != 0 && p.is_empty());
        kani::cover!(r.is_err());
    }
}
