//! Operating system randomness.

use crate::error::{ErrorKind, RusticError, RusticResult};

pub(crate) fn fill(bytes: &mut [u8]) -> RusticResult<()> {
    getrandom::fill(bytes).map_err(|err| {
        RusticError::with_source(
            ErrorKind::Cryptography,
            "Could not obtain operating system randomness.",
            err,
        )
    })
}

/// `SplitMix64` with a fixed byte order for reproducible chunk fixtures.
#[cfg(test)]
pub(crate) fn fill_seeded(mut state: u64, bytes: &mut [u8]) {
    for chunk in bytes.chunks_mut(8) {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = state;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^= value >> 31;
        chunk.copy_from_slice(&value.to_le_bytes()[..chunk.len()]);
    }
}

/// Exercises arbitrary byte vectors over the full 16-bit length range.
#[cfg(test)]
pub(crate) fn check_byte_cases(
    mut check: impl FnMut(&[u8]) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    use anyhow::Context;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let all_bytes: Vec<_> = (0..=u8::MAX).collect();
    for bytes in [
        b"".as_slice(),
        b"\0",
        b"\xff",
        b"\x7f\xc0\x80\xf4\x90\x80\x80\xe2\x82",
        "a/\u{00df}/\u{2764}/\u{1f4af}".as_bytes(),
        &all_bytes,
    ] {
        check(bytes).with_context(|| format!("edge case {bytes:?}"))?;
    }
    for (seed, len) in [
        (0, 1),
        (1, 63),
        (2, 64),
        (3, 65),
        (4, 4095),
        (5, 4096),
        (6, 4097),
        (7, 65535),
    ]
    .into_iter()
    .chain((8..520).map(|seed| {
        let mut len = [0; 2];
        fill_seeded(!seed, &mut len);
        (seed, usize::from(u16::from_le_bytes(len)))
    })) {
        let mut bytes = vec![0; len];
        fill_seeded(seed, &mut bytes);
        match catch_unwind(AssertUnwindSafe(|| check(&bytes))) {
            Ok(result) => result.with_context(|| format!("seed {seed}, length {len}"))?,
            Err(panic) => {
                let message = panic
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| panic.downcast_ref::<&'static str>().copied())
                    .unwrap_or("non-string panic payload");
                panic!("seed {seed}, length {len}: {message}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::check_byte_cases;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn check_byte_cases_reports_seed_when_check_panics() {
        let mut calls = 0;
        let panic = catch_unwind(AssertUnwindSafe(|| {
            let _ = check_byte_cases(|_| {
                calls += 1;
                assert!(calls != 7, "sentinel panic");
                Ok(())
            });
        }))
        .expect_err("the seeded case should panic");

        let message = panic
            .downcast_ref::<String>()
            .expect("the helper should add a string panic message");
        assert!(message.contains("seed 0, length 1"), "{message}");
        assert!(message.contains("sentinel panic"), "{message}");
    }
}
