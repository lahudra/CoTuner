//! Prime95 torture test (GIMPS, mersenne.org), the classic Curve Optimizer test: one worker on
//! one core, small in-cache FFTs, SSE or AVX2 code path. Ships inside our exe as a 5 MB 7z
//! (official 30.19b20 build, unmodified) and is unpacked on first use.
//!
//! The Prime95 EULA grants free download and use; it is bundled unmodified with attribution
//! (see THIRD_PARTY_NOTICES.md) and will be switched to a download if the author objects.

use crate::{tr, ui};
use windows_sys::Win32::System::Threading::{GetProcessAffinityMask, GetProcessTimes, SetProcessAffinityMask};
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
// Verified against the bundled build. SSE has no 18K/21K, FMA3 has no 14K.
const SSE_FFTS: &[u32] = &[4, 5, 6, 8, 10, 12, 14, 16, 20];
const AVX_FFTS: &[u32] = &[4, 5, 6, 8, 10, 12, 16, 18, 20, 21];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Sse,
    Avx2,
}

pub struct Prime95 {
    dir: PathBuf,
}

#[derive(Default, Debug)]
pub struct P95Result {
    pub passed: usize,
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
    pub fn run(&self, mode: Mode, lps: &[usize], secs: f64, seed: u64, mut tick: impl FnMut(f64)) -> Result<P95Result, String> {
        let sizes = if mode == Mode::Sse { SSE_FFTS } else { AVX_FFTS };
        let fft = sizes[(seed % sizes.len() as u64) as usize];
        let mut mask = 0usize;
        for &lp in lps {
            if lp >= usize::BITS as usize { return Err(format!("Prime95: LP {lp}")); }
            mask |= 1usize << lp;
        }
        let n = lps.len();
        if n == 0 || mask.count_ones() as usize != n { return Err(format!("Prime95: LP {lps:?}")); }
        let (avx, fma, avx2) = match mode {
            Mode::Sse => (0, 0, 0),
            Mode::Avx2 => (1, 1, 1),
        };
        let local = format!(
            "NumCPUs={n}\nNumCores={n}\nCoresPerTest=1\nNumThreads=1\nWorkerThreads={n}\nCpuNumHyperthreads=1\nNumWorkers={n}\n\
             CpuSupportsSSE=1\nCpuSupportsSSE2=1\nCpuSupportsAVX={avx}\nCpuSupportsFMA3={fma}\nCpuSupportsAVX2={avx2}\nCpuSupportsAVX512F=0\n\
             RollingAverageIsFromV27=1\n"
        );
        // EnableSetAffinity=0: Prime95 keeps the process affinity we set instead of its own.
        let prime = format!(
            "V24OptionsConverted=1\nV30OptionsConverted=1\nWGUID_version=2\nStressTester=1\nUsePrimenet=0\n\
             MinTortureFFT={fft}\nMaxTortureFFT={fft}\nTortureMem=0\nTortureTime=1\nTortureHyperthreading=0\n\
             TortureWeak=0\nEnableSetAffinity=0\nScreenLog=1\nResultsFileTimestampInterval=0\nresults.txt=results.txt\n"
        );
        let results = self.dir.join("results.txt");
        let screen = self.dir.join("screen.log");
        for file in [&screen, &results] {
            if let Err(e) = std::fs::remove_file(file) {
                if e.kind() != std::io::ErrorKind::NotFound { return Err(format!("Prime95: {e}")); }
            }
        }
        std::fs::write(self.dir.join("local.txt"), local)
            .and_then(|_| std::fs::write(self.dir.join("prime.txt"), prime))
            .map_err(|e| tr!("Prime95: запись конфига: {e}", "Prime95: writing config: {e}"))?;
        if !crate::sys::heal_files(&self.dir, FILES, || Prime95::unpack(&self.dir)) {
            return Err(tr!("Prime95: не удалось проверить файлы", "Prime95: file verification failed"));
        }
        let mut child = Command::new(self.dir.join("prime95.exe"))
            .arg("-t")
            .current_dir(&self.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .show_window(0) // SW_HIDE: Prime95 is a GUI program
            .spawn()
            .map_err(|e| tr!("Prime95 не запустился: {e}", "Prime95 failed to start: {e}"))?;
        let handle = child.as_raw_handle();
        let tag = format!("Prime95 {mode:?} {fft}K");
        let mut run = || -> Result<P95Result, String> {
            if unsafe { SetProcessAffinityMask(handle, mask) } == 0 {
                return Err(format!("{tag}: affinity: {}", std::io::Error::last_os_error()));
            }
            let launch = Instant::now();
            let mut started = None;
            loop {
                if crate::sys::aborted() {
                    return Ok(P95Result { aborted: true, ..Default::default() });
                }
                let mut actual = 0;
                let mut system = 0;
                if unsafe { GetProcessAffinityMask(handle, &mut actual, &mut system) } == 0 || actual != mask {
                    return Err(format!("{tag}: affinity {actual:#x} != {mask:#x}"));
                }
                let log = read_log(&screen)?;
                if let Some(e) = scan(&log).or(scan(&read_log(&results)?)) {
                    return Ok(P95Result { error: Some(e), ..Default::default() });
                }
                if let Some(status) = child.try_wait().map_err(|e| format!("{tag}: {e}"))? {
                    return Err(tr!("{tag}: досрочный выход ({status})", "{tag}: early exit ({status})"));
                }
                if log.contains("Worker stopped") || log.contains("Execution halted") || log.contains("No FFT lengths") {
                    return Err(tr!("{tag}: вычисления остановлены", "{tag}: worker stopped"));
                }
                if started.is_none() && workers_ready(&log, n, mode, fft) {
                    started = Some((Instant::now(), cpu_time(handle)?));
                }
                if let Some((start, base)) = started {
                    let el = start.elapsed().as_secs_f64();
                    tick(el);
                    if el >= secs {
                        let load = (cpu_time(handle)? - base) / (el * n as f64);
                        if load < 0.8 {
                            return Err(tr!("{tag}: недостаточная загрузка ({load:.2})", "{tag}: insufficient load ({load:.2})"));
                        }
                        return Ok(P95Result::default());
                    }
                } else if launch.elapsed().as_secs() >= 5 {
                    return Err(tr!("{tag}: не подтверждён запуск {n} потоков FFT", "{tag}: could not confirm {n} FFT workers"));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        };
        let result = run();
        let _ = child.kill();
        child.wait().map_err(|e| format!("{tag}: {e}"))?;
        let mut res = result?;
        let log = read_log(&screen)?;
        if !res.aborted {
            res.error = res.error.or(scan(&log)).or(scan(&read_log(&results)?));
            res.passed = log.lines().filter(|l| l.contains("Self-test ") && l.contains(" passed!")).count();
        }
        ui::log_only(&format!("{tag} lps={lps:?} {secs:.1}s -> {res:?}"));
        Ok(res)
    }
}

fn cpu_time(handle: windows_sys::Win32::Foundation::HANDLE) -> Result<f64, String> {
    let mut times = [windows_sys::Win32::Foundation::FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 }; 4];
    let [created, exited, kernel, user] = &mut times;
    if unsafe { GetProcessTimes(handle, created, exited, kernel, user) } == 0 {
        return Err(format!("Prime95: GetProcessTimes: {}", std::io::Error::last_os_error()));
    }
    Ok(((user.dwHighDateTime as u64) << 32 | user.dwLowDateTime as u64) as f64 * 1e-7)
}

fn read_log(path: &Path) -> Result<String, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("Prime95: {}: {e}", path.display())),
    }
}

fn workers_ready(log: &str, n: usize, mode: Mode, fft: u32) -> bool {
    let size = format!("FFT length {fft}K");
    (1..=n).all(|i| {
        let prefix = if n == 1 { "[Worker]".to_owned() } else { format!("[Worker #{i}]") };
        log.lines().any(|l| l.starts_with(&prefix) && l.contains("Lucas-Lehmer") && l.contains(&size)
            && l.contains("FMA3") == (mode == Mode::Avx2))
    })
}

fn scan(text: &str) -> Option<String> {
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
        assert_eq!(scan("Self-test 8K passed!\nTorture Test completed 3 tests in 1 minutes - 0 errors, 0 warnings."), None);
        assert!(scan("FATAL ERROR: Rounding was 0.5, expected less than 0.4").is_some());
        assert!(scan("Torture Test completed 2 tests in 1 minutes - 1 errors, 0 warnings.").is_some());
    }

    #[test]
    #[ignore = "runs real Prime95 on two logical CPUs"]
    fn bundled_prime95() {
        let dir = std::env::temp_dir().join(format!("cotuner-prime95-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Prime95::unpack(&dir).unwrap();
        let prime = Prime95::find(&dir).unwrap();
        let n = std::thread::available_parallelism().unwrap().get();
        assert!(n >= 3);
        let lps = [n - 1, n - 3];
        for (mode, sizes) in [(Mode::Sse, SSE_FFTS), (Mode::Avx2, AVX_FFTS)] {
            for seed in 0..sizes.len() {
                let result = prime.run(mode, &lps[..1], 1.0, seed as u64, |_| {}).unwrap();
                assert!(!result.aborted && result.error.is_none(), "{result:?}");
            }
            let result = prime.run(mode, &lps, 65.0, 0, |_| {}).unwrap();
            assert!(result.error.is_none() && result.passed > 0, "{result:?}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn requires_matching_fft_for_every_worker() {
        let line = "[Worker] Test 1, 5000000 Lucas-Lehmer in-place iterations of M125759 using FMA3 FFT length 6K.";
        assert!(workers_ready(line, 1, Mode::Avx2, 6));
        assert!(!workers_ready(line, 1, Mode::Sse, 6));
        assert!(!workers_ready(line, 1, Mode::Avx2, 4));
        assert!(!workers_ready("No FFT lengths available in the range specified.", 1, Mode::Sse, 18));
        let first = line.replace("Worker", "Worker #1");
        assert!(!workers_ready(&format!("{first}\n{first}"), 2, Mode::Avx2, 6));
        assert!(workers_ready(&format!("{first}\n{}", line.replace("Worker", "Worker #2")), 2, Mode::Avx2, 6));
    }
}
