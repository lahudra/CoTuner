//! y-cruncher component stress tester (Alexander J. Yee, numberworld.org) as an extra workload.
//! Its license allows free redistribution ("You may mirror and distribute this software free of
//! charge for any purpose") and free non-commercial use. Three builds (Zen 4, Zen 5, AVX2) plus its
//! readme ship inside our exe as a 5 MB 7z (LZMA2, no BCJ2 so Windows' own tar.exe can unpack it).
//!
//! y-cruncher is driven through its own config format ("config <file>"): it pins its threads to
//! the LogicalCores we give it and prints "Running <TEST>: Passed" or an error per test.

use crate::{sys, ui};
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

static ARCHIVE: &[u8] = include_bytes!("../third_party/y-cruncher/y-cruncher.7z");
pub const VERSION: &str = "0.8.7.9547b";
/// SHA-256 of the official v0.8.7.9547b binaries we ship: checked before every launch.
const FILES: &[(&str, &str)] = &[
    ("19-ZN2 ~ Kagari.exe", "6c245a9c26d269c5ba3f66d92e91b3abea41743727996c29fe5bee07e290fe01"),
    ("22-ZN4 ~ Kizuna.exe", "63413c70bf143ee50f86016157baf4ebe89eb4032bcaf2f0406b8f215479ee51"),
    ("24-ZN5 ~ Komari.exe", "9214957b5714ded07872bea4f2252a356afc11a76a13fc2d98dfeec46b40e14e"),
    ("CilkWrapper.dll", "8f5eb02c1cc9054b64c7355baa38300cf2eddf5ef7d42c4b7603975a860ed3b8"),
    ("TbbWrapper.dll", "abf0eced67aff21d85d8f533597afbedb2cd2cbd5d804c1fa0d40ebcbe8bf2b5"),
    ("cilkrts20.dll", "d9365c1a83c21801aab3001ac47850b2677ce72e722a9109ab176ad1a60f3890"),
    ("tbb12.dll", "9e439505b9d487737decdf6ebec872f1b25298c7b452a9894f8d8ff0ca549c08"),
];
const NO_WINDOW: u32 = 0x0800_0000;
pub const TESTS: [&str; 8] = ["BKT", "BBP", "SFTv4", "SNT", "SVT", "FFTv4", "N63", "VT3"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Build {
    /// Best build for this CPU (AVX-512 on Zen 4/5).
    Native,
    /// AVX2 build: different instruction mix and timing, catches other errors.
    Avx2,
}

pub struct YCruncher {
    bin_dir: PathBuf,
    native: String,
    avx2: String,
}

pub struct YcResult {
    pub passed: u32,
    /// Error text from y-cruncher, or "exited early" etc.
    pub error: Option<String>,
    pub aborted: bool,
}

fn native_name(family: u32, model: u32) -> &'static str {
    match (family, model) {
        (0x1A, _) => "24-ZN5 ~ Komari",
        (0x19, 0x10..=0x1F) | (0x19, 0x60..=0x7F) | (0x19, 0xA0..=0xAF) => "22-ZN4 ~ Kizuna",
        (0x19, _) | (0x17, _) => "19-ZN2 ~ Kagari",
        _ => "13-HSW ~ Airi",
    }
}

impl YCruncher {
    /// Finds an unpacked y-cruncher under `root` (any "*/Binaries" folder that has our builds).
    pub fn find(root: &Path, family: u32, model: u32) -> Option<YCruncher> {
        let native = native_name(family, model).to_string();
        let avx2 = "19-ZN2 ~ Kagari".to_string();
        let mut stack = vec![root.to_path_buf()];
        let mut depth = 0;
        while !stack.is_empty() && depth < 4 {
            let mut next = Vec::new();
            for d in stack {
                if d.file_name().is_some_and(|n| n == "Binaries") && d.join(format!("{native}.exe")).exists() {
                    let avx2 = if d.join(format!("{avx2}.exe")).exists() { avx2.clone() } else { native.clone() };
                    return Some(YCruncher { bin_dir: d, native, avx2 });
                }
                if let Ok(rd) = std::fs::read_dir(&d) {
                    next.extend(rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()));
                }
            }
            stack = next;
            depth += 1;
        }
        None
    }

    /// Unpacks the embedded y-cruncher into `root` with Windows' own tar.exe (no download).
    pub fn unpack(root: &Path) -> Result<(), String> {
        std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
        let arc = root.join("y-cruncher.7z");
        std::fs::write(&arc, ARCHIVE).map_err(|e| format!("y-cruncher: {e}"))?;
        let st = Command::new(crate::sys::sys_tool("tar.exe"))
            .arg("-xf")
            .arg(&arc)
            .arg("-C")
            .arg(root)
            .creation_flags(NO_WINDOW)
            .status()
            .map_err(|e| format!("tar: {e}"))?;
        let _ = std::fs::remove_file(&arc);
        if !st.success() {
            return Err(crate::tr!("не удалось распаковать встроенный y-cruncher", "failed to unpack the embedded y-cruncher"));
        }
        Ok(())
    }

    pub fn describe(&self) -> String {
        format!("{} + {}", self.native, self.avx2)
    }

    /// Runs the stress tester on `lps` for `secs`, cycling through all tests.
    pub fn run(&self, build: Build, lps: &[usize], secs: f64, mut tick: impl FnMut(f64)) -> YcResult {
        let name = match build {
            Build::Native => &self.native,
            Build::Avx2 => &self.avx2,
        };
        let per_test = ((secs / TESTS.len() as f64).floor() as u64).clamp(3, 60);
        let cores = lps.iter().map(|l| l.to_string()).collect::<Vec<_>>().join(" ");
        let tests = TESTS.iter().map(|t| format!("            \"{t}\"")).collect::<Vec<_>>().join("\n");
        // ~13 MB per thread: fits caches, so RAM/EXPO problems are not blamed on CO.
        let mem = 13_418_572u64 * lps.len().max(1) as u64;
        let cfg = format!(
            "{{\n    Action : \"StressTest\"\n    StressTest : {{\n        AllocateLocally : \"true\"\n        LogicalCores : [{cores}]\n        TotalMemory : {mem}\n        SecondsPerTest : {per_test}\n        SecondsTotal : 0\n        StopOnError : \"true\"\n        Tests : [\n{tests}\n        ]\n    }}\n}}\n"
        );
        let cfg_path = self.bin_dir.join("cotuner-stress.cfg");
        if let Err(e) = std::fs::write(&cfg_path, cfg) {
            return YcResult { passed: 0, error: Some(crate::tr!("y-cruncher: запись конфига: {e}", "y-cruncher: writing config: {e}")), aborted: false };
        }
        let root = self.bin_dir.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| self.bin_dir.clone());
        if !sys::heal_files(&self.bin_dir, FILES, || YCruncher::unpack(&root)) {
            crate::sayl!(
                "{}✗ Файлы y-cruncher изменены кем-то и не восстанавливаются — не запускаю их с правами администратора.{}",
                "{}✗ y-cruncher files were modified and cannot be restored: not running them with admin rights.{}",
                crate::ui::R,
                crate::ui::X
            );
            return YcResult { passed: 0, error: None, aborted: true };
        }
        let child = Command::new(self.bin_dir.join(format!("{name}.exe")))
            .arg("config")
            .arg(&cfg_path)
            .current_dir(&self.bin_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(NO_WINDOW)
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => return YcResult { passed: 0, error: Some(crate::tr!("y-cruncher не запустился: {e}", "y-cruncher failed to start: {e}")), aborted: false },
        };
        // Reader thread: y-cruncher redraws lines with \r, so split on both.
        let (tx, rx) = mpsc::channel::<String>();
        let mut out = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut cur = Vec::new();
            loop {
                match out.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        for &b in &buf[..n] {
                            if b == b'\n' || b == b'\r' {
                                if !cur.is_empty() {
                                    let _ = tx.send(String::from_utf8_lossy(&cur).into_owned());
                                    cur.clear();
                                }
                            } else {
                                cur.push(b);
                            }
                        }
                    }
                }
            }
        });
        let t0 = Instant::now();
        let mut res = YcResult { passed: 0, error: None, aborted: false };
        let mut last_line = String::new();
        loop {
            while let Ok(line) = rx.try_recv() {
                let l = line.trim();
                let low = l.to_ascii_lowercase();
                if l.ends_with("Passed") || l.contains(": Passed") {
                    if l != last_line {
                        ui::log_only(l);
                        res.passed += 1;
                    }
                } else if (low.contains("error") || low.contains("fail")) && !low.contains("stop on error") {
                    res.error = Some(format!("y-cruncher {name}: {l}"));
                }
                last_line = l.to_string();
            }
            let el = t0.elapsed().as_secs_f64();
            tick(el);
            if res.error.is_some() {
                break;
            }
            if sys::aborted() {
                res.aborted = true;
                break;
            }
            if el >= secs {
                break;
            }
            if let Ok(Some(st)) = child.try_wait() {
                if el < secs - 2.0 {
                    res.error = Some(crate::tr!("y-cruncher {name} завершился сам ({st}) через {el:.0} с — похоже на сбой", "y-cruncher {name} exited by itself ({st}) after {el:.0} s, looks like a failure"));
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = child.kill();
        let _ = child.wait();
        // Drain anything printed right before the kill.
        while let Ok(line) = rx.recv_timeout(Duration::from_millis(200)) {
            let low = line.to_ascii_lowercase();
            if res.error.is_none() && (low.contains("error") || low.contains("fail")) && !low.contains("stop on error") {
                res.error = Some(format!("y-cruncher {name}: {}", line.trim()));
            }
        }
        ui::log_only(&format!("y-cruncher {name} lps={lps:?} {secs:.0}s -> passed {} error {:?}", res.passed, res.error));
        res
    }
}
