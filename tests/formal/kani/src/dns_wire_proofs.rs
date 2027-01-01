#[cfg(kani)]
mod proofs {
    use super::*;

    const LONGEST: usize = HEADER + MAX_NAME + 4;

    #[kani::proof]
    #[kani::unwind(130)]
    fn dns_question_is_inside_the_message() {
        let msg: [u8; LONGEST + 1] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= msg.len());
        if let Some(end) = name_end(&msg[..len]) {
            assert!(end > HEADER && end - HEADER <= MAX_NAME && end + 4 <= len);
            assert_eq!(msg[end - 1], 0);
            kani::cover!(end - HEADER == MAX_NAME);
            kani::cover!(end == HEADER + 1);
        }
    }
}
