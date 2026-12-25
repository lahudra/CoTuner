//! Vary only the tested core. Compare verified work per second under both loads.
use super::*;

fn candidates(ct: &CoreTune, bound: i32) -> Vec<i32> {
    let mut values = vec![0, bound];
    values.extend(
        ct.history
            .iter()
            .filter(|a| a.ok && (bound..0).contains(&a.value))
            .map(|a| a.value),
    );
    values.sort_unstable_by(|a, b| b.cmp(a));
    values.dedup();
    values
}

fn median(mut samples: [f64; 3]) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[1]
}

pub(super) const INITIAL: f64 = 0.005;
pub(super) const MAX_TOLERANCE: f64 = 0.015;

impl Default for Tolerance {
    fn default() -> Self {
        Self {
            single: INITIAL,
            multi: INITIAL,
            efficiency: INITIAL,
        }
    }
}

// Twice the typical relative median absolute deviation within a triplet.
// Differences between offsets are signal, so estimate noise before pooling.
fn tolerance(samples: impl Iterator<Item = [f64; 3]>) -> f64 {
    let mut noise: Vec<_> = samples
        .map(|runs| {
            let center = median(runs);
            median(runs.map(|x| (x - center).abs())) / center
        })
        .collect();
    noise.sort_by(f64::total_cmp);
    let Some(&upper) = noise.get(noise.len() / 2) else {
        return INITIAL;
    };
    (upper + noise[(noise.len() - 1) / 2]).clamp(INITIAL, MAX_TOLERANCE)
}

pub(super) fn efficiency(
    single: f64,
    one_w: Option<f64>,
    multi: f64,
    all_w: Option<f64>,
) -> Option<f64> {
    let score = ((single / one_w?) * (multi / all_w?)).sqrt();
    (score.is_finite() && score > 0.0).then_some(score)
}

// Compare to each stage's maximum so near ties cannot chain into a large loss.
pub(super) fn select(rows: &mut [Benchmark], tol: Tolerance) -> i32 {
    let (single, multi) = (rows[0].single, rows[0].multi);
    let mut finalists: Vec<_> = rows
        .iter_mut()
        .filter(|b| b.single >= single * (1.0 - STRETCH) && b.multi >= multi * (1.0 - STRETCH))
        .collect();
    let best_mt = finalists.iter().map(|b| b.multi).fold(0.0, f64::max);
    finalists.retain(|b| b.multi >= best_mt * (1.0 - STRETCH));
    let best_st = finalists.iter().map(|b| b.single).fold(0.0, f64::max);
    finalists.retain(|b| b.single >= best_st * (1.0 - tol.single));
    let best_mt = finalists.iter().map(|b| b.multi).fold(0.0, f64::max);
    finalists.retain(|b| b.multi >= best_mt * (1.0 - tol.multi));
    if finalists.iter().all(|b| b.efficiency.is_some()) {
        let best = finalists
            .iter()
            .filter_map(|b| b.efficiency)
            .fold(0.0, f64::max);
        finalists.retain(|b| {
            b.efficiency
                .is_some_and(|e| e >= best * (1.0 - tol.efficiency))
        });
    }
    let winner = finalists.into_iter().max_by_key(|b| b.value).unwrap();
    winner.selected = true;
    winner.value
}

pub(super) fn reject(st: &mut State, core: usize, value: i32, why: &str) -> Res<()> {
    let Some(bound) = st.profile.as_mut().and_then(|p| p.get_mut(core)) else {
        return Err(Stop::Fatal("Invalid benchmark journal".into()));
    };
    if value >= 0 || value < *bound {
        return Err(Stop::Fatal(tr!(
            "Ошибка бенчмарка на ядре {core} при CO {value}: {why}",
            "Benchmark failed on core {core} at CO {value}: {why}"
        )));
    }
    *bound = value + 1;
    st.cores[core].validate_fails += 1;
    let msg = tr!(
        "Бенчмарк · ядро {core}, CO {value} и ниже исключены · {why}",
        "Benchmark · core {core}, excluded CO {value} and below · {why}"
    );
    say!("  {Y}{msg}{X}");
    st.warnings.push(msg);
    Ok(())
}

fn sample(ctx: &Ctx, st: &mut State, c: usize, value: i32) -> Res<Result<Benchmark, String>> {
    let d = st.preset.dur();
    let started = Instant::now();
    ctx.set(c, value)?;
    ctx.verify_isolated(c, value)?;
    let one = run_core(ctx, c, &scalar(ctx, c, d.perf), d.gap)?;
    let one = check_speed(ctx, &st.cores[c], d.perf, one)?;
    let all = if one.fail.is_none() {
        shared_check(ctx, st, &[c], false)?
    } else {
        SeqOut::default()
    };
    ctx.verify_isolated(c, value)?;
    ctx.set(c, 0)?;
    st.active_secs += started.elapsed().as_secs_f64();
    st.running = None;
    if let Some((who, why)) = one.fail.or(all.fail) {
        if who.is_some_and(|other| other != c) || value == 0 {
            return Err(Stop::Fatal(tr!(
                "Ошибка при CO {value} на ядре {c}: {why}",
                "Failure at CO {value} on core {c}: {why}"
            )));
        }
        return Ok(Err(why));
    }
    let single = one.perf.unwrap_or_default();
    let multi = all.shared.map(|(rate, _)| rate).unwrap_or_default();
    if !single.is_finite() || !multi.is_finite() || single <= 0.0 || multi <= 0.0 {
        return Err(Stop::Fatal(tr!(
            "Недостоверный замер скорости",
            "Invalid throughput measurement"
        )));
    }
    sayl!(
        "  Ядро {c} · CO {value:+} · 1T {single:.1} · MT FMA {multi:.1} ед/с",
        "  Core {c} · CO {value:+} · 1T {single:.1} · MT FMA {multi:.1} u/s"
    );
    Ok(Ok(Benchmark {
        value,
        single,
        multi,
        efficiency: efficiency(single, one.watts, multi, all.watts),
        selected: false,
    }))
}

// Re-measure the accepted offset under the same conditions. Group rates cannot
// serve as a reference because the other active offsets change during search.
pub(super) fn advance(
    ctx: &Ctx,
    st: &mut State,
    path: &Path,
    c: usize,
    phase: Phase,
    v: i32,
) -> Res<bool> {
    let prev = st.cores[c].last_pass;
    let mut rounds = [[[0.0; 2]; 2]; 2];
    for (round, pair) in rounds.iter_mut().enumerate() {
        for i in [round, 1 - round] {
            if sys::aborted() {
                return Err(Stop::Abort);
            }
            let value = [prev, v][i];
            // A failed reference must back off from last_pass, not bisect past it.
            let test = if i == 0 { Phase::Confirm } else { phase };
            let kind = if value == 0 {
                RunKind::Calibrate
            } else {
                RunKind::CoreTest {
                    core: c,
                    value,
                    phase: test,
                }
            };
            journal(st, path, kind)?;
            match sample(ctx, st, c, value)? {
                Ok(b) => pair[i] = [b.multi, b.single],
                Err(why) => {
                    say!("  {R}✗ CO {value:+}: {why}{X}");
                    apply_outcome(&mut st.cores[c], st.floor, test, value, false, why, None);
                    st.save(path)?;
                    return Ok(false);
                }
            }
        }
        if round == 0 {
            if ctx.is_sim() || (0..2).all(|j| pair[1][j] >= pair[0][j] * (1.0 - INITIAL)) {
                return Ok(true);
            }
            sayl!(
                "  Перепроверяю в обратном порядке",
                "  Rechecking in reverse order"
            );
        }
    }
    let tol = paired_tolerances(&rounds);
    if !repeated_drop(&rounds, tol) {
        return Ok(true);
    }
    let msg = tr!(
        "Ядро {c} · CO {v:+} дважды медленнее {prev:+} · пороги 1T {:.2}%, MT {:.2}% · подтверждаю {prev:+}",
        "Core {c} · CO {v:+} slower twice than {prev:+} · tolerances 1T {:.2}%, MT {:.2}% · confirming {prev:+}",
        tol[1] * 100., tol[0] * 100.
    );
    say!("  {Y}{msg}{X}");
    st.warnings.push(msg);
    st.cores[c].phase = Phase::Confirm;
    st.save(path)?;
    Ok(false)
}

pub(super) fn run(ctx: &Ctx, st: &mut State, path: &Path) -> Res<()> {
    ctx.set_all(&vec![0; ctx.n()])?;
    sayl!(
        "{B}Бенчмарк CO · одно ядро и все потоки{X}",
        "{B}CO benchmark · single core and all threads{X}"
    );
    for c in ctx.topo.test_order() {
        if st.cores[c].tolerance.is_some() && !st.cores[c].benchmarks.is_empty() {
            continue;
        }
        let ct = &st.cores[c];
        if !ct.benchmarks.is_empty() && ct.validate_fails == 0 {
            // An interrupted older sweep saved its pick in place of the search bound.
            if let (Some(p), Some(limit)) = (&mut st.profile, ct.limit) {
                p[c] = (limit + st.margin).min(0);
            }
            st.cores[c].benchmarks.clear();
        }
        let ct = &st.cores[c];
        let bound = st
            .profile
            .as_ref()
            .ok_or_else(|| Stop::Fatal("Missing benchmark bounds".into()))?[c];
        if bound > 0 || bound < st.floor || ct.limit.is_none_or(|v| bound < (v + st.margin).min(0))
        {
            return Err(Stop::Fatal("Invalid benchmark bounds".into()));
        }
        let values = candidates(ct, bound);
        let mut single = vec![[0.0; 3]; values.len()];
        let mut multi = single.clone();
        let mut energy = vec![Some([0.0; 3]); values.len()];
        for round in 0..3 {
            // Reverse the sweep to reduce bias from rising package temperature.
            for i in 0..values.len() {
                let idx = if round == 1 { values.len() - 1 - i } else { i };
                let value = values[idx];
                if sys::aborted() {
                    return Err(Stop::Abort);
                }
                sayl!(
                    "  Ядро {c} · CO {value:+} · замер {}/3",
                    "  Core {c} · CO {value:+} · sample {}/3",
                    round + 1
                );
                journal(st, path, RunKind::Benchmark { core: c, value })?;
                let b = match sample(ctx, st, c, value)? {
                    Ok(b) => b,
                    Err(why) => {
                        reject(st, c, value, &why)?;
                        st.save(path)?;
                        return Ok(());
                    }
                };
                single[idx][round] = b.single;
                multi[idx][round] = b.multi;
                if let Some(score) = b.efficiency {
                    if let Some(runs) = &mut energy[idx] {
                        runs[round] = score;
                    }
                } else {
                    energy[idx] = None;
                }
            }
        }
        let mut rows: Vec<_> = values
            .into_iter()
            .enumerate()
            .map(|(i, value)| Benchmark {
                value,
                single: median(single[i]),
                multi: median(multi[i]),
                efficiency: energy[i].map(median),
                selected: false,
            })
            .collect();
        let tol = Tolerance {
            single: tolerance(single.into_iter()),
            multi: tolerance(multi.into_iter()),
            efficiency: tolerance(energy.into_iter().flatten()),
        };
        let picked = select(&mut rows, tol);
        sayl!(
            "  Пороги · 1T {:.2}% · MT {:.2}%",
            "  Tolerances · 1T {:.2}% · MT {:.2}%",
            tol.single * 100.0,
            tol.multi * 100.0
        );
        sayl!(
            "  {G}Ядро {c} · выбор по скорости CO {picked:+}{X}",
            "  {G}Core {c} · throughput pick CO {picked:+}{X}"
        );
        st.profile.as_mut().unwrap()[c] = picked;
        st.cores[c].tolerance = Some(tol);
        st.cores[c].benchmarks = rows;
        st.save(path)?;
    }
    st.stage = Stage::Validate;
    st.save(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(value: i32, single: f64, multi: f64) -> Benchmark {
        Benchmark {
            value,
            single,
            multi,
            efficiency: None,
            selected: false,
        }
    }

    #[test]
    fn search_requires_a_repeatable_drop_on_the_same_load() {
        let stop = |runs| repeated_drop::<2>(&runs, paired_tolerances(&runs));
        let pair = [[14300., 10100.], [14300., 10010.]];
        assert!(stop([pair, pair]));
        assert!(!stop([pair, [pair[0], [14100., 10100.]]]));
        assert!(!stop([[[14300., 10000.], [14300., 10005.]]; 2]));
        assert!(stop([[[14300., 10000.], [14100., 10005.]]; 2]));
        assert!(!stop([[[14300., 10000.], [14100., 10100.]]; 2]));
        assert!(stop([[[14300., 10000.], [14000., 10100.]]; 2]));
        let noisy = [pair, [[14300., 10250.], [14300., 10160.]]];
        assert_eq!(paired_tolerances(&noisy)[0], INITIAL);
        assert!(!stop(noisy));
    }

    #[test]
    fn peak_can_precede_the_stability_limit() {
        let mut rows = [
            row(0, 990., 5000.),
            row(-10, 1000., 5000.),
            row(-15, 1025., 5000.),
            row(-20, median([1040., 2900., 1039.]), 5000.),
            row(-25, 1015., 5000.),
            row(-30, 980., 5000.),
        ];
        assert_eq!(select(&mut rows, Tolerance::default()), -20);
        assert!(rows[3].selected);
        assert_eq!(rows.iter().filter(|r| r.selected).count(), 1);
    }

    #[test]
    fn both_rates_matter_and_noise_favors_the_milder_offset() {
        let mut rows = [
            row(0, 100., 1000.),
            row(-5, 102., 1040.),
            row(-10, 102.1, 1041.),
            row(-15, 103., 1000.),
            row(-20, 120., 970.),
            row(-25, 95., 1200.),
        ];
        assert_eq!(select(&mut rows, Tolerance::default()), -5);
        assert_eq!(select(&mut [row(0, 100., 100.)], Tolerance::default()), 0);
    }

    #[test]
    fn single_first_then_multi_with_a_hard_multi_floor() {
        let t = Tolerance::default();
        let mut rows = [
            row(0, 1800., 14000.),
            row(-10, 1840., 14100.),
            row(-20, 1880., 14300.),
            row(-25, 1860., 14320.),
            row(-30, 1830., 14340.),
        ];
        assert_eq!(select(&mut rows, t), -20);
        let pick = |s, m| {
            select(
                &mut [
                    row(0, 9700., 14000.),
                    row(-20, 10000., 14300.),
                    row(-30, s, m),
                ],
                t,
            )
        };
        assert_eq!(pick(10005., 14300.), -20);
        assert_eq!(pick(10080., 14300.), -30);
        assert_eq!(pick(10080., 14100.), -30);
        assert_eq!(pick(10080., 14000.), -20);
        assert_eq!(pick(9990., 14400.), -30);
    }

    #[test]
    fn repeatability_is_per_load_and_ignores_one_spike() {
        let quiet = tolerance([[100., 100., 900.], [200., 200.1, 200.2]].into_iter());
        let noisy = tolerance([[99.4, 100., 100.6], [198.8, 200., 201.2]].into_iter());
        assert_eq!(quiet, INITIAL);
        assert!((noisy - 0.012).abs() < 1e-9);
        let capped = tolerance([[95., 100., 105.]].into_iter());
        assert_eq!(capped, 0.015);
        let mut gain = [row(0, 100., 100.), row(-5, 101.6, 100.)];
        let tol = Tolerance {
            single: capped,
            ..Default::default()
        };
        assert_eq!(select(&mut gain, tol), -5);
        let pick = |single, multi| {
            select(
                &mut [row(0, 100., 100.), row(-5, 100.8, 99.2)],
                Tolerance {
                    single,
                    multi,
                    ..Default::default()
                },
            )
        };
        assert_eq!(pick(quiet, noisy), -5);
        assert_eq!(pick(noisy, quiet), 0);
        let mut rows = [row(0, 100., 100.), row(-5, 100.1, 100.8)];
        assert_eq!(
            select(
                &mut rows,
                Tolerance {
                    multi: noisy,
                    ..Default::default()
                }
            ),
            0
        );
    }

    #[test]
    fn efficiency_only_breaks_performance_ties_with_complete_data() {
        let pick = |s, m, w| {
            let mut rows = [row(0, 100., 1000.), row(-5, s, m)];
            rows[0].efficiency = efficiency(100., Some(30.), 1000., Some(80.));
            rows[1].efficiency = efficiency(s, w, m, Some(80.));
            select(&mut rows, Tolerance::default())
        };
        assert_eq!(pick(100., 1000., Some(27.)), -5);
        assert_eq!(pick(100., 1000., None), 0);
        assert_eq!(pick(100., 1000., Some(29.99)), 0);
        assert_eq!(pick(99., 1000., Some(22.)), 0);
        assert_eq!(pick(100., 990., Some(22.)), 0);
        assert_eq!(pick(101., 1000., Some(40.)), -5);
    }

    #[test]
    fn crash_excludes_the_offset_and_preserves_completed_cores() {
        let mut core = CoreTune::new(1, 0, 1);
        for value in [-5, -10, -15, -20] {
            apply_outcome(
                &mut core,
                -20,
                Phase::Coarse,
                value,
                true,
                String::new(),
                None,
            );
        }
        apply_outcome(
            &mut core,
            -20,
            Phase::Confirm,
            -20,
            true,
            String::new(),
            None,
        );
        assert_eq!(candidates(&core, -18), [0, -5, -10, -15, -18]);
        let mut done = CoreTune::new(0, 0, 0);
        done.benchmarks.push(row(0, 100., 1000.));
        let mut st: State = serde_json::from_value(serde_json::json!({
            "version": VERSION, "preset": "Normal", "floor": -20, "margin": 2,
            "cpu": "test", "sim": true, "stage": "Benchmark", "cores": [done, core],
            "original": [0,0], "profile": [0,-18], "validate_rounds": 0, "warnings": [],
            "crashes": 0, "rr": 0, "started": 0, "active_secs": 0.0
        }))
        .unwrap();
        let path =
            std::env::temp_dir().join(format!("cotuner-benchmark-{}.json", std::process::id()));
        journal(
            &mut st,
            &path,
            RunKind::Benchmark {
                core: 1,
                value: -15,
            },
        )
        .unwrap();
        assert!(resolve_journal(&mut st, &path).is_ok());
        let mut recovered = State::load(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(recovered.cores[0].benchmarks.len(), 1);
        assert_eq!(recovered.profile.as_deref(), Some(&[0, -14][..]));
        assert_eq!(candidates(&recovered.cores[1], -14), [0, -5, -10, -14]);
        assert!(reject(&mut recovered, 1, 0, "stock").is_err());
    }
}
