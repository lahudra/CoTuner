//! Small Win32 helpers: elevation, affinity, Ctrl+C, boot time, scheduled task.

use std::ffi::c_void;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{CloseHandle, BOOL, HANDLE, SYSTEMTIME};
use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows_sys::Win32::System::Console::{
    GetConsoleMode, GetStdHandle, SetConsoleCtrlHandler, SetConsoleMode, CTRL_CLOSE_EVENT,
    CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT, ENABLE_EXTENDED_FLAGS, ENABLE_QUICK_EDIT_MODE,
    ENABLE_VIRTUAL_TERMINAL_PROCESSING, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::SystemInformation::{GetLocalTime, GetTickCount64};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessorNumber, GetCurrentThread, OpenProcessToken,
    SetPriorityClass, SetThreadAffinityMask, ABOVE_NORMAL_PRIORITY_CLASS,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

pub const TASK_NAME: &str = "CoTuner Resume";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static ABORT: AtomicBool = AtomicBool::new(false);
static CLEANED: AtomicBool = AtomicBool::new(false);

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

static STOP_FILE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// A file whose presence requests a graceful stop (same as Ctrl+C).
pub fn set_stop_file(p: std::path::PathBuf) {
    let _ = std::fs::remove_file(&p);
    let _ = STOP_FILE.set(p);
}

pub fn aborted() -> bool {
    if ABORT.load(Ordering::SeqCst) {
        return true;
    }
    if let Some(p) = STOP_FILE.get() {
        if p.exists() {
            let _ = std::fs::remove_file(p);
            ABORT.store(true, Ordering::SeqCst);
            return true;
        }
    }
    false
}

/// Tell a pending console-close handler that state is saved and CO restored.
pub fn mark_cleaned() {
    CLEANED.store(true, Ordering::SeqCst);
}

unsafe extern "system" fn ctrl_handler(ctrl: u32) -> BOOL {
    ABORT.store(true, Ordering::SeqCst);
    if ctrl == CTRL_CLOSE_EVENT || ctrl == CTRL_LOGOFF_EVENT || ctrl == CTRL_SHUTDOWN_EVENT {
        // Give the main thread a moment to stop workers, restore CO and save state.
        for _ in 0..45 {
            if CLEANED.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    1
}

pub fn install_ctrl_handler() {
    unsafe {
        SetConsoleCtrlHandler(Some(ctrl_handler), 1);
    }
}

pub fn enable_vt() {
    unsafe {
        let h = GetStdHandle(STD_OUTPUT_HANDLE);
        let mut mode = 0u32;
        if GetConsoleMode(h, &mut mode) != 0 {
            SetConsoleMode(h, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
        }
        // Disable QuickEdit: a click in the window would freeze all console output (and us).
        let hin = GetStdHandle(STD_INPUT_HANDLE);
        let mut imode = 0u32;
        if GetConsoleMode(hin, &mut imode) != 0 {
            SetConsoleMode(hin, (imode & !ENABLE_QUICK_EDIT_MODE) | ENABLE_EXTENDED_FLAGS);
        }
    }
}

pub fn is_elevated() -> bool {
    unsafe {
        let mut tok: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 {
            return false;
        }
        let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = 0u32;
        let ok = GetTokenInformation(
            tok,
            TokenElevation,
            &mut elev as *mut _ as *mut c_void,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        CloseHandle(tok);
        ok != 0 && elev.TokenIsElevated != 0
    }
}

fn quote_arg(a: &str) -> String {
    if a.is_empty() || a.contains(' ') || a.contains('\t') {
        format!("\"{a}\"")
    } else {
        a.to_string()
    }
}

static HOST_ARGS: OnceLock<Vec<String>> = OnceLock::new();

/// Arguments that put a host program (FerroTune) into CoTuner mode, e.g. `["--cotuner"]`.
pub fn set_host_args(a: Vec<String>) {
    let _ = HOST_ARGS.set(a);
}

fn host_args() -> &'static [String] {
    HOST_ARGS.get().map(|v| v.as_slice()).unwrap_or(&[])
}

/// Start this exe again with a UAC prompt. Returns true if the elevated copy launched.
pub fn relaunch_elevated(args: &[String]) -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let params: Vec<String> = host_args().iter().chain(args).map(|a| quote_arg(a)).collect();
    let exe_w = wide(&exe.to_string_lossy());
    let verb = wide("runas");
    let params_w = wide(&params.join(" "));
    let dir_w = wide(&exe.parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default());
    let r = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            exe_w.as_ptr(),
            params_w.as_ptr(),
            dir_w.as_ptr(),
            SW_SHOWNORMAL,
        )
    };
    r as isize > 32
}

/// Pin the calling thread to one logical processor (group 0) and wait until it runs there.
pub fn pin_thread(lp: usize) -> Option<usize> {
    if lp >= usize::BITS as usize {
        return None;
    }
    unsafe {
        let old = SetThreadAffinityMask(GetCurrentThread(), 1usize << lp);
        if old == 0 {
            return None;
        }
        for _ in 0..200 {
            if GetCurrentProcessorNumber() as usize == lp {
                return Some(old);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        restore_affinity(old);
        None
    }
}

pub fn restore_affinity(mask: usize) {
    unsafe { SetThreadAffinityMask(GetCurrentThread(), mask) };
}

pub fn raise_priority() {
    unsafe {
        SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS);
    }
}

/// 1 ms timer resolution so short sleeps in the bursty test are real.
pub fn fine_timer() {
    unsafe {
        windows_sys::Win32::Media::timeBeginPeriod(1);
    }
}

pub fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Approximate boot timestamp; changes after every reboot.
pub fn boot_time() -> u64 {
    let up = unsafe { GetTickCount64() } / 1000;
    now_unix().saturating_sub(up)
}

pub fn same_boot(recorded: u64) -> bool {
    boot_time().abs_diff(recorded) <= 60
}

pub fn clock() -> String {
    let mut t: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut t) };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

pub fn sleep_abortable(secs: f64) {
    let end = std::time::Instant::now() + Duration::from_secs_f64(secs.max(0.0));
    while std::time::Instant::now() < end && !aborted() {
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn ask(prompt: &str) -> String {
    use std::io::Write;
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut s = String::new();
    let _ = std::io::stdin().read_line(&mut s);
    s.trim().to_string()
}

pub fn pause() {
    let _ = ask(crate::ui::l("\nНажми Enter, чтобы закрыть окно...", "\nPress Enter to close this window..."));
}

/// Logon task that resumes tuning after a crash/reboot.
pub fn create_resume_task(exe: &Path) -> Result<(), String> {
    let host: String = host_args().iter().map(|a| format!("{} ", quote_arg(a))).collect();
    let tr = format!("\"{}\" {host}resume --auto --pause", exe.display());
    let out = Command::new(sys_tool("schtasks.exe"))
        .args(["/Create", "/F", "/TN", TASK_NAME, "/SC", "ONLOGON", "/RL", "HIGHEST", "/DELAY", "0000:20", "/TR", &tr])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("schtasks: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(crate::tr!(
            "не удалось создать задачу автозапуска: {}",
            "failed to create the autostart task: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

pub fn delete_resume_task() {
    let _ = Command::new(sys_tool("schtasks.exe"))
        .args(["/Delete", "/F", "/TN", TASK_NAME])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
}

/// Full path of a Windows tool in System32. Never resolve by bare name: Windows would look in
/// our own folder first (usually Downloads), where anything could have planted a tar.exe.
pub fn sys_tool(name: &str) -> std::path::PathBuf {
    let mut buf = [0u16; 260];
    let n = unsafe { windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW(buf.as_mut_ptr(), 260) } as usize;
    let dir = if n > 0 && n < buf.len() { String::from_utf16_lossy(&buf[..n]) } else { r"C:\Windows\System32".to_string() };
    Path::new(&dir).join(name)
}

/// True if `dir` holds exactly the expected binaries: every listed file has its SHA-256 and no
/// other .exe/.dll lies next to them (the tool would load a planted DLL with our admin rights).
pub fn verify_files(dir: &Path, files: &[(&str, &str)]) -> bool {
    use sha2::{Digest, Sha256};
    for (name, hex) in files {
        let Ok(data) = std::fs::read(dir.join(name)) else { return false };
        let got: String = Sha256::digest(&data).iter().map(|b| format!("{b:02x}")).collect();
        if got != *hex {
            return false;
        }
    }
    extra_binaries(dir, files).is_empty()
}

fn extra_binaries(dir: &Path, files: &[(&str, &str)]) -> Vec<std::path::PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    rd.flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().to_ascii_lowercase();
            (n.ends_with(".dll") || n.ends_with(".exe")) && !files.iter().any(|(f, _)| f.eq_ignore_ascii_case(&n))
        })
        .map(|e| e.path())
        .collect()
}

/// Makes `dir` match `files`: deletes stray binaries and re-unpacks if anything differs.
pub fn heal_files(dir: &Path, files: &[(&str, &str)], unpack: impl Fn() -> Result<(), String>) -> bool {
    if verify_files(dir, files) {
        return true;
    }
    crate::ui::log_only(&format!("third-party binaries in {} changed, restoring", dir.display()));
    for f in extra_binaries(dir, files) {
        let _ = std::fs::remove_file(f);
    }
    unpack().is_ok() && verify_files(dir, files)
}

/// "C:\Program Files" from the shell itself, not from %ProgramFiles% (an environment variable
/// can be overridden by any user process and would let it pick the DLL we load as admin).
pub fn program_files() -> std::path::PathBuf {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath};
    unsafe {
        let mut p: windows_sys::core::PWSTR = std::ptr::null_mut();
        if SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, std::ptr::null_mut(), &mut p) == 0 && !p.is_null() {
            let mut n = 0;
            while *p.add(n) != 0 {
                n += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
            CoTaskMemFree(p as *const c_void);
            return std::path::PathBuf::from(s);
        }
        if !p.is_null() {
            CoTaskMemFree(p as *const c_void);
        }
    }
    std::path::PathBuf::from(r"C:\Program Files")
}
