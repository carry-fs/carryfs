//! CRC32C with the parameters of FORMAT.md section 2.
//!
//! `extend` is the raw reflected register update; callers apply the initial
//! and final inversion. The std build uses SSE4.2 or ARMv8 CRC instructions
//! when the processor has them, the Linux kernel module calls the kernel's
//! `crc32c`, and other no_std builds use the table below.

use super::error::{Error, Result};

/// Bytes in one logical data checksum unit.
pub const UNIT_BYTES: usize = 65_536;

// Slicing-by-8: CRC_TABLES[k][b] is the CRC of byte `b` followed by `k` zero bytes.
const CRC_TABLES: [[u32; 256]; 8] = {
    let mut tables = [[0u32; 256]; 8];
    let mut byte = 0;
    while byte < 256 {
        let mut crc = byte as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc >> 1) ^ if crc & 1 != 0 { 0x82F6_3B78 } else { 0 };
            bit += 1;
        }
        tables[0][byte] = crc;
        byte += 1;
    }
    let mut table = 1;
    while table < 8 {
        let mut byte = 0;
        while byte < 256 {
            let previous = tables[table - 1][byte];
            tables[table][byte] = (previous >> 8) ^ tables[0][(previous & 0xFF) as usize];
            byte += 1;
        }
        table += 1;
    }
    tables
};

/// CRC32C through the ARMv8 CRC instructions when this processor has them. The
/// result matches `software_extend`, which every other target uses.
#[cfg(all(feature = "std", target_arch = "aarch64"))]
mod hardware {
    use std::sync::atomic::{AtomicU8, Ordering};

    const UNKNOWN: u8 = 2;
    static SUPPORTED: AtomicU8 = AtomicU8::new(UNKNOWN);

    pub(super) fn available() -> bool {
        match SUPPORTED.load(Ordering::Relaxed) {
            0 => false,
            1 => true,
            _ => {
                // Miri does not run the intrinsics, so it takes the software path.
                let detected = !cfg!(miri) && std::arch::is_aarch64_feature_detected!("crc");
                SUPPORTED.store(u8::from(detected), Ordering::Relaxed);
                detected
            }
        }
    }

    /// # Safety
    ///
    /// The processor must support the CRC extension, which `available` reports.
    #[target_feature(enable = "crc")]
    pub(super) unsafe fn extend(crc: u32, bytes: &[u8]) -> u32 {
        use std::arch::aarch64::{__crc32cb, __crc32cd};

        /// Bytes per stream, 2^8, so `zero_shifts` levels 8 and 9 shift past
        /// one and two lanes.
        const LANE: usize = 256;
        const STRIDE: usize = 3 * LANE;

        let mut crc = crc;
        // Three independent streams hide `crc32cx` latency, as on x86-64:
        // continuing A, B, C from `s` equals
        // shift(A from s, 2 lanes) ^ shift(B from 0, 1 lane) ^ (C from 0).
        let (strides, tail) = bytes.as_chunks::<STRIDE>();
        if !strides.is_empty() {
            let shifts = super::zero_shifts();
            for stride in strides {
                let (lanes, _) = stride.as_chunks::<LANE>();
                let (a, _) = lanes[0].as_chunks::<8>();
                let (b, _) = lanes[1].as_chunks::<8>();
                let (c, _) = lanes[2].as_chunks::<8>();
                let (mut x, mut y, mut z) = (crc, 0, 0);
                // The intrinsics are safe to call where the target feature is enabled.
                for index in 0..LANE / 8 {
                    x = __crc32cd(x, u64::from_le_bytes(a[index]));
                    y = __crc32cd(y, u64::from_le_bytes(b[index]));
                    z = __crc32cd(z, u64::from_le_bytes(c[index]));
                }
                crc = super::apply_shift(&shifts[9], x) ^ super::apply_shift(&shifts[8], y) ^ z;
            }
        }
        let (chunks, rest) = tail.as_chunks::<8>();
        for chunk in chunks {
            crc = __crc32cd(crc, u64::from_le_bytes(*chunk));
        }
        for &byte in rest {
            crc = __crc32cb(crc, byte);
        }
        crc
    }
}

/// CRC32C through x86-64 SSE4.2, PCLMULQDQ, and AVX2+VPCLMULQDQ instructions
/// when this processor has them. The result matches `software_extend`, which
/// every other target uses.
#[cfg(all(feature = "std", target_arch = "x86_64"))]
mod hardware {
    use std::sync::atomic::{AtomicU8, Ordering};

    const SOFTWARE: u8 = 0;
    const SSE42: u8 = 1;
    const PCLMUL: u8 = 2;
    const VPCLMUL: u8 = 3;
    const UNKNOWN: u8 = 4;
    static SUPPORTED: AtomicU8 = AtomicU8::new(UNKNOWN);

    pub(super) fn level() -> u8 {
        match SUPPORTED.load(Ordering::Relaxed) {
            UNKNOWN => {
                // Miri cannot query the processor, but runs SSE4.2 and PCLMUL
                // intrinsics when enabled at compile time.
                let detected = if cfg!(miri) {
                    if cfg!(all(
                        target_feature = "sse4.2",
                        target_feature = "pclmulqdq",
                        target_feature = "avx2",
                        target_feature = "vpclmulqdq"
                    )) {
                        VPCLMUL
                    } else if cfg!(all(target_feature = "sse4.2", target_feature = "pclmulqdq")) {
                        PCLMUL
                    } else if cfg!(target_feature = "sse4.2") {
                        SSE42
                    } else {
                        SOFTWARE
                    }
                } else if is_x86_feature_detected!("sse4.2") {
                    if is_x86_feature_detected!("pclmulqdq") {
                        if is_x86_feature_detected!("avx2")
                            && is_x86_feature_detected!("vpclmulqdq")
                        {
                            VPCLMUL
                        } else {
                            PCLMUL
                        }
                    } else {
                        SSE42
                    }
                } else {
                    SOFTWARE
                };
                SUPPORTED.store(detected, Ordering::Relaxed);
                detected
            }
            cached => cached,
        }
    }

    pub(super) fn available() -> bool {
        level() != SOFTWARE
    }

    /// Reflected CRC32C folding constants (bitrev32(x^(8*S + 31) mod P),
    /// bitrev32(x^(8*S - 33) mod P)) for advancing a 128-bit lane by S bytes.
    const K16_LO: i64 = 0xf20c_0dfe;
    const K16_HI: i64 = 0x493c_7d27;
    const K32_LO: i64 = 0x3da6_d0cb;
    const K32_HI: i64 = 0xba4f_c28e;
    const K64_LO: i64 = 0x740e_ef02;
    const K64_HI: i64 = 0x9e4a_ddf8;
    const K128_LO: i64 = 0x6992_cea2;
    const K128_HI: i64 = 0x0d3b_6092;
    const K256_LO: i64 = 0xdcb1_7aa4;
    const K256_HI: i64 = 0xb9e0_2b86;

    /// Reflected CRC32C shift constants (bitrev32(x^(8*(D - 8) + 31) mod P))
    /// such that `_mm_crc32_u64(0, clmul(crc, K_SHIFT_D)) == extend(crc, &[0; D])`.
    const K_SHIFT_256: i64 = 0xb9e0_2b86;
    const K_SHIFT_512: i64 = 0xdd7e_3b0c;
    const K_SHIFT_768: i64 = 0xd7a4_825c;
    const K_SHIFT_1024: i64 = 0x1700_76fa;
    const K_SHIFT_1536: i64 = 0x9ef6_8d35;
    const K_SHIFT_2048: i64 = 0xa51b_6135;

    /// Bytes per stream of the three-way SSE4.2 fallback below.
    const LANE: usize = 256;
    const STRIDE: usize = 3 * LANE;

    /// The CRC register after `bytes` zero bytes, as a linear map of the
    /// register before them: one table per register byte.
    struct Shift([[u32; 256]; 4]);

    impl Shift {
        fn new(bytes: usize) -> Self {
            let zeros = &super::ZEROS[..bytes];
            let basis: Vec<u32> = (0..32)
                .map(|bit| super::software_extend(1 << bit, zeros))
                .collect();
            let mut tables = [[0u32; 256]; 4];
            for (index, table) in tables.iter_mut().enumerate() {
                for (value, entry) in table.iter_mut().enumerate() {
                    *entry = (0..8)
                        .filter(|bit| value >> bit & 1 == 1)
                        .fold(0, |acc, bit| acc ^ basis[index * 8 + bit]);
                }
            }
            Self(tables)
        }

        fn apply(&self, crc: u32) -> u32 {
            let [a, b, c, d] = crc.to_le_bytes();
            self.0[0][usize::from(a)]
                ^ self.0[1][usize::from(b)]
                ^ self.0[2][usize::from(c)]
                ^ self.0[3][usize::from(d)]
        }
    }

    /// Shifts past one and two lanes.
    fn shifts() -> &'static (Shift, Shift) {
        static SHIFTS: std::sync::OnceLock<(Shift, Shift)> = std::sync::OnceLock::new();
        SHIFTS.get_or_init(|| (Shift::new(LANE), Shift::new(2 * LANE)))
    }

    /// Finish a short slice with SSE4.2 `crc32` instructions.
    ///
    /// # Safety
    ///
    /// The processor must support SSE4.2.
    #[inline]
    #[target_feature(enable = "sse4.2")]
    unsafe fn extend_short(crc: u32, bytes: &[u8]) -> u32 {
        use std::arch::x86_64::{_mm_crc32_u8, _mm_crc32_u32, _mm_crc32_u64};

        let mut wide = u64::from(crc);
        let (chunks, rest) = bytes.as_chunks::<8>();
        for chunk in chunks {
            wide = _mm_crc32_u64(wide, u64::from_le_bytes(*chunk));
        }
        let mut crc = wide as u32;
        let (words, tail) = rest.as_chunks::<4>();
        for word in words {
            crc = _mm_crc32_u32(crc, u32::from_le_bytes(*word));
        }
        for &byte in tail {
            crc = _mm_crc32_u8(crc, byte);
        }
        crc
    }

    /// Carryless product of a 32-bit CRC register and a 32-bit shift constant.
    ///
    /// # Safety
    ///
    /// The processor must support PCLMULQDQ.
    #[inline]
    #[target_feature(enable = "pclmulqdq")]
    unsafe fn clmul_u32(crc: u32, k: i64) -> u64 {
        use std::arch::x86_64::{_mm_clmulepi64_si128, _mm_cvtsi64_si128, _mm_cvtsi128_si64};
        let prod =
            _mm_clmulepi64_si128::<0x00>(_mm_cvtsi64_si128(crc as i64), _mm_cvtsi64_si128(k));
        _mm_cvtsi128_si64(prod) as u64
    }

    /// Fold one 128-bit lane forward into `next` using `k = (k_lo, k_hi)`.
    ///
    /// # Safety
    ///
    /// The processor must support PCLMULQDQ.
    #[inline]
    #[target_feature(enable = "pclmulqdq")]
    unsafe fn fold128(
        x: std::arch::x86_64::__m128i,
        next: std::arch::x86_64::__m128i,
        k: std::arch::x86_64::__m128i,
    ) -> std::arch::x86_64::__m128i {
        use std::arch::x86_64::{_mm_clmulepi64_si128, _mm_xor_si128};
        let lo = _mm_clmulepi64_si128::<0x00>(x, k);
        let hi = _mm_clmulepi64_si128::<0x11>(x, k);
        _mm_xor_si128(_mm_xor_si128(next, lo), hi)
    }

    /// Fold one 256-bit vector (two 128-bit lanes) forward into `next`.
    ///
    /// # Safety
    ///
    /// The processor must support AVX2 and VPCLMULQDQ.
    #[inline]
    #[target_feature(enable = "avx2,vpclmulqdq")]
    unsafe fn fold256(
        x: std::arch::x86_64::__m256i,
        next: std::arch::x86_64::__m256i,
        k: std::arch::x86_64::__m256i,
    ) -> std::arch::x86_64::__m256i {
        use std::arch::x86_64::{_mm256_clmulepi64_epi128, _mm256_xor_si256};
        let lo = _mm256_clmulepi64_epi128::<0x00>(x, k);
        let hi = _mm256_clmulepi64_epi128::<0x11>(x, k);
        _mm256_xor_si256(_mm256_xor_si256(next, lo), hi)
    }

    /// Reduce a single 128-bit folded state to a 32-bit reflected CRC32C.
    ///
    /// # Safety
    ///
    /// The processor must support SSE4.2.
    #[inline]
    #[target_feature(enable = "sse4.2")]
    unsafe fn reduce128(v: std::arch::x86_64::__m128i) -> u32 {
        use std::arch::x86_64::{_mm_crc32_u64, _mm_cvtsi128_si64, _mm_extract_epi64};
        let lo = _mm_cvtsi128_si64(v) as u64;
        let hi = _mm_extract_epi64::<1>(v) as u64;
        let c = _mm_crc32_u64(0, lo);
        _mm_crc32_u64(c, hi) as u32
    }

    /// Process a 4096-byte block by running four integer `crc32q` streams on
    /// the first half (0..2048) concurrently with four AVX2+VPCLMULQDQ streams
    /// on the second half (2048..4096), saturating both integer and vector
    /// execution pipes in parallel.
    ///
    /// # Safety
    ///
    /// The processor must support SSE4.2, PCLMULQDQ, AVX2, and VPCLMULQDQ.
    #[inline]
    #[target_feature(enable = "sse4.2,pclmulqdq,avx2,vpclmulqdq")]
    unsafe fn extend_4096_hybrid_vpclmul(crc: u32, block: &[u8; 4096]) -> u32 {
        use std::arch::x86_64::{
            __m256i, _mm_crc32_u64, _mm_set_epi64x, _mm256_castsi256_si128,
            _mm256_extracti128_si256, _mm256_loadu_si256, _mm256_set_epi64x,
        };

        let (a0, _) = block[0..512].as_chunks::<8>();
        let (a1, _) = block[512..1024].as_chunks::<8>();
        let (a2, _) = block[1024..1536].as_chunks::<8>();
        let (a3, _) = block[1536..2048].as_chunks::<8>();
        let b_ptr = block[2048..4096].as_ptr().cast::<__m256i>();

        let (mut s0, mut s1, mut s2, mut s3) = (u64::from(crc), 0u64, 0u64, 0u64);
        // SAFETY: `b_ptr` points to 2048 bytes (64 `__m256i` vectors).
        let (mut y0, mut y1, mut y2, mut y3) = unsafe {
            (
                _mm256_loadu_si256(b_ptr),
                _mm256_loadu_si256(b_ptr.add(1)),
                _mm256_loadu_si256(b_ptr.add(2)),
                _mm256_loadu_si256(b_ptr.add(3)),
            )
        };
        let k128 = _mm256_set_epi64x(K128_HI, K128_LO, K128_HI, K128_LO);

        // 16 rounds: each round advances the 4 integer streams by 4x8 = 32 bytes
        // each (128 bytes total = 16 crc32q) and folds 128 bytes of the second
        // half via 4x fold256 (8 vpclmulqdq). Round 0 loads y0..y3 above and
        // folds round 1..15 in lockstep with integer rounds 0..14.
        for round in 0..15 {
            let base = round * 4;
            for step in 0..4 {
                let idx = base + step;
                s0 = _mm_crc32_u64(s0, u64::from_le_bytes(a0[idx]));
                s1 = _mm_crc32_u64(s1, u64::from_le_bytes(a1[idx]));
                s2 = _mm_crc32_u64(s2, u64::from_le_bytes(a2[idx]));
                s3 = _mm_crc32_u64(s3, u64::from_le_bytes(a3[idx]));
            }
            // SAFETY: `(round + 1) * 4 + 3 <= 63`, within the 2048-byte half.
            unsafe {
                let p = b_ptr.add((round + 1) * 4);
                y0 = fold256(y0, _mm256_loadu_si256(p), k128);
                y1 = fold256(y1, _mm256_loadu_si256(p.add(1)), k128);
                y2 = fold256(y2, _mm256_loadu_si256(p.add(2)), k128);
                y3 = fold256(y3, _mm256_loadu_si256(p.add(3)), k128);
            }
        }
        // Final integer round (indices 60..64) overlaps the vector fold-down.
        for idx in 60..64 {
            s0 = _mm_crc32_u64(s0, u64::from_le_bytes(a0[idx]));
            s1 = _mm_crc32_u64(s1, u64::from_le_bytes(a1[idx]));
            s2 = _mm_crc32_u64(s2, u64::from_le_bytes(a2[idx]));
            s3 = _mm_crc32_u64(s3, u64::from_le_bytes(a3[idx]));
        }

        let k64 = _mm256_set_epi64x(K64_HI, K64_LO, K64_HI, K64_LO);
        let k32 = _mm256_set_epi64x(K32_HI, K32_LO, K32_HI, K32_LO);
        let k16 = _mm_set_epi64x(K16_HI, K16_LO);
        // SAFETY: AVX2, VPCLMULQDQ, PCLMULQDQ, and SSE4.2 are enabled.
        unsafe {
            let y2 = fold256(y0, y2, k64);
            let y3 = fold256(y1, y3, k64);
            let y = fold256(y2, y3, k32);
            let v = fold128(
                _mm256_castsi256_si128(y),
                _mm256_extracti128_si256::<1>(y),
                k16,
            );
            let crc_b = reduce128(v);
            let p0 = clmul_u32(s0 as u32, K_SHIFT_1536);
            let p1 = clmul_u32(s1 as u32, K_SHIFT_1024);
            let p2 = clmul_u32(s2 as u32, K_SHIFT_512);
            let crc_a = (_mm_crc32_u64(0, p0 ^ p1 ^ p2) as u32) ^ (s3 as u32);
            (_mm_crc32_u64(0, clmul_u32(crc_a, K_SHIFT_2048)) as u32) ^ crc_b
        }
    }

    /// Process a 2048-byte block by running four integer `crc32q` streams on
    /// `0..1024` concurrently with four AVX2+VPCLMULQDQ streams on `1024..2048`.
    ///
    /// # Safety
    ///
    /// The processor must support SSE4.2, PCLMULQDQ, AVX2, and VPCLMULQDQ.
    #[inline]
    #[target_feature(enable = "sse4.2,pclmulqdq,avx2,vpclmulqdq")]
    unsafe fn extend_2048_hybrid_vpclmul(crc: u32, block: &[u8; 2048]) -> u32 {
        use std::arch::x86_64::{
            __m256i, _mm_crc32_u64, _mm_set_epi64x, _mm256_castsi256_si128,
            _mm256_extracti128_si256, _mm256_loadu_si256, _mm256_set_epi64x,
        };

        let (a0, _) = block[0..256].as_chunks::<8>();
        let (a1, _) = block[256..512].as_chunks::<8>();
        let (a2, _) = block[512..768].as_chunks::<8>();
        let (a3, _) = block[768..1024].as_chunks::<8>();
        let b_ptr = block[1024..2048].as_ptr().cast::<__m256i>();

        let (mut s0, mut s1, mut s2, mut s3) = (u64::from(crc), 0u64, 0u64, 0u64);
        // SAFETY: `b_ptr` points to 1024 bytes (32 `__m256i` vectors).
        let (mut y0, mut y1, mut y2, mut y3) = unsafe {
            (
                _mm256_loadu_si256(b_ptr),
                _mm256_loadu_si256(b_ptr.add(1)),
                _mm256_loadu_si256(b_ptr.add(2)),
                _mm256_loadu_si256(b_ptr.add(3)),
            )
        };
        let k128 = _mm256_set_epi64x(K128_HI, K128_LO, K128_HI, K128_LO);

        for round in 0..7 {
            let base = round * 4;
            for step in 0..4 {
                let idx = base + step;
                s0 = _mm_crc32_u64(s0, u64::from_le_bytes(a0[idx]));
                s1 = _mm_crc32_u64(s1, u64::from_le_bytes(a1[idx]));
                s2 = _mm_crc32_u64(s2, u64::from_le_bytes(a2[idx]));
                s3 = _mm_crc32_u64(s3, u64::from_le_bytes(a3[idx]));
            }
            // SAFETY: `(round + 1) * 4 + 3 <= 31`, within the 1024-byte half.
            unsafe {
                let p = b_ptr.add((round + 1) * 4);
                y0 = fold256(y0, _mm256_loadu_si256(p), k128);
                y1 = fold256(y1, _mm256_loadu_si256(p.add(1)), k128);
                y2 = fold256(y2, _mm256_loadu_si256(p.add(2)), k128);
                y3 = fold256(y3, _mm256_loadu_si256(p.add(3)), k128);
            }
        }
        for idx in 28..32 {
            s0 = _mm_crc32_u64(s0, u64::from_le_bytes(a0[idx]));
            s1 = _mm_crc32_u64(s1, u64::from_le_bytes(a1[idx]));
            s2 = _mm_crc32_u64(s2, u64::from_le_bytes(a2[idx]));
            s3 = _mm_crc32_u64(s3, u64::from_le_bytes(a3[idx]));
        }

        let k64 = _mm256_set_epi64x(K64_HI, K64_LO, K64_HI, K64_LO);
        let k32 = _mm256_set_epi64x(K32_HI, K32_LO, K32_HI, K32_LO);
        let k16 = _mm_set_epi64x(K16_HI, K16_LO);
        // SAFETY: AVX2, VPCLMULQDQ, PCLMULQDQ, and SSE4.2 are enabled.
        unsafe {
            let y2 = fold256(y0, y2, k64);
            let y3 = fold256(y1, y3, k64);
            let y = fold256(y2, y3, k32);
            let v = fold128(
                _mm256_castsi256_si128(y),
                _mm256_extracti128_si256::<1>(y),
                k16,
            );
            let crc_b = reduce128(v);
            let p0 = clmul_u32(s0 as u32, K_SHIFT_768);
            let p1 = clmul_u32(s1 as u32, K_SHIFT_512);
            let p2 = clmul_u32(s2 as u32, K_SHIFT_256);
            let crc_a = (_mm_crc32_u64(0, p0 ^ p1 ^ p2) as u32) ^ (s3 as u32);
            (_mm_crc32_u64(0, clmul_u32(crc_a, K_SHIFT_1024)) as u32) ^ crc_b
        }
    }

    /// # Safety
    ///
    /// The processor must support SSE4.2, PCLMULQDQ, AVX2, and VPCLMULQDQ.
    #[target_feature(enable = "sse4.2,pclmulqdq,avx2,vpclmulqdq")]
    pub(super) unsafe fn extend_vpclmul(mut crc: u32, mut bytes: &[u8]) -> u32 {
        use std::arch::x86_64::{
            __m128i, __m256i, _mm_cvtsi32_si128, _mm_loadu_si128, _mm_set_epi64x,
            _mm256_castsi256_si128, _mm256_extracti128_si256, _mm256_loadu_si256,
            _mm256_set_epi64x, _mm256_xor_si256, _mm256_zextsi128_si256,
        };

        if bytes.len() >= 4096 {
            let (pages, rem) = bytes.as_chunks::<4096>();
            for page in pages {
                // SAFETY: caller guarantees SSE4.2, PCLMULQDQ, AVX2, VPCLMULQDQ.
                crc = unsafe { extend_4096_hybrid_vpclmul(crc, page) };
            }
            bytes = rem;
        }
        if let Some((half, rem)) = bytes.split_first_chunk::<2048>() {
            // SAFETY: caller guarantees SSE4.2, PCLMULQDQ, AVX2, VPCLMULQDQ.
            crc = unsafe { extend_2048_hybrid_vpclmul(crc, half) };
            bytes = rem;
        }
        if bytes.is_empty() {
            return crc;
        }

        let (blocks, mut rest) = bytes.as_chunks::<256>();
        let Some((first, tail_blocks)) = blocks.split_first() else {
            // SAFETY: caller guarantees sse4.2 and pclmulqdq.
            return unsafe { extend_pclmul(crc, bytes) };
        };

        // SAFETY: `first` is 256 bytes, so all 8 unaligned 32-byte loads are in bounds.
        let (mut y0, mut y1, mut y2, mut y3, mut y4, mut y5, mut y6, mut y7) = unsafe {
            let p = first.as_ptr().cast::<__m256i>();
            (
                _mm256_loadu_si256(p),
                _mm256_loadu_si256(p.add(1)),
                _mm256_loadu_si256(p.add(2)),
                _mm256_loadu_si256(p.add(3)),
                _mm256_loadu_si256(p.add(4)),
                _mm256_loadu_si256(p.add(5)),
                _mm256_loadu_si256(p.add(6)),
                _mm256_loadu_si256(p.add(7)),
            )
        };
        let init = _mm256_zextsi128_si256(_mm_cvtsi32_si128(crc as i32));
        y0 = _mm256_xor_si256(y0, init);

        let k256 = _mm256_set_epi64x(K256_HI, K256_LO, K256_HI, K256_LO);
        for block in tail_blocks {
            // SAFETY: `block` is 256 bytes, and AVX2+VPCLMULQDQ are enabled.
            unsafe {
                let p = block.as_ptr().cast::<__m256i>();
                y0 = fold256(y0, _mm256_loadu_si256(p), k256);
                y1 = fold256(y1, _mm256_loadu_si256(p.add(1)), k256);
                y2 = fold256(y2, _mm256_loadu_si256(p.add(2)), k256);
                y3 = fold256(y3, _mm256_loadu_si256(p.add(3)), k256);
                y4 = fold256(y4, _mm256_loadu_si256(p.add(4)), k256);
                y5 = fold256(y5, _mm256_loadu_si256(p.add(5)), k256);
                y6 = fold256(y6, _mm256_loadu_si256(p.add(6)), k256);
                y7 = fold256(y7, _mm256_loadu_si256(p.add(7)), k256);
            }
        }

        // Fold 8 -> 4 -> 2 -> 1 256-bit vectors.
        let k128 = _mm256_set_epi64x(K128_HI, K128_LO, K128_HI, K128_LO);
        let k64 = _mm256_set_epi64x(K64_HI, K64_LO, K64_HI, K64_LO);
        let k32 = _mm256_set_epi64x(K32_HI, K32_LO, K32_HI, K32_LO);
        // SAFETY: AVX2+VPCLMULQDQ are enabled.
        let mut y = unsafe {
            y4 = fold256(y0, y4, k128);
            y5 = fold256(y1, y5, k128);
            y6 = fold256(y2, y6, k128);
            y7 = fold256(y3, y7, k128);
            y6 = fold256(y4, y6, k64);
            y7 = fold256(y5, y7, k64);
            fold256(y6, y7, k32)
        };

        let (chunks32, rem) = rest.as_chunks::<32>();
        rest = rem;
        for chunk in chunks32 {
            // SAFETY: `chunk` is 32 bytes, and AVX2+VPCLMULQDQ are enabled.
            y = unsafe { fold256(y, _mm256_loadu_si256(chunk.as_ptr().cast::<__m256i>()), k32) };
        }

        let k16 = _mm_set_epi64x(K16_HI, K16_LO);
        // SAFETY: PCLMULQDQ is enabled.
        let mut v = unsafe {
            fold128(
                _mm256_castsi256_si128(y),
                _mm256_extracti128_si256::<1>(y),
                k16,
            )
        };
        if let Some((chunk16, rem)) = rest.split_first_chunk::<16>() {
            rest = rem;
            // SAFETY: `chunk16` is 16 bytes, and PCLMULQDQ is enabled.
            v = unsafe { fold128(v, _mm_loadu_si128(chunk16.as_ptr().cast::<__m128i>()), k16) };
        }
        // SAFETY: SSE4.2 is enabled.
        unsafe {
            let c = reduce128(v);
            extend_short(c, rest)
        }
    }

    /// # Safety
    ///
    /// The processor must support SSE4.2 and PCLMULQDQ.
    #[target_feature(enable = "sse4.2,pclmulqdq")]
    pub(super) unsafe fn extend_pclmul(crc: u32, bytes: &[u8]) -> u32 {
        use std::arch::x86_64::{
            __m128i, _mm_cvtsi32_si128, _mm_loadu_si128, _mm_set_epi64x, _mm_xor_si128,
        };

        let (blocks, mut rest) = bytes.as_chunks::<128>();
        let mut v = if let Some((first, tail_blocks)) = blocks.split_first() {
            // SAFETY: `first` is 128 bytes.
            let (mut x0, mut x1, mut x2, mut x3, mut x4, mut x5, mut x6, mut x7) = unsafe {
                let p = first.as_ptr().cast::<__m128i>();
                (
                    _mm_loadu_si128(p),
                    _mm_loadu_si128(p.add(1)),
                    _mm_loadu_si128(p.add(2)),
                    _mm_loadu_si128(p.add(3)),
                    _mm_loadu_si128(p.add(4)),
                    _mm_loadu_si128(p.add(5)),
                    _mm_loadu_si128(p.add(6)),
                    _mm_loadu_si128(p.add(7)),
                )
            };
            x0 = _mm_xor_si128(x0, _mm_cvtsi32_si128(crc as i32));
            let k128 = _mm_set_epi64x(K128_HI, K128_LO);
            for block in tail_blocks {
                // SAFETY: `block` is 128 bytes, and PCLMULQDQ is enabled.
                unsafe {
                    let p = block.as_ptr().cast::<__m128i>();
                    x0 = fold128(x0, _mm_loadu_si128(p), k128);
                    x1 = fold128(x1, _mm_loadu_si128(p.add(1)), k128);
                    x2 = fold128(x2, _mm_loadu_si128(p.add(2)), k128);
                    x3 = fold128(x3, _mm_loadu_si128(p.add(3)), k128);
                    x4 = fold128(x4, _mm_loadu_si128(p.add(4)), k128);
                    x5 = fold128(x5, _mm_loadu_si128(p.add(5)), k128);
                    x6 = fold128(x6, _mm_loadu_si128(p.add(6)), k128);
                    x7 = fold128(x7, _mm_loadu_si128(p.add(7)), k128);
                }
            }
            let k64 = _mm_set_epi64x(K64_HI, K64_LO);
            let k32 = _mm_set_epi64x(K32_HI, K32_LO);
            let k16 = _mm_set_epi64x(K16_HI, K16_LO);
            // SAFETY: PCLMULQDQ is enabled.
            unsafe {
                x4 = fold128(x0, x4, k64);
                x5 = fold128(x1, x5, k64);
                x6 = fold128(x2, x6, k64);
                x7 = fold128(x3, x7, k64);
                x6 = fold128(x4, x6, k32);
                x7 = fold128(x5, x7, k32);
                fold128(x6, x7, k16)
            }
        } else if let Some((first, rem)) = bytes.split_first_chunk::<64>() {
            rest = rem;
            // SAFETY: `first` is 64 bytes, and PCLMULQDQ is enabled.
            unsafe {
                let p = first.as_ptr().cast::<__m128i>();
                let x0 = _mm_xor_si128(_mm_loadu_si128(p), _mm_cvtsi32_si128(crc as i32));
                let x1 = _mm_loadu_si128(p.add(1));
                let x2 = _mm_loadu_si128(p.add(2));
                let x3 = _mm_loadu_si128(p.add(3));
                let k32 = _mm_set_epi64x(K32_HI, K32_LO);
                let k16 = _mm_set_epi64x(K16_HI, K16_LO);
                let y0 = fold128(x0, x2, k32);
                let y1 = fold128(x1, x3, k32);
                fold128(y0, y1, k16)
            }
        } else {
            // SAFETY: SSE4.2 is enabled.
            return unsafe { extend_short(crc, bytes) };
        };

        let k16 = _mm_set_epi64x(K16_HI, K16_LO);
        let (chunks16, rem) = rest.as_chunks::<16>();
        for chunk in chunks16 {
            // SAFETY: `chunk` is 16 bytes, and PCLMULQDQ is enabled.
            v = unsafe { fold128(v, _mm_loadu_si128(chunk.as_ptr().cast::<__m128i>()), k16) };
        }
        // SAFETY: SSE4.2 is enabled.
        unsafe {
            let c = reduce128(v);
            extend_short(c, rem)
        }
    }

    /// # Safety
    ///
    /// The processor must support SSE4.2.
    #[target_feature(enable = "sse4.2")]
    pub(super) unsafe fn extend_sse42(crc: u32, bytes: &[u8]) -> u32 {
        use std::arch::x86_64::_mm_crc32_u64;

        let mut wide = u64::from(crc);
        // One `crc32` takes three cycles but a new one can start every cycle,
        // so three independent streams run about three times as fast as one
        // chain. The register is linear: continuing A, B, C from `s` equals
        // shift(A from s, 2 lanes) ^ shift(B from 0, 1 lane) ^ (C from 0).
        let (strides, tail) = bytes.as_chunks::<STRIDE>();
        if !strides.is_empty() {
            let (one, two) = shifts();
            for stride in strides {
                let (lanes, _) = stride.as_chunks::<LANE>();
                let (a, _) = lanes[0].as_chunks::<8>();
                let (b, _) = lanes[1].as_chunks::<8>();
                let (c, _) = lanes[2].as_chunks::<8>();
                let (mut x, mut y, mut z) = (wide, 0, 0);
                // The intrinsics are safe to call where the target feature is enabled.
                for index in 0..LANE / 8 {
                    x = _mm_crc32_u64(x, u64::from_le_bytes(a[index]));
                    y = _mm_crc32_u64(y, u64::from_le_bytes(b[index]));
                    z = _mm_crc32_u64(z, u64::from_le_bytes(c[index]));
                }
                wide = u64::from(two.apply(x as u32) ^ one.apply(y as u32) ^ z as u32);
            }
        }
        // SAFETY: SSE4.2 is enabled.
        unsafe { extend_short(wide as u32, tail) }
    }

    /// # Safety
    ///
    /// The processor must support at least SSE4.2, which `available` reports.
    pub(super) unsafe fn extend(crc: u32, bytes: &[u8]) -> u32 {
        match level() {
            VPCLMUL => {
                // SAFETY: `level()` reported SSE4.2, PCLMULQDQ, AVX2, and VPCLMULQDQ.
                unsafe { extend_vpclmul(crc, bytes) }
            }
            PCLMUL => {
                // SAFETY: `level()` reported SSE4.2 and PCLMULQDQ.
                unsafe { extend_pclmul(crc, bytes) }
            }
            _ => {
                // SAFETY: caller guarantees at least SSE4.2.
                unsafe { extend_sse42(crc, bytes) }
            }
        }
    }
}

/// The reflected CRC32C register after `bytes`, without pre- or post-inversion.
#[cfg(not(MODULE))]
pub fn extend(crc: u32, bytes: &[u8]) -> u32 {
    #[cfg(all(feature = "std", target_arch = "aarch64"))]
    if hardware::available() {
        // SAFETY: `available` reported CRC support on this processor.
        return unsafe { hardware::extend(crc, bytes) };
    }
    #[cfg(all(feature = "std", target_arch = "x86_64"))]
    if hardware::available() {
        // SAFETY: `available` reported SSE4.2 support on this processor.
        return unsafe { hardware::extend(crc, bytes) };
    }
    software_extend(crc, bytes)
}

/// The reflected CRC32C register after `bytes`, through the kernel's
/// architecture-optimized `crc32c`, which may use vector registers safely.
#[cfg(MODULE)]
pub fn extend(crc: u32, bytes: &[u8]) -> u32 {
    unsafe extern "C" {
        fn carryfs_crc32c(crc: u32, data: *const u8, len: usize) -> u32;
    }
    // SAFETY: `bytes` is a valid slice for the duration of the call, and the
    // helper only reads `len` bytes from `data`.
    unsafe { carryfs_crc32c(crc, bytes.as_ptr(), bytes.len()) }
}

#[cfg_attr(MODULE, allow(dead_code))]
fn software_extend(mut crc: u32, bytes: &[u8]) -> u32 {
    let t = &CRC_TABLES;
    let (chunks, rest) = bytes.as_chunks::<8>();
    for chunk in chunks {
        let low = crc ^ u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        crc = t[7][(low & 0xFF) as usize]
            ^ t[6][(low >> 8 & 0xFF) as usize]
            ^ t[5][(low >> 16 & 0xFF) as usize]
            ^ t[4][(low >> 24) as usize]
            ^ t[3][usize::from(chunk[4])]
            ^ t[2][usize::from(chunk[5])]
            ^ t[1][usize::from(chunk[6])]
            ^ t[0][usize::from(chunk[7])];
    }
    rest.iter().fold(crc, |crc, &byte| {
        (crc >> 8) ^ t[0][((crc ^ u32::from(byte)) & 0xFF) as usize]
    })
}

/// CRC32C in the reflected wire format used by CarryFS.
pub fn crc32c(bytes: &[u8]) -> u32 {
    extend(0xFFFF_FFFF, bytes) ^ 0xFFFF_FFFF
}

static ZEROS: [u8; UNIT_BYTES] = [0; UNIT_BYTES];

/// CRC32C of one backed data unit. `valid` holds its valid bytes; the rest of
/// the 64 KiB unit contributes zeros, as FORMAT.md section 5 specifies.
pub fn data_unit_crc(uuid: &[u8; 16], object: u64, unit: u64, valid: &[u8]) -> Result<u32> {
    let mut crc = DataUnitCrc::new(uuid, object, unit, valid.len())?;
    crc.update(valid);
    crc.finish()
}

/// `data_unit_crc` over valid bytes supplied in pieces, such as the pages of
/// a unit that are not contiguous in memory.
pub struct DataUnitCrc {
    crc: u32,
    valid: usize,
    seen: usize,
}

impl DataUnitCrc {
    /// Start the checksum of `unit` of `object` holding `valid` valid bytes.
    pub fn new(uuid: &[u8; 16], object: u64, unit: u64, valid: usize) -> Result<Self> {
        let valid_len = u32::try_from(valid)
            .ok()
            .filter(|len| (1..=UNIT_BYTES as u32).contains(len))
            .ok_or(Error::InvalidInput("data unit valid length"))?;
        let mut header = [0; 44];
        header[..8].copy_from_slice(b"CFSXDATA");
        header[8..24].copy_from_slice(uuid);
        header[24..32].copy_from_slice(&object.to_le_bytes());
        header[32..40].copy_from_slice(&unit.to_le_bytes());
        header[40..].copy_from_slice(&valid_len.to_le_bytes());
        let crc = extend(0xFFFF_FFFF, &header);
        Ok(Self {
            crc,
            valid,
            seen: 0,
        })
    }

    /// Add the next valid bytes.
    pub fn update(&mut self, bytes: &[u8]) {
        self.crc = extend(self.crc, bytes);
        self.seen = self.seen.saturating_add(bytes.len());
    }

    /// The checksum, once exactly the valid bytes were added.
    pub fn finish(self) -> Result<u32> {
        if self.seen != self.valid {
            return Err(Error::InvalidInput("data unit valid length"));
        }
        Ok(extend_zeros(self.crc, UNIT_BYTES - self.valid) ^ 0xFFFF_FFFF)
    }
}

#[cfg(feature = "std")]
/// The register-to-register maps of 1, 2, 4, ... 65,536 zero bytes, one
/// lookup table per register byte. CRC32C without the final inversion is
/// linear in its register over zero input, so each map is the XOR of its
/// images of the 32 register bits.
fn zero_shifts() -> &'static [[[u32; 256]; 4]; 17] {
    static SHIFTS: std::sync::OnceLock<Box<[[[u32; 256]; 4]; 17]>> = std::sync::OnceLock::new();
    SHIFTS.get_or_init(|| {
        let mut shifts = Box::new([[[0u32; 256]; 4]; 17]);
        let mut basis: [u32; 32] = std::array::from_fn(|bit| software_extend(1 << bit, &[0]));
        for level in 0..17 {
            for (index, table) in shifts[level].iter_mut().enumerate() {
                for (value, entry) in table.iter_mut().enumerate() {
                    *entry = (0..8)
                        .filter(|bit| value >> bit & 1 == 1)
                        .fold(0, |acc, bit| acc ^ basis[index * 8 + bit]);
                }
            }
            // Twice this level's length: apply its map twice.
            let table = &shifts[level];
            basis = basis.map(|image| apply_shift(table, image));
        }
        shifts
    })
}

#[cfg(feature = "std")]
fn apply_shift(table: &[[u32; 256]; 4], crc: u32) -> u32 {
    let [a, b, c, d] = crc.to_le_bytes();
    table[0][usize::from(a)]
        ^ table[1][usize::from(b)]
        ^ table[2][usize::from(c)]
        ^ table[3][usize::from(d)]
}

/// `extend(crc, &[0; len])` without reading any zeros: a 4 KiB write
/// otherwise checksums the 60 KiB of zeros that pad its unit.
#[cfg(feature = "std")]
fn extend_zeros(crc: u32, len: usize) -> u32 {
    if len == 0 {
        return crc;
    }
    if len > UNIT_BYTES {
        return extend(crc, &std::vec![0; len]);
    }
    zero_shifts()
        .iter()
        .enumerate()
        .filter(|(bit, _)| len >> bit & 1 == 1)
        .fold(crc, |crc, (_, table)| apply_shift(table, crc))
}

/// `extend(crc, &[0; len])`. Only a file's last unit has padding, so reading
/// the zeros costs little here.
#[cfg(not(feature = "std"))]
fn extend_zeros(mut crc: u32, mut len: usize) -> u32 {
    while len > 0 {
        let step = len.min(UNIT_BYTES);
        crc = extend(crc, &ZEROS[..step]);
        len -= step;
    }
    crc
}

/// CRC32C of `bytes` with `zero_start..zero_end` read as zeros. Callers pass
/// constant ranges shorter than `ZEROS` that lie inside `bytes`.
pub(crate) fn crc32c_with_zero(bytes: &[u8], zero_start: usize, zero_end: usize) -> u32 {
    let end = zero_end.min(bytes.len());
    let start = zero_start.min(end);
    let zeros = end - start;
    let crc = extend(0xFFFF_FFFF, &bytes[..start]);
    let crc = if zeros == 4 {
        extend(crc, &[0; 4])
    } else if zeros > 0 {
        extend(crc, &ZEROS[..zeros])
    } else {
        crc
    };
    let tail = &bytes[end..];
    let crc = if tail.is_empty() {
        crc
    } else {
        extend(crc, tail)
    };
    crc ^ 0xFFFF_FFFF
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;
    use std::{eprintln, vec};

    use super::*;
    use crate::format::BLOCK_BYTES;

    #[test]
    fn crc32c_matches_reference_vectors() {
        assert_eq!(crc32c(b""), 0x0000_0000);
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
        assert_eq!(crc32c(&[0; 32]), 0x8a91_36aa);
        assert_eq!(crc32c(&[255; 32]), 0x62a8_ab43);
        assert_eq!(crc32c(&(0..32).collect::<Vec<_>>()), 0x46dd_794e);
    }

    #[test]
    #[cfg(all(feature = "std", any(target_arch = "aarch64", target_arch = "x86_64")))]
    fn hardware_crc32c_matches_the_software_tables() {
        if !hardware::available() {
            // scripts/check-miri.sh enables SSE4.2 for this test, so that Miri
            // checks the intrinsics rather than skip them.
            if cfg!(miri) {
                panic!("run Miri with -C target-feature=+sse4.2,+pclmulqdq");
            }
            eprintln!("CRC instructions are unavailable; the software path is the only one");
            return;
        }
        let bytes: Vec<u8> = (0..UNIT_BYTES as u32 + 4_200)
            .map(|index| (index.wrapping_mul(2_654_435_761) >> 11) as u8)
            .collect();
        // Miri interprets every instruction: under it, short lengths and each
        // length where the hardware loop changes stride still reach every path.
        let short = if cfg!(miri) { 17 } else { 71 };
        let long: &[usize] = if cfg!(miri) {
            &[127, 128, 129, 255, 256, 257, 767, 768, 769, 1543, 2304]
        } else {
            &[
                127,
                128,
                129,
                255,
                256,
                257,
                511,
                512,
                513,
                767,
                768,
                769,
                1543,
                2304,
                BLOCK_BYTES - 1,
                BLOCK_BYTES,
                UNIT_BYTES,
            ]
        };
        for start in [0, 1, 7, 8, 9, 4093] {
            for len in (0..=short).chain(long.iter().copied()) {
                let input = &bytes[start..start + len];
                for seed in [0, 0xFFFF_FFFF, 0x1234_5678] {
                    let expected = software_extend(seed, input);
                    // SAFETY: `available` reported support.
                    let fast = unsafe { hardware::extend(seed, input) };
                    assert_eq!(
                        fast, expected,
                        "start {start}, length {len}, seed {seed:#x}"
                    );
                    #[cfg(target_arch = "x86_64")]
                    {
                        let lvl = hardware::level();
                        if lvl >= 1 {
                            // SAFETY: level >= 1 guarantees SSE4.2.
                            let v = unsafe { hardware::extend_sse42(seed, input) };
                            assert_eq!(
                                v, expected,
                                "sse42 start {start}, length {len}, seed {seed:#x}"
                            );
                        }
                        if lvl >= 2 {
                            // SAFETY: level >= 2 guarantees SSE4.2 + PCLMULQDQ.
                            let v = unsafe { hardware::extend_pclmul(seed, input) };
                            assert_eq!(
                                v, expected,
                                "pclmul start {start}, length {len}, seed {seed:#x}"
                            );
                        }
                        if lvl >= 3 {
                            // SAFETY: level >= 3 guarantees AVX2 + VPCLMULQDQ.
                            let v = unsafe { hardware::extend_vpclmul(seed, input) };
                            assert_eq!(
                                v, expected,
                                "vpclmul start {start}, length {len}, seed {seed:#x}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn zero_runs_match_checksumming_the_zeros() {
        for len in (0..=300).chain([4095, 4096, 61_440, UNIT_BYTES - 1, UNIT_BYTES]) {
            for seed in [0, 0xFFFF_FFFF, 0x1234_5678] {
                assert_eq!(
                    extend_zeros(seed, len),
                    software_extend(seed, &ZEROS[..len]),
                    "length {len}, seed {seed:#x}"
                );
            }
        }
    }

    #[test]
    fn crc32c_matches_bitwise_reference() {
        fn bitwise(bytes: &[u8], zero: std::ops::Range<usize>) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for (index, &byte) in bytes.iter().enumerate() {
                crc ^= u32::from(if zero.contains(&index) { 0 } else { byte });
                for _ in 0..8 {
                    crc = (crc >> 1) ^ if crc & 1 != 0 { 0x82F6_3B78 } else { 0 };
                }
            }
            crc ^ 0xFFFF_FFFF
        }
        let bytes: Vec<u8> = (0..UNIT_BYTES as u32)
            .map(|index| (index.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        for len in (0..=70).chain([BLOCK_BYTES, UNIT_BYTES]) {
            let input = &bytes[..len];
            assert_eq!(crc32c(input), bitwise(input, 0..0), "length {len}");
            assert_eq!(
                software_extend(0xFFFF_FFFF, input) ^ 0xFFFF_FFFF,
                bitwise(input, 0..0),
                "software length {len}"
            );
        }
        for (start, end) in [(64, 68), (BLOCK_BYTES - 4, BLOCK_BYTES), (0, 4)] {
            let input = &bytes[..BLOCK_BYTES];
            assert_eq!(
                crc32c_with_zero(input, start, end),
                bitwise(input, start..end)
            );
        }
        let uuid = [7; 16];
        for valid in [1, 4095, UNIT_BYTES] {
            let mut framed = b"CFSXDATA".to_vec();
            framed.extend_from_slice(&uuid);
            framed.extend_from_slice(&9u64.to_le_bytes());
            framed.extend_from_slice(&3u64.to_le_bytes());
            framed.extend_from_slice(&(valid as u32).to_le_bytes());
            framed.extend_from_slice(&bytes[..valid]);
            framed.resize(framed.len() + UNIT_BYTES - valid, 0);
            assert_eq!(
                data_unit_crc(&uuid, 9, 3, &bytes[..valid]).unwrap(),
                bitwise(&framed, 0..0)
            );
        }
    }

    #[test]
    #[ignore = "bounded checksum throughput measurement"]
    fn measure_crc32c_throughput() {
        let bytes = vec![0x59; 1 << 20];
        let start = std::time::Instant::now();
        for _ in 0..64 {
            std::hint::black_box(crc32c(std::hint::black_box(&bytes)));
        }
        eprintln!("64 MiB CRC32C: {:?}", start.elapsed());
    }

    #[test]
    #[ignore = "checksum CPU measurement; run in release with --nocapture"]
    fn measure_data_unit_checksum_costs() {
        let bytes = vec![0x59; UNIT_BYTES];
        let uuid = [7; 16];
        for valid in [1, 4096, UNIT_BYTES] {
            // Initialize the zero-padding tables and runtime CPU dispatch.
            let expected = data_unit_crc(&uuid, 9, 3, &bytes[..valid]).unwrap();
            let iterations = 200_000;
            let start = std::time::Instant::now();
            for _ in 0..iterations {
                std::hint::black_box(
                    data_unit_crc(
                        std::hint::black_box(&uuid),
                        9,
                        3,
                        std::hint::black_box(&bytes[..valid]),
                    )
                    .unwrap(),
                );
            }
            eprintln!(
                "checksum\t{valid}\t{iterations}\t{:.6}",
                start.elapsed().as_secs_f64() * 1e9 / f64::from(iterations)
            );
            assert_eq!(
                data_unit_crc(&uuid, 9, 3, &bytes[..valid]).unwrap(),
                expected
            );
        }
    }
}
