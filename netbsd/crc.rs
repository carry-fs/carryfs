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

/// The reflected CRC32C register after `len` bytes at `data`, without pre-
/// or post-inversion: `ondisk::crc::extend` in a module build.
#[no_mangle]
extern "C" fn carryfs_crc32c(crc: u32, data: *const u8, len: usize) -> u32 {
    // SAFETY: `ondisk::crc` passes a live slice's pointer and length.
    let bytes = unsafe { core::slice::from_raw_parts(data, len) };
    let (words, rest) = bytes.as_chunks::<8>();
    let mut wide = u64::from(crc);
    for word in words {
        // SAFETY: `carryfs_rust_init` refuses processors without SSE4.2.
        unsafe {
            asm!("crc32 {crc}, {word}", crc = inout(reg) wide, word = in(reg) u64::from_le_bytes(*word),
                options(pure, nomem, nostack));
        }
    }
    let mut crc = wide as u32;
    for &byte in rest {
        // SAFETY: As above.
        unsafe {
            asm!("crc32 {crc:e}, {byte}", crc = inout(reg) crc, byte = in(reg_byte) byte,
                options(pure, nomem, nostack));
        }
    }
    crc
}
