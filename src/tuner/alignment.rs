//! Optional refinement of an already validated profile. Keep candidates out of
//! state.json until the entire profile passes again, including idle transitions.
use super::*;

#[derive(Clone, Copy)]
struct Sample {
    clocks: Clocks,
    temp: f64,
    rate: f64,
    watts: Option<f64>,
    vid: u8,
}

impl Sample {
    fn comparable(self, other: Self) -> bool {
        (self.temp - other.temp).abs() <= 3.0
            && (self.clocks.core - other.clocks.core).abs() <= 25.0
    }

    fn holds(self, old: Self) -> bool {
        self.comparable(old)
            && !self.clocks.regressed(old.clocks)
            && !self.clocks.large_gap()
            && self.rate >= old.rate * 0.99
    }
}

fn sample(ctx: &Ctx, c: usize, secs: f64) -> Res<Option<Sample>> {
    let warm = run_core(ctx, c, &scalar(ctx, c, 1.5), 0.0)?;
    if warm.fail.is_some() {
        return Ok(None);
    }
    let mut t = ctx.temp();
    let mut out = run_core(ctx, c, &scalar(ctx, c, secs), 0.0)?;
    if out.fail.is_none() && (out.vid.is_none() || out.clocks.is_none()) {
        t = ctx.temp();
        out = run_core(ctx, c, &scalar(ctx, c, secs), 0.0)?;
    }
    if out.fail.is_some() {
        return Ok(None);
    }
    let (Some(t), Some(end), Some(clocks), Some(rate), Some(vid)) =
        (t, ctx.temp(), out.clocks, out.perf, out.vid)
    else {
        sayl!(
            "  Ядро {c} · нет устойчивых показаний VID, T0 или температуры",
            "  Core {c} · missing stable VID, T0 or temperature"
        );
        return Ok(None);
    };
    if clocks.large_gap()
        || !rate.is_finite()
        || rate <= 0.0
        || t <= 0.0
        || end <= 0.0
        || (t - end).abs() > 3.0
    {
        return Ok(None);
    }
    let temp = (t + end) / 2.0;
    say!("  Core {c} · VID code {vid} · Tctl {temp:.1} °C · {rate:.1}/s");
    Ok(Some(Sample {
        clocks,
        temp,
        rate,
        watts: out.watts,
        vid,
    }))
}

// Never rank cores by raw VID encoding.
fn reference(
    rows: &[Sample],
    cores: &[CoreTune],
    ccd: u8,
    rank: impl Fn(usize) -> u8,
) -> Option<usize> {
    (0..rows.len())
        .filter(|&c| cores[c].ccd == ccd)
        .max_by(|&a, &b| {
            rank(a)
                .cmp(&rank(b))
                .then_with(|| rows[a].rate.total_cmp(&rows[b].rate))
                .then_with(|| b.cmp(&a))
        })
}

fn next(row: Sample, target: Sample, current: i32, limit: i32, floor: i32) -> Option<i32> {
    if !row.comparable(target) || target.vid.abs_diff(row.vid) < 2 {
        return None;
    }
    let trial = current.checked_sub(1)?;
    (trial > limit && trial >= floor && current <= 0).then_some(trial)
}

fn improved(now: Sample, old: Sample, target: Sample, original_target: Sample) -> bool {
    now.holds(old)
        && target.holds(original_target)
        && now.comparable(target)
        && target.vid.abs_diff(original_target.vid) <= 1
        // Require actual movement toward the reference without crossing it.
        && if old.vid < original_target.vid {
            old.vid < now.vid && now.vid <= target.vid.min(original_target.vid)
        } else {
            old.vid > now.vid && now.vid >= target.vid.max(original_target.vid)
        }
        && target.vid.abs_diff(now.vid) < original_target.vid.abs_diff(old.vid)
}

fn refine(ctx: &Ctx, st: &State, profile: &mut [i32]) -> Res<Option<Vec<Clocks>>> {
    let d = st.preset.dur();
    let mut base = Vec::new();
    ctx.set_all(profile)?;
    let before = shared_check(ctx, st, &ctx.topo.test_order(), false)?;
    let Some((base_rate, _)) = before.shared else { return Ok(None) };
    if before.fail.is_some() { return Ok(None); }
    for c in 0..ctx.n() {
        let Some(row) = sample(ctx, c, d.perf)? else {
            return Ok(None);
        };
        base.push(row);
    }
    let mut refs = Vec::new();
    for c in 0..ctx.n() {
        let ccd = st.cores[c].ccd;
        let Some(r) = reference(&base, &st.cores, ccd, |i| {
            st.preference.as_ref().map_or(0, |p| p.score(i))
        }) else {
            return Ok(None);
        };
        refs.push(r);
        if r == c {
            sayl!(
                "  CCD {ccd} · эталон Core {r}",
                "  CCD {ccd} · reference Core {r}"
            );
        }
    }
    let original = profile.to_vec();
    for c in ctx.topo.test_order() {
        let r = refs[c];
        let ct = &st.cores[c];
        if c == r || ct.validate_fails > 0 {
            continue;
        }
        let Some(limit) = ct.limit else { continue };
        let mut row = base[c];
        let mut target = base[r];
        for _ in 0..3 {
            let Some(co) = next(row, target, profile[c], limit, st.floor) else {
                break;
            };
            say!("  Core {c} · CO {co:+}");
            ctx.set(c, co)?;
            let Some(trial) = sample(ctx, c, d.perf)? else {
                return Ok(None);
            };
            let Some(check) = sample(ctx, r, d.perf)? else {
                return Ok(None);
            };
            if !improved(trial, row, check, target) || !trial.holds(base[c]) {
                ctx.set(c, profile[c])?;
                break;
            }
            profile[c] = co;
            row = trial;
            target = check;
        }
    }
    if profile == original {
        return Ok(None);
    }
    // Repeat the confirmation workload for changed cores, then validate every
    // T0 together with the final offsets and repeat the preset's full plan.
    for c in ctx.topo.test_order() {
        if profile[c] != original[c]
            && run_core(ctx, c, &core_recipe(ctx, c, d.confirm), d.gap)?
                .fail
                .is_some()
        {
            return Ok(None);
        }
    }
    let mut final_rows = Vec::new();
    for (c, &old) in base.iter().enumerate() {
        let Some(row) = sample(ctx, c, d.perf)? else {
            return Ok(None);
        };
        let ct = &st.cores[c];
        if !row.holds(old)
            || ct.baseline.is_none_or(|b| row.clocks.regressed(b))
            || ct.validated.is_none_or(|b| row.clocks.regressed(b))
            || ct.base_perf.is_none_or(|p| row.rate < p * (1.0 - STRETCH))
        {
            return Ok(None);
        }
        final_rows.push(row);
    }
    for (c, &r) in refs.iter().enumerate() {
        if profile[c] != original[c] && !improved(final_rows[c], base[c], final_rows[r], base[r]) {
            return Ok(None);
        }
    }
    let after = shared_check(ctx, st, &ctx.topo.test_order(), false)?;
    let Some((rate, _)) = after.shared else { return Ok(None) };
    if after.fail.is_some() || rate < base_rate * 0.99 {
        return Ok(None);
    }
    // A closer VID alone must not overrule the validated benchmark pick.
    for c in 0..ctx.n() {
        let tol = st.cores[c].tolerance.unwrap_or_default();
        if final_rows[c].rate < base[c].rate * (1.0 - tol.single) { return Ok(None); }
        if profile[c] == original[c] { continue; }
        let row = |value, sample: Sample, multi, watts| Benchmark {
            value, single: sample.rate, multi, selected: false,
            efficiency: benchmark::efficiency(sample.rate, sample.watts, multi, watts),
        };
        let mut pair = [row(original[c], base[c], base_rate, before.watts),
                        row(profile[c], final_rows[c], rate, after.watts)];
        if benchmark::select(&mut pair, tol) != profile[c] { return Ok(None); }
    }
    let mut plan = idle_recipe(ctx, d.idle);
    plan.extend(validate_recipe(ctx, d.validate));
    let out = run_seq(
        ctx,
        "Voltage Alignment",
        &plan,
        d.gap,
        &mut |_| Ok(()),
        &|_| None,
    )?;
    if out.aborted {
        return Err(Stop::Abort);
    }
    if out.fail.is_some() || ctx.get_all()? != profile {
        return Ok(None);
    }
    Ok(Some(final_rows.iter().map(|r| r.clocks).collect()))
}

pub(super) fn rollback(st: &mut State) -> bool {
    let Some(old) = st.before_alignment.take() else {
        return false;
    };
    st.profile = Some(old);
    st.warnings.push(tr!(
        "Voltage Alignment отменён после ошибки",
        "Voltage Alignment reverted after error"
    ));
    true
}

pub(super) fn run(ctx: &Ctx, st: &mut State, path: &Path) -> Res<()> {
    st.align = false;
    let mut profile = st
        .profile
        .clone()
        .ok_or_else(|| Stop::Fatal("Missing validated profile".into()))?;
    journal(st, path, RunKind::Alignment)?;
    let start = Instant::now();
    say!("  Voltage Alignment");
    let result = if ctx.is_sim() {
        None
    } else {
        refine(ctx, st, &mut profile)?
    };
    ctx.set_all(&vec![0; ctx.n()])?;
    st.active_secs += start.elapsed().as_secs_f64();
    st.running = None;
    if let Some(rows) = result {
        st.before_alignment = st.profile.replace(profile);
        for (ct, k) in st.cores.iter_mut().zip(rows) {
            ct.validated = Some(k);
        }
        st.validate_rounds += 1;
        sayl!(
            "  Voltage Alignment прошёл проверку",
            "  Voltage Alignment passed validation"
        );
    } else {
        let note = tr!(
            "Voltage Alignment: улучшение не подтверждено, сохранён проверенный профиль",
            "Voltage Alignment: no verified improvement, retained validated profile"
        );
        say!("  {note}");
        st.warnings.push(note);
    }
    st.save(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(vid: u8) -> Sample {
        Sample {
            clocks: Clocks {
                core: 5250.,
                effective: 5248.,
                peak: 5249.,
            },
            temp: 62.,
            rate: 100.,
            watts: None,
            vid,
        }
    }

    #[test]
    fn one_reference_per_ccd() {
        let cores = [
            CoreTune::new(0, 0, 0),
            CoreTune::new(1, 0, 1),
            CoreTune::new(2, 1, 0),
        ];
        let rows = [row(40), row(42), row(43)];
        assert_eq!(reference(&rows, &cores, 0, |i| [230, 210, 255][i]), Some(0));
        assert_eq!(reference(&rows, &cores, 0, |_| 210), Some(0));
        assert_eq!(reference(&rows, &cores, 1, |_| 210), Some(2));
    }

    #[test]
    fn respects_headroom_and_noise() {
        assert_eq!(next(row(40), row(43), -10, -12, -30), Some(-11));
        assert_eq!(next(row(40), row(43), -11, -12, -30), None);
        assert_eq!(next(row(40), row(43), -10, -12, -10), None);
        assert_eq!(next(row(42), row(43), -10, -12, -30), None);
        assert_eq!(next(row(46), row(43), -10, -12, -30), Some(-11));
        assert!(improved(row(45), row(46), row(43), row(43)));
        assert!(!improved(row(47), row(46), row(43), row(43)));
        assert!(!improved(row(42), row(46), row(43), row(43)));
    }

    #[test]
    fn reject_regression_or_reference_drift() {
        let ok = |r, t| improved(r, row(40), t, row(43));
        assert!(ok(row(41), row(43)));
        assert!(!ok(row(41), row(41)));
        assert!(!ok(row(44), row(43)));
        assert!(!ok(
            Sample {
                rate: 97.,
                ..row(41)
            },
            row(43)
        ));
        assert!(!ok(
            Sample {
                temp: 67.,
                ..row(41)
            },
            row(43)
        ));
        let mut r = row(41);
        r.clocks.effective = 5100.;
        assert!(!ok(r, row(43)));
        r = row(41);
        r.clocks.core = 5300.;
        assert!(!ok(r, row(43)));
    }
}
