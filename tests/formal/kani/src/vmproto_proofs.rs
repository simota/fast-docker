use crate::vmproto::{read_frame, write_frame, Frame};

fn round_trip(frame: Frame) {
    let mut wire = Vec::new();
    assert!(write_frame(&mut wire, &frame).is_ok());
    let mut r = &wire[..];
    assert!(matches!(read_frame(&mut r), Ok(Some(got)) if got == frame));
    assert!(r.is_empty());
}

#[kani::proof]
#[kani::unwind(10)]
fn vmproto_resize_round_trip() {
    round_trip(Frame::Resize(kani::any(), kani::any()));
}

#[kani::proof]
#[kani::unwind(10)]
fn vmproto_signal_round_trip() {
    round_trip(Frame::Signal(kani::any()));
}

#[kani::proof]
#[kani::unwind(10)]
fn vmproto_exit_round_trip() {
    round_trip(Frame::Exit(kani::any()));
}

#[kani::proof]
#[kani::unwind(10)]
fn vmproto_stdin_eof_round_trip() {
    round_trip(Frame::StdinEof);
}

/// A frame of `SIZE - 5` body bytes, whole or one byte short, of every kind but Dial, whose
/// UTF-8 check is left to the standard library.
fn read_any_frame<const SIZE: usize>(cut: usize) {
    let mut wire: [u8; SIZE] = kani::any();
    wire[1..5].copy_from_slice(&((SIZE - 5) as u32).to_be_bytes());
    kani::assume(wire[0] != 7);
    let r = read_frame(&mut &wire[..cut]);
    let kind = wire[0];
    let whole = match kind {
        0..=3 => true,
        4..=6 => SIZE == 9,
        _ => false,
    };
    match &r {
        Ok(None) => assert!(cut < 5),
        Ok(Some(_)) => assert!(cut == SIZE && whole),
        Err(_) => assert!(cut >= 5 && (cut < SIZE || !whole)),
    }
    std::mem::forget(r);
}

#[kani::proof]
#[kani::unwind(12)]
fn vmproto_read_empty() {
    read_any_frame::<5>(5);
}

#[kani::proof]
#[kani::unwind(12)]
fn vmproto_read_head_cut() {
    read_any_frame::<5>(4);
}

#[kani::proof]
#[kani::unwind(12)]
fn vmproto_read_int() {
    read_any_frame::<9>(9);
}

#[kani::proof]
#[kani::unwind(12)]
fn vmproto_read_body_cut() {
    read_any_frame::<9>(8);
}

#[kani::proof]
#[kani::unwind(12)]
fn vmproto_read_short_int() {
    read_any_frame::<8>(8);
}

#[kani::proof]
#[kani::unwind(12)]
fn vmproto_read_long_int() {
    read_any_frame::<10>(10);
}
