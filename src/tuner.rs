//! The tuning pipeline.
//!
//! 1. Calibrate   — stock single-thread speed of every core (CO 0).
//! 2. Check PBO response at a shallow offset.
//! 3. Screen each core separately through -10 with built-in workloads.
//! 4. Refine each limit and run a full individual confirmation.
//! 5. Rank offsets by single and multi-thread throughput before full profile validation.
//! 6. Compare the validated profile against CO 0.
//!
//! Every risky step is journaled to disk first. After a BSOD/reboot the logon task resumes and the
//! value that was under test is recorded as unstable. SMU changes are volatile, so a reboot always
//! returns the PC to the BIOS settings.

use std::cell::RefCell;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

mod alignment;
mod benchmark;
use crate::clocks::{Clocks, Meter};
use crate::runner::{self, SegSpec};
use crate::{say, sayl, tr};

/// Bilingual line into a report string.
macro_rules! wl {
    ($s:expr, $ru:literal, $en:literal $(, $a:expr)* $(,)?) => {{
        let _ = writeln!($s, "{}", tr!($ru, $en $(, $a)*));
    }};
}
use crate::smu::Smu;
use crate::state::*;
use crate::topo::Topology;
use crate::ui::{self, fmt_secs, B, C, D, G, R, X, Y};
use crate::work::{splitmix, Golden, Kind};
use crate::{sys, whea};

const COARSE_STEP: i32 = 5;
/// Single-thread slowdown that counts as clock stretching.
const STRETCH: f64 = 0.02;
const MAX_VALIDATE_ROUNDS: u32 = 15;
pub enum Hw {
    Real(Smu),
    /// Simulation without hardware access: fake limits, injected errors and crashes.
    Sim { vals: RefCell<Vec<i32>>, limits: Vec<i32>, vlimits: Vec<i32> },
}

pub struct Ctx {
    pub hw: Hw,
    pub topo: Topology,
    pub golden: Arc<Golden>,
    pub dir: PathBuf,
    pub cpu: String,
    /// y-cruncher, if available: used for the YC segments (else they run our NTT kernel).
    pub yc: Option<crate::ycruncher::YCruncher>,
    /// Prime95, if available: used for the P95 segments (else they run our INT kernel).
    pub p95: Option<crate::prime95::Prime95>,
}

pub enum Stop {
    Abort,
    Fatal(String),
}

impl From<String> for Stop {
    fn from(s: String) -> Stop {
        Stop::Fatal(s)
    }
}

type Res<T> = Result<T, Stop>;

impl Ctx {
    pub fn is_sim(&self) -> bool {
        matches!(self.hw, Hw::Sim { .. })
    }
    pub fn n(&self) -> usize {
        self.topo.cores.len()
    }
    pub fn get(&self, c: usize) -> Result<i32, String> {
        match &self.hw {
            Hw::Real(s) => {
                let k = &self.topo.cores[c];
                s.get_co(k.ccd, k.slot)
            }
            Hw::Sim { vals, .. } => Ok(vals.borrow()[c]),
        }
    }
    pub fn set(&self, c: usize, v: i32) -> Result<(), String> {
        match &self.hw {
            Hw::Real(s) => {
                let k = &self.topo.cores[c];
                let r = s.set_co(k.ccd, k.slot, v);
                ui::log_only(&format!("SMU set core {c} (ccd {} slot {}) = {v}: {:?}", k.ccd, k.slot, r));
                r
            }
            Hw::Sim { vals, .. } => {
                vals.borrow_mut()[c] = v;
                Ok(())
            }
        }
    }
    pub fn get_all(&self) -> Result<Vec<i32>, String> {
        (0..self.n()).map(|c| self.get(c)).collect()
    }
    fn verify_isolated(&self, c: usize, value: i32) -> Result<(), String> {
        let k = &self.topo.cores[c];
        let actual = self.get_all()?;
        ui::log_only(&format!("CO readback core {c} CCD{} slot {} LP{} APIC{}: {actual:?}", k.ccd, k.slot, k.lps[0], k.apic[0]));
        if actual.iter().enumerate().any(|(i, &v)| v != if i == c { value } else { 0 }) {
            return Err(tr!("Ожидался CO {value} только на ядре {c}, прочитано {actual:?}",
                           "Expected CO {value} only on core {c}, read {actual:?}"));
        }
        Ok(())
    }
    pub fn set_all(&self, v: &[i32]) -> Result<(), String> {
        for (c, &x) in v.iter().enumerate() {
            self.set(c, x)?;
        }
        Ok(())
    }
    fn sim_limit(&self, c: usize) -> Option<i32> {
        match &self.hw {
            Hw::Sim { limits, .. } => Some(limits[c]),
            _ => None,
        }
    }
    fn sim_vlimit(&self, c: usize) -> Option<i32> {
        match &self.hw {
            Hw::Sim { vlimits, .. } => Some(vlimits[c]),
            _ => None,
        }
    }
    /// CPU temperature (Tctl), real hardware only.
    pub fn temp(&self) -> Option<f64> {
        match &self.hw {
            Hw::Real(s) => s.tctl().ok(),
            Hw::Sim { .. } => None,
        }
    }
    fn heavy(&self) -> Kind {
        if self.golden.avx512 {
            Kind::Fma512
        } else {
            Kind::Fma256
        }
    }
}

// ---------------------------------------------------------------- recipes

type Plan = Vec<(SegSpec, Option<usize>)>;

const PRIME_CONFIRM_SECS: f64 = 65.0;

/// Mixed single-core test: light max-boost load, transitions, heavy FMA, cache traffic, SMT.
pub fn core_recipe(ctx: &Ctx, c: usize, total: f64) -> Plan {
    let core = &ctx.topo.cores[c];
    let one = vec![core.lps[0]];
    let both = core.lps.clone();
    // Load share 0.70, idle share 0.30: the first real run passed -45 under every load
    // and then crashed within a minute of plain idle.
    let mix = [
        (Kind::Scalar, false, 0.07),
        (Kind::P95Sse, false, 0.12),
        (Kind::YcNative, false, 0.10),
        (Kind::Rest, false, 0.10),
        (Kind::Bursty, false, 0.10),
        (Kind::Fma256, false, 0.03),
        (Kind::Idle, true, 0.10),
        (Kind::NttL2, true, 0.05),
        (Kind::YcAvx2, true, 0.06),
        (Kind::P95Avx2, false, 0.03),
        (Kind::CacheL3, false, 0.03),
        (ctx.heavy(), true, 0.04),
        (Kind::Rest, false, 0.10),
        (Kind::CacheL2, true, 0.02),
        (Kind::Scalar, true, 0.05),
    ];
    let cycles = (total / 120.0).round().max(1.0);
    let cyc = total / cycles;
    let mut plan = Vec::new();
    for cycle in 0..cycles as usize {
        for (kind, two, f) in mix {
            // Restarting Prime95 each cycle discards unfinished FFT self-tests.
            let secs = if ctx.p95.is_some() && matches!(kind, Kind::P95Sse | Kind::P95Avx2) {
                if cycle != 0 { continue; }
                (total * f).max(PRIME_CONFIRM_SECS)
            } else {
                cyc * f
            };
            let lps = if kind == Kind::Rest { Vec::new() } else if two { both.clone() } else { one.clone() };
            plan.push((SegSpec { kind, lps, secs }, Some(c)));
        }
    }
    plan
}

/// Whole-CPU validation: every core alone at max boost, all-core heavy, idle transitions.
pub fn validate_recipe(ctx: &Ctx, total: f64) -> Plan {
    let n = ctx.n() as f64;
    let cycles = (total / 300.0).round().max(1.0);
    let cyc = total / cycles;
    let all = ctx.topo.all_lps();
    let firsts = ctx.topo.first_lps();
    let order = ctx.topo.test_order();
    let mut plan = Vec::new();
    for _ in 0..cycles as usize {
        for &c in &order {
            let core = &ctx.topo.cores[c];
            plan.push((SegSpec { kind: Kind::Scalar, lps: vec![core.lps[0]], secs: cyc * 0.30 / n }, Some(c)));
            plan.push((SegSpec { kind: Kind::Bursty, lps: vec![core.lps[0]], secs: cyc * 0.14 / n }, Some(c)));
        }
        plan.push((SegSpec { kind: Kind::NttL2, lps: all.clone(), secs: cyc * 0.18 }, None));
        plan.push((SegSpec { kind: ctx.heavy(), lps: all.clone(), secs: cyc * 0.14 }, None));
        plan.push((SegSpec { kind: Kind::Bursty, lps: firsts.clone(), secs: cyc * 0.12 }, None));
        // L2-sized on purpose: all cores x 16 MB would spill into DRAM and blame RAM/EXPO issues on CO.
        plan.push((SegSpec { kind: Kind::CacheL2, lps: all.clone(), secs: cyc * 0.06 }, None));
        plan.push((SegSpec { kind: Kind::Scalar, lps: all.clone(), secs: cyc * 0.06 }, None));
        plan.push((SegSpec { kind: Kind::Rest, lps: Vec::new(), secs: cyc * 0.20 }, None));
        plan.push((SegSpec { kind: Kind::YcNative, lps: all.clone(), secs: cyc * 0.12 }, None));
        plan.push((SegSpec { kind: Kind::Idle, lps: all.clone(), secs: cyc * 0.15 }, None));
        plan.push((SegSpec { kind: Kind::YcAvx2, lps: firsts.clone(), secs: cyc * 0.06 }, None));
        plan.push((SegSpec { kind: Kind::P95Sse, lps: firsts.clone(), secs: cyc * 0.08 }, None));
    }
    // The shares above add up to more than 1: scale so the plan really lasts `total`.
    let sum: f64 = plan.iter().map(|(s, _)| s.secs).sum();
    for (s, _) in plan.iter_mut() {
        s.secs *= total / sum;
    }
    plan
}

/// All cores lowered together: mostly true idle and sparse wake-ups, with short light loads.
pub fn idle_recipe(ctx: &Ctx, total: f64) -> Plan {
    let cycles = (total / 120.0).round().max(1.0);
    let cyc = total / cycles;
    let all = ctx.topo.all_lps();
    let firsts = ctx.topo.first_lps();
    let mut plan = Vec::new();
    for k in 0..cycles as usize {
        let core = &ctx.topo.cores[k % ctx.n()];
        plan.push((SegSpec { kind: Kind::Rest, lps: Vec::new(), secs: cyc * 0.35 }, None));
        plan.push((SegSpec { kind: Kind::Idle, lps: all.clone(), secs: cyc * 0.30 }, None));
        plan.push((SegSpec { kind: Kind::Bursty, lps: firsts.clone(), secs: cyc * 0.10 }, None));
        plan.push((SegSpec { kind: Kind::Rest, lps: Vec::new(), secs: cyc * 0.15 }, None));
        plan.push((SegSpec { kind: Kind::Scalar, lps: vec![core.lps[0]], secs: cyc * 0.10 }, Some(k % ctx.n())));
    }
    plan
}

// ---------------------------------------------------------------- execution

#[derive(Default)]
pub struct SeqOut {
    pub fail: Option<(Option<usize>, String)>,
    pub aborted: bool,
    /// Rate of the first single-thread INT segment.
    pub perf: Option<f64>,
    watts: Option<f64>,
    pub clocks: Option<Clocks>,
    pub vid: Option<u8>,
    shared: Option<(f64, Vec<Clocks>)>,
    p95_passed: [bool; 2],
}

fn whea_failure(ctx: &Ctx, start: Instant) -> Result<Option<(Option<usize>, String)>, String> {
    if ctx.is_sim() { return Ok(None); }
    let events = whea::query(start.elapsed().as_millis() as u64 + 3000)?;
    Ok(events.iter().find(|e| whea::relevant(e.id)).map(|e| {
        let core = e.apic.and_then(|id| ctx.topo.core_of_apic(id));
        (core, format!("WHEA {} · {} · APIC {:?}", e.id, e.time, e.apic))
    }))
}

pub fn run_seq(
    ctx: &Ctx,
    label: &str,
    plan: &Plan,
    gap: f64,
    on_seg: &mut dyn FnMut(Option<usize>) -> Result<(), String>,
    sim: &dyn Fn(Option<usize>) -> Option<String>,
) -> Result<SeqOut, String> {
    let total: f64 = plan.iter().map(|(s, _)| s.secs + gap).sum();
    let mut done = 0.0;
    let mut out = SeqOut::default();
    for (i, (spec, core)) in plan.iter().enumerate() {
        on_seg(*core)?;
        ui::log_only(&format!("seg {}/{} {} {} lps={:?} {:.1}s", i + 1, plan.len(), label, spec.kind.name(), spec.lps, spec.secs));
        let t0 = Instant::now();
        let seed = splitmix(sys::now_unix() ^ (i as u64).wrapping_mul(0x9E37));
        let measure = spec.kind == Kind::Scalar && spec.lps.len() == 1 && out.perf.is_none();
        let mut meter = Meter::default();
        let mut package = crate::clocks::PackageMeter::default();
        let warm = (spec.secs * 0.2).min(1.5);
        let mut meters: Vec<_> = if spec.kind == Kind::Fma256 && spec.lps.len() > 1
            && spec.lps == ctx.topo.all_lps() && !ctx.is_sim() {
            ctx.topo.first_lps().into_iter().map(|lp| (lp, Meter::default())).collect()
        } else { Vec::new() };
        let external_tick = |el: f64| {
            if spec.lps.len() == 1 && el >= warm {
                if let Hw::Real(smu) = &ctx.hw { meter.read(smu, spec.lps[0]); }
            }
            ui::progress(&tr!(
                "  {D}{label} │ {:<8} {}T │ {:>3.0}% из {}{X}", "  {D}{label} │ {:<8} {}T │ {:>3.0}% of {}{X}",
                spec.kind.name(),
                spec.lps.len(),
                (100.0 * (done + el) / total).min(100.0),
                fmt_secs(total)
            ));
        };
        let r = if spec.kind == Kind::Rest {
            let t = Instant::now();
            while t.elapsed().as_secs_f64() < spec.secs && !sys::aborted() {
                sys::sleep_abortable(1.0f64.min(spec.secs - t.elapsed().as_secs_f64()));
                let el = t.elapsed().as_secs_f64();
                ui::progress(&tr!(
                    "  {D}{label} │ простой     │ {:>3.0}% из {}{X}", "  {D}{label} │ idle        │ {:>3.0}% of {}{X}",
                    (100.0 * (done + el) / total).min(100.0),
                    fmt_secs(total)
                ));
            }
            runner::SegResult { aborted: sys::aborted(), ..Default::default() }
        } else if let (Some(p), true) = (&ctx.p95, matches!(spec.kind, Kind::P95Sse | Kind::P95Avx2)) {
            let mode = if spec.kind == Kind::P95Sse { crate::prime95::Mode::Sse } else { crate::prime95::Mode::Avx2 };
            let r = p.run(mode, &spec.lps, spec.secs, seed, external_tick)?;
            if !r.aborted && r.error.is_none() {
                out.p95_passed[usize::from(spec.kind == Kind::P95Avx2)] |= r.passed > 0;
                sayl!("  {} · завершено самотестов: {}", "  {} · completed self-tests: {}", spec.kind.name(), r.passed);
            }
            let lp = if spec.lps.len() <= 2 { spec.lps[0] } else { usize::MAX };
            runner::SegResult { error: r.error.map(|m| (lp, m)), rate: r.passed as f64 / spec.secs, aborted: r.aborted }
        } else if let (Some(yc), true) = (&ctx.yc, matches!(spec.kind, Kind::YcNative | Kind::YcAvx2)) {
            let build = if spec.kind == Kind::YcNative { crate::ycruncher::Build::Native } else { crate::ycruncher::Build::Avx2 };
            let y = yc.run(build, &spec.lps, spec.secs, external_tick);
            if !y.aborted && y.error.is_none() && y.passed == 0 {
                return Err(tr!("y-cruncher не завершил ни одного теста", "y-cruncher did not finish a test"));
            }
            // One y-cruncher error line does not say which thread failed: blame a core only if it ran on one.
            let lp = if spec.lps.len() <= 2 { spec.lps[0] } else { usize::MAX };
            runner::SegResult { error: y.error.map(|m| (lp, m)), rate: y.passed as f64 / spec.secs, aborted: y.aborted }
        } else {
            runner::run(spec, &ctx.golden, seed, |el| {
            if el >= warm {
                if let Hw::Real(smu) = &ctx.hw {
                    if measure || !meters.is_empty() { package.read(smu); }
                    if measure { meter.read(smu, spec.lps[0]); }
                    for (lp,m) in &mut meters { m.read(smu,*lp); }
                }
            }
            ui::progress(&tr!(
                "  {D}{label} │ {:<8} {}T │ {:>3.0}% из {}{X}", "  {D}{label} │ {:<8} {}T │ {:>3.0}% of {}{X}",
                spec.kind.name(),
                spec.lps.len(),
                (100.0 * (done + el) / total).min(100.0),
                fmt_secs(total)
            ));
        })
        };
        done += spec.secs;
        ui::log_only(&format!(
            "  -> rate {:.3}/s err={:?} aborted={} in {:.1}s",
            r.rate,
            r.error,
            r.aborted,
            t0.elapsed().as_secs_f64()
        ));
        if r.aborted {
            out.aborted = true;
            return Ok(out);
        }
        if let Some((lp, msg)) = r.error {
            out.fail = Some((ctx.topo.core_of_lp(lp).or(*core), format!("{} — {msg}", spec.kind.name())));
            return Ok(out);
        }
        if measure || !meters.is_empty() {
            if let Hw::Real(smu) = &ctx.hw {
                out.watts = package.watts(smu, spec.secs - warm);
            }
        }
        if ctx.is_sim() && spec.kind == Kind::Fma256 {
            out.shared = Some((r.rate, Vec::new()));
        }
        if !meters.is_empty() {
            let clocks: Option<Vec<_>> = meters.into_iter().map(|(_,m)| m.finish_window(spec.secs-warm)).collect();
            if let Some(rows) = clocks {
                let mhz = rows.iter().map(|k| format!("{:.2}/{:.2}", k.core, k.effective)).collect::<Vec<_>>().join("  ");
                say!("  FMA Core/T0 MHz · {mhz} · {:.1} u/s",r.rate);
                out.shared = Some((r.rate,rows));
            }
        }
        if measure {
            out.perf = Some(r.rate);
            out.vid = meter.vid();
            out.clocks = meter.finish_window(spec.secs-warm);
            if let Some(k) = out.clocks {
                sayl!("  Core {:.2} · T0 Effective {:.2} · P90 {:.2} МГц", "  Core {:.2} · T0 Effective {:.2} · P90 {:.2} MHz", k.core, k.effective, k.peak);
            }
        } else if spec.lps.len() == 1 && !ctx.is_sim() && (
            (ctx.yc.is_some() && matches!(spec.kind, Kind::YcNative | Kind::YcAvx2))
            || (ctx.p95.is_some() && matches!(spec.kind, Kind::P95Sse | Kind::P95Avx2))
        ) {
            let name = spec.kind.name();
            if let Some(k) = meter.finish_window(spec.secs-warm) {
                sayl!("  {name} · Core медиана {:.2} · T0 Effective ср. {:.2} · P90 {:.2} МГц",
                      "  {name} · Core median {:.2} · T0 Effective avg {:.2} · P90 {:.2} MHz", k.core, k.effective, k.peak);
            } else {
                sayl!("  {name} · недостаточно показаний T0", "  {name} · insufficient T0 samples");
            }
        }
        if let Some(failure) = whea_failure(ctx, t0)? {
            out.fail = Some(failure);
            return Ok(out);
        }
        if let Some(m) = sim(*core) {
            out.fail = Some((*core, m));
            return Ok(out);
        }
        sys::sleep_abortable(gap);
        done += gap;
        if sys::aborted() {
            out.aborted = true;
            return Ok(out);
        }
    }
    Ok(out)
}

/// Throughput of one load; Err = instability (core, message).
fn bench(ctx: &Ctx, kind: Kind, lps: Vec<usize>, secs: f64, label: &str) -> Res<Result<f64, (Option<usize>, String)>> {
    Ok(bench_t(ctx, kind, lps, secs, label)?.map(|(r, _)| r))
}

/// Like bench, plus the average temperature over the second half of the run.
fn bench_t(ctx: &Ctx, kind: Kind, lps: Vec<usize>, secs: f64, label: &str) -> Res<Result<(f64, Option<f64>), (Option<usize>, String)>> {
    let started = Instant::now();
    let spec = SegSpec { kind, lps, secs };
    let (mut tsum, mut tn, mut last) = (0.0f64, 0u32, -1.0f64);
    let r = runner::run(&spec, &ctx.golden, splitmix(sys::now_unix()), |el| {
        ui::progress(&format!("  {D}{label} │ {:<8} {}T │ {:>3.0}%{X}", kind.name(), spec.lps.len(), 100.0 * el / secs));
        if el >= secs * 0.5 && el - last >= 0.5 {
            last = el;
            if let Some(t) = ctx.temp() {
                tsum += t;
                tn += 1;
            }
        }
    });
    let temp = (tn > 0).then(|| tsum / tn as f64);
    ui::log_only(&format!(
        "bench {label} {} lps={:?} {secs:.1}s -> rate {:.1}/s temp {:?} err={:?}",
        kind.name(),
        spec.lps,
        r.rate,
        temp.map(|t| (t * 10.0).round() / 10.0),
        r.error
    ));
    if r.aborted {
        return Err(Stop::Abort);
    }
    if let Some((lp, m)) = r.error {
        return Ok(Err((ctx.topo.core_of_lp(lp), format!("{} — {m}", kind.name()))));
    }
    if let Some(failure) = whea_failure(ctx, started)? {
        return Ok(Err(failure));
    }
    if !r.rate.is_finite() || r.rate <= 0.0 {
        return Err(Stop::Fatal(tr!("Недостоверный замер скорости", "Invalid throughput measurement")));
    }
    Ok(Ok((r.rate, temp)))
}

fn journal(st: &mut State, path: &Path, kind: RunKind) -> Result<(), String> {
    st.running = Some(Running { kind, boot: sys::boot_time(), started: sys::now_unix() });
    st.save(path)
}

// ---------------------------------------------------------------- search logic

pub fn next_test(ct: &CoreTune, floor: i32) -> (Phase, i32) {
    let step = (ct.last_pass - COARSE_STEP).max(floor);
    match ct.phase {
        Phase::Coarse if ct.last_pass <= floor => (Phase::Confirm, ct.last_pass),
        Phase::Coarse if ct.fail_at.is_none_or(|bad| step > bad) => (Phase::Coarse, step),
        Phase::Coarse | Phase::Fine => {
            let lo = ct.fail_at.unwrap_or(floor - 1);
            let hi = ct.last_pass;
            if hi - lo <= 1 {
                (Phase::Confirm, hi)
            } else {
                (Phase::Fine, lo + (hi - lo) / 2)
            }
        }
        Phase::Confirm | Phase::Done => (Phase::Confirm, ct.last_pass),
    }
}

pub fn apply_outcome(ct: &mut CoreTune, floor: i32, phase: Phase, v: i32, ok: bool, note: String, perf: Option<f64>) {
    ct.history.push(Attempt { value: v, phase, ok, note, perf });
    match (phase, ok) {
        (Phase::Coarse, true) => {
            ct.last_pass = ct.last_pass.min(v);
            if v <= floor {
                ct.phase = Phase::Confirm;
            }
        }
        (Phase::Coarse, false) | (Phase::Fine, false) => {
            let f = ct.fail_at.map_or(v, |f| f.max(v));
            ct.fail_at = Some(f);
            ct.phase = if ct.last_pass - f > 1 { Phase::Fine } else { Phase::Confirm };
        }
        (Phase::Fine, true) => {
            ct.last_pass = ct.last_pass.min(v);
            if ct.fail_at.map_or(true, |f| ct.last_pass - f <= 1) {
                ct.phase = Phase::Confirm;
            }
        }
        (Phase::Confirm, true) => {
            ct.limit = Some(v);
            ct.phase = Phase::Done;
        }
        (Phase::Confirm, false) => {
            ct.confirm_fails += 1;
            if v >= 0 {
                ct.limit = Some(0);
                ct.unstable_at_zero = true;
                ct.phase = Phase::Done;
            } else {
                ct.fail_at = Some(v);
                ct.last_pass = v + 1;
                ct.phase = Phase::Confirm;
            }
        }
        (Phase::Done, _) => {}
    }
}

fn bump(st: &mut State, core: Option<usize>, why: &str) {
    let Some(p) = st.profile.as_mut() else { return };
    match core {
        Some(c) if p[c] < 0 => {
            p[c] = (p[c] + 1).min(0);
            st.cores[c].validate_fails += 1;
            sayl!("  {R}✗ ядро {c}: {why}{X} → CO ядра {c} теперь {:+}", "  {R}✗ core {c}: {why}{X} → CO of core {c} is now {:+}", p[c]);
        }
        _ => {
            for x in p.iter_mut() {
                *x = (*x + 1).min(0);
            }
            sayl!("  {R}✗ {why}{X} → ядро не определить, всем ядрам +1", "  {R}✗ {why}{X} → core unknown, +1 to all cores");
        }
    }
}

// ---------------------------------------------------------------- stages

fn resolve_journal(st: &mut State, path: &Path) -> Res<()> {
    let Some(r) = st.running.take() else { return Ok(()) };
    let how = if sys::same_boot(r.boot) {
        ui::l("программа аварийно закрылась", "the program crashed")
    } else {
        ui::l("система упала / перезагрузилась", "the system crashed / rebooted")
    };
    st.crashes += 1;
    sayl!("{Y}⚠ Прошлый тест не завершился: {how}.{X}", "{Y}⚠ The previous test did not finish: {how}.{X}");
    match r.kind {
        RunKind::Calibrate => {
            st.save(path)?;
            return Err(Stop::Fatal(tr!(
                "сбой во время калибровки на стоке (все CO = 0): {how}. Это нестабильность без андервольта — \
                 проверь RAM/EXPO, температуры и настройки BIOS, потом запускай подбор заново (cotuner reset).",
                "failure during stock calibration (all CO = 0): {how}. This is instability without any undervolt: \
                 check RAM/EXPO, temperatures and BIOS settings, then start tuning again (cotuner reset)."
            )));
        }
        RunKind::PboCheck => {
            st.warnings.push(tr!("Проверка PBO (все ядра с пробным CO) упала: какое-то ядро слабое, поиск это учтёт.", "The PBO check (all cores with trial CO) crashed: some core is weak, the search will account for it."));
            st.stage = Stage::Screen;
        }
        RunKind::CoreTest { core, value, phase } => {
            sayl!("  → ядро {core}, CO {value:+}: записываю как нестабильное", "  → core {core}, CO {value:+}: recorded as unstable");
            apply_outcome(&mut st.cores[core], st.floor, phase, value, false, tr!("краш ({how})", "crash ({how})"), None);
        }
        RunKind::Benchmark { core, value } => {
            if let Err(e) = benchmark::reject(st, core, value, how) {
                st.save(path)?;
                return Err(e);
            }
        }
        RunKind::Validate { core } => bump(st, core, &tr!("краш при общей проверке ({how})", "crash during the all-core check ({how})")),
        RunKind::GroupProbe { cores, value } => {
            if cores.iter().any(|&c| c >= st.cores.len() || next_test(&st.cores[c], st.floor) != (Phase::Coarse,value)) {
                return Err(Stop::Fatal("Invalid group probe journal".into()));
            }
            for c in cores {
                apply_outcome(&mut st.cores[c], st.floor, Phase::Coarse, value, false,
                    tr!("сбой групповой пробы ({how})", "group probe interrupted ({how})"), None);
            }
        }
        RunKind::Alignment => {
            st.align = false;
            st.stage = Stage::Validate;
            st.warnings.push(tr!("Voltage Alignment прерван, повторная проверка исходного профиля", "Voltage Alignment interrupted, rechecking prior profile"));
        }
        RunKind::FinalBench if alignment::rollback(st) => st.stage = Stage::Validate,
        RunKind::FinalBench => {
            bump(st, None, &tr!("краш при финальном замере ({how})", "crash during the final measurement ({how})"));
            st.stage = Stage::Validate;
        }
    }
    st.save(path)?;
    let limit = 4 * st.cores.len() as u32 + 6;
    if st.crashes > limit {
        return Err(Stop::Fatal(tr!("слишком много крашей ({}) — останавливаюсь, чтобы не мучить систему", "too many crashes ({}), stopping so as not to torture the system", st.crashes)));
    }
    Ok(())
}

fn scalar(ctx: &Ctx, c: usize, secs: f64) -> Plan {
    vec![(SegSpec { kind: Kind::Scalar, lps: vec![ctx.topo.cores[c].lps[0]], secs }, Some(c))]
}

fn check_prime_confirmation(c: usize, out: &SeqOut) -> Res<()> {
    if out.fail.is_none() && !out.p95_passed.iter().all(|&ok| ok) {
        let mode = if !out.p95_passed[0] { "SSE" } else { "AVX2" };
        return Err(Stop::Fatal(tr!(
            "Ядро {c} · Prime95 {mode} не завершил самотест. CO не подтверждён. Повтори через «Продолжить».",
            "Core {c} · no completed Prime95 {mode} self-test. CO unconfirmed. Retry with Resume."
        )));
    }
    Ok(())
}

fn run_core(ctx: &Ctx, c: usize, plan: &Plan, gap: f64) -> Res<SeqOut> {
    let out = run_seq(ctx, &tr!("ядро {c}", "core {c}"), plan, gap, &mut |_| Ok(()), &|_| None)?;
    if out.aborted {
        return Err(Stop::Abort);
    }
    if let Some((Some(other), ref msg)) = out.fail {
        if other != c {
            return Err(Stop::Fatal(tr!("Ошибка другого ядра {other}: {msg}", "Error on another core {other}: {msg}")));
        }
    }
    if ctx.p95.is_some() && plan.iter().any(|(s, _)| matches!(s.kind, Kind::P95Sse | Kind::P95Avx2)) {
        check_prime_confirmation(c, &out)?;
    }
    Ok(out)
}

// Recheck under the same pinned load. Never let a faster sample hide a computation error.
fn check_speed(ctx: &Ctx, ct: &CoreTune, secs: f64, mut out: SeqOut) -> Res<SeqOut> {
    let c = ct.idx;
    for attempt in 0..2 {
        if out.fail.is_some() || ctx.is_sim() {
            break;
        }
        let missing = ct.baseline.is_none() || out.clocks.is_none();
        let slowdown = out.perf.unwrap_or_default() < ct.base_perf.unwrap_or_default() * (1.0 - STRETCH);
        let clock_drop = out.clocks.is_some_and(|now| {
            now.large_gap() || ct.baseline.is_some_and(|base| now.regressed(base))
        });
        if !missing && !slowdown && !clock_drop {
            break;
        }
        if attempt == 0 {
            sayl!("  {Y}Перепроверяю скорость и T0 ядра {c}{X}", "  {Y}Rechecking speed and T0 of core {c}{X}");
            out = run_core(ctx, c, &scalar(ctx, c, secs), 0.0)?;
        } else if missing {
            return Err(Stop::Fatal(tr!("Пропали показания частоты ядра {c}", "Lost clock readings on core {c}")));
        } else {
            out.fail = Some((Some(c), tr!("повторная просадка скорости или T0 (возможен clock stretching)", "repeated speed or T0 drop (possible clock stretching)")));
        }
    }
    Ok(out)
}

fn calibrate(ctx: &Ctx, st: &mut State, path: &Path) -> Res<()> {
    let started = Instant::now();
    let d = st.preset.dur();
    sayl!("{B}Этап 1/6 — калибровка при CO 0{X}", "{B}Stage 1/6, CO 0 calibration{X}");
    ctx.set_all(&vec![0; ctx.n()])?;
    journal(st, path, RunKind::Calibrate)?;
    let mut stock_vid = Vec::with_capacity(ctx.n());
    for c in 0..ctx.n() {
        let stock = scalar(ctx, c, d.perf + 1.0);
        let mut out = run_core(ctx, c, &stock, 0.0)?;
        if !ctx.is_sim() && out.fail.is_none() && out.clocks.is_none_or(|k| k.large_gap()) {
            out = run_core(ctx, c, &stock, 0.0)?;
        }
        if let Some((_, m)) = out.fail {
            return Err(Stop::Fatal(tr!("Ошибка при CO 0 на ядре {c}: {m}", "CO 0 failure on core {c}: {m}")));
        }
        if !ctx.is_sim() && out.perf.unwrap_or_default() <= 0.0 {
            return Err(Stop::Fatal(tr!("Нет замера скорости ядра {c}", "Missing throughput on core {c}")));
        }
        if out.clocks.is_some_and(|k| k.large_gap()) {
            return Err(Stop::Fatal(tr!("Ядро {c}: T0 ниже Core Clock более чем на 2% уже при CO 0. Проверь фоновые задачи, температуру и буст.",
                "Core {c}: T0 is over 2% below Core Clock at CO 0. Check background load, temperature and boost.")));
        }
        st.cores[c].base_perf = out.perf;
        st.cores[c].baseline = out.clocks;
        stock_vid.push(out.vid);
        if !ctx.is_sim() && out.clocks.is_none() {
            return Err(Stop::Fatal(tr!("Нет надёжного замера T0 ядра {c} при CO 0", "No reliable stock T0 reading on core {c}")));
        }
    }
    if !ctx.is_sim() {
        let stock = shared_check(ctx,st,&(0..ctx.n()).collect::<Vec<_>>(),true)?;
        if let Some((_,why)) = stock.fail { return Err(Stop::Fatal(format!("CO 0 · {why}"))); }
        st.shared_baseline = stock.shared;
        map_probe(ctx, st, path, &stock_vid)?;
    }
    st.running = None;
    st.active_secs += started.elapsed().as_secs_f64();
    st.stage = Stage::PboCheck;
    st.save(path)?;
    Ok(())
}

/// Probe the map. A positive offset may lower boost, but the response can be inconclusive.
fn map_probe(ctx: &Ctx, st: &mut State, path: &Path, stock_vid: &[Option<u8>]) -> Res<()> {
    let d = st.preset.dur();
    sayl!("  {D}Проверка карты ядер · скорость и VID при CO 0 и +30{X}", "  {D}Core map check · throughput and VID at CO 0 and +30{X}");
    let mut reacted = Vec::new();
    for (c, &base_vid) in stock_vid.iter().enumerate() {
        ctx.set(c, 30)?;
        ctx.verify_isolated(c, 30)?;
        let out = run_core(ctx, c, &scalar(ctx, c, d.perf + 1.0), 0.0)?;
        ctx.verify_isolated(c, 30)?;
        ctx.set(c, 0)?;
        if let Some((_, m)) = out.fail {
            return Err(Stop::Fatal(tr!("Ядро {c}: ошибка при +30 ({m})", "Core {c}: error at +30 ({m})")));
        }
        let rate = out.perf.filter(|r| r.is_finite() && *r > 0.0)
            .ok_or_else(|| Stop::Fatal(tr!("Недостоверный замер скорости", "Invalid throughput measurement")))?;
        if let (Some(a), Some(b)) = (base_vid, out.vid) {
            sayl!("  Ядро {c} · VID 0 → +30: {a} → {b}", "  Core {c} · VID 0 → +30: {a} → {b}");
        }
        let base = st.cores[c].base_perf.unwrap_or(rate).max(1e-9);
        let delta = rate / base - 1.0;
        if delta < -0.015 {
            reacted.push(c);
        }
        sayl!("  ядро {c}: {:+.1}% при CO +30", "  core {c}: {:+.1}% at CO +30", delta * 100.0);
    }
    let n = ctx.n();
    let msg = if reacted.len() == n {
        tr!("{G}На всех ядрах видна реакция скорости на CO +30{X}", "{G}All cores showed a throughput response at CO +30{X}")
    } else if reacted.is_empty() {
        tr!("{D}+30 не влияет на частоту на стоке — проверка неоднозначна, полагаюсь на фьюзы процессора{X}", "{D}+30 does not change the clock at stock: the check is inconclusive, relying on the CPU fuses{X}")
    } else {
        let w = tr!(
            "При +30 скорость снизилась более чем на 1,5% на ядрах {:?}. Для остальных карта основана на фьюзах.",
            "Throughput fell by over 1.5% at +30 on cores {:?}. Other slots rely on the fuse map.",
            reacted
        );
        st.warnings.push(w.clone());
        format!("{Y}{w}{X}")
    };
    say!("  {msg}");
    st.save(path)?;
    Ok(())
}

fn pbo_check(ctx: &Ctx, st: &mut State, path: &Path, interactive: bool) -> Res<()> {
    let d = st.preset.dur();
    let n = ctx.n();
    let started = Instant::now();
    let offset = st.floor.max(-5);
    sayl!("{B}Этап 2/6 — проверка, что Curve Optimizer реально работает{X} (все ядра: CO 0 против {offset})", "{B}Stage 2/6, checking that Curve Optimizer really works{X} (all cores: CO 0 vs {offset})");
    journal(st, path, RunKind::PboCheck)?;
    let all = ctx.topo.all_lps();
    let (zero, probe) = (vec![0; n], vec![offset; n]);
    let (mut s0, mut s1) = (0.0, 0.0);
    let mut failed = None;
    'outer: for _ in 0..2 {
        for (vals, acc) in [(&zero, &mut s0), (&probe, &mut s1)] {
            ctx.set_all(vals)?;
            match bench(ctx, ctx.heavy(), all.clone(), d.bench, ui::l("проверка PBO", "PBO check"))? {
                Ok(r) => *acc += r,
                Err((_, m)) if vals == &zero => {
                    return Err(Stop::Fatal(tr!("Ошибка при CO 0: {m}", "Failure at CO 0: {m}")));
                }
                Err(e) => {
                    failed = Some(e);
                    break 'outer;
                }
            }
        }
    }
    ctx.set_all(&zero)?;
    st.active_secs += started.elapsed().as_secs_f64();
    st.running = None;
    if let Some((_, m)) = failed {
        sayl!("  {Y}ошибка при CO {offset} на всех ядрах ({m}) — значит есть слабое ядро, поиск это учтёт{X}", "  {Y}error at CO {offset} on all cores ({m}): there is a weak core, the search will account for it{X}");
        st.warnings.push(tr!("При проверке PBO на {offset} была ошибка: как минимум одно ядро слабое.", "The PBO check at {offset} had an error: at least one core is weak."));
    } else {
        let gain = s1 / s0.max(1e-9) - 1.0;
        st.pbo_gain = Some(gain);
        sayl!("  нагрузка на все ядра: CO 0 → {:.0}, CO {offset} → {:.0} ед/с ({}{:+.1}%{X})", "  all-core load: CO 0 → {:.0}, CO {offset} → {:.0} u/s ({}{:+.1}%{X})", s0 / 2.0, s1 / 2.0, if gain > 0.005 { G } else { Y }, gain * 100.0);
        if gain < 0.005 && !ctx.is_sim() {
            let w = ui::l(
                "CO почти не влияет на скорость. Возможно, PBO выключен в BIOS (нужно Enabled/Advanced), \
                 или процессор упирается не в питание. Проверь настройки PBO перед продолжением.",
                "CO barely affects speed. PBO may be disabled in BIOS (needs Enabled/Advanced), \
                 or the CPU is not power-limited. Check PBO settings before continuing.",
            );
            say!("  {Y}⚠ {w}{X}");
            st.warnings.push(w.into());
            if interactive {
                let a = sys::ask(ui::l("  Продолжить всё равно? [Enter — да, n — стоп]: ", "  Continue anyway? [Enter yes, n stop]: "));
                if a.eq_ignore_ascii_case("n") {
                    st.save(path)?;
                    return Err(Stop::Fatal(tr!("остановлено: проверь PBO в BIOS и запусти снова (cotuner resume)", "stopped: check PBO in BIOS and run again (cotuner resume)")));
                }
            }
        }
    }
    st.stage = Stage::Screen;
    st.save(path)?;
    Ok(())
}

fn print_board(st: &State) {
    let done = st.cores.iter().filter(|c| c.phase == Phase::Done).count();
    sayl!(
        "{D}── готово ядер: {done}/{} · крашей: {} · время тестов: {} ──{X}", "{D}── cores done: {done}/{} · crashes: {} · test time: {} ──{X}",
        st.cores.len(),
        st.crashes,
        fmt_secs(st.active_secs)
    );
    for ct in &st.cores {
        let hist: String = ct
            .history
            .iter()
            .map(|a| format!("{}{:+}{X} ", if a.ok { G } else { R }, a.value))
            .collect();
        let tail = match (ct.phase, ct.limit) {
            (Phase::Done, Some(l)) => tr!("{G}{B}предел {l:+}{X}", "{G}{B}limit {l:+}{X}"),
            (p, _) => p.ru().to_string(),
        };
        sayl!("  ядро {} (слот {}): {hist}→ {tail}", "  core {} (slot {}): {hist}→ {tail}", ct.idx, ct.slot);
    }
}

fn basic_recipe(lps: &[usize], c: usize, secs: f64) -> Plan {
    let one = vec![lps[0]];
    [
        (Kind::Scalar, one.clone(), 0.35),
        (Kind::Bursty, one, 0.25),
        (Kind::Fma256, lps.to_vec(), 0.20),
        (Kind::Rest, Vec::new(), 0.10),
        (Kind::Idle, lps.to_vec(), 0.10),
    ].into_iter().map(|(kind, lps, share)| (SegSpec { kind, lps, secs: secs * share }, Some(c))).collect()
}

fn core_test(ctx: &Ctx, st: &mut State, path: &Path, c: usize, phase: Phase, v: i32) -> Res<()> {
    let d = st.preset.dur();
    let mut plan = if phase == Phase::Confirm {
        core_recipe(ctx, c, d.confirm)
    } else {
        let secs = if phase == Phase::Coarse { d.coarse } else { d.fine };
        basic_recipe(&ctx.topo.cores[c].lps, c, secs)
    };
    let est: f64 = plan.iter().map(|(s, _)| s.secs + d.gap).sum();
    sayl!("{C}▶ ядро {c}{X}: CO {B}{v:+}{X} — {} (~{})", "{C}▶ core {c}{X}: CO {B}{v:+}{X}, {} (~{})", phase.ru(), fmt_secs(est));
    journal(st, path, RunKind::CoreTest { core: c, value: v, phase })?;
    // Isolate the candidate. The complete profile gets a separate idle and load test.
    ctx.set(c, v)?;
    ctx.verify_isolated(c, v)?;
    let t0 = Instant::now();
    // Both recipes begin with a pinned scalar probe. Reject a repeatable loss
    // before starting the remaining loads, especially external confirmation tools.
    let rest = plan.split_off(1);
    let mut out = run_core(ctx, c, &plan, d.gap)?;
    if ctx.sim_limit(c).is_some_and(|limit| v < limit) {
        out.fail = Some((Some(c), tr!("[SIM] ошибка вычислений", "[SIM] computation error")));
    }
    let mut out = check_speed(ctx, &st.cores[c], d.perf, out)?;
    if out.fail.is_none() {
        out.fail = run_core(ctx, c, &rest, d.gap)?.fail;
    }
    ctx.verify_isolated(c, v)?;
    ctx.set(c, 0)?;
    st.active_secs += t0.elapsed().as_secs_f64();
    st.running = None;
    let ok = out.fail.is_none();
    let note = out.fail.map(|(_, m)| m).unwrap_or_default();
    if ok {
        sayl!("  {G}✓ CO {v:+} прошёл тест{X}", "  {G}✓ CO {v:+} passed{X}");
    } else {
        say!("  {R}✗ CO {v:+}: {note}{X}");
    }
    apply_outcome(&mut st.cores[c], st.floor, phase, v, ok, note, out.perf);
    if phase == Phase::Confirm {
        st.cores[c].prime_confirmed = ok && ctx.p95.is_some();
    }
    st.save(path)?;
    Ok(())
}

// Keep every tested offset active through the single-thread boost probes and
// shared load transitions. No candidate gets a pass before the entire round ends.
fn coarse_batch(cores: &[CoreTune], order: &[usize], floor: i32) -> Option<(i32, Vec<usize>)> {
    let next = |c: usize| next_test(&cores[c], floor);
    let v = order
        .iter()
        .map(|&c| next(c))
        .filter(|x| x.0 == Phase::Coarse)
        .map(|x| x.1)
        .max()?;
    Some((
        v,
        order
            .iter()
            .copied()
            .filter(|&c| next(c) == (Phase::Coarse, v))
            .collect(),
    ))
}

fn shared_recipe(first: Vec<usize>, all: Vec<usize>, secs: f64) -> Plan {
    [
        (Kind::Bursty, first.clone(), 0.20),
        (Kind::Rest, vec![], 0.10),
        (Kind::NttL2, all.clone(), 0.20),
        (Kind::Idle, all, 0.10),
        (Kind::Bursty, first, 0.20),
    ]
    .into_iter()
    .map(|(kind, lps, share)| {
        (
            SegSpec {
                kind,
                lps,
                secs: secs * share,
            },
            None,
        )
    })
    .collect()
}

// Compare ratios under the same workload. Lower boost under all-core FMA
// than under single-thread INT is normal.
fn shared_drop(now: Clocks, base: Clocks) -> bool {
    now.effective / now.core < (base.effective / base.core) * (1.0 - STRETCH)
}

fn shared_check(ctx: &Ctx, st: &State, cores: &[usize], stock: bool) -> Res<SeqOut> {
    let d = st.preset.dur();
    let plan = vec![(
        SegSpec {
            kind: Kind::Fma256,
            lps: ctx.topo.all_lps(),
            secs: d.coarse * 0.2,
        },
        None,
    )];
    let mut prior = None;
    for attempt in 0..2 {
        let mut out = run_seq(ctx, "FMA", &plan, d.gap, &mut |_| Ok(()), &|_| None)?;
        if out.aborted {
            return Err(Stop::Abort);
        }
        if out.fail.is_some() || ctx.is_sim() {
            return Ok(out);
        }
        let Some((rate, rows)) = out.shared.as_ref().filter(|(r, v)| *r > 0.0 && v.len() == ctx.n()) else {
            if attempt == 0 {
                continue;
            }
            return Err(Stop::Fatal(tr!(
                "Неполные данные T0 под общей нагрузкой",
                "Incomplete T0 readings under combined load"
            )));
        };
        let (bad, slow) = if stock {
            (cores.iter().copied().find(|&c| rows[c].large_gap()), false)
        } else {
            let Some((speed, base)) = st.shared_baseline.as_ref().filter(|(_, v)| v.len() == rows.len()) else {
                return Err(Stop::Fatal("Missing CO 0 FMA baseline".into()));
            };
            (
                cores.iter().copied().find(|&c| shared_drop(rows[c], base[c])),
                *rate < speed * (1.0 - STRETCH),
            )
        };
        if bad.is_none() && !slow {
            return Ok(out);
        }
        if attempt == 0 {
            prior = Some((bad, slow));
            sayl!(
                "  Перепроверяю просадку под общей нагрузкой",
                "  Rechecking combined load regression"
            );
            continue;
        }
        let same = prior.is_some_and(|(c, _)| bad.is_some() && bad == c);
        if !same && !(slow && prior.is_some_and(|(_, s)| s)) {
            return Err(Stop::Fatal(tr!(
                "Замеры FMA расходятся. Проверь фоновую нагрузку.",
                "Inconsistent FMA samples. Check background tasks."
            )));
        }
        out.fail = Some((
            if same { bad } else { None },
            tr!(
                "Повторная просадка T0 или скорости FMA",
                "Repeated T0 or FMA throughput drop"
            ),
        ));
        return Ok(out);
    }
    unreachable!()
}

fn group_probe(ctx: &Ctx, st: &mut State, path: &Path, v: i32, batch: Vec<usize>) -> Res<()> {
    let d = st.preset.dur();
    let mut cores = Vec::new();
    for c in batch {
        if benchmark::advance(ctx, st, path, c, Phase::Coarse, v)? {
            cores.push(c);
        }
    }
    if cores.is_empty() {
        return Ok(());
    }
    let mut profile = vec![0; ctx.n()];
    for &c in &cores {
        profile[c] = v;
    }
    sayl!(
        "  Проба CO {v:+} · ядра {cores:?} · T0 и совместная нагрузка",
        "  Trial CO {v:+} · cores {cores:?} · T0 and combined load"
    );
    journal(
        st,
        path,
        RunKind::GroupProbe {
            cores: cores.clone(),
            value: v,
        },
    )?;
    let started = Instant::now();
    ctx.set_all(&profile)?;
    let mut perf = vec![None; ctx.n()];
    let mut fail = None;
    for &c in &cores {
        let mut plan = scalar(ctx, c, d.perf);
        plan.push((
            SegSpec {
                kind: Kind::Bursty,
                lps: vec![ctx.topo.cores[c].lps[0]],
                secs: d.coarse * 0.1,
            },
            Some(c),
        ));
        let out = run_seq(
            ctx,
            &tr!("ядро {c}", "core {c}"),
            &plan,
            d.gap,
            &mut |_| Ok(()),
            &|_| None,
        )?;
        if out.aborted {
            return Err(Stop::Abort);
        }
        let out = check_speed(ctx, &st.cores[c], d.perf, out)?;
        perf[c] = out.perf;
        fail = out.fail;
        if ctx.sim_limit(c).is_some_and(|limit| v < limit) {
            fail = Some((Some(c), "[SIM]".into()));
        }
        if fail.is_some() {
            break;
        }
    }
    if fail.is_none() {
        fail = shared_check(ctx, st, &cores, false)?.fail;
    }
    if fail.is_none() {
        let plan = shared_recipe(ctx.topo.first_lps(), ctx.topo.all_lps(), d.coarse);
        let out = run_seq(ctx, "CO", &plan, d.gap, &mut |_| Ok(()), &|_| None)?;
        if out.aborted {
            return Err(Stop::Abort);
        }
        fail = out.fail;
    }
    let retained = ctx.get_all()? == profile;
    ctx.set_all(&vec![0; ctx.n()])?;
    if !retained {
        return Err(Stop::Fatal(tr!(
            "CO изменился во время пробы",
            "CO changed during the probe"
        )));
    }
    st.active_secs += started.elapsed().as_secs_f64();
    st.running = None;
    if let Some((who, reason)) = &fail {
        sayl!(
            "  Ошибка CO {v:+} {who:?} · {reason}",
            "  Failed CO {v:+} {who:?} · {reason}"
        );
    }
    let offender = fail.as_ref().and_then(|x| x.0).filter(|c| cores.contains(c));
    for c in cores {
        // A named failure rejects just that core. All others must retry.
        if offender.is_some_and(|bad| bad != c) {
            continue;
        }
        let note = fail.as_ref().map(|x| x.1.clone()).unwrap_or_default();
        apply_outcome(
            &mut st.cores[c],
            st.floor,
            Phase::Coarse,
            v,
            fail.is_none(),
            note,
            perf[c],
        );
    }
    st.save(path)?;
    Ok(())
}

fn screen(ctx: &Ctx, st: &mut State, path: &Path) -> Res<()> {
    sayl!("{B}Этап 3/6 — предварительная проверка каждого ядра{X}", "{B}Stage 3/6, per-core screening{X}");
    ctx.set_all(&vec![0; ctx.n()])?;
    let order = ctx.topo.test_order();
    while let Some((v,cores)) = coarse_batch(&st.cores,&order,st.floor) {
        if v < -2 * COARSE_STEP { break; }
        if sys::aborted() { return Err(Stop::Abort); }
        group_probe(ctx,st,path,v,cores)?;
    }
    print_board(st);
    sayl!("  Это предварительные замеры. Дождись проверки профиля.", "  Preliminary measurements only. Wait for profile validation.");
    st.stage = Stage::Search;
    st.save(path)?;
    Ok(())
}

fn next_position(order: &[usize], cursor: usize, cores: &[CoreTune]) -> Option<usize> {
    (1..=order.len())
        .map(|k| (cursor + k) % order.len())
        .find(|&pos| cores[order[pos]].phase != Phase::Done)
}

fn recheck_unverified_limits(cores: &mut [CoreTune]) {
    for ct in cores {
        if ct.phase == Phase::Done && !ct.unstable_at_zero && !ct.prime_confirmed {
            ct.phase = Phase::Confirm;
            ct.limit = None;
            sayl!("  Ядро {} · повторю подтверждение, в журнале нет завершённых самотестов Prime95.",
                  "  Core {} · repeating confirmation, journal lacks completed Prime95 self-tests.", ct.idx);
        }
    }
}

fn search(ctx: &Ctx, st: &mut State, path: &Path) -> Res<()> {
    sayl!("{B}Этап 4/6 — уточнение и подтверждение по ядрам{X}", "{B}Stage 4/6, per-core refinement and confirmation{X}");
    ctx.set_all(&vec![0; ctx.n()])?;
    if ctx.p95.is_some() {
        recheck_unverified_limits(&mut st.cores);
    }
    let order = ctx.topo.test_order();
    loop {
        if sys::aborted() {
            return Err(Stop::Abort);
        }
        if st.cores.iter().any(|ct| ct.unstable_at_zero) {
            return Err(Stop::Fatal(tr!("Ошибка подтверждения при CO 0. Проверь систему.", "Confirmation failed at CO 0. Check system stability.")));
        }
        if let Some((v,cores)) = coarse_batch(&st.cores,&order,st.floor) {
            group_probe(ctx,st,path,v,cores)?;
            continue;
        }
        // rr is the round-robin cursor. Only the schedule is sorted, never the CO vector.
        let Some(pos) = next_position(&order, st.rr, &st.cores) else {
            break;
        };
        st.rr = pos;
        let c = order[pos];
        let (phase, v) = next_test(&st.cores[c], st.floor);
        if phase == Phase::Fine && !benchmark::advance(ctx, st, path, c, phase, v)? {
            continue;
        }
        core_test(ctx, st, path, c, phase, v)?;
        if phase == Phase::Confirm {
            print_board(st);
        }
    }
    let at_floor: Vec<_> = st.cores.iter().filter(|k| k.limit == Some(st.floor)).map(|k| k.idx).collect();
    if !at_floor.is_empty() {
        st.warnings.push(tr!(
            "Ядра {:?} прошли нижнюю границу поиска {}. Более отрицательные значения не проверялись.",
            "Cores {:?} passed the search floor of {}. More negative offsets were not tested.",
            at_floor, st.floor
        ));
    }
    let profile: Vec<i32> = st.cores.iter().map(|k| (k.limit.unwrap_or(0) + st.margin).min(0)).collect();
    sayl!("{G}Пределы найдены.{X} Границы бенчмарка с запасом {}: {}", "{G}Limits found.{X} Benchmark bounds with margin {}: {}", st.margin, fmt_vals(&profile));
    st.profile = Some(profile);
    st.stage = Stage::Benchmark;
    st.save(path)?;
    Ok(())
}

fn validate(ctx: &Ctx, st: &mut State, path: &Path) -> Res<()> {
    let d = st.preset.dur();
    let n = ctx.n();
    let profile = st
        .profile
        .clone()
        .unwrap_or_else(|| st.cores.iter().map(|k| (k.limit.unwrap_or(0) + st.margin).min(0)).collect());
    st.profile = Some(profile.clone());
    sayl!(
        "{B}Этап 5/6 — общая проверка всех ядер вместе{X} (раунд {}): {}", "{B}Stage 5/6, all-core check{X} (round {}): {}",
        st.validate_rounds + 1,
        fmt_vals(&profile)
    );
    journal(st, path, RunKind::Validate { core: None })?;
    ctx.set_all(&profile)?;
    let mut plan = idle_recipe(ctx, d.idle);
    plan.extend(validate_recipe(ctx, d.validate));
    let t0 = Instant::now();
    let simf = |core: Option<usize>| {
        let c = core?;
        let l = ctx.sim_vlimit(c)?;
        (profile[c] < l).then(|| tr!("[SIM] ошибка на общей проверке", "[SIM] error in the all-core check"))
    };
    // The margin changes the operating point. Re-measure every T0 with all offsets active.
    let mut failure = None;
    for c in ctx.topo.test_order() {
        journal(st, path, RunKind::Validate { core: Some(c) })?;
        let out = run_core(ctx, c, &scalar(ctx, c, d.perf), d.gap)?;
        let out = check_speed(ctx, &st.cores[c], d.perf, out)?;
        st.cores[c].validated = out.clocks;
        if out.fail.is_some() {
            failure = Some(out);
            break;
        }
    }
    if failure.is_none() && !ctx.is_sim() {
        journal(st, path, RunKind::Validate { core: None })?;
        let out = shared_check(ctx, st, &ctx.topo.test_order(), false)?;
        if out.fail.is_some() { failure = Some(out); }
    }
    let out = if let Some(out) = failure {
        out
    } else {
        let mut on_seg = |core: Option<usize>| journal(st, path, RunKind::Validate { core });
        run_seq(ctx, ui::l("общая проверка", "all-core check"), &plan, d.gap, &mut on_seg, &simf)?
    };
    let retained = ctx.get_all()? == profile;
    ctx.set_all(&vec![0; n])?;
    if !retained {
        return Err(Stop::Fatal(tr!("CO изменился во время общей проверки", "CO changed during validation")));
    }
    st.active_secs += t0.elapsed().as_secs_f64();
    st.running = None;
    if out.aborted {
        st.save(path)?;
        return Err(Stop::Abort);
    }
    st.validate_rounds += 1;
    match out.fail {
        None => {
            sayl!("  {G}✓ профиль прошёл проверку{X}", "  {G}✓ profile passed validation{X}");
            st.stage = Stage::FinalBench;
        }
        Some((core, m)) => {
            if profile.iter().all(|&x| x == 0) {
                st.save(path)?;
                return Err(Stop::Fatal(tr!("ошибка даже при всех CO = 0: {m}. Проблема не в Curve Optimizer.", "error even with all CO = 0: {m}. The problem is not Curve Optimizer.")));
            }
            bump(st, core, &m);
        }
    }
    st.save(path)?;
    if st.validate_rounds >= MAX_VALIDATE_ROUNDS && st.stage == Stage::Validate {
        return Err(Stop::Fatal(tr!("общая проверка не проходит слишком много раз подряд — остановка", "the all-core check failed too many times in a row, stopping")));
    }
    Ok(())
}

fn paired_tolerances<const N: usize>(rounds: &[[[f64; N]; 2]; 2]) -> [f64; N] {
    // With two repeats, twice relative MAD is the range divided by the mean.
    std::array::from_fn(|j| {
        let noise = |i: usize| {
            let (a, b) = (rounds[0][i][j], rounds[1][i][j]);
            (a - b).abs() / (a + b)
        };
        (noise(0) + noise(1)).clamp(benchmark::INITIAL, benchmark::MAX_TOLERANCE)
    })
}

// The last rate in each sample is the pinned single-thread workload.
fn repeated_drop<const N: usize>(rounds: &[[[f64; N]; 2]; 2], tol: [f64; N]) -> bool {
    let st = N - 1;
    let single_gain = rounds.iter().all(|pair| pair[1][st] > pair[0][st] * (1.0 + tol[st]));
    (0..N).any(|j| {
        let limit = if j != st && single_gain { STRETCH } else { tol[j] };
        rounds.iter().all(|pair| pair[1][j] < pair[0][j] * (1.0 - limit))
    })
}

fn final_bench(ctx: &Ctx, st: &mut State, path: &Path) -> Res<()> {
    let d = st.preset.dur();
    let n = ctx.n();
    sayl!("{B}Этап 6/6 — замер прироста{X}: сток против профиля, по очереди", "{B}Stage 6/6, measuring the gain{X}: stock vs profile, alternating");
    let started = Instant::now();
    journal(st, path, RunKind::FinalBench)?;
    let profile = st.profile.clone().unwrap_or_else(|| vec![0; n]);
    let zeros = vec![0; n];
    let all = ctx.topo.all_lps();
    let best = (0..n)
        .max_by(|&a, &b| {
            let pa = st.cores[a].base_perf.unwrap_or(0.0);
            let pb = st.cores[b].base_perf.unwrap_or(0.0);
            pa.partial_cmp(&pb).unwrap_or(std::cmp::Ordering::Equal)
        })
        .unwrap_or(0);
    let single = vec![ctx.topo.cores[best].lps[0]];
    let mut rounds = [[[0.0f64; 3]; 2]; 2]; // [round][stock/profile][fma, ntt, single]
    let mut temps: [Vec<f64>; 2] = [Vec::new(), Vec::new()];
    for pair in &mut rounds {
        for (i, vals) in [&zeros, &profile].into_iter().enumerate() {
            ctx.set_all(vals)?;
            let loads = [(ctx.heavy(), all.clone()), (Kind::NttL2, all.clone()), (Kind::Scalar, single.clone())];
            for (j, (kind, lps)) in loads.into_iter().enumerate() {
                // The all-core heavy load runs longer so temperature and clocks settle.
                let secs = if j == 0 { d.bench * 2.5 } else { d.bench };
                match bench_t(ctx, kind, lps, secs, if i == 0 { ui::l("сток", "stock") } else { ui::l("профиль", "profile") })? {
                    Ok((r, t)) => {
                        pair[i][j] = r;
                        if j == 0 {
                            temps[i].extend(t);
                        }
                    }
                    Err((core, m)) => {
                        ctx.set_all(&zeros)?;
                        st.running = None;
                        if i == 1 {
                            if !alignment::rollback(st) {
                                bump(st, core, &tr!("ошибка на финальном замере: {m}", "error in the final measurement: {m}"));
                            }
                            st.stage = Stage::Validate;
                            st.save(path)?;
                            return Ok(());
                        }
                        st.save(path)?;
                        return Err(Stop::Fatal(tr!("ошибка на стоке во время замера: {m}", "error at stock during the measurement: {m}")));
                    }
                }
            }
            if ctx.get_all()? != *vals {
                return Err(Stop::Fatal(tr!("CO изменился во время замера", "CO changed during benchmark")));
            }
        }
    }
    let tol = paired_tolerances(&rounds);
    if !ctx.is_sim() && repeated_drop(&rounds, tol) {
        ctx.set_all(&zeros)?;
        st.running = None;
        if alignment::rollback(st) {
            st.stage = Stage::Validate;
            st.save(path)?;
            return Ok(());
        }
        return Err(Stop::Fatal(tr!("Повторная потеря производительности сверх допуска. Рекомендация не выдана.",
            "Repeated performance loss beyond tolerance. Recommendation withheld.")));
    }
    let g = |j: usize| (rounds[0][1][j] + rounds[1][1][j]) / (rounds[0][0][j] + rounds[1][0][j]) - 1.0;
    let avg = |v: &Vec<f64>| (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64);
    st.gains = Some(Gains { fma: g(0), ntt: g(1), single: g(2), tolerances: Some(tol), temp_stock: avg(&temps[0]), temp_profile: avg(&temps[1]) });
    ctx.set_all(&st.original.clone())?;
    st.running = None;
    st.active_secs += started.elapsed().as_secs_f64();
    st.stage = Stage::Done;
    st.save(path)?;
    Ok(())
}

pub fn fmt_vals(v: &[i32]) -> String {
    v.iter().map(|x| format!("{x:+}")).collect::<Vec<_>>().join(" ")
}

pub struct Columns {
    pub max: Vec<i32>,
    pub reco: Vec<i32>,
    pub safe: Vec<i32>,
}

pub fn columns(st: &State) -> Option<Columns> {
    let confirmed = |ct: &CoreTune| {
        !ct.unstable_at_zero && ct.phase == Phase::Done && ct.history.last().is_some_and(|a| {
            a.ok && a.phase == Phase::Confirm && Some(a.value) == ct.limit
        })
    };
    if st.version != VERSION || st.stage != Stage::Done || st.validate_rounds == 0 || !st.cores.iter().all(confirmed) {
        return None;
    }
    let reco = st.profile.clone()?;
    if reco.len() != st.cores.len() {
        return None;
    }
    let max = st
        .cores
        .iter()
        .zip(&reco)
        .map(|(c, &r)| if c.validate_fails > 0 { r } else { c.limit.unwrap_or(r).min(r) })
        .collect();
    let safe = reco.iter().map(|&r| (r + 3).min(0)).collect();
    Some(Columns { max, reco, safe })
}

pub fn report(st: &State) -> String {
    let mut s = String::new();
    wl!(s, "CoTuner — подбор Curve Optimizer по ядрам", "CoTuner: per-core Curve Optimizer tuning");
    let _ = writeln!(s, "CPU: {}", st.cpu);
    if let Some(old) = &st.before_alignment {
        wl!(s, "До Voltage Alignment (для отката): {}", "Before Voltage Alignment (rollback): {}", fmt_vals(old));
    }
    if let Some(rank) = &st.preference {
        wl!(s, "Приоритет ядер · {}", "Core preference · {}", rank.label());
    }
    wl!(s,
        "Пресет: {} · время тестов: {} · крашей по ходу: {} · раундов общей проверки: {}", "Preset: {} · test time: {} · crashes along the way: {} · all-core check rounds: {}",
        st.preset.name(),
        fmt_secs(st.active_secs),
        st.crashes,
        st.validate_rounds
    );
    let _ = writeln!(s);
    let Some(cols) = columns(st) else {
        wl!(s, "Подбор ещё не дошёл до итогов (этап: {:?}).", "Tuning has not reached the results yet (stage: {:?}).", st.stage);
        return s;
    };
    wl!(s, " Ядро │ Физ.слот │ Предел │  MAX │ РЕКОМЕНД. │ SAFE", " Core │ Phys.slot│  Limit │  MAX │ RECOMMEND │ SAFE");
    let _ = writeln!(s, "──────┼──────────┼────────┼──────┼───────────┼─────");
    for (i, ct) in st.cores.iter().enumerate() {
        let lim = ct.limit.map(|l| format!("{l:+}")).unwrap_or("—".into());
        let _ = writeln!(
            s,
            "  {:<3} │ CCD{} / {} │ {:>6} │ {:>4} │ {:>9} │ {:>4}{}",
            ct.idx,
            ct.ccd,
            ct.slot,
            lim,
            format!("{:+}", cols.max[i]),
            format!("{:+}", cols.reco[i]),
            format!("{:+}", cols.safe[i]),
            if ct.unstable_at_zero { ui::l("  ⚠ нестабильно даже на 0", "  ⚠ unstable even at 0") } else { "" }
        );
    }
    let _ = writeln!(s);
    wl!(s, "РЕКОМЕНД. — профиль, прошедший общую проверку. Смена буста требует нового подбора.", "RECOMMEND passed profile validation. Tune again after changing boost.");
    wl!(s, "MAX без запаса. SAFE ближе к нулю на 3 пункта. Эти варианты отдельно не проверялись в сборе.", "MAX has no margin. SAFE adds 3 steps. These alternatives were not validated as complete profiles.");
    if st.cores.iter().any(|ct| !ct.benchmarks.is_empty()) {
        wl!(s, "\nБенчмарк CO · медиана трёх замеров, ед/с · * выбор до общей проверки и Voltage Alignment",
            "\nCO benchmark · median of three runs, units/s · * pick before validation and Voltage Alignment");
        for ct in &st.cores {
            if let Some(t) = ct.tolerance {
                wl!(s, "Ядро {} · пороги 1T {:.2}% · MT {:.2}% · эффективность {:.2}%",
                       "Core {} · thresholds 1T {:.2}% · MT {:.2}% · efficiency {:.2}%",
                       ct.idx, t.single * 100., t.multi * 100., t.efficiency * 100.);
            }
            for b in &ct.benchmarks {
                let mark = if b.selected { '*' } else { ' ' };
                let _ = write!(s, " {mark} Core {:>2} · CO {:+3} · 1T {:>10.1} · MT FMA {:>10.1}", ct.idx, b.value, b.single, b.multi);
                if ct.tolerance.is_some() {
                    match b.efficiency {
                        Some(e) => wl!(s, " · {:.2} ед/Дж", " · {:.2} units/J", e),
                        None => wl!(s, " · нет показаний энергии", " · energy unavailable"),
                    }
                } else { let _ = writeln!(s); }
            }
        }
        let _ = writeln!(s);
    }
    for ct in &st.cores {
        if let (Some(base), Some(now)) = (ct.baseline, ct.validated) {
            wl!(s, "Ядро {} · МГц (CO 0 → профиль) · Core {:.2} → {:.2} · T0 Effective {:.2} → {:.2} · T0 P90 {:.2} → {:.2}",
                   "Core {} · MHz (CO 0 → profile) · Core {:.2} → {:.2} · T0 Effective {:.2} → {:.2} · T0 P90 {:.2} → {:.2}",
                   ct.idx, base.core, now.core, base.effective, now.effective, base.peak, now.peak);
        }
    }
    if let Some(g) = &st.gains {
        let _ = writeln!(s);
        wl!(s,
            "Прирост с профилем: многопоток FMA {:+.1}% · многопоток NTT {:+.1}% · одно ядро {:+.1}%", "Gain with the profile: multi-thread FMA {:+.1}% · multi-thread NTT {:+.1}% · single core {:+.1}%",
            g.fma * 100.0,
            g.ntt * 100.0,
            g.single * 100.0
        );
        if let Some([f, n, s1]) = g.tolerances {
            wl!(s, "Пороги профиля · FMA {:.2}% · NTT {:.2}% · 1T {:.2}%",
                "Profile thresholds · FMA {:.2}% · NTT {:.2}% · 1T {:.2}%", f*100., n*100., s1*100.);
        }
        if let (Some(a), Some(b)) = (g.temp_stock, g.temp_profile) {
            wl!(s, "Температура при нагрузке на все ядра: сток {a:.1}°C → профиль {b:.1}°C ({:+.1}°C)", "Temperature under all-core load: stock {a:.1}°C → profile {b:.1}°C ({:+.1}°C)", b - a);
        }
    }
    if !st.warnings.is_empty() {
        let _ = writeln!(s);
        for w in &st.warnings {
            let _ = writeln!(s, "⚠ {w}");
        }
    }
    let _ = writeln!(s);
    wl!(s, "Как вбить в BIOS (названия пунктов немного отличаются у разных плат):", "How to enter it in BIOS (menu names differ slightly between boards):");
    wl!(s, "  AMD Overclocking → Precision Boost Overdrive = Advanced (PBO Limits можно оставить Auto)", "  AMD Overclocking → Precision Boost Overdrive = Advanced (PBO Limits can stay Auto)");
    wl!(s, "  Curve Optimizer → Per Core → для каждого ядра: Sign = Negative, Magnitude = число без минуса.", "  Curve Optimizer → Per Core → for each core: Sign = Negative, Magnitude = the number without the minus.");
    wl!(s, "  Если все значения одинаковые — проще All Cores, Sign = Negative, Magnitude = число.", "  If all values are the same, All Cores is simpler: Sign = Negative, Magnitude = the number.");
    wl!(s, "  Сохрани: F10 → Save & Exit.", "  Save: F10 → Save & Exit.");
    wl!(s, "  Если в BIOS ядер столько же, сколько в Windows ({}): бери номер из столбца «Ядро».", "  If BIOS lists as many cores as Windows ({}): use the number from the Core column.", st.cores.len());
    wl!(s, "  Если в BIOS 8 строк (с отключёнными ядрами): бери номер слота из «Физ.слот».", "  If BIOS lists 8 rows (including disabled cores): use the slot from Phys.slot.");
    wl!(s, "  После загрузки запусти cotuner verify — он прочитает значения прямо с процессора", "  After booting run cotuner verify: it reads the values straight from the CPU");
    wl!(s, "  и скажет, легли ли они на правильные ядра, потом погоняет общую проверку.", "  and tells you whether they landed on the right cores, then runs the all-core check.");
    s
}

fn finish(ctx: &Ctx, st: &mut State, _path: &Path) -> Res<()> {
    ctx.set_all(&st.original)?;
    if !ctx.is_sim() {
        sys::delete_resume_task();
    }
    let rep = report(st);
    let file = ctx.dir.join("report.txt");
    let _ = std::fs::write(&file, &rep);
    sayl!("\n{G}{B}Готово!{X}\n", "\n{G}{B}Done!{X}\n");
    for l in rep.lines() {
        say!("{l}");
    }
    sayl!("\nОтчёт сохранён: {}", "\nReport saved: {}", file.display());
    sayl!("{D}Сейчас снова действуют значения из BIOS. Новые применятся, когда впишешь их в BIOS.{X}", "{D}The BIOS values apply again now. The new ones take effect once you enter them in BIOS.{X}");
    Ok(())
}

fn resume_paired_search(st: &mut State) {
    if st.paired_search {
        return;
    }
    st.paired_search = true;
    if !matches!(st.stage, Stage::Screen | Stage::Search) {
        return;
    }
    // Keep previous failures as bisection bounds. Old passes lack isolated rates.
    for ct in &mut st.cores {
        if ct.last_pass < 0 && !ct.prime_confirmed {
            ct.phase = Phase::Coarse;
            ct.last_pass = 0;
            ct.limit = None;
        }
    }
    sayl!("  Проверяю старые шаги заново от CO 0 с парными замерами. Прошлые ошибки сохранены.",
          "  Rechecking offsets missing paired measurements from CO 0. Previous failures retained.");
}

fn run_inner(ctx: &Ctx, st: &mut State, path: &Path, interactive: bool) -> Res<()> {
    st.preference = ctx.topo.preference.clone();
    say!("  {}", ctx.topo.preference_label());
    resolve_journal(st, path)?;
    resume_paired_search(st);
    if !ctx.is_sim() && st.stage != Stage::Done {
        if let Ok(exe) = std::env::current_exe() {
            if let Err(e) = sys::create_resume_task(&exe) {
                sayl!("{Y}⚠ {e}. После краша запусти cotuner resume вручную.{X}", "{Y}⚠ {e}. After a crash run cotuner resume manually.{X}");
            }
        }
    }
    loop {
        if sys::aborted() {
            return Err(Stop::Abort);
        }
        match st.stage {
            Stage::Calibrate => calibrate(ctx, st, path)?,
            Stage::PboCheck => pbo_check(ctx, st, path, interactive)?,
            Stage::Screen => screen(ctx, st, path)?,
            Stage::Search => search(ctx, st, path)?,
            Stage::Benchmark => benchmark::run(ctx, st, path)?,
            Stage::Validate => validate(ctx, st, path)?,
            Stage::FinalBench if st.align => alignment::run(ctx, st, path)?,
            Stage::FinalBench => final_bench(ctx, st, path)?,
            Stage::Done => return finish(ctx, st, path),
        }
    }
}

/// Run / resume the whole pipeline. Always leaves CO at BIOS values and state saved.
pub fn run(ctx: &Ctx, st: &mut State, path: &Path, interactive: bool) -> Result<(), String> {
    if st.sim != ctx.is_sim() || st.cpu != ctx.cpu || st.cores.len() != ctx.n()
        || st.original.len() != ctx.n() || st.profile.as_ref().is_some_and(|p| p.len() != ctx.n())
        || st.before_alignment.as_ref().is_some_and(|p| p.len() != ctx.n())
        || st.cores.iter().zip(&ctx.topo.cores).any(|(a, b)| (a.idx, a.ccd, a.slot) != (b.idx, b.ccd, b.slot))
    {
        return Err(tr!("Изменилась конфигурация CPU. Начни новый подбор.", "CPU configuration changed. Start a new tuning run."));
    }
    let r = run_inner(ctx, st, path, interactive);
    let cleanup = |st: &mut State| {
        // Attempt every core even when one SMU write fails.
        let mut restored = Ok(());
        for (c, &value) in st.original.iter().enumerate() {
            if let Err(e) = ctx.set(c, value) {
                restored = Err(e);
            }
        }
        st.running = None;
        let _ = st.save(path);
        if !ctx.is_sim() {
            sys::delete_resume_task();
        }
        sys::mark_cleaned();
        restored.map_err(|e| tr!("Не удалось вернуть CO. Перезагрузи ПК. {e}", "Could not restore CO. Reboot the PC. {e}"))
    };
    match r {
        Ok(()) => {
            sys::mark_cleaned();
            Ok(())
        }
        Err(Stop::Abort) => {
            cleanup(st)?;
            sayl!("\n{Y}Остановлено.{X} Прогресс сохранён, CO возвращены к значениям BIOS.", "\n{Y}Stopped.{X} Progress saved, CO restored to the BIOS values.");
            sayl!("Продолжить с этого места: {B}cotuner resume{X} (или пункт 5 в меню).", "Continue from here: {B}cotuner resume{X} (or menu item 5).");
            Ok(())
        }
        Err(Stop::Fatal(e)) => {
            cleanup(st)?;
            Err(e)
        }
    }
}

pub fn new_state(ctx: &Ctx, preset: Preset, floor: i32, margin: i32) -> Result<State, String> {
    let original = ctx.get_all()?;
    let n = ctx.n();
    Ok(State {
        version: VERSION,
        grouped_search: true,
        paired_search: true,
        shared_baseline: None,
        preset,
        floor,
        margin,
        cpu: ctx.cpu.clone(),
        sim: ctx.is_sim(),
        stage: Stage::Calibrate,
        cores: ctx.topo.cores.iter().map(|c| CoreTune::new(c.idx, c.ccd, c.slot)).collect(),
        preference: ctx.topo.preference.clone(),
        original,
        profile: None,
        align: false,
        before_alignment: None,
        validate_rounds: 0,
        pbo_gain: None,
        warnings: Vec::new(),
        gains: None,
        running: None,
        crashes: 0,
        rr: n - 1,
        started: sys::now_unix(),
        active_secs: 0.0,
    })
}

/// Rough total duration estimate for the plan.
/// Wall time of a plan: segment lengths, gaps, and ~1 s per segment of start-up overhead.
fn plan_secs(plan: &Plan, gap: f64) -> f64 {
    plan.iter().map(|(s, _)| s.secs + gap + 1.0).sum()
}

pub fn estimate(n: usize, p: Preset) -> f64 {
    let d = p.dur();
    let n = n as f64;
    // Estimate for a core reaching the middle of the SMU range, then two bisections.
    let coarse = (-crate::smu::CO_MIN as f64 / (2 * COARSE_STEP) as f64).ceil() + 1.0;
    let overhead = d.gap + 0.25;
    let group = d.coarse + 6.0 * overhead;
    let short = coarse * (d.perf + 0.1 * d.coarse + 2.0 * overhead + group / n.max(1.0))
        + 2.0 * (d.fine + 5.0 * overhead);
    // Include CO 0 and the margin-adjusted boundary as well as passed coarse steps.
    let sample = d.perf + d.coarse * 0.2 + 2.0 * overhead;
    let paired = (coarse + 2.0) * 2.0 * sample;
    let ranking = (coarse + 1.0) * 3.0 * sample;
    let prime_extra = if p == Preset::Sim { 0.0 } else {
        (PRIME_CONFIRM_SECS - d.confirm * 0.12).max(0.) + (PRIME_CONFIRM_SECS - d.confirm * 0.03).max(0.)
    };
    let per_core = short + paired + d.confirm + prime_extra + 3.0 * d.perf + 2.0 + ranking;
    (n * per_core + d.idle + d.validate + 22.0 * d.bench) * 1.08
}

pub fn status(st: &State) {
    sayl!("Этап: {:?} · пресет {} · крашей {} · время тестов {}", "Stage: {:?} · preset {} · crashes {} · test time {}", st.stage, st.preset.name(), st.crashes, fmt_secs(st.active_secs));
    print_board(st);
    if st.stage != Stage::Done && st.profile.is_some() {
        sayl!("Проверка профиля не завершена.", "Profile validation is incomplete.");
    }
    if st.stage == Stage::Done {
        for l in report(st).lines() {
            say!("{l}");
        }
    }
}

// ---------------------------------------------------------------- verify after BIOS

#[derive(serde::Serialize, serde::Deserialize)]
struct VerifyJournal {
    core: Option<usize>,
    boot: u64,
}

pub fn verify(ctx: &Ctx, preset: Preset) -> Result<(), String> {
    let jpath = ctx.dir.join("verify.json");
    if let Some(j) = std::fs::read_to_string(&jpath).ok().and_then(|s| serde_json::from_str::<VerifyJournal>(&s).ok()) {
        let how = if sys::same_boot(j.boot) { ui::l("программа закрылась", "the program closed") } else { ui::l("система упала/перезагрузилась", "the system crashed/rebooted") };
        match j.core {
            Some(c) => sayl!("{R}⚠ Прошлая проверка не завершилась ({how}) на ядре {c}.{X} Подними CO этого ядра в BIOS на 1-2 ближе к нулю.", "{R}⚠ The previous check did not finish ({how}) on core {c}.{X} Raise this core's CO in BIOS by 1-2 towards zero."),
            None => sayl!("{R}⚠ Прошлая проверка не завершилась ({how}) на общей нагрузке.{X} Подними CO всех ядер на 1 ближе к нулю.", "{R}⚠ The previous check did not finish ({how}) under all-core load.{X} Raise all cores' CO by 1 towards zero."),
        }
        let _ = std::fs::remove_file(&jpath);
    }
    let cur = ctx.get_all()?;
    sayl!("CO сейчас (прочитано с процессора): {B}{}{X}", "CO now (read from the CPU): {B}{}{X}", fmt_vals(&cur));
    if cur.iter().all(|&v| v == 0) {
        sayl!("{Y}Все CO = 0: значения не введены в BIOS или PBO выключен.{X}", "{Y}All CO = 0: values not entered in BIOS, or PBO is off.{X}");
    }
    if let Some(st) = State::load(&ctx.dir.join("state.json")) {
        if let Some(cols) = columns(&st) {
            let named = [(ui::l("РЕКОМЕНД.", "RECOMMEND"), &cols.reco), ("MAX", &cols.max), ("SAFE", &cols.safe)];
            if let Some((name, _)) = named.iter().find(|(_, v)| **v == cur) {
                sayl!("{G}✓ Совпадает со столбцом {name} — значения легли на правильные ядра.{X}", "{G}✓ Matches the {name} column: the values landed on the right cores.{X}");
            } else {
                let mut a = cur.clone();
                a.sort();
                let permuted = named.iter().any(|(_, v)| {
                    let mut b = (*v).clone();
                    b.sort();
                    a == b
                });
                if permuted {
                    sayl!("{R}✗ Значения те же, но стоят не на тех ядрах.{X} Похоже, BIOS нумерует ядра по физическим слотам — вбей по столбцу «Физ.слот» из отчёта.", "{R}✗ Same values, but on the wrong cores.{X} BIOS seems to number cores by physical slot: enter them by the Phys.slot column of the report.");
                } else {
                    sayl!("{Y}Не совпадает ни с одним столбцом отчёта{X} (РЕКОМЕНД.: {}). Проверяю то, что стоит.", "{Y}Does not match any column of the report{X} (RECOMMEND: {}). Checking what is set.", fmt_vals(&cols.reco));
                }
            }
        }
    }
    let d = preset.dur();
    sayl!("{B}Проверка стабильности текущих настроек BIOS{X} (~{}), CO не меняю.", "{B}Stability check of the current BIOS settings{X} (~{}), CO unchanged.", fmt_secs(plan_secs(&validate_recipe(ctx, d.validate), d.gap)));
    let plan = validate_recipe(ctx, d.validate);
    let mut on_seg = |core: Option<usize>| -> Result<(), String> {
        let j = VerifyJournal { core, boot: sys::boot_time() };
        std::fs::write(&jpath, serde_json::to_string(&j).unwrap()).map_err(|e| e.to_string())
    };
    let out = run_seq(ctx, "verify", &plan, d.gap, &mut on_seg, &|_| None);
    let _ = std::fs::remove_file(&jpath);
    let out = out?;
    sys::mark_cleaned();
    if out.aborted {
        sayl!("{Y}Проверка прервана.{X}", "{Y}Check interrupted.{X}");
        return Ok(());
    }
    match out.fail {
        None => sayl!("{G}{B}✓ Всё стабильно.{X} Пользуйся. Если когда-нибудь будут вылеты — добавь +2 проблемному ядру или возьми SAFE.", "{G}{B}✓ All stable.{X} Enjoy. If you ever get crashes, add +2 to the problem core or use SAFE."),
        Some((Some(c), m)) => sayl!("{R}✗ Ядро {c}: {m}{X}\n  → поставь в BIOS для ядра {c} CO {:+} (на 1-2 ближе к нулю) и запусти verify снова.", "{R}✗ Core {c}: {m}{X}\n  → set CO {:+} for core {c} in BIOS (1-2 closer to zero) and run verify again.", (cur[c] + 2).min(0)),
        Some((None, m)) => sayl!("{R}✗ {m}{X}\n  → ядро не определить: подними все CO на 1 ближе к нулю или возьми столбец SAFE.", "{R}✗ {m}{X}\n  → core unknown: raise all CO by 1 towards zero or use the SAFE column."),
    }
    Ok(())
}

/// CoreCycler-style check of the CO that is set right now: one core at a time, single thread,
/// Prime95 small FFTs (SSE, then AVX2) and y-cruncher, in 1-minute chunks so FFT sizes rotate.
/// A failing core is reported and the run moves on to the next core.
pub fn stress(ctx: &Ctx, per_core: f64, test: &str) -> Result<(), String> {
    let cur = ctx.get_all()?;
    sayl!("CO сейчас: {B}{}{X}", "CO now: {B}{}{X}", fmt_vals(&cur));
    let mut kinds: Vec<(Kind, f64)> = Vec::new();
    if test != "yc" {
        if ctx.p95.is_none() {
            return Err(tr!("Prime95 недоступен", "Prime95 is unavailable"));
        }
        kinds.push((Kind::P95Sse, if test == "p95" { 0.75 } else { 0.45 }));
        kinds.push((Kind::P95Avx2, if test == "p95" { 0.25 } else { 0.15 }));
    }
    if test != "p95" {
        if ctx.yc.is_none() {
            return Err(tr!("y-cruncher недоступен", "y-cruncher is unavailable"));
        }
        kinds.push((Kind::YcNative, if test == "yc" { 1.0 } else { 0.40 }));
    }
    sayl!(
        "{B}Стресс по ядрам{X}: {} мин на ядро × {} ядер ≈ {}, CO не меняю. Остановить: Ctrl+C.", "{B}Per-core stress{X}: {} min per core × {} cores ≈ {}, CO unchanged. Stop: Ctrl+C.",
        per_core / 60.0,
        ctx.n(),
        fmt_secs((per_core + 5.0) * ctx.n() as f64)
    );
    let jpath = ctx.dir.join("verify.json");
    let mut failed: Vec<(usize, String)> = Vec::new();
    let mut incomplete = false;
    for (c, core) in ctx.topo.cores.iter().enumerate() {
        let mut plan = scalar(ctx, c, 5.0);
        for &(kind, share) in &kinds {
            let mut left = per_core * share;
            while left > 1.0 {
                let secs = if left <= 65.0 { left } else { 60.0 };
                plan.push((SegSpec { kind, lps: vec![core.lps[0]], secs }, Some(c)));
                left -= secs;
            }
        }
        let mut on_seg = |core: Option<usize>| -> Result<(), String> {
            let j = VerifyJournal { core, boot: sys::boot_time() };
            std::fs::write(&jpath, serde_json::to_string(&j).unwrap()).map_err(|e| e.to_string())
        };
        let out = run_seq(ctx, &tr!("ядро {c}", "core {c}"), &plan, 0.0, &mut on_seg, &|_| None);
        let _ = std::fs::remove_file(&jpath);
        let out = out?;
        if out.aborted {
            sayl!("{Y}Прервано.{X}", "{Y}Interrupted.{X}");
            return Ok(());
        }
        if let Some(vid) = out.vid { say!("  Core {c} · VID code {vid}"); }
        if out.fail.is_none() && out.clocks.is_none_or(|k| k.large_gap()) {
            return Err(tr!("Ядро {c}: отсутствует T0 или разрыв с Core Clock больше 2%",
                "Core {c}: missing T0 or gap to Core Clock above 2%"));
        }
        match out.fail {
            None if test != "yc" && !out.p95_passed.iter().all(|&passed| passed) => {
                incomplete = true;
                sayl!("  {Y}Ядро {c}: не во всех режимах Prime95 завершён самотест.{X}",
                      "  {Y}Core {c}: a Prime95 mode did not finish a self-test.{X}");
            }
            None => sayl!("  {G}✓ ядро {c} (CO {:+}): без ошибок{X}", "  {G}✓ core {c} (CO {:+}): no errors{X}", cur[c]),
            Some((_, m)) => {
                sayl!("  {R}✗ ядро {c} (CO {:+}): {m}{X}", "  {R}✗ core {c} (CO {:+}): {m}{X}", cur[c]);
                failed.push((c, m));
            }
        }
    }
    let _ = std::fs::remove_file(&jpath);
    sys::mark_cleaned();
    if !failed.is_empty() {
        for (c, _) in &failed {
            sayl!("{R}→ ядро {c}: подними CO на 2 ближе к нулю ({:+}) и повтори.{X}", "{R}→ core {c}: raise CO by 2 towards zero ({:+}) and repeat.{X}", (cur[*c] + 2).min(0));
        }
        return Err(tr!("Стресс-тест не пройден", "Stress test failed"));
    }
    if incomplete {
        return Err(tr!("Неполный тест Prime95. Увеличь время проверки.", "Incomplete Prime95 self-tests. Increase the test duration."));
    }
    if ctx.get_all()? != cur {
        return Err(tr!("CO изменился во время теста", "CO changed during stress test"));
    }
    sayl!("{G}{B}✓ Все ядра прошли.{X}", "{G}{B}✓ All cores passed.{X}");
    Ok(())
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    /// Drive the search against a hidden "true limit" with deterministic outcomes.
    fn simulate(limit: i32, floor: i32) -> (i32, usize) {
        let mut ct = CoreTune::new(0, 0, 0);
        let mut tests = 0;
        while ct.phase != Phase::Done {
            let (ph, v) = next_test(&ct, floor);
            apply_outcome(&mut ct, floor, ph, v, v >= limit, String::new(), None);
            tests += 1;
            assert!(tests < 60, "search does not terminate for limit {limit}");
        }
        (ct.limit.unwrap(), tests)
    }

    #[test]
    fn incomplete_prime_is_not_a_pass_or_a_hardware_failure() {
        let mut out = SeqOut::default();
        for passed in [[false, false], [true, false], [false, true]] {
            out.p95_passed = passed;
            assert!(matches!(check_prime_confirmation(1, &out), Err(Stop::Fatal(_))));
            assert!(out.fail.is_none());
        }
        out.p95_passed = [true, true];
        assert!(check_prime_confirmation(1, &out).is_ok());
        out.p95_passed = [false, false];
        out.fail = Some((Some(1), "rounding error".into()));
        assert!(check_prime_confirmation(1, &out).is_ok());
        assert!(out.fail.is_some());
    }

    #[test]
    fn paired_search_resumes_without_retrying_a_known_failure() {
        let mut ct = CoreTune::new(2, 0, 3);
        ct.last_pass = -48;
        ct.phase = Phase::Confirm;
        ct.fail_at = Some(-49);
        let mut st: State = serde_json::from_value(serde_json::json!({
            "version": VERSION, "preset": "Normal", "floor": -50, "margin": 2,
            "cpu": "test", "sim": true, "stage": "Search", "cores": [ct],
            "original": [0], "validate_rounds": 0, "warnings": [], "crashes": 2,
            "rr": 0, "started": 0, "active_secs": 0.0
        })).unwrap();
        resume_paired_search(&mut st);
        assert_eq!(next_test(&st.cores[0], -50), (Phase::Coarse, -5));
        st.cores[0].last_pass = -45;
        resume_paired_search(&mut st);
        assert_eq!(next_test(&st.cores[0], -50), (Phase::Fine, -47));
        assert_eq!(st.crashes, 2);
    }

    #[test]
    fn resume_rechecks_only_unverified_limits() {
        let mut old = CoreTune::new(1, 0, 1);
        old.last_pass = -49;
        old.fail_at = Some(-50);
        apply_outcome(&mut old, -50, Phase::Confirm, -49, true, String::new(), None);
        let mut verified = old.clone();
        verified.prime_confirmed = true;
        let mut cores = [old, verified];
        recheck_unverified_limits(&mut cores);
        assert_eq!(cores[0].limit, None);
        assert_eq!(next_test(&cores[0], -50), (Phase::Confirm, -49));
        assert_eq!(cores[0].fail_at, Some(-50));
        assert_eq!(cores[1].limit, Some(-49));
        assert_eq!(cores[1].phase, Phase::Done);
    }

    #[test]
    fn preferred_order_rotates_without_reordering_results() {
        let order = [2, 0, 1];
        let limits = [-7, -30, -12];
        let mut cores: Vec<_> = (0..3).map(|i| CoreTune::new(i, 0, i as u8)).collect();
        let mut cursor = order.len() - 1;
        let mut visits = Vec::new();
        while let Some(pos) = next_position(&order, cursor, &cores) {
            cursor = pos;
            let c = order[pos];
            visits.push(c);
            let (phase, v) = next_test(&cores[c], crate::smu::CO_MIN);
            apply_outcome(&mut cores[c], crate::smu::CO_MIN, phase, v, v >= limits[c], String::new(), None);
        }
        assert_eq!(&visits[..6], &[2, 0, 1, 2, 0, 1]);
        assert_eq!(cores.iter().map(|ct| ct.limit.unwrap()).collect::<Vec<_>>(), limits);
    }

    #[test]
    fn six_core_limits_are_independent_and_confirmed_even_at_floor() {
        let limits = [-7, -12, -12, -11, -8, -8];
        for (i, limit) in limits.into_iter().enumerate() {
            let mut core = CoreTune::new(i, 0, i as u8);
            for _ in 0..15 {
                let (phase, v) = next_test(&core, -25);
                apply_outcome(&mut core, -25, phase, v, v >= limit, String::new(), None);
                if core.phase == Phase::Done {
                    break;
                }
            }
            assert_eq!(core.limit, Some(limit));
            assert_eq!(core.history[0].value, -5);
            assert!(core.history.last().is_some_and(|a| a.ok && a.phase == Phase::Confirm));
        }
        let mut core = CoreTune::new(0, 0, 0);
        for v in [-5, -10, -15, -20, -25] {
            apply_outcome(&mut core, -25, Phase::Coarse, v, true, String::new(), None);
        }
        assert_eq!(core.limit, None);
        assert_eq!(next_test(&core, -25), (Phase::Confirm, -25));
    }

    #[test]
    fn batch_retries_unfinished_cores_and_honors_floor() {
        let mut cores = [CoreTune::new(0,0,0),CoreTune::new(1,0,1)];
        for v in [-5,-10,-15] {
            assert_eq!(coarse_batch(&cores,&[1,0],-33),Some((v,vec![1,0])));
            for ct in &mut cores {
                apply_outcome(ct,-33,Phase::Coarse,v,true,String::new(),None);
            }
        }
        apply_outcome(&mut cores[1],-33,Phase::Coarse,-20,false,String::new(),None);
        for v in [-20,-25,-30,-33] {
            assert_eq!(coarse_batch(&cores,&[1,0],-33),Some((v,vec![0])));
            apply_outcome(&mut cores[0],-33,Phase::Coarse,v,true,String::new(),None);
        }
        assert_eq!(coarse_batch(&cores,&[1,0],-33),None);
        assert_eq!(next_test(&cores[1],-33).0,Phase::Fine);
    }

    #[test]
    fn normal_screen_budget_and_workloads() {
        let d = Preset::Normal.dur();
        let plan = shared_recipe(vec![0,2,4,6,8,10],(0..12).collect(),d.coarse);
        let shared = plan.iter().map(|(s,_)| s.secs+d.gap).sum::<f64>() + d.coarse*0.2 + d.gap;
        assert!((shared-d.coarse-6.0*d.gap).abs()<1e-6);
        assert!(plan.iter().all(|(s,_)|matches!(s.kind, Kind::Bursty|Kind::Idle|Kind::Rest|Kind::NttL2)));
        let paired = 6.0*2.0*2.0*(d.perf+d.coarse*0.2+2.0*d.gap);
        let secs = paired + 6.0*2.0*(d.perf+1.0) + 4.0*d.bench + d.coarse*0.2
            + 2.0*(6.0*(d.perf+d.coarse*0.1+2.0*d.gap)+shared);
        assert!((secs - 448.6).abs() < 0.1);
        let base = Clocks {core:4900.0,effective:4895.0,peak:4900.0};
        assert!(!shared_drop(Clocks{core:4700.0,effective:4695.0,..base},base));
        assert!(shared_drop(Clocks{effective:4700.0,..base},base));
    }

    #[test]
    fn final_loss_requires_two_drops_on_the_same_workload() {
        let mut rates = [[[100.0; 3]; 2]; 2];
        rates[0][1][0] = 96.0;
        rates[1][1][1] = 95.0;
        assert!(!repeated_drop(&rates, paired_tolerances(&rates)));
        rates[1][1][0] = 97.0;
        assert!(repeated_drop(&rates, paired_tolerances(&rates)));
    }

    #[test]
    fn negligible_single_gain_cannot_hide_a_repeatable_multi_loss() {
        let mut rates = [[[100.; 3], [99., 100., 100.2]]; 2];
        rates[0][1][1] = 105.;
        let tol = paired_tolerances(&rates);
        assert_eq!(tol, [0.005, 0.015, 0.005]);
        assert!(repeated_drop(&rates, tol));
        for pair in &mut rates { pair[1][2] = 101.; }
        assert!(!repeated_drop(&rates, tol));
        for pair in &mut rates { pair[1][0] = 97.; }
        assert!(repeated_drop(&rates, tol));
    }

    #[test]
    fn interrupted_group_never_advances() {
        let path = std::env::temp_dir().join(format!("cotuner-group-{}.json",std::process::id()));
        let mut st: State = serde_json::from_value(serde_json::json!({
            "version": VERSION, "preset": "Normal", "floor": -50, "margin": 2,
            "cpu": "test", "sim": true, "stage": "Screen", "cores": [CoreTune::new(0,0,0),CoreTune::new(1,0,1)],
            "original": [0,0], "validate_rounds": 0, "warnings": [],
            "crashes": 0, "rr": 0, "started": 0, "active_secs": 0.0
        })).unwrap();
        assert!(!st.grouped_search);
        st.grouped_search = true;
        journal(&mut st,&path,RunKind::GroupProbe {cores:vec![0,1],value:-5}).unwrap();
        let mut loaded = State::load(&path).unwrap();
        assert!(resolve_journal(&mut loaded,&path).is_ok());
        let recovered = State::load(&path).unwrap();
        assert!(recovered.running.is_none() && recovered.grouped_search);
        assert!(recovered.cores.iter().all(|c| c.last_pass == 0 && c.fail_at == Some(-5) && c.phase == Phase::Fine));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn hide_unvalidated_profile() {
        let mut ct = CoreTune::new(0, 0, 0);
        apply_outcome(&mut ct, -5, Phase::Coarse, -5, true, String::new(), None);
        apply_outcome(&mut ct, -5, Phase::Confirm, -5, true, String::new(), None);
        let mut st: State = serde_json::from_value(serde_json::json!({
            "version": VERSION, "preset": "Normal", "floor": -5, "margin": 2,
            "cpu": "test", "sim": true, "stage": "Validate", "cores": [ct],
            "original": [0], "profile": [-3], "validate_rounds": 0, "warnings": [],
            "crashes": 0, "rr": 0, "started": 0, "active_secs": 0.0
        })).unwrap();
        assert!(columns(&st).is_none());
        assert!(!st.align);
        assert!(st.before_alignment.is_none());
        st.before_alignment = st.profile.replace(vec![-4]);
        assert!(alignment::rollback(&mut st));
        assert_eq!(st.profile.as_deref(), Some(&[-3][..]));
        assert!(!alignment::rollback(&mut st));
        st.validate_rounds = 1;
        st.stage = Stage::FinalBench;
        assert!(columns(&st).is_none());
        st.stage = Stage::Done;
        assert_eq!(columns(&st).unwrap().reco, [-3]);
        st.version = 1;
        assert!(columns(&st).is_none());
        st.version = VERSION;
        st.cores[0].unstable_at_zero = true;
        assert!(columns(&st).is_none());
        st.cores[0].unstable_at_zero = false;
        st.cores[0].history.clear();
        assert!(columns(&st).is_none());
    }

    #[test]
    fn search_finds_exact_limit() {
        for limit in -50..=0 {
            let (found, tests) = simulate(limit, -50);
            assert_eq!(found, limit, "limit {limit}");
            assert!(tests <= 14, "too many tests ({tests}) for limit {limit}");
        }
    }

    #[test]
    fn default_tune_reaches_strong_cores_and_honors_an_explicit_floor() {
        let args = crate::parse(&["tune".into()]).unwrap();
        assert_eq!(args.floor, crate::smu::CO_MIN);
        for limit in [-7, -12, -25, -30, -38, crate::smu::CO_MIN] {
            assert_eq!(simulate(limit, args.floor).0, limit);
        }
        let bounded = crate::parse(&["tune".into(), "--floor".into(), "-18".into()]).unwrap();
        assert_eq!(simulate(-30, bounded.floor).0, -18);
    }

    #[test]
    fn search_respects_floor() {
        assert_eq!(simulate(-50, -30).0, -30);
        assert_eq!(simulate(-28, -33).0, -28);
        assert_eq!(simulate(-40, -33).0, -33);
    }

    #[test]
    fn confirm_backs_off() {
        // passes short tests down to -25 but the long confirm only holds at -22
        let mut ct = CoreTune::new(0, 0, 0);
        let mut n = 0;
        while ct.phase != Phase::Done {
            let (ph, v) = next_test(&ct, -50);
            let ok = if ph == Phase::Confirm { v >= -22 } else { v >= -25 };
            apply_outcome(&mut ct, -50, ph, v, ok, String::new(), None);
            n += 1;
            assert!(n < 40);
        }
        assert_eq!(ct.limit, Some(-22));
    }

    #[test]
    fn unstable_at_zero() {
        let mut ct = CoreTune::new(0, 0, 0);
        while ct.phase != Phase::Done {
            let (ph, v) = next_test(&ct, -50);
            apply_outcome(&mut ct, -50, ph, v, false, String::new(), None);
        }
        assert_eq!(ct.limit, Some(0));
        assert!(ct.unstable_at_zero);
    }
}
