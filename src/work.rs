//! Built-in self-checking stress kernels.
//!
//! Curve Optimizer instability shows up as wrong results, WHEA errors or crashes. Every kernel
//! here verifies its own output:
//! - INT / BURST / FMA: deterministic chains compared against a golden table computed at start.
//! - NTT: exact modular transform forward + inverse must give back the input (multiplier + cache).
//! - CACHE: fill a buffer with a hash of the index, read back in scattered order.
//!
//! Load shapes: INT = light, max boost clock (the classic CO failure point), BURST = load/idle
//! transitions, FMA = heavy current (droop), NTT/CACHE = L2/L3 traffic.

use std::arch::x86_64::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Kind {
    Scalar,
    Bursty,
    Fma256,
    Fma512,
    NttL2,
    NttL3,
    CacheL2,
    CacheL3,
    /// Sparse wake-ups: sleep 20..800 ms, then one verified INT unit (C-state exit transitions).
    Idle,
    /// Nothing runs at all: true system idle (handled by the sequencer, not by worker threads).
    Rest,
    /// y-cruncher stress tester, build optimised for this CPU (falls back to NTT-L2 if absent).
    YcNative,
    /// y-cruncher AVX2 build.
    YcAvx2,
    /// Prime95 torture, SSE path, small FFT (falls back to INT if absent).
    P95Sse,
    /// Prime95 torture, AVX2/FMA3 path, small FFT.
    P95Avx2,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Scalar => "INT",
            Kind::Bursty => "BURST",
            Kind::Fma256 => "FMA256",
            Kind::Fma512 => "FMA512",
            Kind::NttL2 => "NTT-L2",
            Kind::NttL3 => "NTT-L3",
            Kind::CacheL2 => "CACHE-L2",
            Kind::CacheL3 => "CACHE-L3",
            Kind::Idle => "IDLE",
            Kind::Rest => "REST",
            Kind::YcNative => "Y-CRUNCHER",
            Kind::YcAvx2 => "Y-CRUNCHER-AVX2",
            Kind::P95Sse => "PRIME95-SSE",
            Kind::P95Avx2 => "PRIME95-AVX2",
        }
    }
}

pub const NSEEDS: usize = 64;
const SCALAR_ITERS: u32 = 400_000;
const FMA_STEPS: u32 = 50_000;

#[inline(always)]
pub fn splitmix(x: u64) -> u64 {
    let mut z = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

pub fn seed_of(i: usize) -> u64 {
    splitmix(0xC0FF_EE00_D15E_A5E5 ^ (i as u64).wrapping_mul(0x0100_0000_01B3))
}

const fn make_sbox() -> [u64; 256] {
    let mut t = [0u64; 256];
    let mut x: u64 = 0x243F_6A88_85A3_08D3;
    let mut i = 0;
    while i < 256 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        t[i] = x;
        i += 1;
    }
    t
}
static SBOX: [u64; 256] = make_sbox();

/// Light integer load: ALU, 64x64->128 multiply, L1 table lookups.
#[inline(never)]
pub fn scalar_kernel(seed: u64) -> u64 {
    let seed = std::hint::black_box(seed);
    let mut a = seed ^ 0x9E37_79B9_7F4A_7C15;
    let mut b = seed.wrapping_mul(0xBF58_476D_1CE4_E5B9) | 1;
    let mut c = seed.rotate_left(17) ^ 0x94D0_49BB_1331_11EB;
    let mut d = !seed;
    for i in 0..SCALAR_ITERS {
        a = a.wrapping_add(b).rotate_left(23) ^ i as u64;
        b = (b ^ c).wrapping_mul(0x2545_F491_4F6C_DD1D);
        c = c.wrapping_add(d.rotate_right(11)) ^ SBOX[(a >> 56) as usize];
        let m = (a as u128) * ((d | 1) as u128);
        d = ((m >> 64) as u64) ^ (m as u64) ^ b;
    }
    a ^ b.rotate_left(7) ^ c.rotate_left(19) ^ d.rotate_left(41)
}

fn init_lanes(seed: u64, n: usize) -> Vec<f64> {
    let mut s = seed;
    (0..n)
        .map(|_| {
            s = splitmix(s);
            0.1 + 0.8 * ((s >> 11) as f64 * (1.0 / 9_007_199_254_740_992.0))
        })
        .collect()
}

fn fold_bits(vals: &[f64]) -> u64 {
    vals.iter()
        .fold(0u64, |h, v| (h ^ v.to_bits()).rotate_left(5).wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

/// Heavy FP: 12 independent chaotic logistic-map chains (x = r*x*(1-x)) on 256-bit FMA.
/// Chaotic = any bit error grows instead of fading out.
#[target_feature(enable = "avx2,fma")]
unsafe fn fma256_impl(seed: u64) -> u64 {
    let init = init_lanes(seed, 48);
    let r = _mm256_set1_pd(3.98);
    let mut v = [_mm256_setzero_pd(); 12];
    for k in 0..12 {
        v[k] = _mm256_loadu_pd(init.as_ptr().add(4 * k));
    }
    for _ in 0..FMA_STEPS {
        for k in 0..12 {
            let t = _mm256_mul_pd(r, v[k]);
            v[k] = _mm256_fnmadd_pd(t, v[k], t);
        }
    }
    let mut out = [0f64; 48];
    for k in 0..12 {
        _mm256_storeu_pd(out.as_mut_ptr().add(4 * k), v[k]);
    }
    fold_bits(&out)
}

#[target_feature(enable = "avx512f")]
unsafe fn fma512_impl(seed: u64) -> u64 {
    let init = init_lanes(seed, 96);
    let r = _mm512_set1_pd(3.98);
    let mut v = [_mm512_setzero_pd(); 12];
    for k in 0..12 {
        v[k] = _mm512_loadu_pd(init.as_ptr().add(8 * k));
    }
    for _ in 0..FMA_STEPS {
        for k in 0..12 {
            let t = _mm512_mul_pd(r, v[k]);
            v[k] = _mm512_fnmadd_pd(t, v[k], t);
        }
    }
    let mut out = [0f64; 96];
    for k in 0..12 {
        _mm512_storeu_pd(out.as_mut_ptr().add(8 * k), v[k]);
    }
    fold_bits(&out)
}

pub struct Golden {
    pub scalar: Vec<u64>,
    pub fma256: Vec<u64>,
    pub fma512: Vec<u64>,
    pub avx512: bool,
}

impl Golden {
    pub fn compute() -> Golden {
        let avx512 = is_x86_feature_detected!("avx512f");
        let scalar = (0..NSEEDS).map(|i| scalar_kernel(seed_of(i))).collect();
        let fma256 = (0..NSEEDS).map(|i| unsafe { fma256_impl(seed_of(i)) }).collect();
        let fma512 = if avx512 {
            (0..NSEEDS).map(|i| unsafe { fma512_impl(seed_of(i)) }).collect()
        } else {
            Vec::new()
        };
        Golden { scalar, fma256, fma512, avx512 }
    }

    pub fn same_as(&self, o: &Golden) -> bool {
        self.scalar == o.scalar && self.fma256 == o.fma256 && self.fma512 == o.fma512
    }
}

// ---------------- NTT over the Goldilocks prime p = 2^64 - 2^32 + 1 ----------------

const P: u64 = 0xFFFF_FFFF_0000_0001;
const EPS: u64 = 0xFFFF_FFFF;

#[inline(always)]
fn reduce128(x: u128) -> u64 {
    let lo = x as u64;
    let hi = (x >> 64) as u64;
    let hi_hi = hi >> 32;
    let hi_lo = hi & EPS;
    let (mut t0, borrow) = lo.overflowing_sub(hi_hi);
    if borrow {
        t0 = t0.wrapping_sub(EPS);
    }
    let t1 = hi_lo * EPS;
    let (mut r, carry) = t0.overflowing_add(t1);
    if carry {
        r = r.wrapping_add(EPS);
    }
    if r >= P {
        r - P
    } else {
        r
    }
}

#[inline(always)]
fn mulm(a: u64, b: u64) -> u64 {
    reduce128(a as u128 * b as u128)
}

#[inline(always)]
fn addm(a: u64, b: u64) -> u64 {
    let (s, c) = a.overflowing_add(b);
    if c || s >= P {
        s.wrapping_sub(P)
    } else {
        s
    }
}

#[inline(always)]
fn subm(a: u64, b: u64) -> u64 {
    if a >= b {
        a - b
    } else {
        a.wrapping_sub(b).wrapping_add(P)
    }
}

fn powm(mut b: u64, mut e: u64) -> u64 {
    let mut r = 1u64;
    while e > 0 {
        if e & 1 == 1 {
            r = mulm(r, b);
        }
        b = mulm(b, b);
        e >>= 1;
    }
    r
}

pub struct Ntt {
    data: Vec<u64>,
    orig: Vec<u64>,
    tw: Vec<u64>,
    itw: Vec<u64>,
    rev: Vec<u32>,
    n_inv: u64,
    rng: u64,
}

fn transform(a: &mut [u64], tw: &[u64], rev: &[u32]) {
    let n = a.len();
    for i in 0..n {
        let j = rev[i] as usize;
        if i < j {
            a.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let half = len / 2;
        let step = n / len;
        for start in (0..n).step_by(len) {
            let (lo, hi) = a[start..start + len].split_at_mut(half);
            for j in 0..half {
                let w = tw[j * step];
                let u = lo[j];
                let v = mulm(hi[j], w);
                lo[j] = addm(u, v);
                hi[j] = subm(u, v);
            }
        }
        len <<= 1;
    }
}

impl Ntt {
    pub fn new(log_n: u32, seed: u64) -> Ntt {
        let n = 1usize << log_n;
        // 7 generates the multiplicative group, so w has order exactly n.
        let w = powm(7, (P - 1) >> log_n);
        assert_eq!(powm(w, (n / 2) as u64), P - 1, "bad root of unity");
        let wi = powm(w, P - 2);
        let mut tw = Vec::with_capacity(n / 2);
        let mut itw = Vec::with_capacity(n / 2);
        let (mut x, mut y) = (1u64, 1u64);
        for _ in 0..n / 2 {
            tw.push(x);
            itw.push(y);
            x = mulm(x, w);
            y = mulm(y, wi);
        }
        let rev = (0..n as u32).map(|i| i.reverse_bits() >> (32 - log_n)).collect();
        Ntt {
            data: vec![0; n],
            orig: vec![0; n],
            tw,
            itw,
            rev,
            n_inv: powm(n as u64, P - 2),
            rng: seed | 1,
        }
    }

    pub fn unit(&mut self) -> Result<(), String> {
        for x in self.orig.iter_mut() {
            self.rng = splitmix(self.rng);
            *x = self.rng % P;
        }
        self.data.copy_from_slice(&self.orig);
        transform(&mut self.data, &self.tw, &self.rev);
        transform(&mut self.data, &self.itw, &self.rev);
        for (i, (&x, &o)) in self.data.iter().zip(self.orig.iter()).enumerate() {
            if mulm(x, self.n_inv) != o {
                return Err(crate::tr!("NTT: ошибка вычислений (элемент {i})", "NTT: computation error (element {i})"));
            }
        }
        Ok(())
    }
}

pub struct CacheBuf {
    buf: Vec<u64>,
    seed: u64,
}

impl CacheBuf {
    /// `n` must be a power of two.
    pub fn new(n: usize, seed: u64) -> CacheBuf {
        CacheBuf { buf: vec![0; n], seed }
    }

    pub fn unit(&mut self) -> Result<(), String> {
        self.seed = splitmix(self.seed);
        let s = self.seed;
        let n = self.buf.len();
        let mask = n - 1;
        for (i, x) in self.buf.iter_mut().enumerate() {
            *x = splitmix(i as u64 ^ s);
        }
        std::hint::black_box(&mut self.buf);
        let stride = (n / 2 + 0x9E3B) | 1; // odd => visits every index once
        let mut idx = 0usize;
        for _ in 0..n {
            idx = (idx + stride) & mask;
            if self.buf[idx] != splitmix(idx as u64 ^ s) {
                return Err(crate::tr!("CACHE: повреждены данные в памяти/кэше (индекс {idx})", "CACHE: corrupted data in memory/cache (index {idx})"));
            }
        }
        Ok(())
    }
}

pub enum KState {
    Scalar,
    Bursty { rng: u64 },
    Fma256,
    Fma512,
    Ntt(Box<Ntt>),
    Cache(Box<CacheBuf>),
    Idle { rng: u64 },
}

impl KState {
    pub fn new(kind: Kind, seed: u64, avx512: bool) -> KState {
        match kind {
            Kind::Scalar | Kind::P95Sse | Kind::P95Avx2 => KState::Scalar,
            Kind::Bursty => KState::Bursty { rng: seed | 1 },
            Kind::Fma256 => KState::Fma256,
            Kind::Fma512 if avx512 => KState::Fma512,
            Kind::Fma512 => KState::Fma256,
            Kind::NttL2 | Kind::YcNative | Kind::YcAvx2 => KState::Ntt(Box::new(Ntt::new(14, seed))), // ~450 KB working set
            Kind::NttL3 => KState::Ntt(Box::new(Ntt::new(19, seed))), // ~14 MB working set
            Kind::CacheL2 => KState::Cache(Box::new(CacheBuf::new(1 << 16, seed))), // 512 KB
            Kind::CacheL3 => KState::Cache(Box::new(CacheBuf::new(1 << 21, seed))), // 16 MB
            Kind::Idle | Kind::Rest => KState::Idle { rng: seed | 1 },
        }
    }

    /// Do one verified unit of work. Returns how many units to count.
    pub fn unit(&mut self, g: &Golden, k: u64, stop: &AtomicBool) -> Result<u64, String> {
        let i = (k as usize) % NSEEDS;
        match self {
            KState::Scalar => {
                if scalar_kernel(seed_of(i)) != g.scalar[i] {
                    return Err(crate::tr!("INT: неверный результат вычислений (набор {i})", "INT: wrong computation result (set {i})"));
                }
                Ok(1)
            }
            KState::Fma256 => {
                if unsafe { fma256_impl(seed_of(i)) } != g.fma256[i] {
                    return Err(crate::tr!("FMA256: неверный результат вычислений (набор {i})", "FMA256: wrong computation result (set {i})"));
                }
                Ok(1)
            }
            KState::Fma512 => {
                if unsafe { fma512_impl(seed_of(i)) } != g.fma512[i] {
                    return Err(crate::tr!("FMA512: неверный результат вычислений (набор {i})", "FMA512: wrong computation result (set {i})"));
                }
                Ok(1)
            }
            KState::Ntt(n) => n.unit().map(|_| 1),
            KState::Cache(c) => c.unit().map(|_| 1),
            KState::Idle { rng } => {
                *rng = splitmix(*rng);
                let pause = 20 + *rng % 780;
                let t = Instant::now();
                while t.elapsed() < Duration::from_millis(pause) && !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(pause.min(100)));
                }
                if scalar_kernel(seed_of(i)) != g.scalar[i] {
                    return Err(crate::tr!("IDLE: неверный результат после пробуждения (набор {i})", "IDLE: wrong result after wake-up (set {i})"));
                }
                Ok(1)
            }
            KState::Bursty { rng } => {
                *rng = splitmix(*rng);
                let burst = Duration::from_millis(1 + *rng % 40);
                let pause = Duration::from_millis(1 + (*rng >> 20) % 60);
                let t = Instant::now();
                let mut n = 0u64;
                let mut j = i;
                while t.elapsed() < burst {
                    if scalar_kernel(seed_of(j)) != g.scalar[j] {
                        return Err(crate::tr!("BURST: неверный результат вычислений (набор {j})", "BURST: wrong computation result (set {j})"));
                    }
                    j = (j + 1) % NSEEDS;
                    n += 1;
                }
                if !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(pause);
                }
                Ok(n)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ntt_roundtrip() {
        let mut n = Ntt::new(10, 42);
        for _ in 0..5 {
            n.unit().unwrap();
        }
    }

    #[test]
    fn ntt_detects_corruption() {
        let mut n = Ntt::new(8, 7);
        for x in n.orig.iter_mut() {
            n.rng = splitmix(n.rng);
            *x = n.rng % P;
        }
        n.data.copy_from_slice(&n.orig);
        transform(&mut n.data, &n.tw, &n.rev);
        n.data[17] ^= 1 << 40; // simulated bit flip
        transform(&mut n.data, &n.itw, &n.rev);
        let bad = n.data.iter().zip(n.orig.iter()).filter(|(&x, &o)| mulm(x, n.n_inv) != o).count();
        assert!(bad > 0);
    }

    #[test]
    fn modular_arith() {
        assert_eq!(mulm(P - 1, P - 1), 1);
        assert_eq!(addm(P - 1, 2), 1);
        assert_eq!(subm(0, 1), P - 1);
        assert_eq!(reduce128(P as u128), 0);
        assert_eq!(reduce128(u128::MAX), (u128::MAX % P as u128) as u64);
        for i in 0..1000u64 {
            let a = splitmix(i) % P;
            let b = splitmix(i + 99) % P;
            assert_eq!(mulm(a, b) as u128, (a as u128 * b as u128) % P as u128);
        }
    }

    #[test]
    fn golden_deterministic() {
        let a = Golden::compute();
        let b = Golden::compute();
        assert!(a.same_as(&b));
        // chaotic chains must not collapse to a constant
        assert_ne!(a.fma256[0], a.fma256[1]);
    }

    #[test]
    fn cache_roundtrip() {
        let mut c = CacheBuf::new(1 << 12, 5);
        c.unit().unwrap();
    }
}
