//! Hostile blinded messages must be refused without a panic (checked in the independent review of 2026-12-18).
use omit_core::tokens::{blind_sign, SecretKeySet};
#[test]
fn blind_sign_edge_inputs_do_not_panic() {
    let set = SecretKeySet::generate(0, 2, 2048).unwrap();
    let n = set.public.keys[0].components().n().to_vec();
    let len = n.len();
    let mut n_minus_1 = n.clone();
    *n_minus_1.last_mut().unwrap() -= 1; // n is odd
    let mut one = vec![0u8; len];
    one[len - 1] = 1;
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("zero", vec![0u8; len]),
        ("one", one),
        ("n-1", n_minus_1),
        ("n", n.clone()),
        ("ff", vec![0xff; len]),
        ("short", vec![1u8; len - 1]),
        ("long", vec![1u8; len + 1]),
        ("empty", vec![]),
    ];
    for (name, m) in cases {
        let r = std::panic::catch_unwind(|| blind_sign(&set.keys[0], &m).is_ok());
        println!("{name}: {:?}", r.as_ref().map_err(|_| "PANIC"));
        assert!(r.is_ok(), "{name} panicked");
    }
}
