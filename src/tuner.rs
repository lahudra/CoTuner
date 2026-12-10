//! The tuning pipeline.
//!
//! 1. Calibrate   — stock single-thread speed of every core (CO 0).
//! 2. PboCheck    — all cores 0 vs -10 under a power-limited load: proves CO is actually active.
//! 3. Search      — per core, round-robin, others held at 0:
//!                  coarse steps down from 0 (-10, -20, -25 ... floor) -> binary search between the
//!                  last pass and the first fail -> long confirmation at the limit (fail => +1, repeat).
//!                  Also watches single-thread throughput: if a deeper value gets *slower*
//!                  (clock stretching) it is treated as the limit, because going deeper only loses speed.
//! 4. Validate    — all cores together at limit + margin, mixed single/all-core/idle-transition
//!                  loads; a failing core is moved +1 and validation repeats.
//! 5. FinalBench  — stock vs profile, measured back to back, to show the real gain.
//!
//! Every risky step is journaled to disk first. After a BSOD/reboot the logon task resumes and the
//! value that was under test is recorded as unstable. SMU changes are volatile, so a reboot always
//! returns the PC to the BIOS settings.

use std::cell::RefCell;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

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

const COARSE: [i32; 10] = [-5, -10, -15, -20, -25, -30, -35, -40, -45, -50];
/// Single-thread slowdown that counts as clock stretching.
const STRETCH: f64 = 0.02;
const MAX_VALIDATE_ROUNDS: u32 = 15;
/// Per-core descent step below the all-core idle floor.
const PUSH_STEP: i32 = 3;
const ALL_CONFIRM_BACKOFF: i32 = 3;
/// Simulated all-core idle floor (sim mode only).
const SIM_IDLE_FLOOR: i32 = -12;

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
    for _ in 0..cycles as usize {
        for (kind, two, f) in mix {
            let lps = if kind == Kind::Rest { Vec::new() } else if two { both.clone() } else { one.clone() };
            plan.push((SegSpec { kind, lps, secs: cyc * f }, Some(c)));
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
    let mut plan = Vec::new();
    for _ in 0..cycles as usize {
        for (c, core) in ctx.topo.cores.iter().enumerate() {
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
}

static WHEA_WARNED: AtomicBool = AtomicBool::new(false);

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
            let r = p.run(mode, &spec.lps, spec.secs, seed, |el| {
                ui::progress(&tr!(
                    "  {D}{label} │ {:<8} {}T │ {:>3.0}% из {}{X}", "  {D}{label} │ {:<8} {}T │ {:>3.0}% of {}{X}",
                    spec.kind.name(),
                    spec.lps.len(),
                    (100.0 * (done + el) / total).min(100.0),
                    fmt_secs(total)
                ));
            });
            let lp = if spec.lps.len() <= 2 { spec.lps[0] } else { usize::MAX };
            runner::SegResult { error: r.error.map(|m| (lp, m)), rate: 0.0, aborted: r.aborted }
        } else if let (Some(yc), true) = (&ctx.yc, matches!(spec.kind, Kind::YcNative | Kind::YcAvx2)) {
            let build = if spec.kind == Kind::YcNative { crate::ycruncher::Build::Native } else { crate::ycruncher::Build::Avx2 };
            let y = yc.run(build, &spec.lps, spec.secs, |el| {
                ui::progress(&tr!(
                    "  {D}{label} │ {:<8} {}T │ {:>3.0}% из {}{X}", "  {D}{label} │ {:<8} {}T │ {:>3.0}% of {}{X}",
                    spec.kind.name(),
                    spec.lps.len(),
                    (100.0 * (done + el) / total).min(100.0),
                    fmt_secs(total)
                ));
            });
            // One y-cruncher error line does not say which thread failed: blame a core only if it ran on one.
            let lp = if spec.lps.len() <= 2 { spec.lps[0] } else { usize::MAX };
            runner::SegResult { error: y.error.map(|m| (lp, m)), rate: y.passed as f64, aborted: y.aborted }
        } else {
            runner::run(spec, &ctx.golden, seed, |el| {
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
            "  -> rate {:.1}/s err={:?} aborted={} in {:.1}s",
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
        if out.perf.is_none() && spec.kind == Kind::Scalar && spec.lps.len() == 1 {
            out.perf = Some(r.rate);
        }
        let window = t0.elapsed().as_millis() as u64 + 3000;
        match whea::query(window) {
            Ok(evs) => {
                if let Some(e) = evs.iter().find(|e| whea::relevant(e.id)) {
                    let by_apic = e.apic.and_then(|a| ctx.topo.core_of_apic(a));
                    let who = e.apic.map(|a| format!(", APIC {a}")).unwrap_or_default();
                    ui::log_only(&format!("WHEA event {} at {} apic {:?}", e.id, e.time, e.apic));
                    out.fail = Some((by_apic.or(*core), tr!("WHEA {} — аппаратная ошибка CPU{who}", "WHEA {}: CPU hardware error{who}", e.id)));
                    return Ok(out);
                }
            }
            Err(e) => {
                if !WHEA_WARNED.swap(true, Ordering::SeqCst) {
                    sayl!("  {Y}не могу читать журнал WHEA ({e}); ловлю только ошибки вычислений и краши{X}", "  {Y}cannot read the WHEA log ({e}); catching only computation errors and crashes{X}");
                }
            }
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
    Ok(Ok((r.rate, temp)))
}

fn journal(st: &mut State, path: &Path, kind: RunKind) -> Result<(), String> {
    st.running = Some(Running { kind, boot: sys::boot_time(), started: sys::now_unix() });
    st.save(path)
}

// ---------------------------------------------------------------- search logic

pub fn next_test(ct: &CoreTune, floor: i32) -> (Phase, i32) {
    match ct.phase {
        Phase::Coarse => match COARSE.iter().map(|&v| v.max(floor)).find(|&v| v < ct.last_pass) {
            Some(v) => (Phase::Coarse, v),
            None => (Phase::Confirm, ct.last_pass),
        },
        Phase::Fine => {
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

/// Per-core descent from the idle floor: steps of PUSH_STEP, then bisect after the first failure.
/// Confirm means "done": the long confirmation is the all-core validation that follows.
pub fn next_push(ct: &CoreTune, floor: i32) -> (Phase, i32) {
    match ct.phase {
        Phase::Coarse => {
            let v = (ct.last_pass - PUSH_STEP).max(floor);
            if v < ct.last_pass {
                (Phase::Coarse, v)
            } else {
                (Phase::Confirm, ct.last_pass)
            }
        }
        Phase::Fine => next_test(ct, floor),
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
        Some(c) => {
            p[c] = (p[c] + 1).min(0);
            st.cores[c].validate_fails += 1;
            sayl!("  {R}✗ ядро {c}: {why}{X} → CO ядра {c} теперь {:+}", "  {R}✗ core {c}: {why}{X} → CO of core {c} is now {:+}", p[c]);
        }
        None => {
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
            st.warnings.push(tr!("Проверка PBO (все ядра -10) упала: какое-то ядро слабое, поиск это учтёт.", "The PBO check (all cores -10) crashed: some core is weak, the search will account for it."));
            st.stage = Stage::IdleFloor;
        }
        RunKind::AllCore { value, phase } => {
            sayl!("  → все ядра, CO {value:+}: записываю как нестабильное", "  → all cores, CO {value:+}: recorded as unstable");
            let floor = st.floor;
            if let Some(a) = st.all.as_mut() {
                all_outcome(a, floor, phase, value, false, tr!("краш ({how})", "crash ({how})"));
            }
        }
        RunKind::CoreTest { core, value, phase } => {
            sayl!("  → ядро {core}, CO {value:+}: записываю как нестабильное", "  → core {core}, CO {value:+}: recorded as unstable");
            apply_outcome(&mut st.cores[core], st.floor, phase, value, false, tr!("краш ({how})", "crash ({how})"), None);
        }
        RunKind::Validate { core } => bump(st, core, &tr!("краш при общей проверке ({how})", "crash during the all-core check ({how})")),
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

fn calibrate(ctx: &Ctx, st: &mut State, path: &Path) -> Res<()> {
    let d = st.preset.dur();
    sayl!("{B}Этап 1/6 — калибровка:{X} скорость каждого ядра на стоке (CO 0)", "{B}Stage 1/6, calibration:{X} each core's speed at stock (CO 0)");
    ctx.set_all(&vec![0; ctx.n()])?;
    journal(st, path, RunKind::Calibrate)?;
    for c in 0..ctx.n() {
        let lp = ctx.topo.cores[c].lps[0];
        match bench(ctx, Kind::Scalar, vec![lp], d.perf + 1.0, &tr!("ядро {c}", "core {c}"))? {
            Ok(rate) => {
                st.cores[c].base_perf = Some(rate);
                sayl!("  ядро {c}: {rate:.1} ед/с", "  core {c}: {rate:.1} u/s");
            }
            Err((_, m)) => {
                st.running = None;
                st.save(path)?;
                return Err(Stop::Fatal(tr!(
                    "ошибка уже на стоке (CO 0), ядро {c}: {m}. Система нестабильна без андервольта — сначала разберись с RAM/BIOS.", "error already at stock (CO 0), core {c}: {m}. The system is unstable without any undervolt: sort out RAM/BIOS first."
                )));
            }
        }
    }
    if !ctx.is_sim() {
        map_probe(ctx, st, path)?;
    }
    st.running = None;
    st.stage = Stage::PboCheck;
    st.save(path)?;
    Ok(())
}

/// Safe check that CO really lands on the core we load: +30 (more voltage, cannot destabilize)
/// on the mapped slot should lower that core's boost a little.
fn map_probe(ctx: &Ctx, st: &mut State, path: &Path) -> Res<()> {
    let d = st.preset.dur();
    sayl!("  {D}проверка карты ядер: CO +30 (больше напряжения, безопасно) должен замедлить именно своё ядро{X}", "  {D}core map check: CO +30 (more voltage, safe) must slow down exactly its own core{X}");
    let mut reacted = Vec::new();
    for c in 0..ctx.n() {
        let lp = ctx.topo.cores[c].lps[0];
        ctx.set(c, 30)?;
        let r = bench(ctx, Kind::Scalar, vec![lp], d.perf + 1.0, &tr!("ядро {c} +30", "core {c} +30"));
        ctx.set(c, 0)?;
        let rate = match r? {
            Ok(x) => x,
            Err((_, m)) => {
                sayl!("  {Y}ядро {c}: ошибка даже при +30 ({m}){X}", "  {Y}core {c}: error even at +30 ({m}){X}");
                continue;
            }
        };
        let base = st.cores[c].base_perf.unwrap_or(rate).max(1e-9);
        let delta = rate / base - 1.0;
        if delta < -0.015 {
            reacted.push(c);
        }
        sayl!("  ядро {c}: {:+.1}% при CO +30", "  core {c}: {:+.1}% at CO +30", delta * 100.0);
    }
    let n = ctx.n();
    let msg = if reacted.len() == n {
        tr!("{G}карта ядер подтверждена: каждое ядро реагирует на свой CO{X}", "{G}core map confirmed: each core reacts to its own CO{X}")
    } else if reacted.is_empty() {
        tr!("{D}+30 не влияет на частоту на стоке — проверка неоднозначна, полагаюсь на фьюзы процессора{X}", "{D}+30 does not change the clock at stock: the check is inconclusive, relying on the CPU fuses{X}")
    } else {
        let w = tr!(
            "на +30 отреагировали не все ядра ({:?} из {n}). Обычно это запас по напряжению, но если итог покажется странным — \
             сверь нумерацию через cotuner verify после ввода в BIOS.",
            "not all cores reacted to +30 ({:?} of {n}). Usually that is voltage headroom, but if the result looks odd, \
             check the numbering with cotuner verify after entering values in BIOS.",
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
    sayl!("{B}Этап 2/6 — проверка, что Curve Optimizer реально работает{X} (все ядра: CO 0 против -10)", "{B}Stage 2/6, checking that Curve Optimizer really works{X} (all cores: CO 0 vs -10)");
    journal(st, path, RunKind::PboCheck)?;
    let all = ctx.topo.all_lps();
    let (zero, ten) = (vec![0; n], vec![-10; n]);
    let (mut s0, mut s1) = (0.0, 0.0);
    let mut failed = None;
    'outer: for _ in 0..2 {
        for (vals, acc) in [(&zero, &mut s0), (&ten, &mut s1)] {
            ctx.set_all(vals)?;
            match bench(ctx, ctx.heavy(), all.clone(), d.bench, ui::l("проверка PBO", "PBO check"))? {
                Ok(r) => *acc += r,
                Err(e) => {
                    failed = Some(e);
                    break 'outer;
                }
            }
        }
    }
    ctx.set_all(&zero)?;
    st.running = None;
    if let Some((_, m)) = failed {
        sayl!("  {Y}ошибка при CO -10 на всех ядрах ({m}) — значит есть слабое ядро, поиск это учтёт{X}", "  {Y}error at CO -10 on all cores ({m}): there is a weak core, the search will account for it{X}");
        st.warnings.push(tr!("При проверке PBO на -10 была ошибка: как минимум одно ядро слабое.", "The PBO check at -10 had an error: at least one core is weak."));
    } else {
        let gain = s1 / s0.max(1e-9) - 1.0;
        st.pbo_gain = Some(gain);
        sayl!("  нагрузка на все ядра: CO 0 → {:.0}, CO -10 → {:.0} ед/с ({}{:+.1}%{X})", "  all-core load: CO 0 → {:.0}, CO -10 → {:.0} u/s ({}{:+.1}%{X})", s0 / 2.0, s1 / 2.0, if gain > 0.005 { G } else { Y }, gain * 100.0);
        if gain < 0.005 && !ctx.is_sim() {
            let w = ui::l(
                "CO почти не влияет на скорость. Возможно, PBO выключен в BIOS (нужно Enabled/Advanced), \
                 или процессор упирается не в питание. Подбор всё равно найдёт стабильные значения.",
                "CO barely affects speed. PBO may be disabled in BIOS (needs Enabled/Advanced), \
                 or the CPU is not power-limited. Tuning will still find stable values.",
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
    st.stage = Stage::IdleFloor;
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

fn core_test(ctx: &Ctx, st: &mut State, path: &Path, c: usize, phase: Phase, v: i32) -> Res<()> {
    let d = st.preset.dur();
    let secs = match phase {
        Phase::Coarse => d.coarse,
        Phase::Fine => d.fine,
        _ => d.confirm,
    };
    let plan = core_recipe(ctx, c, secs);
    let est: f64 = plan.iter().map(|(s, _)| s.secs + d.gap).sum();
    sayl!("{C}▶ ядро {c}{X}: CO {B}{v:+}{X} — {} (~{})", "{C}▶ core {c}{X}: CO {B}{v:+}{X}, {} (~{})", phase.ru(), fmt_secs(est));
    journal(st, path, RunKind::CoreTest { core: c, value: v, phase })?;
    // Others sit at their current passing values: the shared rail at idle is set by all cores
    // together (every core alone survived -45 at idle; all of them at -45 crashed in a minute).
    let mut prof: Vec<i32> = st.cores.iter().map(|k| k.last_pass).collect();
    prof[c] = v;
    ctx.set_all(&prof)?;
    if let Some(lim) = ctx.sim_limit(c) {
        if v <= lim - 8 {
            sayl!("  {Y}[SIM] имитирую краш системы на этом значении{X}", "  {Y}[SIM] simulating a system crash at this value{X}");
            std::process::exit(77);
        }
    }
    let t0 = Instant::now();
    let simf = |_: Option<usize>| {
        ctx.sim_limit(c).filter(|&l| v < l).map(|_| tr!("[SIM] ошибка вычислений", "[SIM] computation error"))
    };
    let out = run_seq(ctx, &tr!("ядро {c} CO {v:+}", "core {c} CO {v:+}"), &plan, d.gap, &mut |_| Ok(()), &simf)?;
    let mut aborted = out.aborted;
    let mut fail = out.fail.map(|(_, m)| m);
    let mut perf = out.perf;

    // Clock-stretch guard: deeper CO must not make the core slower.
    if !aborted && fail.is_none() && phase != Phase::Confirm && !ctx.is_sim() {
        if let Some(p) = perf {
            let ct = &st.cores[c];
            let reference = ct.best_perf.unwrap_or(0.0).max(ct.base_perf.unwrap_or(0.0));
            if reference > 0.0 && p < reference * (1.0 - STRETCH) {
                sayl!("  {Y}скорость ниже лучшей на {:.1}% — перепроверяю (clock stretching?){X}", "  {Y}speed is {:.1}% below the best, rechecking (clock stretching?){X}", (1.0 - p / reference) * 100.0);
                let mut best = p;
                for _ in 0..2 {
                    match bench(ctx, Kind::Scalar, vec![ctx.topo.cores[c].lps[0]], d.perf + 1.0, ui::l("перепроверка", "recheck")) {
                        Err(Stop::Abort) => {
                            aborted = true;
                            break;
                        }
                        Err(e) => return Err(e),
                        Ok(Err((_, m))) => {
                            fail = Some(m);
                            break;
                        }
                        Ok(Ok(r)) => best = best.max(r),
                    }
                }
                perf = Some(best);
                if !aborted && fail.is_none() && best < reference * (1.0 - STRETCH) {
                    fail = Some(tr!(
                        "скорость упала на {:.1}% (clock stretching): глубже — только медленнее", "speed dropped by {:.1}% (clock stretching): deeper is only slower",
                        (1.0 - best / reference) * 100.0
                    ));
                }
            }
        }
    }

    ctx.set_all(&vec![0; ctx.n()])?;
    st.active_secs += t0.elapsed().as_secs_f64();
    st.running = None;
    if aborted {
        st.save(path)?;
        return Err(Stop::Abort);
    }
    let ok = fail.is_none();
    if ok {
        if let Some(p) = perf {
            let b = &mut st.cores[c].best_perf;
            *b = Some(b.map_or(p, |x: f64| x.max(p)));
        }
        let rel = match (perf, st.cores[c].base_perf) {
            (Some(p), Some(b)) if b > 0.0 => tr!(" · скорость {:.1}% от стока", " · speed {:.1}% of stock", p / b * 100.0),
            _ => String::new(),
        };
        sayl!("  {G}✓ CO {v:+} стабильно{X}{D}{rel}{X}", "  {G}✓ CO {v:+} stable{X}{D}{rel}{X}");
    } else {
        say!("  {R}✗ CO {v:+}: {}{X}", fail.as_deref().unwrap_or(""));
    }
    let floor = st.floor;
    apply_outcome(&mut st.cores[c], floor, phase, v, ok, fail.unwrap_or_default(), perf);
    st.save(path)?;
    Ok(())
}

/// All-core idle results are noisy (-45 passed 3 min once and crashed in 50 s another time), and
/// every failure there is a hard crash: so a failed confirmation backs off by 3, not by 1.
fn all_outcome(a: &mut CoreTune, floor: i32, phase: Phase, v: i32, ok: bool, note: String) {
    apply_outcome(a, floor, phase, v, ok, note, None);
    if phase == Phase::Confirm && !ok && a.phase == Phase::Confirm {
        a.last_pass = (v + ALL_CONFIRM_BACKOFF).min(0);
    }
}

fn idle_floor(ctx: &Ctx, st: &mut State, path: &Path) -> Res<()> {
    let d = st.preset.dur();
    let n = ctx.n();
    sayl!("{B}Этап 3/6 — общий предел в простое{X}: все ядра опускаются вместе (простой, пробуждения, лёгкая нагрузка)", "{B}Stage 3/6, shared idle limit{X}: all cores lowered together (idle, wake-ups, light load)");
    if st.all.is_none() {
        st.all = Some(CoreTune::new(usize::MAX, 0, 0));
    }
    loop {
        if sys::aborted() {
            return Err(Stop::Abort);
        }
        let a = st.all.as_ref().unwrap();
        if a.phase == Phase::Done {
            break;
        }
        let (phase, v) = next_test(a, st.floor);
        let secs = match phase {
            Phase::Coarse => d.idle_coarse,
            Phase::Fine => d.idle_fine,
            _ => d.idle_confirm,
        };
        let plan = idle_recipe(ctx, secs);
        let est: f64 = plan.iter().map(|(s, _)| s.secs + d.gap).sum();
        sayl!("{C}▶ все ядра{X}: CO {B}{v:+}{X} — {} (~{})", "{C}▶ all cores{X}: CO {B}{v:+}{X}, {} (~{})", phase.ru(), fmt_secs(est));
        journal(st, path, RunKind::AllCore { value: v, phase })?;
        ctx.set_all(&vec![v; n])?;
        if ctx.is_sim() && v <= SIM_IDLE_FLOOR - 8 {
            sayl!("  {Y}[SIM] имитирую краш системы на этом значении{X}", "  {Y}[SIM] simulating a system crash at this value{X}");
            std::process::exit(77);
        }
        let t0 = Instant::now();
        let simf = |_: Option<usize>| (ctx.is_sim() && v < SIM_IDLE_FLOOR).then(|| tr!("[SIM] ошибка в простое", "[SIM] error at idle"));
        let out = run_seq(ctx, &tr!("все ядра CO {v:+}", "all cores CO {v:+}"), &plan, d.gap, &mut |_| Ok(()), &simf)?;
        ctx.set_all(&vec![0; n])?;
        st.active_secs += t0.elapsed().as_secs_f64();
        st.running = None;
        if out.aborted {
            st.save(path)?;
            return Err(Stop::Abort);
        }
        let fail = out.fail.map(|(_, m)| m);
        match &fail {
            None => sayl!("  {G}✓ все ядра на CO {v:+} стабильны{X}", "  {G}✓ all cores at CO {v:+} stable{X}"),
            Some(m) => sayl!("  {R}✗ все ядра на CO {v:+}: {m}{X}", "  {R}✗ all cores at CO {v:+}: {m}{X}"),
        }
        let floor = st.floor;
        all_outcome(st.all.as_mut().unwrap(), floor, phase, v, fail.is_none(), fail.unwrap_or_default());
        st.save(path)?;
    }
    let a = st.all.as_ref().unwrap();
    let base = a.limit.unwrap_or(0);
    let hist: String = a.history.iter().map(|h| format!("{}{:+}{X} ", if h.ok { G } else { R }, h.value)).collect();
    sayl!("  все ядра: {hist}→ {G}{B}общий предел {base:+}{X}", "  all cores: {hist}→ {G}{B}shared limit {base:+}{X}");
    st.base = base;
    st.warnings.push(if base <= st.floor {
        tr!(
            "Все ядра вместе прошли проверку простоя вплоть до нижней границы {base:+} (глубже не проверялось: --floor).",
            "All cores together passed the idle check down to the lower bound {base:+} (deeper was not tested: --floor)."
        )
    } else {
        tr!(
            "Общий предел в простое (все ядра вместе): {base:+}. Ниже него ядра опускались только по одному.",
            "Shared idle limit (all cores together): {base:+}. Below it cores were lowered one at a time."
        )
    });
    for ct in st.cores.iter_mut() {
        ct.last_pass = base;
        if base <= st.floor {
            ct.limit = Some(base);
            ct.phase = Phase::Done;
        }
    }
    st.stage = Stage::Search;
    st.save(path)?;
    Ok(())
}

fn search(ctx: &Ctx, st: &mut State, path: &Path) -> Res<()> {
    sayl!(
        "{B}Этап 4/6 — опускаю ядра по одному{X} от общего предела {:+} шагом {PUSH_STEP} (остальные ядра на своих текущих значениях)", "{B}Stage 4/6, lowering cores one at a time{X} from the shared limit {:+} in steps of {PUSH_STEP} (other cores stay at their current values)",
        st.base
    );
    print_board(st);
    loop {
        if sys::aborted() {
            return Err(Stop::Abort);
        }
        let n = st.cores.len();
        let Some(c) = (1..=n).map(|k| (st.rr + k) % n).find(|&c| st.cores[c].phase != Phase::Done) else {
            break;
        };
        st.rr = c;
        let (phase, v) = next_push(&st.cores[c], st.floor);
        if phase == Phase::Confirm {
            let ct = &mut st.cores[c];
            ct.limit = Some(ct.last_pass);
            ct.phase = Phase::Done;
            st.save(path)?;
            print_board(st);
            continue;
        }
        core_test(ctx, st, path, c, phase, v)?;

    }
    let profile: Vec<i32> = st.cores.iter().map(|k| (k.limit.unwrap_or(0) + st.margin).min(0)).collect();
    sayl!("{G}Пределы найдены.{X} Профиль для общей проверки (предел + запас {}): {}", "{G}Limits found.{X} Profile for the all-core check (limit + margin {}): {}", st.margin, fmt_vals(&profile));
    st.profile = Some(profile);
    st.stage = Stage::Validate;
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
    ctx.set_all(&profile)?;
    let plan = validate_recipe(ctx, d.validate);
    let t0 = Instant::now();
    let simf = |core: Option<usize>| {
        let c = core?;
        let l = ctx.sim_vlimit(c)?;
        (profile[c] < l).then(|| tr!("[SIM] ошибка на общей проверке", "[SIM] error in the all-core check"))
    };
    let out = {
        let mut on_seg = |core: Option<usize>| journal(st, path, RunKind::Validate { core });
        run_seq(ctx, ui::l("общая проверка", "all-core check"), &plan, d.gap, &mut on_seg, &simf)?
    };
    ctx.set_all(&vec![0; n])?;
    st.active_secs += t0.elapsed().as_secs_f64();
    st.running = None;
    if out.aborted {
        st.save(path)?;
        return Err(Stop::Abort);
    }
    st.validate_rounds += 1;
    match out.fail {
        None => {
            sayl!("  {G}✓ профиль стабилен на всех нагрузках{X}", "  {G}✓ profile stable under all loads{X}");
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

fn final_bench(ctx: &Ctx, st: &mut State, path: &Path) -> Res<()> {
    let d = st.preset.dur();
    let n = ctx.n();
    sayl!("{B}Этап 6/6 — замер прироста{X}: сток против профиля, по очереди", "{B}Stage 6/6, measuring the gain{X}: stock vs profile, alternating");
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
    let mut acc = [[0.0f64; 3]; 2]; // [stock/profile][fma, ntt, single]
    let mut temps: [Vec<f64>; 2] = [Vec::new(), Vec::new()];
    for _ in 0..2 {
        for (i, vals) in [&zeros, &profile].into_iter().enumerate() {
            ctx.set_all(vals)?;
            let loads = [(ctx.heavy(), all.clone()), (Kind::NttL2, all.clone()), (Kind::Scalar, single.clone())];
            for (j, (kind, lps)) in loads.into_iter().enumerate() {
                // The all-core heavy load runs longer so temperature and clocks settle.
                let secs = if j == 0 { d.bench * 2.5 } else { d.bench };
                match bench_t(ctx, kind, lps, secs, if i == 0 { ui::l("сток", "stock") } else { ui::l("профиль", "profile") })? {
                    Ok((r, t)) => {
                        acc[i][j] += r;
                        if j == 0 {
                            temps[i].extend(t);
                        }
                    }
                    Err((core, m)) => {
                        ctx.set_all(&zeros)?;
                        st.running = None;
                        if i == 1 {
                            bump(st, core, &tr!("ошибка на финальном замере: {m}", "error in the final measurement: {m}"));
                            st.stage = Stage::Validate;
                            st.save(path)?;
                            return Ok(());
                        }
                        st.save(path)?;
                        return Err(Stop::Fatal(tr!("ошибка на стоке во время замера: {m}", "error at stock during the measurement: {m}")));
                    }
                }
            }
        }
    }
    let g = |j: usize| acc[1][j] / acc[0][j].max(1e-9) - 1.0;
    let avg = |v: &Vec<f64>| (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64);
    st.gains = Some(Gains { fma: g(0), ntt: g(1), single: g(2), temp_stock: avg(&temps[0]), temp_profile: avg(&temps[1]) });
    ctx.set_all(&st.original.clone())?;
    st.running = None;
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
    let reco = st.profile.clone()?;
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
    wl!(s, "MAX       — предел, прошедший долгий тест ядра (без запаса).", "MAX       = the limit that passed the long per-core test (no margin).");
    wl!(s, "РЕКОМЕНД. — проверено всеми ядрами вместе. Это и вбивай в BIOS.", "RECOMMEND = verified with all cores together. Enter this in BIOS.");
    wl!(s, "SAFE      — РЕКОМЕНД. + 3, если вдруг будут редкие вылеты/WHEA.", "SAFE      = RECOMMEND + 3, in case of rare crashes/WHEA.");
    if let Some(g) = &st.gains {
        let _ = writeln!(s);
        wl!(s,
            "Прирост с профилем: многопоток FMA {:+.1}% · многопоток NTT {:+.1}% · одно ядро {:+.1}%", "Gain with the profile: multi-thread FMA {:+.1}% · multi-thread NTT {:+.1}% · single core {:+.1}%",
            g.fma * 100.0,
            g.ntt * 100.0,
            g.single * 100.0
        );
        wl!(s, "(одно ядро на стоке и так упирается в заводской потолок частоты — там прирост мал, основной выигрыш в многопотоке и температурах)", "(a single core already hits the factory clock ceiling at stock, so the gain there is small; the main win is multi-thread and temperatures)");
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
    let _ = ctx.set_all(&st.original.clone());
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

fn run_inner(ctx: &Ctx, st: &mut State, path: &Path, interactive: bool) -> Res<()> {
    resolve_journal(st, path)?;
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
            Stage::IdleFloor => idle_floor(ctx, st, path)?,
            Stage::Search => search(ctx, st, path)?,
            Stage::Validate => validate(ctx, st, path)?,
            Stage::FinalBench => final_bench(ctx, st, path)?,
            Stage::Done => return finish(ctx, st, path),
        }
    }
}

/// Run / resume the whole pipeline. Always leaves CO at BIOS values and state saved.
pub fn run(ctx: &Ctx, st: &mut State, path: &Path, interactive: bool) -> Result<(), String> {
    let r = run_inner(ctx, st, path, interactive);
    let cleanup = |st: &mut State| {
        let _ = ctx.set_all(&st.original.clone());
        st.running = None;
        let _ = st.save(path);
        if !ctx.is_sim() {
            sys::delete_resume_task();
        }
        sys::mark_cleaned();
    };
    match r {
        Ok(()) => {
            sys::mark_cleaned();
            Ok(())
        }
        Err(Stop::Abort) => {
            cleanup(st);
            sayl!("\n{Y}Остановлено.{X} Прогресс сохранён, CO возвращены к значениям BIOS.", "\n{Y}Stopped.{X} Progress saved, CO restored to the BIOS values.");
            sayl!("Продолжить с этого места: {B}cotuner resume{X} (или пункт 5 в меню).", "Continue from here: {B}cotuner resume{X} (or menu item 5).");
            Ok(())
        }
        Err(Stop::Fatal(e)) => {
            cleanup(st);
            Err(e)
        }
    }
}

pub fn new_state(ctx: &Ctx, preset: Preset, floor: i32, margin: i32) -> Result<State, String> {
    let original = ctx.get_all()?;
    let n = ctx.n();
    Ok(State {
        version: 1,
        preset,
        floor,
        margin,
        cpu: ctx.cpu.clone(),
        sim: ctx.is_sim(),
        stage: Stage::Calibrate,
        cores: ctx.topo.cores.iter().map(|c| CoreTune::new(c.idx, c.ccd, c.slot)).collect(),
        original,
        profile: None,
        validate_rounds: 0,
        pbo_gain: None,
        warnings: Vec::new(),
        gains: None,
        running: None,
        crashes: 0,
        rr: n - 1,
        started: sys::now_unix(),
        active_secs: 0.0,
        all: None,
        base: 0,
    })
}

/// Rough total duration estimate for the plan.
/// Wall time of a plan: segment lengths, gaps, and ~1 s per segment of start-up overhead.
fn plan_secs(plan: &Plan, gap: f64) -> f64 {
    plan.iter().map(|(s, _)| s.secs + gap + 1.0).sum()
}

pub fn estimate(n: usize, p: Preset) -> f64 {
    let d = p.dur();
    let per_core = 3.0 * d.coarse + 3.0 * d.fine + 1.3 * d.confirm;
    let idle = 3.0 * d.idle_coarse + 3.0 * d.idle_fine + 1.2 * d.idle_confirm + 3.0 * 150.0;
    (idle + n as f64 * per_core + 1.3 * d.validate + 12.0 * d.bench + n as f64 * d.perf) * 1.08
}

pub fn status(st: &State) {
    sayl!("Этап: {:?} · пресет {} · крашей {} · время тестов {}", "Stage: {:?} · preset {} · crashes {} · test time {}", st.stage, st.preset.name(), st.crashes, fmt_secs(st.active_secs));
    print_board(st);
    if let Some(p) = &st.profile {
        sayl!("Профиль: {}", "Profile: {}", fmt_vals(p));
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
    let out = run_seq(ctx, "verify", &plan, d.gap, &mut on_seg, &|_| None)?;
    let _ = std::fs::remove_file(&jpath);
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
        (per_core / 60.0).round(),
        ctx.n(),
        fmt_secs(per_core * ctx.n() as f64)
    );
    let jpath = ctx.dir.join("verify.json");
    let mut failed: Vec<(usize, String)> = Vec::new();
    for (c, core) in ctx.topo.cores.iter().enumerate() {
        let mut plan: Plan = Vec::new();
        for &(kind, share) in &kinds {
            let mut left = per_core * share;
            while left > 1.0 {
                let secs = left.min(60.0);
                plan.push((SegSpec { kind, lps: vec![core.lps[0]], secs }, Some(c)));
                left -= secs;
            }
        }
        let mut on_seg = |core: Option<usize>| -> Result<(), String> {
            let j = VerifyJournal { core, boot: sys::boot_time() };
            std::fs::write(&jpath, serde_json::to_string(&j).unwrap()).map_err(|e| e.to_string())
        };
        let out = run_seq(ctx, &tr!("ядро {c}", "core {c}"), &plan, 0.0, &mut on_seg, &|_| None)?;
        if out.aborted {
            let _ = std::fs::remove_file(&jpath);
            sayl!("{Y}Прервано.{X}", "{Y}Interrupted.{X}");
            return Ok(());
        }
        match out.fail {
            None => sayl!("  {G}✓ ядро {c} (CO {:+}): без ошибок{X}", "  {G}✓ core {c} (CO {:+}): no errors{X}", cur[c]),
            Some((_, m)) => {
                sayl!("  {R}✗ ядро {c} (CO {:+}): {m}{X}", "  {R}✗ core {c} (CO {:+}): {m}{X}", cur[c]);
                failed.push((c, m));
            }
        }
    }
    let _ = std::fs::remove_file(&jpath);
    sys::mark_cleaned();
    if failed.is_empty() {
        sayl!("{G}{B}✓ Все ядра прошли.{X}", "{G}{B}✓ All cores passed.{X}");
    } else {
        for (c, _) in &failed {
            sayl!("{R}→ ядро {c}: подними CO на 2 ближе к нулю ({:+}) и повтори.{X}", "{R}→ core {c}: raise CO by 2 towards zero ({:+}) and repeat.{X}", (cur[*c] + 2).min(0));
        }
    }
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
    fn search_finds_exact_limit() {
        for limit in -50..=0 {
            let (found, tests) = simulate(limit, -50);
            assert_eq!(found, limit, "limit {limit}");
            assert!(tests <= 14, "too many tests ({tests}) for limit {limit}");
        }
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
