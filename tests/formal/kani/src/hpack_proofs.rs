#[cfg(kani)]
mod proofs {
    use super::*;

    /// An integer is at most seven bytes, so eight symbolic bytes cover every buffer.
    #[kani::proof]
    #[kani::unwind(9)]
    fn hpack_int_never_fails_a_check() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let mut pos: usize = kani::any();
        kani::assume(pos <= len);
        let prefix: u8 = kani::any();
        kani::assume((4..=7).contains(&prefix));
        let start = pos;
        let r = int(&buf[..len], &mut pos, prefix);
        assert!(start <= pos && pos <= len && pos - start <= 7);
        kani::cover!(r.is_ok() && pos - start == 6);
        kani::cover!(r.is_err() && pos - start == 7);
    }

    #[kani::proof]
    #[kani::unwind(9)]
    fn hpack_int_round_trip() {
        let v: usize = kani::any();
        kani::assume(v < 1 << 35);
        let prefix: u8 = kani::any();
        kani::assume((4..=7).contains(&prefix));
        let mut out = Vec::new();
        put_int(&mut out, 0, prefix, v);
        let mut pos = 0;
        assert!(matches!(int(&out, &mut pos, prefix), Ok(got) if got == v));
        assert_eq!(pos, out.len());
    }
}
