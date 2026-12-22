//! Runs one stress segment: N pinned worker threads, a supervisor that watches errors,
//! hangs, Ctrl+C and measures throughput after warm-up.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::sys;
use crate::work::{Golden, KState, Kind};

#[derive(Clone, Debug)]
pub struct SegSpec {
    pub kind: Kind,
    pub lps: Vec<usize>,
    pub secs: f64,
}

#[derive(Debug, Default)]
pub struct SegResult {
    /// (logical processor, message)
    pub error: Option<(usize, String)>,
    /// Verified work units per second (all threads, after warm-up).
    pub rate: f64,
    pub aborted: bool,
}

struct Shared {
    stop: AtomicBool,
    err: Mutex<Option<(usize, String)>>,
    counters: Vec<AtomicU64>,
    ready: AtomicUsize,
}

impl Shared {
    fn fail(&self, lp: usize, m: String) {
        let mut e = self.err.lock().unwrap();
        if e.is_none() {
            *e = Some((lp, m));
        }
        self.stop.store(true, SeqCst);
    }
}

const HANG_SECS: u64 = 25;

pub fn run(spec: &SegSpec, golden: &Arc<Golden>, seed: u64, mut tick: impl FnMut(f64)) -> SegResult {
    let n = spec.lps.len();
    let sh = Arc::new(Shared {
        stop: AtomicBool::new(false),
        err: Mutex::new(None),
        counters: (0..n).map(|_| AtomicU64::new(0)).collect(),
        ready: AtomicUsize::new(0),
    });
    let avx512 = golden.avx512;
    let mut handles = Vec::with_capacity(n);
    for (i, &lp) in spec.lps.iter().enumerate() {
        let sh = sh.clone();
        let g = golden.clone();
        let kind = spec.kind;
        handles.push(std::thread::spawn(move || {
            if sys::pin_thread(lp).is_none() {
                sh.fail(lp, crate::tr!("не удалось закрепить поток на CPU {lp}", "cannot pin worker to CPU {lp}"));
                sh.ready.fetch_add(1, SeqCst);
                return;
            }
            let st = catch_unwind(AssertUnwindSafe(|| KState::new(kind, seed ^ ((lp as u64) << 40), avx512)));
            let mut st = match st {
                Ok(s) => s,
                Err(_) => {
                    sh.fail(lp, crate::tr!("сбой при подготовке теста", "failure while preparing the test"));
                    sh.ready.fetch_add(1, SeqCst);
                    return;
                }
            };
            sh.ready.fetch_add(1, SeqCst);
            let mut k = (lp as u64).wrapping_mul(7919);
            while !sh.stop.load(Relaxed) {
                match catch_unwind(AssertUnwindSafe(|| st.unit(&g, k, &sh.stop))) {
                    Ok(Ok(units)) => {
                        sh.counters[i].fetch_add(units, Relaxed);
                    }
                    Ok(Err(m)) => {
                        sh.fail(lp, m);
                        break;
                    }
                    Err(_) => {
                        sh.fail(lp, crate::tr!("аварийное завершение потока (повреждение данных)", "thread crashed (data corruption)"));
                        break;
                    }
                }
                k = k.wrapping_add(1);
            }
        }));
    }

    let t_ready = Instant::now();
    while sh.ready.load(SeqCst) < n && t_ready.elapsed().as_secs() < 30 {
        std::thread::sleep(Duration::from_millis(5));
    }

    let mut res = SegResult::default();
    let t0 = Instant::now();
    let warm = (spec.secs * 0.2).min(1.5);
    let mut warm_mark: Option<(f64, u64)> = None;
    let mut last = vec![0u64; n];
    let mut last_change = vec![Instant::now(); n];
    loop {
        std::thread::sleep(Duration::from_millis(100));
        let el = t0.elapsed().as_secs_f64();
        if sys::aborted() {
            res.aborted = true;
            break;
        }
        if sh.err.lock().unwrap().is_some() {
            break;
        }
        let total: u64 = sh.counters.iter().map(|c| c.load(Relaxed)).sum();
        if warm_mark.is_none() && el >= warm {
            warm_mark = Some((el, total));
        }
        for i in 0..n {
            let c = sh.counters[i].load(Relaxed);
            if c != last[i] {
                last[i] = c;
                last_change[i] = Instant::now();
            } else if last_change[i].elapsed().as_secs() > HANG_SECS {
                sh.fail(spec.lps[i], crate::tr!("поток завис (нет прогресса {HANG_SECS} с)", "thread hung (no progress for {HANG_SECS} s)"));
            }
        }
        if el >= spec.secs {
            let (wel, wtot) = warm_mark.unwrap_or((0.0, 0));
            res.rate = (total - wtot) as f64 / (el - wel).max(1e-3);
            break;
        }
        tick(el);
    }
    sh.stop.store(true, SeqCst);
    // Join, but never wait forever on a hung worker.
    let deadline = Instant::now() + Duration::from_secs(10);
    for h in handles {
        while !h.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if h.is_finished() {
            let _ = h.join();
        }
    }
    res.error = sh.err.lock().unwrap().take();
    res
}
