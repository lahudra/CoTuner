//! Diagnostic: apply one CO to all cores at runtime and run the workloads at several
//! frequency caps (Windows "maximum processor state") plus idle. Answers whether the
//! tuner missed instability because it only tested the top of the V/F curve.

use crate::runner::{self, SegSpec};
use crate::tuner::Ctx;
use crate::work::Kind;
use crate::{say, sys, ui, whea};
use std::process::Command;

const CAP_FILE: &str = "powercap-restore.txt";

fn powercfg(args: &[&str]) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    let o = Command::new(crate::sys::sys_tool("powercfg.exe"))
        .args(args)
        .creation_flags(0x0800_0000)
        .output()
        .map_err(|e| format!("powercfg: {e}"))?;
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

fn get_setting(name: &str) -> Result<u32, String> {
    let out = powercfg(&["/query", "SCHEME_CURRENT", "SUB_PROCESSOR", name])?;
    let line = out.lines().find(|l| l.contains("Current AC")).ok_or_else(|| crate::tr!("powercfg: нет Current AC", "powercfg: no Current AC"))?;
    let hex = line.rsplit("0x").next().ok_or_else(|| crate::tr!("powercfg: формат", "powercfg: format"))?.trim();
    u32::from_str_radix(hex, 16).map_err(|e| format!("powercfg: {e}"))
}

/// Cap state packed as pct*100000 + mhz (PROCFREQMAX, 0 = unlimited).
fn get_cap() -> Result<u32, String> {
    let pct = get_setting("PROCTHROTTLEMAX")?;
    let mhz = get_setting("PROCFREQMAX").unwrap_or(0);
    Ok(pct * 100_000 + mhz)
}

fn set_both(pct: u32, mhz: u32) -> Result<(), String> {
    powercfg(&["/setacvalueindex", "SCHEME_CURRENT", "SUB_PROCESSOR", "PROCTHROTTLEMAX", &pct.to_string()])?;
    powercfg(&["/setacvalueindex", "SCHEME_CURRENT", "SUB_PROCESSOR", "PROCFREQMAX", &mhz.to_string()])?;
    powercfg(&["/setactive", "SCHEME_CURRENT"])?;
    Ok(())
}

/// Restore a packed state from get_cap().
fn set_cap(packed: u32) -> Result<(), String> {
    set_both(packed / 100_000, packed % 100_000)
}

/// A test limit: <=100 is a percent cap, >100 is a max frequency in MHz.
fn apply_limit(l: u32) -> Result<(), String> {
    if l <= 100 {
        set_both(l, 0)
    } else {
        set_both(100, l)
    }
}

/// If a previous probe crashed the PC, the power-plan cap is still lowered: put it back.
pub fn restore_cap_if_left(dir: &std::path::Path) {
    let f = dir.join(CAP_FILE);
    if let Ok(s) = std::fs::read_to_string(&f) {
        if let Ok(v) = s.trim().parse::<u32>() {
            // Old format was a bare percent; new one is packed pct*100000+mhz.
            let r = if v <= 100 { set_both(v, 0) } else { set_cap(v) };
            if r.is_ok() {
                ui::log_only(&format!("probe: restored PROCTHROTTLEMAX={v} after interrupted probe"));
                let _ = std::fs::remove_file(&f);
            }
        }
    }
}

pub fn run(ctx: &Ctx, co: i32, caps: &[u32]) -> Result<(), String> {
    let orig_cap = get_cap()?;
    let orig_co = ctx.get_all()?;
    std::fs::write(ctx.dir.join(CAP_FILE), orig_cap.to_string()).map_err(|e| e.to_string())?;
    crate::sayl!("probe: CO {co} на всех ядрах, лимиты {caps:?} (<=100 — %, больше — МГц)", "probe: CO {co} on all cores, caps {caps:?} (<=100 is %, above is MHz)");
    let res = (|| -> Result<(), String> {
        ctx.set_all(&vec![co; ctx.n()])?;
        let all = ctx.topo.all_lps();
        let firsts = ctx.topo.first_lps();
        let heavy = if ctx.golden.avx512 { Kind::Fma512 } else { Kind::Fma256 };
        for &cap in caps {
            apply_limit(cap)?;
            sys::sleep_abortable(1.0);
            let mut segs: Vec<(String, SegSpec)> = Vec::new();
            for c in &ctx.topo.cores {
                segs.push((crate::tr!("ядро {} INT 1T", "core {} INT 1T", c.idx), SegSpec { kind: Kind::Scalar, lps: vec![c.lps[0]], secs: 8.0 }));
                segs.push((crate::tr!("ядро {} BURST 1T", "core {} BURST 1T", c.idx), SegSpec { kind: Kind::Bursty, lps: vec![c.lps[0]], secs: 8.0 }));
            }
            segs.push((crate::tr!("NTT-L2 все", "NTT-L2 all"), SegSpec { kind: Kind::NttL2, lps: all.clone(), secs: 20.0 }));
            segs.push((crate::tr!("{} все", "{} all", heavy.name()), SegSpec { kind: heavy, lps: all.clone(), secs: 20.0 }));
            segs.push((crate::tr!("BURST по ядру", "BURST per core"), SegSpec { kind: Kind::Bursty, lps: firsts.clone(), secs: 20.0 }));
            for (i, (label, spec)) in segs.iter().enumerate() {
                if sys::aborted() {
                    return Err(crate::tr!("остановлено", "stopped"));
                }
                ui::log_only(&format!("probe cap={cap} co={co} {label}"));
                let r = runner::run(spec, &ctx.golden, 777 + i as u64, |el| {
                    ui::progress(&format!("  [{cap}] {label} {:.0}%", 100.0 * el / spec.secs))
                });
                let w = whea::query((spec.secs as u64 + 5) * 1000).unwrap_or_default();
                let w: Vec<_> = w.into_iter().filter(|e| whea::relevant(e.id)).collect();
                crate::sayl!("  [{cap:>4}] {label:<18} {:>9.1} ед/с  err={:?} whea={}", "  [{cap:>4}] {label:<18} {:>9.1} u/s  err={:?} whea={}", r.rate, r.error, w.len());
                if r.error.is_some() || !w.is_empty() {
                    crate::sayl!("  ✗ НАЙДЕНА ОШИБКА при лимите {cap}", "  ✗ ERROR FOUND at cap {cap}");
                    return Ok(());
                }
            }
        }
        crate::sayl!("  простой 60 с...", "  idle 60 s...");
        ui::log_only(&format!("probe idle co={co}"));
        sys::sleep_abortable(60.0);
        let w: Vec<_> = whea::query(65_000).unwrap_or_default().into_iter().filter(|e| whea::relevant(e.id)).collect();
        crate::sayl!("  простой: whea={}", "  idle: whea={}", w.len());
        Ok(())
    })();
    let _ = ctx.set_all(&orig_co);
    let _ = set_cap(orig_cap);
    let _ = std::fs::remove_file(ctx.dir.join(CAP_FILE));
    crate::sayl!("probe: CO и лимит частоты возвращены ({}% / {} МГц)", "probe: CO and clock cap restored ({}% / {} MHz)", orig_cap / 100_000, orig_cap % 100_000);
    res
}

/// Idle test, one core at a time: that core at `co`, the rest at 0, system idle.
/// The -45 all-core probe passed every load at every clock and then crashed at idle.
pub fn run_idle_each(ctx: &Ctx, co: i32, secs: f64) -> Result<(), String> {
    let orig_co = ctx.get_all()?;
    crate::sayl!("probe idle: по очереди одно ядро на CO {co}, остальные 0, простой {secs:.0} с на ядро", "probe idle: one core at a time at CO {co}, others at 0, {secs:.0} s idle per core");
    let res = (|| -> Result<(), String> {
        for c in 0..ctx.n() {
            let mut v = vec![0; ctx.n()];
            v[c] = co;
            ctx.set_all(&v)?;
            crate::sayl!("  простой: ядро {c} на CO {co}...", "  idle: core {c} at CO {co}...");
            sys::sleep_abortable(secs);
            if sys::aborted() {
                return Err(crate::tr!("остановлено", "stopped"));
            }
            let w: Vec<_> = whea::query((secs as u64 + 5) * 1000).unwrap_or_default().into_iter().filter(|e| whea::relevant(e.id)).collect();
            crate::sayl!("  простой: ядро {c} CO {co} выжило, whea={}", "  idle: core {c} CO {co} survived, whea={}", w.len());
        }
        Ok(())
    })();
    let _ = ctx.set_all(&orig_co);
    crate::sayl!("probe idle: CO возвращены", "probe idle: CO restored");
    res
}

/// Performance/temperature sweep over all-core CO values (only values already proven stable).
/// Two interleaved passes (ascending, then descending) cancel slow thermal drift.
pub fn sweep(ctx: &Ctx, values: &[i32], secs_heavy: f64, secs_light: f64) -> Result<(), String> {
    let orig_co = ctx.get_all()?;
    let all = ctx.topo.all_lps();
    let heavy = if ctx.golden.avx512 { Kind::Fma512 } else { Kind::Fma256 };
    let best = ctx.topo.cores[0].lps[0];
    let n = values.len();
    // [value][fma, ntt, int, temp_fma, temp_int]
    let mut acc = vec![[0.0f64; 5]; n];
    let mut cnt = vec![0u32; n];
    let mut order: Vec<usize> = (0..n).collect();
    order.extend((0..n).rev());
    crate::sayl!("sweep: значения {values:?}, два прохода (туда и обратно)", "sweep: values {values:?}, two passes (up and back)");
    let res = (|| -> Result<(), String> {
        for (k, &i) in order.iter().enumerate() {
            let v = values[i];
            ctx.set_all(&vec![v; ctx.n()])?;
            sys::sleep_abortable(3.0);
            let run = |kind: Kind, lps: Vec<usize>, secs: f64| -> Result<(f64, f64), String> {
                let spec = SegSpec { kind, lps, secs };
                let (mut ts, mut tn, mut last) = (0.0, 0u32, -1.0);
                let r = runner::run(&spec, &ctx.golden, 4242 + k as u64, |el| {
                    ui::progress(&format!("  [{}/{}] CO {v:+} {} {:.0}%", k + 1, order.len(), kind.name(), 100.0 * el / secs));
                    if el >= secs * 0.5 && el - last >= 0.5 {
                        last = el;
                        if let Some(t) = ctx.temp() {
                            ts += t;
                            tn += 1;
                        }
                    }
                });
                if sys::aborted() {
                    return Err(crate::tr!("остановлено", "stopped"));
                }
                if let Some((lp, m)) = r.error {
                    return Err(crate::tr!("ошибка на CO {v:+}, поток {lp}: {m}", "error at CO {v:+}, thread {lp}: {m}"));
                }
                Ok((r.rate, if tn > 0 { ts / tn as f64 } else { 0.0 }))
            };
            let (f, tf) = run(heavy, all.clone(), secs_heavy)?;
            let (nt, _) = run(Kind::NttL2, all.clone(), secs_light)?;
            let (si, ti) = run(Kind::Scalar, vec![best], secs_light)?;
            ui::log_only(&format!("sweep CO {v:+}: fma {f:.1} ntt {nt:.1} int {si:.1} t_fma {tf:.1} t_int {ti:.1}"));
            for (j, x) in [f, nt, si, tf, ti].into_iter().enumerate() {
                acc[i][j] += x;
            }
            cnt[i] += 1;
        }
        Ok(())
    })();
    let _ = ctx.set_all(&orig_co);
    res?;
    let base = values.iter().position(|&v| v == 0).unwrap_or(0);
    let avg = |i: usize, j: usize| acc[i][j] / cnt[i].max(1) as f64;
    crate::sayl!("\n   CO │ FMA все ядра │ NTT все ядра │ 1 ядро │ темп. FMA │ темп. 1 ядро", "\n   CO │ FMA all core │ NTT all core │ 1 core │  FMA temp │  1-core temp");
    for i in 0..n {
        let rel = |j: usize| (avg(i, j) / avg(base, j) - 1.0) * 100.0;
        say!(
            "  {:+4} │ {:>+11.2}% │ {:>+11.2}% │ {:>+5.2}% │ {:>7.1}°C │ {:>9.1}°C",
            values[i],
            rel(0),
            rel(1),
            rel(2),
            avg(i, 3),
            avg(i, 4)
        );
    }
    Ok(())
}
