//! scrypt (RFC 7914), the key derivation of restic key files.
//!
//! In-tree so that what is derived from the password is wiped and the memory is bounded. The
//! `scrypt` crate frees its work memory as it is (128 MiB for a key hodd writes) and aborts
//! the process if it cannot reserve it, and the `hmac` crate leaves the padded password on the
//! stack. SHA-256 stays with the `sha2` crate.
//!
//! Every heap buffer, the HMAC pad, the digests and the hash states are wiped where they are
//! dropped. The compiler's own copies of them, in registers and on the stack, are beyond safe
//! code. [`derive`] overwrites the stack below it when it returns, which is a best effort. An
//! aborted or killed process wipes nothing.
//!
//! It is a package of its own, not a module of `hodd-repo`, so that the dev profile can
//! optimise it alone. Unoptimised, one derivation takes seconds.
#![forbid(unsafe_code)]

use std::{
    collections::TryReserveError,
    sync::{Mutex, PoisonError},
};

use sha2::{Digest, Sha256};
use zeroize::{DefaultIsZeroes, Zeroizing};

/// How much stack [`derive`] overwrites. Generous for optimised code, not a measured bound.
const STACK_WIPE: usize = 16 * 1024;

/// Held by a derivation as long as it has its work memory, so that a process never holds more
/// than one derivation's, however many repositories it opens at once.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// An scrypt cost: valid for scrypt, and within hodd's limits.
///
/// Key files are read before the password is checked, so the cost they name cannot be
/// trusted. The only way to a derivation is through this type, which bounds it: at most
/// [`Params::MAX_MEMORY`] bytes and [`Params::MAX_WORK`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Params {
    n: u32,
    r: u32,
    p: u32,
}

/// Why a cost was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamsError {
    /// scrypt is not defined for it: `N` must be a power of two above 1, `r` and `p` above 0.
    Invalid,
    /// It needs more memory or work than hodd allows.
    TooCostly,
}

impl Params {
    /// Most memory a cost may need, as `128 * r * (N + p)` bytes: 1 GiB. The derivation needs
    /// another `128 * r` bytes of scratch. That is 1 KiB at the usual `r` of 8, and with the
    /// smallest `N` and `p` it brings the most a derivation can take to 4/3 GiB. The limit
    /// leaves it out because counting it would refuse key files that hodd has opened.
    pub const MAX_MEMORY: u128 = 1 << 30;

    /// Most work a cost may need, as `128 * r * N * p`. The runtime grows linearly with it.
    pub const MAX_WORK: u128 = 1 << 32;

    /// Checks a cost.
    ///
    /// # Errors
    ///
    /// Says whether the cost is invalid or over the limits.
    pub const fn new(n: u32, r: u32, p: u32) -> Result<Self, ParamsError> {
        if n < 2 || !n.is_power_of_two() || r == 0 || p == 0 {
            return Err(ParamsError::Invalid);
        }
        let (wide_n, wide_r, wide_p) = (n as u128, r as u128, p as u128);
        if 128 * wide_r * (wide_n + wide_p) > Self::MAX_MEMORY
            || 128 * wide_r * wide_n * wide_p > Self::MAX_WORK
        {
            return Err(ParamsError::TooCostly);
        }
        Ok(Self { n, r, p })
    }

    /// The number of steps through the work memory.
    #[must_use]
    pub const fn n(self) -> u32 {
        self.n
    }

    /// The block size, in units of 128 bytes.
    #[must_use]
    pub const fn r(self) -> u32 {
        self.r
    }

    /// The number of lanes, which run one after another in the same work memory.
    #[must_use]
    pub const fn p(self) -> u32 {
        self.p
    }
}

/// Derives a 64-byte key into `out`, after any other derivation of this process is done.
///
/// # Errors
///
/// If the work memory cannot be reserved. `out` is then unchanged.
pub fn derive(
    password: &[u8],
    salt: &[u8],
    params: Params,
    out: &mut [u8; 64],
) -> Result<(), TryReserveError> {
    // The lock guards no data, so a panic under it leaves nothing broken.
    let _permit = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let result = derive_leaving_stack(password, salt, params, out);
    zeroize::zeroize_stack::<STACK_WIPE>();
    result
}

// Not inlined, so that its frame lies in what the caller overwrites.
#[inline(never)]
fn derive_leaving_stack(
    password: &[u8],
    salt: &[u8],
    params: Params,
    out: &mut [u8; 64],
) -> Result<(), TryReserveError> {
    // `Params` bounds the sizes in bytes to less than 2^31.
    let (n, r, p) = (params.n as usize, params.r as usize, params.p as usize);
    let lane = 2 * r;

    // Nothing here grows later, which would leave a copy behind unwiped. All three are
    // reserved before any is wrapped: wiping one touches its whole capacity, which a failure
    // for lack of memory must not do.
    let (mut lanes, mut scratch, mut memory) = (Vec::new(), Vec::new(), Vec::new());
    lanes.try_reserve_exact(lane * p)?;
    scratch.try_reserve_exact(lane)?;
    memory.try_reserve_exact(lane * n)?;
    let mut lanes: Zeroizing<Vec<Block>> = Zeroizing::new(lanes);
    let mut scratch: Zeroizing<Vec<Block>> = Zeroizing::new(scratch);
    let mut memory: Zeroizing<Vec<Block>> = Zeroizing::new(memory);
    scratch.resize(lane, Block::default());

    let mut bytes = Zeroizing::new([0; 64]);
    let mut expand = Pbkdf2::new(password);
    expand.salt(salt);
    for first in (1_u32..).step_by(2).take(lane * p) {
        expand.output(first, &mut bytes);
        lanes.push(Block::from_bytes(&bytes));
    }
    for x in lanes.chunks_exact_mut(lane) {
        ro_mix(x, &mut scratch, &mut memory, n);
    }
    let mut extract = Pbkdf2::new(password);
    for block in lanes.iter() {
        block.write_bytes(&mut bytes);
        extract.salt(&*bytes);
    }
    extract.output(1, out);
    Ok(())
}

/// PBKDF2-HMAC-SHA-256 with one iteration, the only count scrypt uses. `sha2` wipes a hash
/// state when it is dropped.
struct Pbkdf2 {
    /// The inner hash of HMAC, keyed and fed the salt so far.
    inner: Sha256,
    /// The outer hash of HMAC, keyed.
    outer: Sha256,
}

impl Pbkdf2 {
    fn new(password: &[u8]) -> Self {
        let mut pad = Zeroizing::new([0; 64]);
        if let Some(start) = pad.get_mut(..password.len()) {
            start.copy_from_slice(password);
        } else {
            let mut digest = Zeroizing::new([0; 32]);
            Sha256::new_with_prefix(password).finalize_into((&mut *digest).into());
            pad[..32].copy_from_slice(&*digest);
        }
        let mut keyed = Self {
            inner: Sha256::new(),
            outer: Sha256::new(),
        };
        pad.iter_mut().for_each(|byte| *byte ^= 0x36);
        keyed.inner.update(pad.as_slice());
        pad.iter_mut().for_each(|byte| *byte ^= 0x36 ^ 0x5c);
        keyed.outer.update(pad.as_slice());
        keyed
    }

    fn salt(&mut self, part: &[u8]) {
        self.inner.update(part);
    }

    /// Output blocks `first` and `first + 1`, counted from 1.
    fn output(&self, first: u32, out: &mut [u8; 64]) {
        let mut digest = Zeroizing::new([0; 32]);
        for (index, half) in (first..).zip(out.as_chunks_mut::<32>().0) {
            let mut inner = self.inner.clone();
            inner.update(index.to_be_bytes());
            inner.finalize_into((&mut *digest).into());
            let mut outer = self.outer.clone();
            outer.update(digest.as_slice());
            outer.finalize_into(half.into());
        }
    }
}

/// A Salsa20 state as its four diagonals, so that each quarter-round works on whole rows.
#[derive(Clone, Copy, Default)]
#[repr(align(64))]
struct Block([[u32; 4]; 4]);

impl DefaultIsZeroes for Block {}

/// Where word `i` of the rows of a [`Block`] sits in the bytes.
const DIAGONALS: [usize; 16] = [0, 5, 10, 15, 4, 9, 14, 3, 8, 13, 2, 7, 12, 1, 6, 11];

impl Block {
    fn from_bytes(bytes: &[u8; 64]) -> Self {
        let words = bytes.as_chunks::<4>().0;
        let mut block = Self::default();
        for (word, from) in block.0.as_flattened_mut().iter_mut().zip(DIAGONALS) {
            *word = u32::from_le_bytes(words[from]);
        }
        block
    }

    fn write_bytes(&self, bytes: &mut [u8; 64]) {
        let words = bytes.as_chunks_mut::<4>().0;
        for (word, to) in self.0.as_flattened().iter().zip(DIAGONALS) {
            words[to] = word.to_le_bytes();
        }
    }

    #[inline(always)]
    fn xor(self, other: &Self) -> Self {
        let mut block = self;
        for (row, other) in block.0.iter_mut().zip(&other.0) {
            *row = xor(*row, *other);
        }
        block
    }

    /// The Salsa20/8 core.
    #[inline(always)]
    fn salsa20_8(self) -> Self {
        let [mut a, mut b, mut c, mut d] = self.0;
        // Every other round works on the rows of the state instead of its columns. Rotating
        // the diagonals and swapping two of them turns one into the other.
        for _ in 0..8 {
            b = xor(b, rotl::<7>(add(a, d)));
            c = xor(c, rotl::<9>(add(b, a)));
            d = xor(d, rotl::<13>(add(c, b)));
            a = xor(a, rotl::<18>(add(d, c)));
            let [b0, b1, b2, b3] = b;
            let [c0, c1, c2, c3] = c;
            let [d0, d1, d2, d3] = d;
            b = [d1, d2, d3, d0];
            c = [c2, c3, c0, c1];
            d = [b3, b0, b1, b2];
        }
        let [a0, b0, c0, d0] = self.0;
        Self([add(a, a0), add(b, b0), add(c, c0), add(d, d0)])
    }
}

#[inline(always)]
fn add(x: [u32; 4], y: [u32; 4]) -> [u32; 4] {
    std::array::from_fn(|i| x[i].wrapping_add(y[i]))
}

#[inline(always)]
fn xor(x: [u32; 4], y: [u32; 4]) -> [u32; 4] {
    std::array::from_fn(|i| x[i] ^ y[i])
}

#[inline(always)]
fn rotl<const BITS: u32>(x: [u32; 4]) -> [u32; 4] {
    x.map(|word| word.rotate_left(BITS))
}

/// scryptBlockMix: `out` from the blocks that `input` returns by index.
#[inline(always)]
fn block_mix(input: impl Fn(usize) -> Block, out: &mut [Block]) {
    let mut state = input(out.len() - 1);
    let (even, odd) = out.split_at_mut(out.len() / 2);
    for (i, (even, odd)) in even.iter_mut().zip(odd).enumerate() {
        state = state.xor(&input(2 * i)).salsa20_8();
        *even = state;
        state = state.xor(&input(2 * i + 1)).salsa20_8();
        *odd = state;
    }
}

/// scryptROMix of `x` in place. `scratch` is as long as `x`, and `memory` has room for `n`
/// times that.
fn ro_mix(x: &mut [Block], scratch: &mut [Block], memory: &mut Vec<Block>, n: usize) {
    memory.clear();
    for _ in 0..n {
        let from = memory.len();
        memory.extend_from_slice(x);
        let last = &memory[from..];
        block_mix(|i| last[i], x);
    }
    // `n` is even.
    for _ in 0..n / 2 {
        mix_with_memory(x, scratch, memory, n);
        mix_with_memory(scratch, x, memory, n);
    }
}

#[inline(always)]
fn mix_with_memory(x: &[Block], out: &mut [Block], memory: &[Block], n: usize) {
    let lane = x.len();
    // The first word is the same in both layouts, and `n` is a power of two.
    let step = x[lane - 1].0[0][0] as usize & (n - 1);
    let from = &memory[step * lane..][..lane];
    block_mix(|i| x[i].xor(&from[i]), out);
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, thread, time::Duration};

    use super::*;

    type Case<'a> = (&'a [u8], &'a [u8], (u32, u32, u32), &'a str);

    fn check(cases: &[Case<'_>]) {
        for (password, salt, (n, r, p), expected) in cases {
            let mut key = [0; 64];
            derive(
                password,
                salt,
                Params::new(*n, *r, *p).expect("a valid cost"),
                &mut key,
            )
            .expect("enough memory");
            let key: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
            assert_eq!(key, *expected, "N = {n}, r = {r}, p = {p}");
        }
    }

    /// RFC 7914, section 12. Its fourth vector needs more memory than hodd allows.
    #[test]
    fn rfc_7914_vectors() {
        check(&[
            (
                b"",
                b"",
                (16, 1, 1),
                "77d6576238657b203b19ca42c18a0497f16b4844e3074ae8dfdffa3fede21442\
             fcd0069ded0948f8326a753a0fc81f17e8d3e0fb2e0d3628cf35e20c38d18906",
            ),
            (
                b"password",
                b"NaCl",
                (1024, 8, 16),
                "fdbabe1c9d3472007856e7190d01e9fe7c6ad7cbc8237830e77376634b373162\
             2eaf30d92e22a3886ff109279d9830dac727afb94a83ee6d8360cbdfa2cc0640",
            ),
            (
                b"pleaseletmein",
                b"SodiumChloride",
                (16_384, 8, 1),
                "7023bdcb3afd7348461c06cd81fd38ebfda8fbba904f8e3ea9b543f6545da1f2\
             d5432955613f0fcf62d49705242a9af9e61e85dc0d651e40dfcf017b45575887",
            ),
        ]);
        assert_eq!(Params::new(1 << 20, 8, 1), Err(ParamsError::TooCostly));
    }

    /// Passwords around the HMAC block size, odd block sizes and several lanes. The answers
    /// are from OpenSSL, except where noted.
    #[test]
    fn answers_of_other_implementations() {
        let salt: [u8; 64] = std::array::from_fn(|i| u8::try_from(i).expect("below 64"));
        check(&[
            (
                &[b'p'; 63],
                &salt,
                (2, 1, 1),
                "067c5418e1a1a7b4f10cacf73684e572593fe89455c72bc26508de9e639d9afd\
             a47aacc4ea4fcab05e36338596fc3b2758221dc08b4dcda93fa890c855451aca",
            ),
            (
                &[b'p'; 64],
                &salt,
                (2, 1, 2),
                "a51a5f5e51024310159f18413c31c0caae8443f9a20525085cb4dd2e1a3bda45\
             4445a0178d593f729315dec9174339f4fdd301a283b79dab43e83c102b078cfc",
            ),
            (
                &[b'p'; 65],
                &salt,
                (4, 2, 3),
                "8a9b8015d2d46536667fbc15549f0a9f428962bc6eacc5a93fbc25192bf0420d\
             a558eb2fc2b884801b2db105c3a969fad8cb6547b894280a6f7373848742a02f",
            ),
            (
                &[b'p'; 100],
                &salt,
                (8, 3, 5),
                "c168397a230eb1d76891e928970b9ed10bd5b0b452fcdafffc3826d9b4539e09\
             fdccd760f05b171acdc79e1639be5a8f3a075f3bee5807fa540086a6194c7c04",
            ),
            (
                &[b'p'; 300],
                &salt,
                (128, 9, 2),
                "efd999dde9dab38f200ea2b1d69ae4cc5253a7aadd5529674bdb19b815386e1a\
             8c679be476f11ed533b15bf1581573f1a9e8137813b90ab873925d27afa9bdc3",
            ),
            // N = 2^(16 r) and up, which RFC 7914 excludes by mistake. OpenSSL refuses it, Go
            // (so restic) does not. The answer is from the `scrypt` crate.
            (
                b"pw",
                &[7; 64],
                (65_536, 1, 1),
                "65810be231ab4009e4f6fd28328e2f089735f2ba2357a47e59031564387405d4\
             06bcb6a51025c42a31c6cb88cf2142ef2ddb586aff713cc055a5912695513616",
            ),
        ]);
    }

    #[test]
    fn costs_are_checked() {
        for (n, r, p) in [(0, 8, 1), (1, 8, 1), (17, 8, 1), (16, 0, 1), (16, 8, 0)] {
            assert_eq!(Params::new(n, r, p), Err(ParamsError::Invalid));
        }
        // At the memory limit, over it, at the work limit, over it, and as wide as it gets.
        assert!(Params::new(2, 1 << 21, 2).is_ok());
        assert!(Params::new(2, (1 << 21) + 1, 2).is_err());
        assert!(Params::new(1 << 15, 8, 128).is_ok());
        assert!(Params::new(1 << 15, 8, 129).is_err());
        let widest = Params::new(1 << 31, u32::MAX, u32::MAX);
        assert_eq!(widest, Err(ParamsError::TooCostly));
    }

    #[test]
    fn a_derivation_waits_for_the_one_before_it() {
        let permit = ONE_AT_A_TIME.lock().expect("no panic under it");
        let (done, wait) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(move || {
                let params = Params::new(2, 1, 1).expect("a valid cost");
                done.send(Ok(())).expect("the receiver outlives the thread");
                done.send(derive(b"", b"", params, &mut [0; 64]))
                    .expect("the receiver outlives the thread");
            });
            wait.recv().expect("the thread starts").expect("no error");
            assert!(wait.recv_timeout(Duration::from_millis(50)).is_err());
            drop(permit);
            wait.recv()
                .expect("the thread answers")
                .expect("enough memory");
        });
    }
}
