//! A hash for small integer keys.
//!
//! The JIT looks up the page of every block that the interpreter runs. With the hash of the
//! standard library (SipHash) those lookups took 16 % of an interpreted boot. This is the
//! multiplicative hash that rustc uses for its own tables: not safe against chosen keys, which
//! a guest's page numbers are not.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

pub type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<FastHasher>>;
pub type FastSet<K> = HashSet<K, BuildHasherDefault<FastHasher>>;

#[derive(Default)]
pub struct FastHasher(u64);

const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

impl FastHasher {
    #[inline]
    fn add(&mut self, word: u64) { self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(SEED); }
}

impl Hasher for FastHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.add(byte as u64);
        }
    }
    #[inline]
    fn write_u16(&mut self, value: u16) { self.add(value as u64); }
    #[inline]
    fn write_u32(&mut self, value: u32) { self.add(value as u64); }
    #[inline]
    fn write_u64(&mut self, value: u64) { self.add(value); }
    #[inline]
    fn write_usize(&mut self, value: usize) { self.add(value as u64); }
    // The table takes the top bits for its groups and the low ones for its buckets
    #[inline]
    fn finish(&self) -> u64 { self.0.rotate_left(26) }
}
