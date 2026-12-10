//! Console output: colors, progress line, log file.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

pub const G: &str = "\x1b[32m";
pub const R: &str = "\x1b[31m";
pub const Y: &str = "\x1b[33m";
pub const C: &str = "\x1b[36m";
pub const B: &str = "\x1b[1m";
pub const D: &str = "\x1b[2m";
pub const X: &str = "\x1b[0m";

static LOG: Mutex<Option<File>> = Mutex::new(None);
static EN: AtomicBool = AtomicBool::new(false);

/// Static text in the current language.
pub fn l(ru: &'static str, eng: &'static str) -> &'static str {
    if en() { eng } else { ru }
}

/// True when the interface is in English.
pub fn en() -> bool {
    EN.load(Ordering::Relaxed)
}

/// Picks the language: `--lang`/COTUNER_LANG if given, else Russian when the Windows UI language
/// or any installed keyboard layout is Russian, Ukrainian or Belarusian, else English.
pub fn init_lang(forced: Option<&str>) {
    let env = std::env::var("COTUNER_LANG").ok();
    let pick = forced.or(env.as_deref()).map(|s| s.to_ascii_lowercase());
    let ru = match pick.as_deref() {
        Some("ru") => true,
        Some("en") => false,
        _ => system_is_russian(),
    };
    EN.store(!ru, Ordering::Relaxed);
}

fn system_is_russian() -> bool {
    // Primary language ids: 0x19 Russian, 0x22 Ukrainian, 0x23 Belarusian.
    let slavic = |lang: u16| matches!(lang & 0x3FF, 0x19 | 0x22 | 0x23);
    unsafe {
        if slavic(windows_sys::Win32::Globalization::GetUserDefaultUILanguage()) {
            return true;
        }
        let mut hkl = [std::ptr::null_mut(); 32];
        let n = windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyboardLayoutList(32, hkl.as_mut_ptr());
        hkl[..n.max(0) as usize].iter().any(|&h| slavic((h as usize & 0xFFFF) as u16))
    }
}

pub fn log_to(path: &Path) {
    if let Ok(f) = OpenOptions::new().create(true).append(true).open(path) {
        *LOG.lock().unwrap() = Some(f);
    }
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            for n in it.by_ref() {
                if n.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Print a line (clearing any progress line) and append it to the log.
pub fn line(s: &str) {
    let mut o = std::io::stdout().lock();
    let _ = write!(o, "\r\x1b[2K{s}\n");
    let _ = o.flush();
    log_only(s);
}

pub fn log_only(s: &str) {
    if let Some(f) = LOG.lock().unwrap().as_mut() {
        let _ = writeln!(f, "[{}] {}", crate::sys::clock(), strip_ansi(s));
        // Flush to disk: after a BSOD the last lines are exactly the ones we need.
        let _ = f.sync_data();
    }
}

/// Overwrite the current console line (not logged).
pub fn progress(s: &str) {
    let mut o = std::io::stdout().lock();
    let _ = write!(o, "\r\x1b[2K{s}");
    let _ = o.flush();
}

/// Bilingual format: `tr!("рус {x}", "eng {x}", args...)` → String in the current language.
/// Both strings must use the same arguments.
#[macro_export]
macro_rules! tr {
    ($ru:literal, $en:literal $(, $a:expr)* $(,)?) => {
        if $crate::ui::en() { format!($en $(, $a)*) } else { format!($ru $(, $a)*) }
    };
}

/// Bilingual `say!`: prints a line in the current language.
#[macro_export]
macro_rules! sayl {
    ($ru:literal, $en:literal $(, $a:expr)* $(,)?) => { $crate::ui::line(&$crate::tr!($ru, $en $(, $a)*)) };
}

#[macro_export]
macro_rules! say {
    ($($t:tt)*) => { $crate::ui::line(&format!($($t)*)) };
}

pub fn fmt_secs(s: f64) -> String {
    let s = s.max(0.0) as u64;
    let (h, m, sec) = (s / 3600, (s % 3600) / 60, s % 60);
    if s >= 3600 {
        tr!("{h} ч {m:02} мин", "{h} h {m:02} min")
    } else if s >= 60 {
        tr!("{m} мин {sec:02} с", "{m} min {sec:02} s")
    } else {
        tr!("{s} с", "{s} s")
    }
}
