//! Prime95 torture test (GIMPS, mersenne.org), the classic Curve Optimizer test: one worker on
//! one core, small in-cache FFTs, SSE or AVX2 code path. Ships inside our exe as a 5 MB 7z
//! (official 30.19b20 build, unmodified) and is unpacked on first use.
//!
//! The Prime95 EULA grants free download and use; it is bundled unmodified with attribution
//! (see THIRD_PARTY_NOTICES.md) and will be switched to a download if the author objects.

use crate::ui;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

static ARCHIVE: &[u8] = include_bytes!("../third_party/prime95/prime95.7z");
pub const VERSION: &str = "30.19b20";
const NO_WINDOW: u32 = 0x0800_0000;
/// SHA-256 of the official 30.19b20 binaries: checked before every launch.
const FILES: &[(&str, &str)] = &[
    ("prime95.exe", "e28a68ac36dda0e29cb86d62032d9ffbe37862e926a5e905cd3b20a02cb48289"),
    ("libcurl-x64.dll", "ce40ae459704c8c0d7d005c8be8d280d099e59acf881dd453c7032323638bdea"),
    ("libgmp-gw1.dll", "817a628a2f8fadc696527d8246d3b1bde10aa3fc95fd13ebf0f58d9ff68ffdec"),
    ("libhwloc-15.dll", "8de3dec1a892d0c4aa5a5985ab2ba7c6346f228d7651e287bedf3936f0936fb1"),
];
/// Small FFT sizes (K) that live in L1/L2: maximum boost, minimum voltage, the CO failure zone.
const SMALL_FFTS: [u32; 11] = [4, 5, 6, 8, 10, 12, 14, 16, 18, 20, 21];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Sse,
    Avx2,
}

pub struct Prime95 {
    dir: PathBuf,
}

pub struct P95Result {
    pub error: Option<String>,
    pub aborted: bool,
}

impl Prime95 {
    pub fn find(root: &Path) -> Option<Prime95> {
        root.join("prime95.exe").exists().then(|| Prime95 { dir: root.to_path_buf() })
    }

    pub fn unpack(root: &Path) -> Result<(), String> {
        std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
        let arc = root.join("prime95.7z");
        std::fs::write(&arc, ARCHIVE).map_err(|e| format!("Prime95: {e}"))?;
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
            return Err(crate::tr!("не удалось распаковать встроенный Prime95", "failed to unpack the embedded Prime95"));
        }
        Ok(())
    }

    /// Runs a torture test with `lps.len()` workers pinned to `lps` for `secs`.
    pub fn run(&self, mode: Mode, lps: &[usize], secs: f64, seed: u64, mut tick: impl FnMut(f64)) -> P95Result {
        let fft = SMALL_FFTS[(seed % SMALL_FFTS.len() as u64) as usize];
        let (avx, fma, avx2) = match mode {
            Mode::Sse => (0, 0, 0),
            Mode::Avx2 => (1, 1, 1),
        };
        let n = lps.len().max(1);
        let local = format!(
            "NumCPUs={n}\nNumCores={n}\nCoresPerTest=1\nNumThreads=1\nWorkerThreads=1\nCpuNumHyperthreads=1\nNumWorkers={n}\n\
             CpuSupportsSSE=1\nCpuSupportsSSE2=1\nCpuSupportsAVX={avx}\nCpuSupportsFMA3={fma}\nCpuSupportsAVX2={avx2}\nCpuSupportsAVX512F=0\n\
             RollingAverageIsFromV27=1\n"
        );
        // EnableSetAffinity=0: Prime95 keeps the process affinity we set instead of its own.
        let prime = format!(
            "V24OptionsConverted=1\nV30OptionsConverted=1\nWGUID_version=2\nStressTester=1\nUsePrimenet=0\n\
             MinTortureFFT={fft}\nMaxTortureFFT={fft}\nTortureMem=0\nTortureTime=1\nTortureHyperthreading=0\n\
             TortureWeak=0\nEnableSetAffinity=0\nResultsFileTimestampInterval=0\nresults.txt=results.txt\n"
        );
        let results = self.dir.join("results.txt");
        let _ = std::fs::remove_file(&results);
        if let Err(e) = std::fs::write(self.dir.join("local.txt"), local).and_then(|_| std::fs::write(self.dir.join("prime.txt"), prime)) {
            return P95Result { error: Some(crate::tr!("Prime95: запись конфига: {e}", "Prime95: writing config: {e}")), aborted: false };
        }
        if !crate::sys::heal_files(&self.dir, FILES, || Prime95::unpack(&self.dir)) {
            crate::sayl!(
                "{}✗ Файлы Prime95 изменены кем-то и не восстанавливаются — не запускаю их с правами администратора.{}",
                "{}✗ Prime95 files were modified and cannot be restored: not running them with admin rights.{}",
                crate::ui::R,
                crate::ui::X
            );
            return P95Result { error: None, aborted: true };
        }
        let child = Command::new(self.dir.join("prime95.exe"))
            .arg("-t")
            .current_dir(&self.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .show_window(0) // SW_HIDE: Prime95 is a GUI program
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => return P95Result { error: Some(crate::tr!("Prime95 не запустился: {e}", "Prime95 failed to start: {e}")), aborted: false },
        };
        let mask: usize = lps.iter().fold(0, |m, &l| m | (1usize << l));
        unsafe {
            windows_sys::Win32::System::Threading::SetProcessAffinityMask(child.as_raw_handle() as _, mask);
        }
        let t0 = Instant::now();
        let mut res = P95Result { error: None, aborted: false };
        loop {
            let el = t0.elapsed().as_secs_f64();
            tick(el);
            if let Some(e) = scan(&results) {
                res.error = Some(format!("Prime95 {mode:?} {fft}K: {e}"));
                break;
            }
            if crate::sys::aborted() {
                res.aborted = true;
                break;
            }
            if el >= secs {
                break;
            }
            if let Ok(Some(st)) = child.try_wait() {
                if el < secs - 2.0 {
                    res.error = Some(crate::tr!("Prime95 завершился сам ({st}) через {el:.0} с — похоже на сбой", "Prime95 exited by itself ({st}) after {el:.0} s, looks like a failure"));
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        let _ = child.kill();
        let _ = child.wait();
        if res.error.is_none() {
            if let Some(e) = scan(&results) {
                res.error = Some(format!("Prime95 {mode:?} {fft}K: {e}"));
            }
        }
        ui::log_only(&format!("prime95 {mode:?} {fft}K lps={lps:?} {secs:.0}s -> error {:?}", res.error));
        res
    }
}

/// Looks for a failure line in results.txt. "0 errors, 0 warnings" summaries are not failures.
fn scan(results: &Path) -> Option<String> {
    let text = std::fs::read_to_string(results).ok()?;
    for line in text.lines() {
        let low = line.to_ascii_lowercase();
        let bad = low.contains("fatal error")
            || low.contains("hardware failure")
            || low.contains("rounding was")
            || low.contains("failed")
            || low.contains("illegal sumout")
            || low.contains("sum(inputs) != sum(outputs)")
            || low.split(|c: char| !c.is_ascii_alphanumeric()).collect::<Vec<_>>().windows(2).any(|w| {
                (w[1] == "errors" || w[1] == "error") && w[0].parse::<u32>().is_ok_and(|n| n > 0)
            });
        if bad {
            return Some(line.trim().to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_detects_failures_only() {
        let d = std::env::temp_dir().join("cotuner-p95-test");
        let _ = std::fs::create_dir_all(&d);
        let f = d.join("results.txt");
        std::fs::write(&f, "Self-test 8K passed!\nTorture Test completed 3 tests in 1 minutes - 0 errors, 0 warnings.\n").unwrap();
        assert_eq!(scan(&f), None);
        std::fs::write(&f, "FATAL ERROR: Rounding was 0.5, expected less than 0.4\n").unwrap();
        assert!(scan(&f).is_some());
        std::fs::write(&f, "Torture Test completed 2 tests in 1 minutes - 1 errors, 0 warnings.\n").unwrap();
        assert!(scan(&f).is_some());
        let _ = std::fs::remove_dir_all(&d);
    }
}
