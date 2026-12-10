# CoTuner

**Automatic per-core Curve Optimizer tuning for AMD Ryzen 7000 on Windows.**
Start it, wait a few hours, enter the numbers it gives you in BIOS. No manual trial and error, no external stress tools to download: Prime95 and y-cruncher are built in.

CoTuner sets Curve Optimizer values live through the CPU's SMU (no reboot per step), stress-tests them, survives the crashes that finding a limit inevitably causes, and at the end measures what you actually gained in speed and temperature.

> Интерфейс на русском и английском: язык выбирается автоматически (`--lang ru|en`, чтобы задать вручную).

## Results on the author's PC

Ryzen 5 7500F, all cores at the value CoTuner found (−23), measured back to back with stock:

| | Stock (CO 0) | CO −15 | **CO −23 (CoTuner)** |
|---|---|---|---|
| Multi-thread, heavy math (NTT) | 100 % | +3.3 % | **+4.8 %** |
| Multi-thread, AVX/FMA | 100 % | +2.0 % | +1.8 % |
| Single core | 100 % | 0 % | 0 % |
| **CPU temperature, all-core load** | 79.9 °C | 75.7 °C | **70.2 °C** |

The −23 profile then passed 3 hours of y-cruncher (CoreCycler, all 8 tests, 3 rounds), 1 hour of per-core Prime95 small FFT and CoTuner's own `verify` from BIOS with zero errors and zero WHEA events.

Single-core speed does not change: a single core already hits the factory clock ceiling. The win is in multi-thread throughput and, above all, **~10 °C lower temperatures**.

## Why another tool

Tools like CoreCycler test the values *you* choose, one core at a time, under load. CoTuner:

- **finds the values itself**, starting from zero;
- **tests idle and wake-ups**, not just load. On Zen 4 the deepest crashes happen at idle: all cores share one voltage rail, so a value every core survives alone under load can crash the whole PC at the desktop. CoTuner first finds the limit of all cores *together* at idle, then pushes cores one by one below it;
- **survives crashes**: the value under test is journaled to disk before each step; after a BSOD/reboot a logon task resumes the run and records that value as unstable;
- **measures the gain**: stock vs profile, speed and temperature;
- **checks your BIOS entry**: `cotuner verify` reads the values back from the CPU and tells you whether they landed on the right cores.

## Requirements

- **AMD Ryzen 7000 desktop (Zen 4, Raphael).** Tested on a Ryzen 5 7500F (single CCD). Other CPUs are refused: the SMU commands are verified for this family only. Reports from other Ryzen 7000 models are very welcome.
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
cotuner tune             full auto-tuning (--quick | --thorough, --floor -30, --margin 2)
cotuner resume           continue after a crash or stop
cotuner status           progress / report
cotuner verify           after entering values in BIOS: did they land right + stability check
cotuner stress           CoreCycler-style: core by core, Prime95 + y-cruncher (--minutes 10 --test all|p95|yc)
cotuner sweep            speed and temperature at several all-core CO values (--values 0,-15,-23)
cotuner bench            speed measurement, CO unchanged
cotuner apply --co -20   set CO on all cores until reboot
cotuner reset            restore BIOS CO, remove autostart and progress
--lang ru|en             interface language
--sim                    simulate the whole run without touching hardware
```

By default CoTuner never goes below −30: deeper values almost never pay off and only add crashes.

## How it works

1. **Calibration.** Each core's stock speed, plus a safe CO +30 per core to confirm the core map (fused-off cores on 6-core parts).
2. **PBO check.** All cores at 0 vs −10 under a power-limited load: if nothing changes, CO is not being applied.
3. **Shared idle limit.** All cores lowered together through idle, wake-ups and light load until it fails, then confirmed.
4. **Per-core push.** From that shared limit, each core is lowered alone in steps of 3 while the others stay at their current values, under a mix of single-thread max-boost loads, Prime95, y-cruncher, bursts and idle.
5. **All-core validation** of the final profile (limit + margin). A core that fails gets +1 and the round repeats.
6. **Gain measurement:** stock vs profile, alternating, speed and temperature.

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
