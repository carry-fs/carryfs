// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0

//! CRC32C for `ondisk::crc` with the SSE4.2 `crc32` instruction, which works
//! on general registers: no FPU state to save, so it is safe anywhere in the
//! kernel. NetBSD's kernel exports no CRC32C.

use core::arch::asm;
use core::arch::x86_64::__cpuid;

/// Whether the processor has the instruction: CPUID leaf 1, ECX bit 20.
pub(crate) fn available() -> bool {
    __cpuid(1).ecx & (1 << 20) != 0
}

/// The reflected CRC32C polynomial.
const POLY: u32 = 0x82F6_3B78;

/// Bytes in each of the three blocks a round checksums at once.
const BLOCK: usize = 4096;
/// Smaller 3-way stride so 4 KiB metadata pages also run 3-way parallel.
const SMALL: usize = 1024;

/// `a * b` modulo the polynomial, in the reflected representation, where
/// `1 << 31` is 1 (zlib's `multmodp`).
const fn multiply(a: u32, mut b: u32) -> u32 {
    let mut product = 0;
    let mut bit = 1 << 31;
    while bit != 0 {
        if a & bit != 0 {
            product ^= b;
        }
        bit >>= 1;
        b = if b & 1 != 0 { (b >> 1) ^ POLY } else { b >> 1 };
    }
    product
}

/// `x^(8 * bytes)` modulo the polynomial: the factor that runs a CRC
/// register over `bytes` zero bytes.
const fn zeros(bytes: usize) -> u32 {
    let (mut power, mut square, mut bits) = (1 << 31, 1 << 30, 8 * bytes);
    while bits != 0 {
        if bits & 1 != 0 {
            power = multiply(power, square);
        }
        square = multiply(square, square);
        bits >>= 1;
    }
    power
}

const ONE_BLOCK: u32 = zeros(BLOCK);
const TWO_BLOCK: u32 = zeros(2 * BLOCK);
const ONE_SMALL: u32 = zeros(SMALL);
const TWO_SMALL: u32 = zeros(2 * SMALL);

fn word(crc: u64, bytes: &[u8; 8]) -> u64 {
    let mut crc = crc;
    // SAFETY: `carryfs_rust_init` refuses processors without SSE4.2.
    unsafe {
        asm!("crc32 {crc}, {word}", crc = inout(reg) crc, word = in(reg) u64::from_le_bytes(*bytes),
            options(pure, nomem, nostack));
    }
    crc
}

/// The CRC register after `bytes`, one instruction after another.
fn serial(crc: u32, bytes: &[u8]) -> u32 {
    let (words, rest) = bytes.as_chunks::<8>();
    let mut wide = u64::from(crc);
    for chunk in words {
        wide = word(wide, chunk);
    }
    let mut crc = wide as u32;
    for &byte in rest {
        // SAFETY: As in `word`.
        unsafe {
            asm!("crc32 {crc:e}, {byte}", crc = inout(reg) crc, byte = in(reg_byte) byte,
                options(pure, nomem, nostack));
        }
    }
    crc
}

/// The reflected CRC32C register after `len` bytes at `data`, without pre-
/// or post-inversion: `ondisk::crc::extend` in a module build.
///
/// Each `crc32` waits three cycles for the one before it but the processor
/// starts one a cycle, so a round runs three blocks as independent chains,
/// then joins them: the register is linear, so running it over `a || b`
/// gives `run(a) * x^(8|b|) ^ run_from_zero(b)`. A 64 KiB data unit, which
/// a read verifies before the reader may see it, takes about a third of the
/// time it took serially.
#[no_mangle]
extern "C" fn carryfs_crc32c(crc: u32, data: *const u8, len: usize) -> u32 {
    // SAFETY: `ondisk::crc` passes a live slice's pointer and length.
    let bytes = unsafe { core::slice::from_raw_parts(data, len) };
    let (rounds, rest) = bytes.as_chunks::<{ 3 * BLOCK }>();
    let mut crc = crc;
    for round in rounds {
        let (a, b, c) = (&round[..BLOCK], &round[BLOCK..2 * BLOCK], &round[2 * BLOCK..]);
        let (mut x, mut y, mut z) = (u64::from(crc), 0, 0);
        let (a, b, c) = (a.as_chunks::<8>().0, b.as_chunks::<8>().0, c.as_chunks::<8>().0);
        for i in 0..BLOCK / 8 {
            x = word(x, &a[i]);
            y = word(y, &b[i]);
            z = word(z, &c[i]);
        }
        crc = multiply(x as u32, TWO_BLOCK) ^ multiply(y as u32, ONE_BLOCK) ^ z as u32;
    }
    let (small_rounds, tail) = rest.as_chunks::<{ 3 * SMALL }>();
    for round in small_rounds {
        let (a, b, c) = (
            &round[..SMALL],
            &round[SMALL..2 * SMALL],
            &round[2 * SMALL..],
        );
        let (mut x, mut y, mut z) = (u64::from(crc), 0, 0);
        let (a, b, c) = (
            a.as_chunks::<8>().0,
            b.as_chunks::<8>().0,
            c.as_chunks::<8>().0,
        );
        for i in 0..SMALL / 8 {
            x = word(x, &a[i]);
            y = word(y, &b[i]);
            z = word(z, &c[i]);
        }
        crc = multiply(x as u32, TWO_SMALL) ^ multiply(y as u32, ONE_SMALL) ^ z as u32;
    }
    serial(crc, tail)
}
