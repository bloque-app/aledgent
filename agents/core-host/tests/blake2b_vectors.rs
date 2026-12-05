// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: AGPL-3.0-or-later
//! VOS's BLAKE2b (`vos_protocol::blake2b::digest`, what the guests hash with under CipherClerk's
//! `vos-blake2b` feature) gives the same digests as the default backend of the core's crates.
//!
//! The known answers are the core's own (`crates/compact-smt/tests/vectors/blake2b256.txt`, made
//! with Python's `hashlib`); `crates/compact-smt/tests/blake2b_vectors.rs` holds the default
//! backend and the `blake2` crate to them. VOS is AGPL, so this check lives here, in the
//! distribution layer, and the MIT core never names it. On a host `digest` is `blake2b_simd`; the
//! guest's own compression (riscv64) is exercised by the code-history gate and `check-upgrade`,
//! which replay the recorded book through the real packages.

use vos::protocol::blake2b::digest;

fn unhex(s: &str) -> Vec<u8> {
    assert!(s.len() % 2 == 0, "odd hex");
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).expect("hex"))
        .collect()
}

#[test]
fn vos_blake2b_gives_the_cores_recorded_digests() {
    let text = include_str!("../../../crates/compact-smt/tests/vectors/blake2b256.txt");
    let mut n = 0;
    for l in text
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
    {
        let mut f = l.split('|');
        let domain = unhex(f.next().unwrap());
        let parts = f.next().unwrap();
        let parts: Vec<Vec<u8>> = if parts.is_empty() {
            Vec::new()
        } else {
            parts.split(',').map(unhex).collect()
        };
        let want = unhex(f.next().unwrap());
        let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
        assert_eq!(digest::<32>(&domain, &refs).as_slice(), &want[..]);
        n += 1;
    }
    assert!(n > 50, "the vector file is read whole");
}
