# CoTuner

**Automatic per-core Curve Optimizer tuning for AMD Ryzen 7000 on Windows.**
Start it, wait a few hours, enter the numbers it gives you in BIOS. No manual trial and error, no external stress tools to download: Prime95 and y-cruncher are built in.

CoTuner sets Curve Optimizer values live through the CPU's SMU (no reboot per step), stress-tests them, survives the crashes that finding a limit inevitably causes, and at the end measures what you actually gained in speed and temperature.

> Интерфейс на русском и английском: язык выбирается автоматически (`--lang ru|en`, чтобы задать вручную).

## Interpreting results

An earlier version could report −23 across a Ryzen 5 7500F after passing an all-core idle test at −25 without testing each core independently. Those reports are obsolete. Start a fresh run at the intended boost override. Changing boost, firmware or power settings can invalidate a previous result.

## Why another tool

Tools like CoreCycler test the values *you* choose, one core at a time, under load. CoTuner:

- **finds the values itself**, starting from zero;
- **tests the combined profile** through idle, wake-ups and load transitions after individual confirmation;
- **survives crashes**: the value under test is journaled to disk before each step; after a BSOD/reboot a logon task resumes the run and records that value as unstable;
- **measures the gain**: stock vs profile, speed and temperature;
- **checks your BIOS entry**: `cotuner verify` reads the values back from the CPU and tells you whether they landed on the right cores.

## Requirements

SMU tuning is limited to AMD Ryzen 7000 desktop (Zen 4, Raphael). Intel users can run diagnostics and built-in CPU tests. See [Intel support](docs/INTEL_BACKEND_RU.md) and the [interface audit](docs/INTEL_SOURCES_RU.md).
- **Windows 10/11, run as administrator** (it asks via UAC).
- **The PawnIO driver.** If it is missing, CoTuner offers to install it with the official signed installer it carries inside (PawnIO 2.2.0 by namazso). The RyzenSMU and AMDFamily17 modules are embedded too.
- **In BIOS:** Precision Boost Overdrive = Advanced (or Enabled), Curve Optimizer = 0 / Disabled. CoTuner refuses to start if non-zero CO values are already active.

## Quick start

1. In BIOS set PBO = Advanced and Curve Optimizer = Disabled (or 0), save, boot.
2. Close games and heavy apps. Save your work: **the PC will crash and reboot a few times, that is how a limit is found.**
3. Run `cotuner.exe` → *Auto-tune: normal*. Stay near the PC: after a crash, log in and the run continues by itself a couple of minutes later.
4. When it finishes it prints a table. Enter the **RECOMMEND** column in BIOS (Curve Optimizer → Per Core, Sign = Negative; or All Cores if all values are equal).
5. Boot and run `cotuner verify`.

Tip: three crashes shortly after boot can send Windows into Automatic Repair, which stalls the run. If that happens, choose *Continue to Windows*. To prevent it during tuning: `bcdedit /set {current} bootstatuspolicy ignoreallfailures` (undo with `bcdedit /deletevalue {current} bootstatuspolicy`).

## Commands

```
cotuner                  menu
cotuner info             CPU, core map, current CO values (read-only)
cotuner tune             full auto-tuning (--quick | --thorough, optional --floor, --margin 2)
cotuner resume           continue after a crash or stop
cotuner status           progress / report
cotuner verify           after entering values in BIOS: did they land right + stability check
cotuner stress --test yc --minutes 0.25    5 seconds of scalar clock sampling plus 15 seconds of y-cruncher per core, current CO unchanged
cotuner stress           CoreCycler-style: core by core, Prime95 + y-cruncher (--minutes 10 --test all|p95|yc)
cotuner sweep            speed and temperature at several all-core CO values (--values 0,-15,-23)
cotuner bench            speed measurement, CO unchanged
cotuner apply --co -20   set CO on all cores until reboot
cotuner reset            restore BIOS CO, remove autostart and progress
--lang ru|en             interface language
--sim                    simulate the whole run without touching hardware
```

Each core starts at zero. By default the search uses the full range supported by the SMU backend (currently down to −50 on Raphael). It stops descending a core on the first failure or a confirmed slowdown. Use `--floor -25` to limit the search manually. The recommended profile moves two steps toward zero from each confirmed limit by default (`--margin 2`). Resuming preserves the lower bound from the previous run.

## Optional Voltage Alignment

Start a fresh run with `cotuner tune --align` or enable Voltage Alignment in FerroTune. This is off by default. The estimate excludes this step. It follows the [RyzenPboStudio approach](https://github.com/lengmo23/RyzenPboStudio/blob/7f41a5aacb097cac12edf4bff9ac69ebd4045078/RyzenPboStudio/VoltageAlign.cs) with stricter limits.

After validation, CoTuner selects a reference per CCD using the available core ranking, then boost and effective clock. It compares relative CurCpuVid codes from MSRC001_0293 under the same pinned scalar load, within 25 MHz Core Clock, 1% effective clock and 3 °C Tctl. These codes are not measured supply voltages. Missing or noisy data can leave the profile unchanged.

A more negative CO step is kept only if the measured VID code moves closer to the reference without crossing it. This avoids assuming a voltage conversion from raw codes. At most three single steps per core may use the margin, leaving at least one step above its confirmed limit. A margin of 0 or 1 normally leaves no room. The reference and cores that already failed validation stay unchanged. Changed cores repeat confirmation. All cores repeat speed, clock, idle and stress checks. A failed candidate is discarded. The report lists the previous validated CO values for manual rollback. Resume uses the saved choice. An interrupted trial is discarded and the original profile is rechecked after a crash.

## Core preference

`cotuner info`, the tuning console, the report and FerroTune show the preferred cores in descending order. Equal scores share a rank. CoTuner reads the AMD CPPC HighestPerf field on the first logical processor of each physical core. If those readings are incomplete or identical, it tries Windows SchedulingClass for all cores. Without a distinct ranking, it keeps core number order.

The ranking only changes which core is tested first. It never determines an offset or changes the BIOS numbering. A repeatable loss during the initial scalar probe ends that attempt before the remaining stress workloads run.

## How it works

1. **Calibration.** Measure each core on its first thread at CO 0 under the current boost settings. A separate +30 probe checks whether the core map looks plausible.
2. **PBO check.** Compare all-core throughput at 0 and −5, respecting the configured lower bound.
3. **Screening.** Try −5 and −10 on the active group. Run pinned light and bursty loads on each core, then shared FMA, transitions, cache and idle work. Normal schedules roughly 230 seconds through this stage on six cores before startup overhead, retries and reboots. For unfinished runs from before group testing, choose Start tuning. The old journal is backed up and calibration restarts at CO 0.
4. **Refinement.** Continue in steps of five with the remaining candidates. A specific failure takes that core out for bisection and the rest retry. A group crash or unattributed failure stops descent for the active group. Inactive cores return to zero. Refine and confirm individually, including Prime95 and y-cruncher at confirmation when available. A failed confirmation moves one step toward zero.
5. **Validation.** Check every core again with the complete profile applied, then run idle and mixed tests. Back off and repeat if a failure occurs.
6. **Gain measurement.** Compare the profile and CO 0 with alternating benchmarks. A greater than 2% loss on the same workload in both rounds rolls back a trial alignment or withholds the recommendation. Tuning stops if WHEA cannot be read. Short stress runs can identify errors but cannot establish long-term stability.

Core Clock is the sampled clock. T0 Effective reflects cycles over elapsed time. The y-cruncher reading includes workload changes and pauses. Use the steady scalar segment for the boost comparison. Two decimal places show rounding differences, not guaranteed sensor accuracy.

T0 Effective divides accumulated valid APERF deltas by their combined duration. P90 tracks sustained high frequency. Core Clock is estimated from the Raphael hardware P-state at nominal 100 MHz BCLK. The single-thread test compares effective frequency, P90 and the effective/core ratio against the same core at CO 0 (1% tolerance), plus throughput and the gap from Core Clock (2%). All-core FMA compares individual effective/core ratios and aggregate throughput with its own CO 0 baseline (2%). A drop triggers a repeat. Persistent gaps over 2% at stock or inadequate clock coverage after a retry stop the run. At least five intervals covering 80% of the post-warmup window are required. Temperature, scheduling and background work affect the result.

See [SkatterBencher on per-core tuning](https://skatterbencher.com/2022/10/19/skatterbencher-48-amd-ryzen-5-7600x-overclocked-to-5544-mhz/), [CoreCycler on light workloads](https://github.com/sp00n/CoreCycler/blob/master/readme.txt) and [HWiNFO on effective clocks](https://www.hwinfo.com/forum/threads/effective-clock-vs-instant-discrete-clock.5958/).

Errors are caught three ways: wrong computation results (every workload checks itself), WHEA events in the Windows log, and system crashes.
Values set from Windows are volatile: after any reboot the BIOS values are active again.

## Workloads

| Test | What it stresses |
|---|---|
| Prime95 small FFT, SSE / AVX2 (built in) | the classic CO test: one core at max boost, in-cache FFTs |
| y-cruncher, Zen 4 / AVX2 builds (built in) | 8 different heavy algorithms (BKT, BBP, SFTv4, SNT, SVT, FFTv4, N63, VT3) |
| INT | integer ALU and multiplier at max boost |
| BURST | short bursts and pauses: boost and C-state transitions |
| IDLE | sleep, wake up, verify one unit of work: the idle failure mode |
| FMA256 / FMA512 | heavy AVX2 / AVX-512, high current, voltage droop |
| NTT-L2 | exact modular FFT: forward and inverse must return the input |
| CACHE-L2 / L3 | scattered write/read through L2 and L3 |

RAM is deliberately not tested: memory overclocking is a separate job for a separate tool.

## Building

```
cargo build --release
```

Rust 1.100 or newer, Windows (MSVC toolchain).

## Security notes

CoTuner runs as administrator, so it is careful about what it starts:
- Windows tools (`tar`, `schtasks`, `wevtutil`, `powercfg`) are always started from System32 by full path, never looked up next to the exe (where a planted `tar.exe` in your Downloads folder would otherwise win).
- The PawnIO library is loaded from the real Program Files folder (asked from the shell, not taken from the `%ProgramFiles%` variable), and the bundled PawnIO installer is SHA-256-checked before it runs.
- The bundled Prime95 and y-cruncher are checked against their official SHA-256 hashes before every launch; stray DLLs next to them are removed and modified files are restored from the copy inside the exe.
- While a tuning run is in progress, a logon task (`CoTuner Resume`) starts `cotuner.exe` with admin rights after a crash. It is removed when the run finishes or on `cotuner reset`. Keep the exe in a folder only you write to while tuning.

## Disclaimer

Undervolting and stress testing are at your own risk. Finding a limit means crashing the PC on purpose a few times; unsaved work will be lost. CoTuner only writes volatile values that reset on reboot, but always keep a stable fallback in BIOS.

## License

CoTuner's own code: [MIT](LICENSE). Third-party components keep their own licenses, see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
