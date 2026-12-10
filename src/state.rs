//! Crash-safe persisted state. Saved (fsync + atomic rename) before every risky step, so after
//! a BSOD / hard reboot we know exactly which core and value were under test.

use std::fs;
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Preset {
    Quick,
    Normal,
    Thorough,
    Sim,
}

pub struct Dur {
    pub coarse: f64,
    pub fine: f64,
    pub confirm: f64,
    pub validate: f64,
    pub perf: f64,
    pub bench: f64,
    pub gap: f64,
    /// All-core idle-floor search step lengths.
    pub idle_coarse: f64,
    pub idle_fine: f64,
    pub idle_confirm: f64,
}

impl Preset {
    pub fn parse(s: &str) -> Option<Preset> {
        match s {
            "quick" => Some(Preset::Quick),
            "normal" => Some(Preset::Normal),
            "thorough" => Some(Preset::Thorough),
            "sim" => Some(Preset::Sim),
            _ => None,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Preset::Quick => "quick",
            Preset::Normal => "normal",
            Preset::Thorough => "thorough",
            Preset::Sim => "sim",
        }
    }
    pub fn dur(self) -> Dur {
        match self {
            Preset::Quick => Dur { coarse: 60.0, fine: 80.0, confirm: 300.0, validate: 960.0, perf: 4.0, bench: 8.0, gap: 0.8, idle_coarse: 120.0, idle_fine: 150.0, idle_confirm: 480.0 },
            Preset::Normal => Dur { coarse: 120.0, fine: 160.0, confirm: 600.0, validate: 2400.0, perf: 5.0, bench: 12.0, gap: 0.8, idle_coarse: 180.0, idle_fine: 240.0, idle_confirm: 900.0 },
            Preset::Thorough => Dur { coarse: 240.0, fine: 300.0, confirm: 1800.0, validate: 5760.0, perf: 6.0, bench: 15.0, gap: 0.8, idle_coarse: 300.0, idle_fine: 420.0, idle_confirm: 1800.0 },
            Preset::Sim => Dur { coarse: 1.6, fine: 1.6, confirm: 3.2, validate: 6.0, perf: 0.6, bench: 0.6, gap: 0.02, idle_coarse: 1.6, idle_fine: 1.6, idle_confirm: 3.2 },
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    Coarse,
    Fine,
    Confirm,
    Done,
}

impl Phase {
    pub fn ru(self) -> &'static str {
        match self {
            Phase::Coarse => crate::ui::l("грубый шаг", "coarse step"),
            Phase::Fine => crate::ui::l("точный поиск", "fine search"),
            Phase::Confirm => crate::ui::l("подтверждение", "confirmation"),
            Phase::Done => crate::ui::l("готово", "done"),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stage {
    Calibrate,
    PboCheck,
    /// All cores lowered together, mostly idle: finds the shared-rail idle floor.
    IdleFloor,
    Search,
    Validate,
    FinalBench,
    Done,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum RunKind {
    Calibrate,
    PboCheck,
    CoreTest { core: usize, value: i32, phase: Phase },
    AllCore { value: i32, phase: Phase },
    Validate { core: Option<usize> },
    FinalBench,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Running {
    pub kind: RunKind,
    pub boot: u64,
    pub started: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Attempt {
    pub value: i32,
    pub phase: Phase,
    pub ok: bool,
    pub note: String,
    pub perf: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CoreTune {
    pub idx: usize,
    pub ccd: u8,
    pub slot: u8,
    pub phase: Phase,
    /// Most negative value that passed so far.
    pub last_pass: i32,
    /// Least negative value that failed so far.
    pub fail_at: Option<i32>,
    /// Confirmed limit (passed the long test).
    pub limit: Option<i32>,
    pub base_perf: Option<f64>,
    pub best_perf: Option<f64>,
    pub confirm_fails: u32,
    pub validate_fails: u32,
    pub unstable_at_zero: bool,
    pub history: Vec<Attempt>,
}

impl CoreTune {
    pub fn new(idx: usize, ccd: u8, slot: u8) -> CoreTune {
        CoreTune {
            idx,
            ccd,
            slot,
            phase: Phase::Coarse,
            last_pass: 0,
            fail_at: None,
            limit: None,
            base_perf: None,
            best_perf: None,
            confirm_fails: 0,
            validate_fails: 0,
            unstable_at_zero: false,
            history: Vec::new(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Gains {
    pub fma: f64,
    pub ntt: f64,
    pub single: f64,
    /// Average Tctl during the all-core heavy bench (second half of each run).
    #[serde(default)]
    pub temp_stock: Option<f64>,
    #[serde(default)]
    pub temp_profile: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct State {
    pub version: u32,
    pub preset: Preset,
    pub floor: i32,
    pub margin: i32,
    pub cpu: String,
    pub sim: bool,
    pub stage: Stage,
    pub cores: Vec<CoreTune>,
    /// CO values found at the very first start (= BIOS values).
    pub original: Vec<i32>,
    pub profile: Option<Vec<i32>>,
    pub validate_rounds: u32,
    pub pbo_gain: Option<f64>,
    pub warnings: Vec<String>,
    pub gains: Option<Gains>,
    pub running: Option<Running>,
    pub crashes: u32,
    pub rr: usize,
    pub started: u64,
    pub active_secs: f64,
    /// All-core idle-floor search (same search logic as one core).
    #[serde(default)]
    pub all: Option<CoreTune>,
    /// Value the other cores sit at while one core is searched (= confirmed idle floor).
    #[serde(default)]
    pub base: i32,
}

impl State {
    pub fn load(path: &Path) -> Option<State> {
        let s = fs::read_to_string(path).ok()?;
        serde_json::from_str(&s).ok()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let tmp = path.with_extension("tmp");
        let data = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        {
            let mut f = fs::File::create(&tmp).map_err(|e| crate::tr!("запись состояния: {e}", "writing state: {e}"))?;
            f.write_all(&data).map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
        }
        durable_replace(&tmp, path).map_err(|e| crate::tr!("запись состояния: {e}", "writing state: {e}"))
    }
}

/// Rename that survives a hard crash: plain rename can sit in NTFS's lazy metadata log and be
/// lost on BSOD (that happened on the first real run). MOVEFILE_WRITE_THROUGH flushes it.
fn durable_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH};
    let w = |p: &Path| p.as_os_str().encode_wide().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (a, b) = (w(from), w(to));
    let ok = unsafe { MoveFileExW(a.as_ptr(), b.as_ptr(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}
