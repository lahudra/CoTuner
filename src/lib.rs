//! CoTuner — automatic per-core Curve Optimizer tuning for AMD Ryzen 7000 (Zen 4) on Windows.
//!
//! Library form: `cotuner.exe` is a thin wrapper over [`run_cli`], and other programs
//! (FerroTune) run the same code in their own console window via [`run_hosted`].

pub mod api;
mod clocks;
mod intel;
mod pawnio;
mod preference;
mod prime95;
mod probe;
mod runner;
mod smu;
mod state;
mod sys;
mod topo;
mod tuner;
mod ui;
mod whea;
mod work;
mod ycruncher;

use std::path::PathBuf;
use std::sync::Arc;

use state::{Preset, Stage, State};
use tuner::{Ctx, Hw};
use ui::{fmt_secs, B, C, D, G, R, X, Y};

struct Args {
    cmd: String,
    sim: bool,
    preset: Option<Preset>,
    floor: i32,
    align: bool,
    margin: i32,
    auto: bool,
    pause: bool,
    co: i32,
    caps: Vec<u32>,
    idle_each: Option<f64>,
    no_yc: bool,
    force: bool,
    values: Vec<i32>,
    minutes: f64,
    test: String,
}

fn parse(raw: &[String]) -> Result<Args, String> {
    let mut a = Args { cmd: "menu".into(), sim: false, preset: None, floor: smu::CO_MIN, margin: 2, align: false, auto: false, pause: false, co: 0, caps: vec![100, 80, 60, 40], idle_each: None, no_yc: false, force: false, minutes: 10.0, test: "all".into(), values: vec![0, -5, -10, -12, -15, -18, -20, -23, -25] };
    let mut it = raw.iter();
    let mut cmd_set = false;
    while let Some(s) = it.next() {
        match s.as_str() {
            "--sim" => a.sim = true,
            "--auto" => a.auto = true,
            "--no-ycruncher" => a.no_yc = true,
            "--force" => a.force = true,
            "--pause" => a.pause = true,
            "--preset" => {
                let v = it.next().ok_or_else(|| tr!("--preset: нужно quick|normal|thorough", "--preset: expected quick|normal|thorough"))?;
                a.preset = Some(Preset::parse(v).filter(|p| *p != Preset::Sim).ok_or("--preset: quick|normal|thorough")?);
            }
            "--align" => a.align = true,
            "--quick" => a.preset = Some(Preset::Quick),
            "--thorough" => a.preset = Some(Preset::Thorough),
            "--floor" => {
                let v: i32 = it.next().and_then(|v| v.parse().ok()).ok_or_else(|| tr!("--floor: число, например -40", "--floor: a number, e.g. -40"))?;
                a.floor = v.clamp(smu::CO_MIN, -1);
            }
            "--margin" => {
                let v: i32 = it.next().and_then(|v| v.parse().ok()).ok_or_else(|| tr!("--margin: число 0..10", "--margin: a number 0..10"))?;
                a.margin = v.clamp(0, 10);
            }
            "--co" => {
                let v: i32 = it.next().and_then(|v| v.parse().ok()).ok_or_else(|| tr!("--co: число, например -20", "--co: a number, e.g. -20"))?;
                a.co = v.clamp(smu::CO_MIN, 0);
            }
            "--minutes" => {
                let v: f64 = it.next().and_then(|v| v.parse().ok()).ok_or_else(|| tr!("--minutes: минут на ядро", "--minutes: minutes per core"))?;
                if !v.is_finite() { return Err("--minutes: invalid duration".into()); }
                a.minutes = v.clamp(0.25, 600.0);
            }
            "--test" => {
                let v = it.next().ok_or("--test: p95|yc|all")?;
                if !matches!(v.as_str(), "p95" | "yc" | "all") {
                    return Err("--test: p95|yc|all".into());
                }
                a.test = v.clone();
            }
            "--idle-each" => {
                let v: f64 = it.next().and_then(|v| v.parse().ok()).ok_or_else(|| tr!("--idle-each: секунд на ядро", "--idle-each: seconds per core"))?;
                a.idle_each = Some(v.clamp(5.0, 3600.0));
            }
            "--values" => {
                let v = it.next().ok_or_else(|| tr!("--values: например 0,-10,-20", "--values: e.g. 0,-10,-20"))?;
                a.values = v.split(',').filter_map(|x| x.trim().parse().ok()).map(|x: i32| x.clamp(smu::CO_MIN, 0)).collect();
                if !a.values.contains(&0) {
                    a.values.insert(0, 0);
                }
            }
            "--caps" => {
                let v = it.next().ok_or_else(|| tr!("--caps: например 100,80,60,40", "--caps: e.g. 100,80,60,40"))?;
                a.caps = v.split(',').filter_map(|x| x.trim().parse().ok()).filter(|&x: &u32| (5..=100).contains(&x)).collect();
                if a.caps.is_empty() {
                    return Err(tr!("--caps: например 100,80,60,40", "--caps: e.g. 100,80,60,40"));
                }
            }
            "-h" | "--help" | "help" => a.cmd = "help".into(),
            "--lang" => {
                it.next();
            }
            c if !c.starts_with('-') && !cmd_set => {
                a.cmd = c.to_string();
                cmd_set = true;
            }
            other => return Err(tr!("неизвестный параметр {other} (см. cotuner help)", "unknown option {other} (see cotuner help)")),
        }
    }
    Ok(a)
}

const HELP_RU: &str = "\
CoTuner — автоподбор Curve Optimizer по ядрам (AMD Ryzen 7000)

  cotuner                 меню
  cotuner info            процессор, карта ядер, текущие CO
  cotuner tune            полный автоподбор (по умолчанию пресет normal)
      --quick | --thorough | --preset quick|normal|thorough
      --floor -25         вручную ограничить поиск (по умолчанию весь диапазон SMU)
      --align             Voltage Alignment с повторной проверкой
      --margin 2          запас для рекомендуемого профиля (по умолчанию 2)
  cotuner resume          продолжить после краша/остановки
  cotuner status          прогресс / отчёт
  cotuner verify          после ввода в BIOS: проверить, что значения легли, и погонять тест
  cotuner stress [--minutes 10] [--test all|p95|yc]  по ядрам по очереди: Prime95 + y-cruncher, CO не меняю
  cotuner bench           замер скорости без изменения CO
  cotuner probe --co -20 [--caps 100,80,60,40]  диагностика: CO на всех ядрах при разных лимитах частоты
  cotuner sweep [--values 0,-10,-20]  скорость и температура при разных CO на всех ядрах
  cotuner apply --co -20  поставить CO на все ядра до перезагрузки (для внешних тестов)
  cotuner reset           вернуть CO как в BIOS, удалить автозапуск и прогресс
  --no-ycruncher          не использовать встроенные y-cruncher и Prime95
  --sim                   режим симуляции без доступа к железу (для проверки программы)
  --lang ru|en            язык интерфейса (по умолчанию — по системе)
";
const HELP_EN: &str = "\
CoTuner — automatic per-core Curve Optimizer tuning (AMD Ryzen 7000)

  cotuner                 menu
  cotuner info            CPU, core map, current CO values
  cotuner tune            full auto-tuning (preset normal by default)
      --quick | --thorough | --preset quick|normal|thorough
      --floor -25         optional search limit (default: full supported SMU range)
      --align             Voltage Alignment with revalidation
      --margin 2          safety margin for the recommended profile (default 2)
  cotuner resume          continue after a crash/stop
  cotuner status          progress / report
  cotuner verify          after entering values in BIOS: check they landed right and run a test
  cotuner stress [--minutes 10] [--test all|p95|yc]  core by core: Prime95 + y-cruncher, CO unchanged
  cotuner bench           speed measurement without changing CO
  cotuner probe --co -20 [--caps 100,80,60,40]  diagnostics: CO on all cores at several clock caps
  cotuner sweep [--values 0,-10,-20]  speed and temperature at several all-core CO values
  cotuner apply --co -20  set CO on all cores until reboot (for external tests)
  cotuner reset           restore BIOS CO, remove autostart and progress
  --no-ycruncher          do not use the embedded y-cruncher and Prime95
  --sim                   simulation without hardware access (for testing the program)
  --lang ru|en            interface language (default: from the system)
";

/// Run CoTuner from another program. `prefix` is what goes between that program's exe and
/// CoTuner's own arguments (e.g. `["--cotuner"]`): used for the UAC relaunch and the
/// after-crash resume task, so they start the host exe in CoTuner mode.
pub fn run_hosted(prefix: Vec<String>, raw: Vec<String>) -> i32 {
    sys::set_host_args(prefix);
    run_cli(raw)
}

/// The whole command line program: `raw` = arguments without the exe name. Returns the exit code.
pub fn run_cli(raw: Vec<String>) -> i32 {
    sys::enable_vt();
    ui::init_lang(raw.iter().position(|s| s == "--lang").and_then(|i| raw.get(i + 1)).map(|s| s.as_str()));
    let args = match parse(&raw) {
        Ok(a) => a,
        Err(e) => {
            say!("{R}{e}{X}");
            return 2;
        }
    };
    let code = match run(&args, &raw) {
        Ok(()) => 0,
        Err(e) => {
            sayl!("\n{R}{B}Ошибка:{X} {e}", "\n{R}{B}Error:{X} {e}");
            1
        }
    };
    if args.pause || args.cmd == "menu" {
        sys::pause();
    }
    code
}

fn data_dir(sim: bool) -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let base = exe.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
    let dir = base.join(if sim { "cotuner-data-sim" } else { "cotuner-data" });
    std::fs::create_dir_all(&dir).map_err(|e| tr!("не могу создать {}: {e}", "cannot create {}: {e}", dir.display()))?;
    Ok(dir)
}

fn run(a: &Args, raw: &[String]) -> Result<(), String> {
    if a.cmd == "help" {
        print!("{}", ui::l(HELP_RU, HELP_EN));
        return Ok(());
    }
    if !a.sim && intel::detected() {
        let dir = data_dir(false)?;
        ui::log_to(&dir.join("log.txt"));
        sys::set_stop_file(dir.join("STOP"));
        return intel::run(a);
    }
    let needs_admin = !a.sim && matches!(a.cmd.as_str(), "menu" | "info" | "tune" | "resume" | "verify" | "stress" | "reset" | "probe" | "sweep" | "apply");
    if needs_admin && !sys::is_elevated() {
        let mut r = raw.to_vec();
        if !r.iter().any(|x| x == "--pause") && a.cmd != "menu" {
            r.push("--pause".into());
        }
        sayl!("{Y}CoTuner нужно запускать от имени администратора{X} — без этого нет доступа к процессору (SMU).", "{Y}CoTuner must run as administrator{X}: without it there is no access to the CPU (SMU).");
        sayl!("Открываю запрос прав (UAC) — нажми «Да»...", "Opening the UAC prompt, click Yes...");
        if sys::relaunch_elevated(&r) {
            std::process::exit(0);
        }
        return Err(tr!("нет прав администратора. Закрой окно и запусти cotuner.exe так: правой кнопкой → «Запуск от имени администратора».", "no administrator rights. Close this window and run cotuner.exe via right click → Run as administrator."));
    }
    let dir = data_dir(a.sim)?;
    ui::log_to(&dir.join("log.txt"));
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current().name().unwrap_or("worker").to_string();
        ui::log_only(&format!("PANIC in {thread}: {info}"));
        default_hook(info);
    }));
    ui::log_only(&format!("--- start: {}", raw.join(" ")));
    sys::set_stop_file(dir.join("STOP"));
    if !a.sim && a.cmd != "stress" {
        probe::restore_cap_if_left(&dir);
    }
    sys::install_ctrl_handler();
    sys::fine_timer();
    sys::raise_priority();

    match a.cmd.as_str() {
        "menu" => menu(a, dir),
        "info" => info(a, dir),
        "tune" => tune(a, dir, a.preset.unwrap_or(Preset::Normal)),
        "resume" => resume(a, dir),
        "status" => status(&dir),
        "verify" => verify(a, dir),
        "bench" => bench(a, dir),
        "stress" => make_ctx(a.sim, dir).and_then(|mut ctx| {
            ensure_yc(a, &mut ctx);
            tuner::stress(&ctx, a.minutes * 60.0, &a.test)
        }),
        "reset" => reset(a, dir),
        "apply" => make_ctx(a.sim, dir).and_then(|ctx| {
            let n = ctx.n();
            ctx.set_all(&vec![a.co; n])?;
            sayl!("CO {:+} на всех ядрах до перезагрузки (или cotuner apply --co 0). Сейчас: {}", "CO {:+} on all cores until reboot (or cotuner apply --co 0). Now: {}", a.co, tuner::fmt_vals(&ctx.get_all()?));
            Ok(())
        }),
        "sweep" => make_ctx(a.sim, dir).and_then(|ctx| {
            probe::sweep(&ctx, &a.values, 30.0, 12.0)
        }),
        "probe" => make_ctx(a.sim, dir).and_then(|ctx| match a.idle_each {
            Some(secs) => probe::run_idle_each(&ctx, a.co, secs),
            None => probe::run(&ctx, a.co, &a.caps),
        }),
        other => Err(tr!("неизвестная команда {other} (см. cotuner help)", "unknown command {other} (see cotuner help)")),
    }
}

fn menu(a: &Args, dir: PathBuf) -> Result<(), String> {
    let ci = smu::cpu_info();
    let n_hint = std::thread::available_parallelism().map(|p| p.get() / 2).unwrap_or(6).max(1) as f64;
    sayl!("\n{B}{C}CoTuner{X} — автоподбор Curve Optimizer по ядрам", "\n{B}{C}CoTuner{X}: automatic per-core Curve Optimizer tuning");
    say!("{D}{}{X}\n", ci.brand);
    sayl!("  1) Информация: процессор, карта ядер, текущие CO", "  1) Info: CPU, core map, current CO");
    sayl!("  2) Автоподбор — normal   (~{})", "  2) Auto-tune: normal   (~{})", fmt_secs(tuner::estimate(n_hint as usize, Preset::Normal)));
    sayl!("  3) Автоподбор — quick    (~{})", "  3) Auto-tune: quick    (~{})", fmt_secs(tuner::estimate(n_hint as usize, Preset::Quick)));
    sayl!("  4) Автоподбор — thorough (~{})", "  4) Auto-tune: thorough (~{})", fmt_secs(tuner::estimate(n_hint as usize, Preset::Thorough)));
    sayl!("  5) Продолжить прерванный подбор", "  5) Continue an interrupted tuning");
    sayl!("  6) Прогресс / отчёт", "  6) Progress / report");
    sayl!("  7) Проверка после ввода в BIOS (verify)", "  7) Check after entering values in BIOS (verify)");
    sayl!("  8) Замер скорости (без изменения CO)", "  8) Speed measurement (CO unchanged)");
    sayl!("  9) Сброс (CO как в BIOS, удалить автозапуск и прогресс)", "  9) Reset (BIOS CO, remove autostart and progress)");
    sayl!("  0) Выход", "  0) Exit");
    let ch = sys::ask("\n> ");
    match ch.as_str() {
        "1" => info(a, dir),
        "2" => tune(a, dir, Preset::Normal),
        "3" => tune(a, dir, Preset::Quick),
        "4" => tune(a, dir, Preset::Thorough),
        "5" => resume(a, dir),
        "6" => status(&dir),
        "7" => verify(a, dir),
        "8" => bench(a, dir),
        "9" => reset(a, dir),
        _ => Ok(()),
    }
}

fn golden_checked(topo: &topo::Topology) -> Result<Arc<work::Golden>, String> {
    let lp_a = topo.cores[0].lps[0];
    let lp_b = topo.cores.last().unwrap().lps[0];
    let on = |lp: usize| {
        std::thread::spawn(move || {
            sys::pin_thread(lp).map(|_| work::Golden::compute())
        })
        .join()
        .map_err(|_| tr!("сбой при эталонных вычислениях", "reference computation failed"))?
        .ok_or_else(|| tr!("Не удалось закрепить поток на CPU {lp}", "Could not pin thread to CPU {lp}"))
    };
    let ga = on(lp_a)?;
    let gb = on(lp_b)?;
    if !ga.same_as(&gb) {
        return Err(tr!(
            "эталонные вычисления разошлись между ядрами уже на текущих настройках — система нестабильна. \
             Верни в BIOS CO = 0 и проверь RAM/EXPO.",
            "reference results differ between cores at the current settings: the system is unstable. \
             Set CO = 0 in BIOS and check RAM/EXPO."
        ));
    }
    Ok(Arc::new(ga))
}

/// Unpacks the embedded y-cruncher once. Without it the YC segments fall back to our own NTT kernel.
fn ensure_yc(a: &Args, ctx: &mut Ctx) {
    if a.sim || a.no_yc {
        return;
    }
    if ctx.yc.is_none() {
        let root = ctx.dir.join(format!("y-cruncher-{}", ycruncher::VERSION));
        match ycruncher::YCruncher::unpack(&root) {
            Ok(()) => {
                let ci = smu::cpu_info();
                ctx.yc = ycruncher::YCruncher::find(&root, ci.family, ci.model);
            }
            Err(e) => sayl!("{Y}⚠ {e}. Тесты пойдут без y-cruncher (на встроенных нагрузках).{X}", "{Y}⚠ {e}. Tests will run without y-cruncher (built-in loads).{X}"),
        }
    }
    match &ctx.yc {
        Some(y) => say!("{D}y-cruncher: {}{X}", y.describe()),
        None => sayl!("{Y}⚠ y-cruncher недоступен — тяжёлые сегменты заменены встроенным NTT.{X}", "{Y}⚠ y-cruncher unavailable: its segments use the built-in NTT.{X}"),
    }
    if ctx.p95.is_none() {
        let root = ctx.dir.join(format!("prime95-{}", prime95::VERSION));
        match prime95::Prime95::unpack(&root) {
            Ok(()) => ctx.p95 = prime95::Prime95::find(&root),
            Err(e) => say!("{Y}⚠ {e}{X}"),
        }
    }
    match &ctx.p95 {
        Some(_) => say!("{D}Prime95: {} (torture, small FFT, SSE/AVX2){X}", prime95::VERSION),
        None => sayl!("{Y}⚠ Prime95 недоступен — его сегменты заменены встроенным INT.{X}", "{Y}⚠ Prime95 unavailable: its segments use the built-in INT.{X}"),
    }
}

fn make_ctx(sim: bool, dir: PathBuf) -> Result<Ctx, String> {
    let ci = smu::cpu_info();
    let (hw, topo) = if sim {
        let topo = topo::build(None)?;
        let n = topo.cores.len();
        let base = [-23, -31, -17, -40, -27, -12, -34, -20];
        let limits: Vec<i32> = (0..n).map(|i| base[i % base.len()]).collect();
        let mut vlimits = limits.clone();
        if n > 2 {
            vlimits[2] += 3; // one core weaker under all-core load: exercises the validation back-off
        }
        (Hw::Sim { vals: std::cell::RefCell::new(vec![0; n]), limits, vlimits }, topo)
    } else {
        if !smu::supported(&ci) {
            return Err(tr!(
                "процессор {} ({}) не поддерживается: команды SMU проверены только для Ryzen 7000 (Raphael).",
                "CPU {} ({}) is not supported: the SMU commands are verified for Ryzen 7000 (Raphael) only.",
                ci.brand,
                smu::codename(&ci)
            ));
        }
        if !pawnio::installed() {
            sayl!(
                "\n{Y}Нужен драйвер PawnIO{X} — через него CoTuner общается с процессором (открытый, подписан автором namazso).",
                "\n{Y}The PawnIO driver is required{X}: CoTuner talks to the CPU through it (open source, signed by its author namazso)."
            );
            if !ask_yes(ui::l("Установить его сейчас? [Enter — да, n — нет]: ", "Install it now? [Enter yes, n no]: ")) {
                return Err(tr!("без драйвера PawnIO работать не могу", "cannot work without the PawnIO driver"));
            }
            pawnio::install(&dir)?;
            sayl!("{G}✓ PawnIO установлен.{X}", "{G}✓ PawnIO installed.{X}");
        }
        let s = smu::Smu::open()?;
        let topo = topo::build(Some(&s))?;
        (Hw::Real(s), topo)
    };
    let golden = golden_checked(&topo)?;
    let yc = if sim { None } else { ycruncher::YCruncher::find(&dir.join(format!("y-cruncher-{}", ycruncher::VERSION)), ci.family, ci.model) };
    let p95 = if sim { None } else { prime95::Prime95::find(&dir.join(format!("prime95-{}", prime95::VERSION))) };
    Ok(Ctx { hw, topo, golden, dir, cpu: ci.brand, yc, p95 })
}

fn info(a: &Args, dir: PathBuf) -> Result<(), String> {
    let ci = smu::cpu_info();
    sayl!("{B}Процессор:{X} {}", "{B}CPU:{X} {}", ci.brand);
    sayl!("  семейство 0x{:X}, модель 0x{:X} → {} · AVX-512: {}", "  family 0x{:X}, model 0x{:X} → {} · AVX-512: {}", ci.family, ci.model, smu::codename(&ci), if ci.avx512 { ui::l("да", "yes") } else { ui::l("нет", "no") });
    let ctx = make_ctx(a.sim, dir)?;
    if let Hw::Real(s) = &ctx.hw {
        match s.smu_version() {
            Ok(v) => sayl!("  SMU firmware: {} · драйвер PawnIO: OK", "  SMU firmware: {} · PawnIO driver: OK", smu::fmt_smu_version(v)),
            Err(e) => sayl!("  {Y}SMU версия: {e}{X}", "  {Y}SMU version: {e}{X}"),
        }
        if let Ok(t) = s.tctl() {
            sayl!("  Температура CPU (Tctl): {t:.1}°C", "  CPU temperature (Tctl): {t:.1}°C");
        }
    }
    say!("  {}", ctx.topo.preference_label());
    let cur = ctx.get_all()?;
    sayl!("\n{B} Ядро │ потоки │ APIC    │ CCD │ физ.слот │ CO сейчас{X}", "\n{B} Core │ thread │ APIC    │ CCD │ phys.slot│ CO now{X}");
    for (i, c) in ctx.topo.cores.iter().enumerate() {
        say!(
            "  {:<3} │ {:<6} │ {:<7} │ {:<3} │ {:<8} │ {:+}",
            c.idx,
            c.lps.iter().map(|l| l.to_string()).collect::<Vec<_>>().join(","),
            c.apic.iter().map(|l| l.to_string()).collect::<Vec<_>>().join(","),
            c.ccd,
            c.slot,
            cur[i]
        );
    }
    for (i, f) in ctx.topo.fuses.iter().enumerate() {
        if let Some(f) = f {
            sayl!("{D}  фьюз ядер CCD{i}: 0x{f:08X} (отключённые слоты: {:?}){X}", "{D}  CCD{i} core fuse: 0x{f:08X} (disabled slots: {:?}){X}", (0..8).filter(|b| f >> b & 1 == 1).collect::<Vec<_>>());
        }
    }
    if let Some(n) = &ctx.topo.map_note {
        say!("  {Y}{n}{X}");
    }
    // If APIC IDs skip the fused slots they encode the physical core: a free cross-check.
    let apic_core: Vec<u32> = ctx.topo.cores.iter().map(|c| c.apic[0] >> 1).collect();
    let slots: Vec<u32> = ctx.topo.cores.iter().map(|c| c.slot as u32 + 8 * c.ccd as u32).collect();
    let contiguous = apic_core.iter().enumerate().all(|(i, &a)| a == i as u32);
    if apic_core == slots && !contiguous {
        sayl!("  {G}APIC ID совпадают с физическими слотами — карта ядер подтверждена.{X}", "  {G}APIC IDs match the physical slots: core map confirmed.{X}");
    } else if contiguous {
        sayl!("{D}  APIC ID идут подряд. Слоты определены по фьюзам, APIC не подтверждает их независимо.{X}", "{D}  Contiguous APIC IDs cannot independently verify the fuse-based slot map.{X}");
    } else {
        sayl!("  {Y}APIC ID ({apic_core:?}) не совпадают со слотами ({slots:?}) — нестандартная топология, сверим при калибровке.{X}", "  {Y}APIC IDs ({apic_core:?}) do not match the slots ({slots:?}): unusual topology, will be checked during calibration.{X}");
    }
    let tuning = State::load(&ctx.dir.join("state.json")).is_some_and(|s| s.stage != Stage::Done);
    if tuning && cur.iter().any(|&v| v != 0) {
        sayl!("\n{D}Идёт (или прерван) подбор — ненулевые CO сейчас временные тестовые значения, не из BIOS.{X}", "\n{D}A tuning is running (or was interrupted): non-zero CO values are temporary test values, not from BIOS.{X}");
    } else if cur.iter().any(|&v| v != 0) {
        sayl!("\n{Y}В BIOS уже выставлены CO.{X} Сравни этот столбец с BIOS: если цифры совпадают по ядрам — нумерация понята правильно.", "\n{Y}CO values are already set in BIOS.{X} Compare this column with BIOS: if the numbers match per core, the core numbering is right.");
        sayl!("Перед подбором лучше выставить в BIOS CO = 0 (PBO оставить Enabled/Advanced).", "Before tuning, set CO = 0 in BIOS (leave PBO Enabled/Advanced).");
    }
    Ok(())
}

fn ask_yes(prompt: &str) -> bool {
    !sys::ask(prompt).eq_ignore_ascii_case("n")
}

fn tune(a: &Args, dir: PathBuf, preset: Preset) -> Result<(), String> {
    let preset = if a.sim { Preset::Sim } else { preset };
    let mut ctx = make_ctx(a.sim, dir.clone())?;
    ensure_yc(a, &mut ctx);
    let path = dir.join("state.json");
    let mut st = match State::load(&path) {
        Some(old) if !old.grouped_search && old.stage != Stage::Done => {
            let backup = dir.join(format!("state-pre-group-{}.json", sys::now_unix()));
            std::fs::copy(&path, &backup).map_err(|e| e.to_string())?;
            sayl!("Изменился метод замера. Начинаю с CO 0. Старый журнал сохранён в {}", "New measurement method. Restarting at CO 0. Old journal saved to {}", backup.display());
            tuner::new_state(&ctx, preset, a.floor, a.margin)?
        }
        Some(old) if old.stage != Stage::Done => {
            sayl!("Найден незаконченный подбор (этап {:?}, крашей {}, нижняя граница {}).", "Found an unfinished tuning (stage {:?}, crashes {}, search floor {}).", old.stage, old.crashes, old.floor);
            if ask_yes(ui::l("[Enter] — продолжить его, n — начать заново: ", "[Enter] continue it, n start over: ")) {
                old
            } else {
                let _ = std::fs::rename(&path, dir.join(format!("state-{}.json", sys::now_unix())));
                tuner::new_state(&ctx, preset, a.floor, a.margin)?
            }
        }
        Some(_) => {
            let _ = std::fs::rename(&path, dir.join(format!("state-{}.json", sys::now_unix())));
            tuner::new_state(&ctx, preset, a.floor, a.margin)?
        }
        None => {
            if path.exists() {
                // Legacy runs could finish without a single per-core test.
                let backup = dir.join(format!("state-legacy-{}.json", sys::now_unix()));
                std::fs::copy(&path, &backup).map_err(|e| e.to_string())?;
                sayl!("Старый подбор сохранён в {}. Нужна повторная проверка ядер.", "Old run saved in {}. A new per-core test is required.", backup.display());
            }
            tuner::new_state(&ctx, preset, a.floor, a.margin)?
        }
    };
    if st.stage == Stage::Calibrate && st.running.is_none() {
        st.align |= a.align;
        if st.original.iter().any(|&v| v != 0) && !a.sim {
            sayl!("\n{R}{B}✗ На процессоре уже стоит Curve Optimizer: {}.{X}", "\n{R}{B}✗ Curve Optimizer is already set on this CPU: {}.{X}", tuner::fmt_vals(&st.original));
            sayl!("  Для подбора нужен чистый старт, иначе после краша ПК загрузится с этими значениями,", "  Tuning needs a clean start: otherwise after a crash the PC boots with these values");
            sayl!("  а результаты будут сдвинуты на них.", "  and the results are shifted by them.");
            sayl!("  {B}Что сделать:{X} в BIOS поставь Curve Optimizer = Disabled (или 0 на всех ядрах),", "  {B}What to do:{X} in BIOS set Curve Optimizer = Disabled (or 0 on all cores),");
            sayl!("  сохрани, перезагрузись и запусти CoTuner снова.", "  save, reboot and start CoTuner again.");
            sayl!("  {D}Если ставил значения через cotuner apply — просто выполни: cotuner apply --co 0{X}", "  {D}If you set them with cotuner apply, just run: cotuner apply --co 0{X}");
            if !a.force {
                return Ok(());
            }
            sayl!("  {Y}--force: продолжаю на твой риск.{X}", "  {Y}--force: continuing at your own risk.{X}");
        }
        sayl!("\n{B}План:{X} пресет {}, ядер {}, примерно {} (+ перезагрузки, если будут краши).", "\n{B}Plan:{X} preset {}, {} cores, about {} (+ reboots if there are crashes).", st.preset.name(), ctx.n(), fmt_secs(tuner::estimate(ctx.n(), st.preset)));
        sayl!("  · пробую CO до {}. На каждом шаге сравню 1T и MT, при повторной просадке остановлюсь на предыдущем CO ядра.",
              "  · testing offsets down to {}. Each step compares 1T and MT. A repeated drop stops that core at the previous CO.", st.floor);
        if st.align {
            sayl!("  · Voltage Alignment может уменьшить запас до 1 шага и добавит время на повторную проверку сверх оценки.",
                  "  · Voltage Alignment may reduce the margin to 1 step and adds revalidation time beyond this estimate.");
        }
        sayl!("  · закрой игры, браузер, Ryzen Master — фоновая нагрузка мешает тестам;", "  · close games, the browser, Ryzen Master: background load disturbs the tests;");
        sayl!("  · если ПК упадёт/перезагрузится — это нормально, так находится предел. Просто войди в Windows,", "  · if the PC crashes/reboots, that is normal: that is how the limit is found. Just log in to Windows,");
        sayl!("    через 20 с после входа откроется окно, затем начнётся отсчёт 40 с до продолжения.",
              "    the window opens 20 s after sign-in, then counts down 40 s before resuming.");
        sayl!("  · будь рядом с ПК: после краша нужно войти в систему. Остановить в любой момент: Ctrl+C.", "  · stay near the PC: after a crash you need to log in. Stop at any time: Ctrl+C.");
        if let Ok(evs) = whea::query(30 * 60 * 1000) {
            let k = evs.iter().filter(|e| whea::relevant(e.id)).count();
            if k > 0 {
                sayl!("{Y}⚠ За последние 30 минут в журнале уже есть {k} ошибок WHEA — система может быть нестабильна и без подбора.{X}", "{Y}⚠ The log already has {k} WHEA errors in the last 30 minutes: the system may be unstable even without tuning.{X}");
            }
        }
        if !a.sim && !ask_yes(ui::l("\nНачинаем? [Enter — да, n — нет]: ", "\nStart? [Enter yes, n no]: ")) {
            return Ok(());
        }
    }
    tuner::run(&ctx, &mut st, &path, true)
}

fn resume(a: &Args, dir: PathBuf) -> Result<(), String> {
    let path = dir.join("state.json");
    let Some(mut st) = State::load(&path) else {
        if a.auto && !a.sim {
            sys::delete_resume_task();
        }
        return Err(tr!("нет сохранённого подбора — нечего продолжать", "no saved tuning, nothing to continue"));
    };
    if st.stage == Stage::Done {
        if !a.sim {
            sys::delete_resume_task();
        }
        tuner::status(&st);
        return Ok(());
    }
    if !st.grouped_search {
        if !a.sim { sys::delete_resume_task(); }
        return Err(tr!("Старые замеры несовместимы. Выбери «Начать подбор» для калибровки с CO 0.", "Old measurements are incompatible. Start a new tuning run from CO 0."));
    }
    if a.auto {
        sayl!("{B}CoTuner{X}: продолжаю подбор после перезагрузки.", "{B}CoTuner{X}: continuing the tuning after a reboot.");
        for s in (1..=40).rev() {
            ui::progress(&tr!("Старт через {s} с — Ctrl+C, чтобы отменить автопродолжение", "Starting in {s} s, Ctrl+C to cancel auto-continue"));
            sys::sleep_abortable(1.0);
            if sys::aborted() {
                sys::delete_resume_task();
                sayl!("\nАвтопродолжение отменено. Продолжить вручную: cotuner resume (или пункт 5 в меню).", "\nAuto-continue cancelled. Continue manually: cotuner resume (or menu item 5).");
                return Ok(());
            }
        }
        say!("");
    }
    let mut ctx = make_ctx(a.sim || st.sim, dir)?;
    ensure_yc(a, &mut ctx);
    tuner::run(&ctx, &mut st, &path, false)
}

fn status(dir: &PathBuf) -> Result<(), String> {
    match State::load(&dir.join("state.json")) {
        Some(st) => {
            tuner::status(&st);
            Ok(())
        }
        None => Err(tr!("подбор ещё не запускался", "no tuning has been started yet")),
    }
}

fn verify(a: &Args, dir: PathBuf) -> Result<(), String> {
    let mut ctx = make_ctx(a.sim, dir)?;
    ensure_yc(a, &mut ctx);
    tuner::verify(&ctx, if a.sim { Preset::Sim } else { a.preset.unwrap_or(Preset::Normal) })
}

fn bench(a: &Args, dir: PathBuf) -> Result<(), String> {
    let ci = smu::cpu_info();
    let topo = topo::build(None)?;
    let golden = golden_checked(&topo)?;
    let _ = (a, dir);
    let heavy = if ci.avx512 { work::Kind::Fma512 } else { work::Kind::Fma256 };
    let run = |kind: work::Kind, lps: Vec<usize>, secs: f64| -> Result<f64, String> {
        let spec = runner::SegSpec { kind, lps, secs };
        let r = runner::run(&spec, &golden, 12345, |el| ui::progress(&format!("  {} {}T {:.0}%", kind.name(), spec.lps.len(), 100.0 * el / secs)));
        if let Some((lp, m)) = r.error {
            return Err(tr!("ошибка на потоке {lp}: {m}", "error on thread {lp}: {m}"));
        }
        Ok(r.rate)
    };
    sayl!("{B}Замер скорости{X} (CO не меняю)", "{B}Speed measurement{X} (CO unchanged)");
    let all = topo.all_lps();
    sayl!("  все потоки {heavy:?}: {:.0} ед/с", "  all threads {heavy:?}: {:.0} u/s", run(heavy, all.clone(), 12.0)?);
    sayl!("  все потоки NTT-L2: {:.0} ед/с", "  all threads NTT-L2: {:.0} u/s", run(work::Kind::NttL2, all, 12.0)?);
    for c in &topo.cores {
        sayl!("  ядро {} INT 1T: {:.1} ед/с", "  core {} INT 1T: {:.1} u/s", c.idx, run(work::Kind::Scalar, vec![c.lps[0]], 6.0)?);
    }
    Ok(())
}

fn reset(a: &Args, dir: PathBuf) -> Result<(), String> {
    let path = dir.join("state.json");
    if !a.sim {
        sys::delete_resume_task();
    }
    match State::load(&path) {
        Some(st) => {
            if let Ok(ctx) = make_ctx(a.sim, dir.clone()) {
                if ctx.set_all(&st.original).is_ok() {
                    sayl!("CO возвращены к значениям BIOS: {}", "CO restored to the BIOS values: {}", tuner::fmt_vals(&st.original));
                }
            }
            let _ = std::fs::rename(&path, dir.join(format!("state-{}.json", sys::now_unix())));
            sayl!("{G}Сброшено.{X} Автозапуск удалён, прогресс отправлен в архив.", "{G}Reset done.{X} Autostart removed, progress archived.");
        }
        None => sayl!("Сохранённого подбора нет. Автозапуск удалён (если был).", "No saved tuning. Autostart removed (if there was one)."),
    }
    sayl!("{D}После перезагрузки в любом случае действуют значения из BIOS.{X}", "{D}After a reboot the BIOS values apply in any case.{X}");
    Ok(())
}
