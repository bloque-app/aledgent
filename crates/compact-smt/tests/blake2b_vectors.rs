// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! BLAKE2b-256 known answers for every hash the core's crates take (`compact-smt`, `ledger-kernel`,
//! `ledger-core`, `core-binding` all hash through `cipher_clerk::crypto::blake2b_256`).
//!
//! The digest must be the same bytes whichever backend computes it: the `blake2` crate (the
//! default, MIT OR Apache-2.0, what every build of the core crates in this workspace uses) and
//! VOS's BLAKE2b (`vos-blake2b`, a feature only `agents/core` and `agents/shard` turn on, in the
//! guest: the VOS-linked path stays in the distribution layer). `tests/vectors/blake2b256.txt` holds
//! answers made with Python's `hashlib`, independent of both; this file holds the default backend
//! and the `blake2` crate to them, and `agents/core-host/tests/blake2b_vectors.rs` holds VOS's to
//! the same file. A change of backend that alters one byte breaks the book's roots, and the
//! code-history gate with them.

use blake2::digest::consts::U32;
use blake2::{Blake2b, Digest};
use cipher_clerk::crypto::blake2b_256;

struct Vector {
    domain: Vec<u8>,
    parts: Vec<Vec<u8>>,
    digest: [u8; 32],
}

fn unhex(s: &str) -> Vec<u8> {
    assert!(s.len() % 2 == 0, "odd hex");
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).expect("hex"))
        .collect()
}

fn vectors() -> Vec<Vector> {
    let text = include_str!("vectors/blake2b256.txt");
    text.lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .map(|l| {
            let mut f = l.split('|');
            let domain = unhex(f.next().expect("domain"));
            let parts = f.next().expect("parts");
            let parts = if parts.is_empty() {
                Vec::new()
            } else {
                parts.split(',').map(unhex).collect()
            };
            let digest: [u8; 32] = unhex(f.next().expect("digest"))
                .try_into()
                .expect("32 bytes");
            Vector {
                domain,
                parts,
                digest,
            }
        })
        .collect()
}

#[test]
fn the_default_backend_gives_the_recorded_digests() {
    let all = vectors();
    assert!(all.len() > 50, "the vector file is read whole");
    for v in &all {
        let parts: Vec<&[u8]> = v.parts.iter().map(Vec::as_slice).collect();
        assert_eq!(
            blake2b_256(&v.domain, &parts),
            v.digest,
            "domain {} bytes, {} parts",
            v.domain.len(),
            v.parts.len()
        );
    }
}

#[test]
fn the_blake2_crate_gives_the_recorded_digests() {
    for v in &vectors() {
        let mut h = Blake2b::<U32>::new();
        h.update(&v.domain);
        for p in &v.parts {
            h.update(p);
        }
        assert_eq!(h.finalize().as_slice(), &v.digest[..]);
    }
}
