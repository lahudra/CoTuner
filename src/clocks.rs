//! Raphael T0 clocks. Sample scalar, y-cruncher and all-core FMA workloads separately.
use crate::{smu::Smu, sys};
use serde::{Deserialize, Serialize};
use std::time::Instant;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Clocks {
    pub core: f64,
    pub effective: f64,
    pub peak: f64,
}

impl Clocks {
    pub fn large_gap(self) -> bool {
        self.effective < self.core * 0.98
    }

    pub fn regressed(self, base: Self) -> bool {
        // Compare like-for-like under load. CoreCOF assumes nominal 100 MHz BCLK.
        // A ratio relative to CO 0 cancels a fixed BCLK error.
        self.effective / self.core < (base.effective / base.core) * 0.99
    }
}

/// Package energy across the same steady load as the throughput measurement.
#[derive(Default)]
pub struct PackageMeter {
    first: Option<(Instant, u32)>,
    last: Option<(Instant, u32)>,
}

impl PackageMeter {
    pub fn read(&mut self, smu: &Smu) {
        if let Some(counter) = smu.read_msr(0xc001_029b) {
            let sample = (Instant::now(), counter as u32);
            self.first.get_or_insert(sample);
            self.last = Some(sample);
        }
    }

    pub fn watts(self, smu: &Smu, window: f64) -> Option<f64> {
        let (start, from) = self.first?;
        let (end, to) = self.last?;
        let secs = end.duration_since(start).as_secs_f64();
        if secs < window * 0.8 { return None; }
        package_watts(from, to, secs, smu.read_msr(0xc001_0299)?)
    }
}

fn package_watts(from: u32, to: u32, secs: f64, units: u64) -> Option<f64> {
    // AMD ESU encodes joules per tick as 2^-ESU. The package counter wraps at 32 bits.
    let esu = (units >> 8) & 31;
    let watts = to.wrapping_sub(from) as f64 / (1u64 << esu) as f64 / secs;
    (esu != 0 && (1.0..=500.0).contains(&watts)).then_some(watts)
}

#[derive(Default)]
pub struct Meter {
    prev: Option<(Instant, u64, u64)>,
    samples: Vec<(f64, f64)>,
    window: f64,
    elapsed: f64,
    cycles: u64,
    vids: Vec<(f64, u8)>,
}

impl Meter {
    pub fn read(&mut self, smu: &Smu, lp: usize) {
        let Some(mask) = sys::pin_thread(lp) else { return };
        let status = smu.read_msr(0xc001_0293);
        let mperf = smu.read_msr(0xc000_00e7);
        let before = Instant::now();
        let aperf = smu.read_msr(0xc000_00e8);
        let now = before + before.elapsed() / 2;
        sys::restore_affinity(mask);
        if let (Some(s), Some(m), Some(a)) = (status, mperf, aperf) {
            self.record(now, s, m, a);
        }
    }

    fn record(&mut self, now: Instant, status: u64, mperf: u64, aperf: u64) {
        let Some((start, m, a)) = self.prev.replace((now, mperf, aperf)) else { return };
        let dt = now.duration_since(start).as_secs_f64();
        self.window += dt;
        let dfs = (status >> 8) & 63;
        if dfs == 0 || mperf <= m || aperf <= a || !(0.05..=0.5).contains(&dt) {
            return;
        }
        let core = 200.0 * (status & 255) as f64 / dfs as f64;
        let effective = (aperf - a) as f64 / (dt * 1e6);
        if (500.0..=8000.0).contains(&core) && (500.0..=8000.0).contains(&effective) {
            self.elapsed += dt;
            self.cycles += aperf - a;
            self.samples.push((core, effective));
            // MSRC001_0293 CurCpuVid [21:14], as in LibreHardwareMonitor Amd17Cpu.
            // Compare codes on this CPU only. Never substitute package Vcore.
            let vid = (status >> 14) as u8;
            if vid != 0 && vid != u8::MAX {
                self.vids.push((core, vid));
            }
        }
    }

    pub fn vid(&self) -> Option<u8> {
        let mut codes: Vec<_> = self.vids.iter().map(|s| s.1).collect();
        let n = codes.len();
        if n < 8 || n != self.samples.len() {
            return None;
        }
        let mut freq: Vec<_> = self.vids.iter().map(|s| s.0).collect();
        freq.sort_by(f64::total_cmp);
        codes.sort_unstable();
        // Reject shifting boost plateaus and noisy voltage requests.
        (freq[n * 9 / 10] - freq[n / 10] <= 25.0
            && codes[n * 9 / 10] - codes[n / 10] <= 2).then_some(codes[n / 2])
    }

    pub fn finish_window(self, expected: f64) -> Option<Clocks> {
        if self.elapsed < expected * 0.8 { return None; }
        self.finish()
    }

    pub fn finish(self) -> Option<Clocks> {
        let n = self.samples.len();
        if n < 5 || self.elapsed < 0.8 * self.window {
            return None;
        }
        let (mut core, mut effective): (Vec<_>, Vec<_>) = self.samples.into_iter().unzip();
        core.sort_by(f64::total_cmp);
        effective.sort_by(f64::total_cmp);
        // Sustained high clock (p90), insensitive to a single lucky sample.
        Some(Clocks { core: core[n / 2], effective: self.cycles as f64 / (self.elapsed * 1e6), peak: effective[(n - 1) * 9 / 10] })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn vid_needs_consistent_samples() {
        let read = |values: &[u64]| {
            let mut m = Meter::default();
            let start = Instant::now();
            for (i, &v) in values.iter().enumerate() {
                let i = i as u64;
                m.record(start + std::time::Duration::from_millis(i * 100),
                    (v << 14) | (8 << 8) | 210, i * 370_000_000, i * 524_800_000);
            }
            m.vid()
        };
        assert_eq!(read(&[50; 12]), Some(50));
        assert_eq!(read(&[0; 12]), None);
        assert_eq!(read(&[255; 12]), None);
        assert_eq!(read(&[50; 5]), None);
        assert_eq!(read(&[50,50,50,50,50,50,55,55,55,55,55]), None);
    }

    #[test]
    fn sustained_frequency_includes_slow_intervals() {
        let mut meter = Meter::default();
        let start = Instant::now();
        let mut elapsed = 0;
        let mut cycles = 0;
        for ms in [0,100,100,100,100,200] {
            elapsed += ms;
            cycles += ms * if ms == 200 { 4_800_000 } else { 5_250_000 };
            meter.record(start + std::time::Duration::from_millis(elapsed),
                8 << 8 | 210, elapsed * 3_700_000, cycles);
        }
        let k = meter.finish().unwrap();
        assert!((k.effective - 5100.0).abs() < 0.01);
        assert_eq!(k.peak, 5250.0);
        assert!(k.large_gap());
    }

    #[test]
    fn tracks_non_default_boost_and_fractional_effective_clock() {
        let mut meter = Meter::default();
        let start = Instant::now();
        for i in 0..=10 {
            meter.record(start + std::time::Duration::from_millis(i*100),
                8 << 8 | 196, i*370_000_000, i*489_975_000);
        }
        let clocks = meter.finish_window(1.0).unwrap();
        assert_eq!(clocks.core, 4900.0);
        assert!((clocks.effective - 4899.75).abs() < 0.001);
    }

    #[test]
    fn incomplete_window_rejected() {
        let mut meter = Meter::default();
        let start = Instant::now();
        for i in [0,1,2,3,4,5,15] {
            meter.record(start + std::time::Duration::from_millis(i * 100),
                8 << 8 | 210, i * 370_000_000, i * 524_800_000);
        }
        assert!(meter.finish().is_none());
    }

    #[test]
    fn raphael_t0() {
        let mut meter = Meter::default();
        let start = Instant::now();
        for i in 0..11 {
            meter.record(start + std::time::Duration::from_millis(i * 100), 8 << 8 | 210, i * 370_000_000, i * 524_800_000);
        }
        let stock = meter.finish().unwrap();
        assert_eq!(stock.core, 5250.0);
        assert!(!stock.large_gap());
        assert!(Clocks { effective: 5100.0, ..stock }.large_gap());
        assert!((stock.effective - 5248.0).abs() < 0.1);
        assert!(!Clocks { effective: 5240.0, ..stock }.regressed(stock));
        assert!(Clocks { effective: 5150.0, ..stock }.regressed(stock));
        assert!(Clocks { core: 5400.0, ..stock }.regressed(stock));
        assert!(!Clocks { peak: 5100.0, ..stock }.regressed(stock));
        assert!(!Clocks { core: 5000.0, effective: 4998.0, ..stock }.regressed(stock));
    }

    #[test]
    fn energy_wrap_and_missing_or_implausible_measurements() {
        assert_eq!(package_watts(u32::MAX - 65535, 65536, 2.0, 10 << 8), Some(64.0));
        assert_eq!(package_watts(0, 0, 1.0, 16 << 8), None);
        assert_eq!(package_watts(0, 100, 1.0, 0), None);
        assert_eq!(package_watts(100, 10, 1.0, 16 << 8), None);
    }

    #[test]
    fn rejects_bad_samples() {
        let mut meter = Meter::default();
        let start = Instant::now();
        for i in 0..12 {
            meter.record(start + std::time::Duration::from_millis(i * 100), 210, i, i * 524_800_000);
        }
        assert!(meter.finish().is_none());
    }
}
