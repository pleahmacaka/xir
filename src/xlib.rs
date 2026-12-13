//! Xir's standard library kernels. Each builtin has:
//! - target variants (`generic`, `avx2` on x86_64, `neon` on aarch64), chosen at
//!   compile time from the artifact's pinned target, never by runtime dispatch;
//! - a naive oracle that defines its meaning;
//! - differential fuzzing against the oracle and a per-target perf record.
//!
//! The avx2 variants are only reachable from artifacts whose target has avx2,
//! and an artifact only runs where its target matches (E0303), so calling them
//! is sound.

// ---------- oracles: the definition of each function ----------

pub mod oracle {
    pub fn sort(v: &mut [i64]) {
        // insertion sort: obviously correct, quadratic
        for i in 1..v.len() {
            let mut j = i;
            while j > 0 && v[j - 1] > v[j] {
                v.swap(j - 1, j);
                j -= 1;
            }
        }
    }

    /// Exact mathematical sum; None if it does not fit in i64.
    pub fn sum(v: &[i64]) -> Option<i64> {
        let mut acc: i128 = 0;
        for &x in v {
            acc += x as i128;
        }
        i64::try_from(acc).ok()
    }

    pub fn count(v: &[u8], b: u8) -> i64 {
        let mut n = 0;
        for &x in v {
            if x == b {
                n += 1;
            }
        }
        n
    }

    /// First index of `needle` in `hay`, or -1. The empty needle is found at 0.
    pub fn find(hay: &[u8], needle: &[u8]) -> i64 {
        if needle.is_empty() {
            return 0;
        }
        if needle.len() > hay.len() {
            return -1;
        }
        for i in 0..=hay.len() - needle.len() {
            if &hay[i..i + needle.len()] == needle {
                return i as i64;
            }
        }
        -1
    }

    /// Levenshtein distance (unit insert, delete, substitute), Wagner-Fischer.
    pub fn edit_distance(a: &[u8], b: &[u8]) -> i64 {
        let mut prev: Vec<usize> = (0..=b.len()).collect();
        let mut cur = vec![0; b.len() + 1];
        for i in 1..=a.len() {
            cur[0] = i;
            for j in 1..=b.len() {
                let sub = prev[j - 1] + (a[i - 1] != b[j - 1]) as usize;
                cur[j] = sub.min(prev[j] + 1).min(cur[j - 1] + 1);
            }
            std::mem::swap(&mut prev, &mut cur);
        }
        prev[b.len()] as i64
    }
}

// ---------- portable kernels (generic variant, and the shared parts) ----------

/// MSD radix sort on sign-flipped keys. Each level splits on up to 11 bits right
/// below the highest bit where the keys differ (small value ranges need few
/// levels), scatters into scratch memory, and sorts each bucket while it is hot
/// in cache: small buckets with the std pattern-defeating sort, large ones by
/// recursing with the input as scratch.
#[inline(always)]
fn sort_impl(v: &mut [i64]) {
    let n = v.len();
    if n <= SMALL_SORT {
        v.sort_unstable();
        return;
    }
    const FLIP: u64 = 1 << 63;
    // SAFETY: i64 and u64 have the same size and alignment
    let keys: &mut [u64] = unsafe { std::slice::from_raw_parts_mut(v.as_mut_ptr().cast(), n) };
    for k in keys.iter_mut() {
        *k ^= FLIP;
    }
    let mut tmp: Vec<u64> = vec![0; n];
    msd(keys, &mut tmp);
    for k in keys.iter_mut() {
        *k ^= FLIP;
    }
}

const SMALL_SORT: usize = 256;
const BUCKET_SORT: usize = 4096;

/// Sort `keys` in place; `tmp` (same length) is scratch.
fn msd(keys: &mut [u64], tmp: &mut [u64]) {
    let n = keys.len();
    let (mut lo, mut hi) = (u64::MAX, 0u64);
    for &k in keys.iter() {
        lo = lo.min(k);
        hi = hi.max(k);
    }
    if lo == hi {
        return;
    }
    let width = 64 - (lo ^ hi).leading_zeros();
    let bits = if n >= 1 << 16 { 11 } else { 8 }.min(width);
    let shift = width - bits;
    let mask = (1u64 << bits) - 1;
    let buckets = 1usize << bits;
    let mut count = vec![0usize; buckets];
    for &k in keys.iter() {
        count[((k >> shift) & mask) as usize] += 1;
    }
    let mut off = vec![0usize; buckets];
    let mut s = 0;
    for d in 0..buckets {
        off[d] = s;
        s += count[d];
    }
    for &k in keys.iter() {
        let d = ((k >> shift) & mask) as usize;
        // SAFETY: off[d] < n: the offsets partition 0..n by the histogram
        unsafe {
            let o = off.get_unchecked_mut(d);
            *tmp.get_unchecked_mut(*o) = k;
            *o += 1;
        }
    }
    let mut a = 0;
    for &c in count.iter() {
        let b = a + c;
        let (src, dst) = (&mut tmp[a..b], &mut keys[a..b]);
        if c > 1 && shift > 0 {
            if c <= BUCKET_SORT {
                src.sort_unstable();
            } else {
                msd(src, dst);
            }
        }
        dst.copy_from_slice(src);
        a = b;
    }
}

#[inline(always)]
fn sum_scalar(v: &[i64]) -> i128 {
    // unsigned high halves, low halves and a count of negatives: plain 64-bit adds,
    // vectorizable, exact (signed high = unsigned high - 2^32 for negatives)
    let mut total: i128 = 0;
    for chunk in v.chunks(1 << 28) {
        let (mut hi, mut lo, mut neg) = (0u64, 0u64, 0u64);
        for &x in chunk {
            hi += x as u64 >> 32;
            lo += x as u64 & 0xffff_ffff;
            neg += (x < 0) as u64;
        }
        total += ((hi as i128 - ((neg as i128) << 32)) << 32) + lo as i128;
    }
    total
}

#[inline(always)]
fn count_scalar(v: &[u8], b: u8) -> i64 {
    // byte-wide counters per lane, folded before they can overflow: vectorizes on any SIMD
    let mut total = 0i64;
    let mut blocks = v.chunks_exact(16 * 255);
    for block in blocks.by_ref() {
        let mut acc = [0u8; 16];
        for c in block.chunks_exact(16) {
            for j in 0..16 {
                acc[j] += (c[j] == b) as u8;
            }
        }
        total += acc.iter().map(|&x| x as i64).sum::<i64>();
    }
    total + blocks.remainder().iter().filter(|&&x| x == b).count() as i64
}

/// Knuth-Morris-Pratt from `from`: linear worst case, used when the prefilter
/// keeps producing false candidates.
fn kmp(hay: &[u8], needle: &[u8], from: usize) -> i64 {
    let m = needle.len();
    let mut fail = vec![0usize; m];
    let mut k = 0;
    for i in 1..m {
        while k > 0 && needle[i] != needle[k] {
            k = fail[k - 1];
        }
        if needle[i] == needle[k] {
            k += 1;
        }
        fail[i] = k;
    }
    let mut q = 0;
    for (i, &c) in hay.iter().enumerate().skip(from) {
        while q > 0 && c != needle[q] {
            q = fail[q - 1];
        }
        if c == needle[q] {
            q += 1;
        }
        if q == m {
            return (i + 1 - m) as i64;
        }
    }
    -1
}

/// Verification work allowed per scanned byte before switching to KMP.
const VERIFY_BUDGET: usize = 4;

/// High bit set in exactly the bytes of `x` that are zero.
#[inline(always)]
fn zero_bytes(x: u64) -> u64 {
    const LO7: u64 = 0x7f7f_7f7f_7f7f_7f7f;
    !(((x & LO7) + LO7) | x | LO7)
}

#[inline(always)]
fn find_scalar(hay: &[u8], needle: &[u8]) -> i64 {
    let (n, m) = (hay.len(), needle.len());
    if m == 0 {
        return 0;
    }
    if m > n {
        return -1;
    }
    let (first, last) = (needle[0], needle[m - 1]);
    let mut work = 0usize;
    let mut i = 0;
    // 8 candidate starts per step (SWAR): first and last byte must both match
    let (fb, lb) = (
        u64::from_ne_bytes([first; 8]),
        u64::from_ne_bytes([last; 8]),
    );
    while i + m + 7 <= n {
        let a = u64::from_le_bytes(hay[i..i + 8].try_into().unwrap());
        let b = u64::from_le_bytes(hay[i + m - 1..i + m + 7].try_into().unwrap());
        let mut bits = zero_bytes(a ^ fb) & zero_bytes(b ^ lb);
        while bits != 0 {
            let k = i + bits.trailing_zeros() as usize / 8;
            work += m;
            if hay[k..k + m] == *needle {
                return k as i64;
            }
            bits &= bits - 1;
        }
        if work > VERIFY_BUDGET * (i + 8) + 256 {
            return kmp(hay, needle, i + 8);
        }
        i += 8;
    }
    while i + m <= n {
        if hay[i] == first && hay[i + m - 1] == last && hay[i..i + m] == *needle {
            return i as i64;
        }
        i += 1;
    }
    -1
}

/// Myers/Hyyro bit-parallel Levenshtein distance, multi-word for any length.
/// O(n * ceil(m / 64)) with m the shorter input.
#[inline(always)]
fn edit_distance_impl(a: &[u8], b: &[u8]) -> i64 {
    let (p, t) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let m = p.len();
    if m == 0 {
        return t.len() as i64;
    }
    let blocks = m.div_ceil(64);
    let mut peq = vec![0u64; 256 * blocks];
    for (i, &c) in p.iter().enumerate() {
        peq[c as usize * blocks + i / 64] |= 1 << (i % 64);
    }
    let mut pv = vec![!0u64; blocks];
    let mut mv = vec![0u64; blocks];
    let last_bit = 1u64 << ((m - 1) % 64);
    let mut score = m as i64;
    for &c in t {
        let eqs = &peq[c as usize * blocks..(c as usize + 1) * blocks];
        let mut hin: i64 = 1;
        for k in 0..blocks {
            let high = if k == blocks - 1 { last_bit } else { 1 << 63 };
            let (p0, m0) = (pv[k], mv[k]);
            let mut eq = eqs[k];
            let xv = eq | m0;
            if hin < 0 {
                eq |= 1;
            }
            let xh = (((eq & p0).wrapping_add(p0)) ^ p0) | eq;
            let mut ph = m0 | !(xh | p0);
            let mut mh = p0 & xh;
            let hout = if ph & high != 0 {
                1
            } else if mh & high != 0 {
                -1
            } else {
                0
            };
            ph <<= 1;
            mh <<= 1;
            if hin < 0 {
                mh |= 1;
            } else if hin > 0 {
                ph |= 1;
            }
            pv[k] = mh | !(xv | ph);
            mv[k] = ph & xv;
            hin = hout;
        }
        score += hin;
    }
    score
}

unsafe fn sl<'a, T>(p: *const T, n: i64) -> &'a [T] {
    if n == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(p, n as usize) }
    }
}

unsafe fn sl_mut<'a, T>(p: *mut T, n: i64) -> &'a mut [T] {
    if n == 0 {
        &mut []
    } else {
        unsafe { std::slice::from_raw_parts_mut(p, n as usize) }
    }
}

fn sum_out(total: i128, ovf: *mut i32) -> i64 {
    match i64::try_from(total) {
        Ok(v) => {
            unsafe { *ovf = 0 };
            v
        }
        Err(_) => {
            unsafe { *ovf = 1 };
            0
        }
    }
}

// ---------- generic variant ----------

pub mod generic {
    use super::*;

    pub extern "C" fn sort_i64(p: *mut i64, n: i64) {
        sort_impl(unsafe { sl_mut(p, n) })
    }
    pub extern "C" fn sum_i64(p: *const i64, n: i64, ovf: *mut i32) -> i64 {
        sum_out(sum_scalar(unsafe { sl(p, n) }), ovf)
    }
    pub extern "C" fn count_u8(p: *const u8, n: i64, b: u32) -> i64 {
        count_scalar(unsafe { sl(p, n) }, b as u8)
    }
    pub extern "C" fn find(h: *const u8, hn: i64, nd: *const u8, nn: i64) -> i64 {
        find_scalar(unsafe { sl(h, hn) }, unsafe { sl(nd, nn) })
    }
    pub extern "C" fn edit_distance(a: *const u8, an: i64, b: *const u8, bn: i64) -> i64 {
        edit_distance_impl(unsafe { sl(a, an) }, unsafe { sl(b, bn) })
    }
}

// ---------- avx2 variant ----------

#[cfg(target_arch = "x86_64")]
pub mod avx2 {
    use super::*;
    use std::arch::x86_64::*;

    #[target_feature(enable = "avx2")]
    fn sort(v: &mut [i64]) {
        sort_impl(v)
    }

    #[target_feature(enable = "avx2")]
    fn sum(v: &[i64]) -> i128 {
        // per lane: unsigned high halves, low halves, and a count of negative values
        // (signed high = unsigned high - 2^32 for negatives)
        let mut total: i128 = 0;
        let mut rest = v;
        while !rest.is_empty() {
            let take = rest.len().min(1 << 28);
            let (block, next) = rest.split_at(take);
            rest = next;
            let mask = _mm256_set1_epi64x(0xffff_ffff);
            let zero = _mm256_setzero_si256();
            let (mut hi, mut lo, mut neg) = (zero, zero, zero);
            let chunks = block.chunks_exact(4);
            let tail = chunks.remainder();
            for c in chunks {
                let x = unsafe { _mm256_loadu_si256(c.as_ptr().cast()) };
                hi = _mm256_add_epi64(hi, _mm256_srli_epi64(x, 32));
                lo = _mm256_add_epi64(lo, _mm256_and_si256(x, mask));
                neg = _mm256_sub_epi64(neg, _mm256_cmpgt_epi64(zero, x));
            }
            let mut h = [0u64; 4];
            let mut l = [0u64; 4];
            let mut n = [0u64; 4];
            unsafe {
                _mm256_storeu_si256(h.as_mut_ptr().cast(), hi);
                _mm256_storeu_si256(l.as_mut_ptr().cast(), lo);
                _mm256_storeu_si256(n.as_mut_ptr().cast(), neg);
            }
            for k in 0..4 {
                total += ((h[k] as i128 - ((n[k] as i128) << 32)) << 32) + l[k] as i128;
            }
            total += sum_scalar(tail);
        }
        total
    }

    #[target_feature(enable = "avx2")]
    fn count(v: &[u8], b: u8) -> i64 {
        let needle = _mm256_set1_epi8(b as i8);
        let zero = _mm256_setzero_si256();
        let mut total = 0i64;
        let mut chunks = v.chunks_exact(32);
        loop {
            // byte counters overflow after 255 steps: fold them every 255 chunks
            let mut acc = zero;
            let mut steps = 0;
            for c in chunks.by_ref() {
                let x = unsafe { _mm256_loadu_si256(c.as_ptr().cast()) };
                acc = _mm256_sub_epi8(acc, _mm256_cmpeq_epi8(x, needle));
                steps += 1;
                if steps == 255 {
                    break;
                }
            }
            let sums = _mm256_sad_epu8(acc, zero);
            let mut s = [0u64; 4];
            unsafe { _mm256_storeu_si256(s.as_mut_ptr().cast(), sums) };
            total += s.iter().sum::<u64>() as i64;
            if steps < 255 {
                break;
            }
        }
        total + count_scalar(chunks.remainder(), b)
    }

    #[target_feature(enable = "avx2")]
    fn find_impl(hay: &[u8], needle: &[u8]) -> i64 {
        let (n, m) = (hay.len(), needle.len());
        if m <= 1 || n < m + 32 {
            return find_scalar(hay, needle);
        }
        // compare the first and last needle bytes at 32 positions at once,
        // verify only where both match
        let first = _mm256_set1_epi8(needle[0] as i8);
        let last = _mm256_set1_epi8(needle[m - 1] as i8);
        let mut work = 0usize;
        let mut i = 0;
        while i + m + 31 <= n {
            let a = unsafe { _mm256_loadu_si256(hay.as_ptr().add(i).cast()) };
            let b = unsafe { _mm256_loadu_si256(hay.as_ptr().add(i + m - 1).cast()) };
            let eq = _mm256_and_si256(_mm256_cmpeq_epi8(a, first), _mm256_cmpeq_epi8(b, last));
            let mut bits = _mm256_movemask_epi8(eq) as u32;
            while bits != 0 {
                let k = i + bits.trailing_zeros() as usize;
                work += m;
                if hay[k + 1..k + m - 1] == needle[1..m - 1] {
                    return k as i64;
                }
                bits &= bits - 1;
            }
            if work > VERIFY_BUDGET * (i + 32) + 256 {
                // every start before i + 32 is ruled out
                return kmp(hay, needle, i + 32);
            }
            i += 32;
        }
        match find_scalar(&hay[i..], needle) {
            -1 => -1,
            k => i as i64 + k,
        }
    }

    #[target_feature(enable = "avx2")]
    fn edit(a: &[u8], b: &[u8]) -> i64 {
        edit_distance_impl(a, b)
    }

    pub extern "C" fn sort_i64(p: *mut i64, n: i64) {
        unsafe { sort(sl_mut(p, n)) }
    }
    pub extern "C" fn sum_i64(p: *const i64, n: i64, ovf: *mut i32) -> i64 {
        sum_out(unsafe { sum(sl(p, n)) }, ovf)
    }
    pub extern "C" fn count_u8(p: *const u8, n: i64, b: u32) -> i64 {
        unsafe { count(sl(p, n), b as u8) }
    }
    pub extern "C" fn find(h: *const u8, hn: i64, nd: *const u8, nn: i64) -> i64 {
        unsafe { find_impl(sl(h, hn), sl(nd, nn)) }
    }
    pub extern "C" fn edit_distance(a: *const u8, an: i64, b: *const u8, bn: i64) -> i64 {
        unsafe { edit(sl(a, an), sl(b, bn)) }
    }
}

// ---------- neon variant ----------

#[cfg(target_arch = "aarch64")]
pub mod neon {
    use super::*;
    use std::arch::aarch64::*;

    fn count(v: &[u8], b: u8) -> i64 {
        let mut total = 0i64;
        let mut chunks = v.chunks_exact(16);
        unsafe {
            let needle = vdupq_n_u8(b);
            loop {
                let mut acc = vdupq_n_u8(0);
                let mut steps = 0;
                for c in chunks.by_ref() {
                    let x = vld1q_u8(c.as_ptr());
                    acc = vsubq_u8(acc, vceqq_u8(x, needle));
                    steps += 1;
                    if steps == 255 {
                        break;
                    }
                }
                total += vaddlvq_u8(acc) as i64;
                if steps < 255 {
                    break;
                }
            }
        }
        total + count_scalar(chunks.remainder(), b)
    }

    pub extern "C" fn sort_i64(p: *mut i64, n: i64) {
        sort_impl(unsafe { sl_mut(p, n) })
    }
    pub extern "C" fn sum_i64(p: *const i64, n: i64, ovf: *mut i32) -> i64 {
        sum_out(sum_scalar(unsafe { sl(p, n) }), ovf)
    }
    pub extern "C" fn count_u8(p: *const u8, n: i64, b: u32) -> i64 {
        count(unsafe { sl(p, n) }, b as u8)
    }
    pub extern "C" fn find(h: *const u8, hn: i64, nd: *const u8, nn: i64) -> i64 {
        find_scalar(unsafe { sl(h, hn) }, unsafe { sl(nd, nn) })
    }
    pub extern "C" fn edit_distance(a: *const u8, an: i64, b: *const u8, bn: i64) -> i64 {
        edit_distance_impl(unsafe { sl(a, an) }, unsafe { sl(b, bn) })
    }
}

// ---------- registry ----------

pub struct Variant {
    pub name: &'static str,
    /// Target feature the variant needs; "" for none.
    pub needs: &'static str,
    pub sort: extern "C" fn(*mut i64, i64),
    pub sum: extern "C" fn(*const i64, i64, *mut i32) -> i64,
    pub count: extern "C" fn(*const u8, i64, u32) -> i64,
    pub find: extern "C" fn(*const u8, i64, *const u8, i64) -> i64,
    pub edit_distance: extern "C" fn(*const u8, i64, *const u8, i64) -> i64,
}

/// Variants compiled into this runtime (the host architecture's).
pub fn variants() -> Vec<Variant> {
    let mut v = vec![Variant {
        name: "generic",
        needs: "",
        sort: generic::sort_i64,
        sum: generic::sum_i64,
        count: generic::count_u8,
        find: generic::find,
        edit_distance: generic::edit_distance,
    }];
    #[cfg(target_arch = "x86_64")]
    v.push(Variant {
        name: "avx2",
        needs: "avx2",
        sort: avx2::sort_i64,
        sum: avx2::sum_i64,
        count: avx2::count_u8,
        find: avx2::find,
        edit_distance: avx2::edit_distance,
    });
    #[cfg(target_arch = "aarch64")]
    v.push(Variant {
        name: "neon",
        needs: "neon",
        sort: neon::sort_i64,
        sum: neon::sum_i64,
        count: neon::count_u8,
        find: neon::find,
        edit_distance: neon::edit_distance,
    });
    v
}

/// JIT symbols `xir_lib_<fn>_<variant>` for every compiled variant.
pub fn symbols() -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for v in variants() {
        out.push((format!("xir_lib_sort_i64_{}", v.name), v.sort as usize));
        out.push((format!("xir_lib_sum_i64_{}", v.name), v.sum as usize));
        out.push((format!("xir_lib_count_u8_{}", v.name), v.count as usize));
        out.push((format!("xir_lib_find_{}", v.name), v.find as usize));
        out.push((
            format!("xir_lib_edit_distance_{}", v.name),
            v.edit_distance as usize,
        ));
    }
    out
}

pub const FUNCS: &[(&str, &str, &str)] = &[
    ("sort", "sort(b: buf[i64])", "insertion sort"),
    (
        "sum",
        "sum(b: buf[i64]) -> i64  (exact; R0001 if the sum does not fit)",
        "i128 accumulation",
    ),
    ("count", "count(b: bytes, v: u8) -> i64", "byte loop"),
    (
        "find",
        "find(hay: bytes, needle: bytes) -> i64  (-1 if absent)",
        "every window compared",
    ),
    (
        "edit_distance",
        "edit_distance(a: bytes, b: bytes) -> i64  (Levenshtein)",
        "Wagner-Fischer",
    ),
];

// ---------- safe wrappers used by fuzzing and benchmarks ----------

pub fn call_sort(v: &Variant, x: &mut [i64]) {
    (v.sort)(x.as_mut_ptr(), x.len() as i64)
}
pub fn call_sum(v: &Variant, x: &[i64]) -> Option<i64> {
    let mut ovf = 0;
    let s = (v.sum)(x.as_ptr(), x.len() as i64, &mut ovf);
    (ovf == 0).then_some(s)
}
pub fn call_count(v: &Variant, x: &[u8], b: u8) -> i64 {
    (v.count)(x.as_ptr(), x.len() as i64, b as u32)
}
pub fn call_find(v: &Variant, h: &[u8], n: &[u8]) -> i64 {
    (v.find)(h.as_ptr(), h.len() as i64, n.as_ptr(), n.len() as i64)
}
pub fn call_edit(v: &Variant, a: &[u8], b: &[u8]) -> i64 {
    (v.edit_distance)(a.as_ptr(), a.len() as i64, b.as_ptr(), b.len() as i64)
}
