#[cfg(kani)]
mod proofs {
    use super::*;

    /// A varint is at most ten bytes, so eleven symbolic bytes cover every buffer.
    #[kani::proof]
    #[kani::unwind(12)]
    fn proto_read_varint_never_fails_a_check() {
        let buf: [u8; 11] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let mut pos: usize = kani::any();
        kani::assume(pos <= len);
        let start = pos;
        let r = read_varint(&buf[..len], &mut pos);
        assert!(start <= pos && pos <= len && pos - start <= 10);
        kani::cover!(r.is_ok() && pos - start == 10);
        kani::cover!(r.is_err());
    }

    #[kani::proof]
    #[kani::unwind(12)]
    fn proto_varint_round_trip() {
        let v: u64 = kani::any();
        let mut out = Vec::new();
        varint(&mut out, v);
        let mut pos = 0;
        assert!(matches!(read_varint(&out, &mut pos), Ok(got) if got == v));
        assert_eq!(pos, out.len());
        kani::cover!(out.len() == 10);
    }

    /// One field: a key and a length of at most ten bytes each, then a slice.
    #[kani::proof]
    #[kani::unwind(12)]
    fn proto_next_stays_inside_the_buffer() {
        let buf: [u8; 24] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let pos: usize = kani::any();
        kani::assume(pos <= len);
        let mut r = Reader { buf: &buf[..len], pos };
        let next = r.next();
        assert!(pos <= r.pos && r.pos <= len);
        assert!(!matches!(next, Ok(Some(_))) || r.pos > pos);
        kani::cover!(matches!(next, Ok(Some((_, Value::Bytes(_))))));
        kani::cover!(matches!(next, Ok(Some((_, Value::Fixed64(_))))));
        kani::cover!(next.is_err());
    }

    #[kani::proof]
    fn proto_take_any_length() {
        let buf: [u8; 4] = kani::any();
        let pos: usize = kani::any();
        kani::assume(pos <= 4);
        let n: usize = kani::any();
        let mut r = Reader { buf: &buf, pos };
        assert_eq!(r.take(n).is_ok(), n <= 4 - pos);
        kani::cover!(n == usize::MAX);
    }
}
