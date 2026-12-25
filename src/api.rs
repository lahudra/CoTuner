//! Read-only facts for a GUI host (FerroTune): is this CPU supported, how long the presets
//! take, and where the last tuning stands. Nothing here touches the hardware settings:
//! the actual work always runs through [`crate::run_hosted`] in its own console window.

use std::path::{Path, PathBuf};

use crate::state::{Preset, Stage, State};
use crate::{smu, tuner};

pub use crate::intel::detected as is_intel;
pub use crate::state::{Benchmark, Tolerance};

pub struct CpuSupport {
    pub brand: String,
    pub codename: &'static str,
    /// The SMU commands are verified for this CPU (Ryzen 7000 desktop).
    pub supported: bool,
}

pub fn cpu_support() -> CpuSupport {
    let ci = smu::cpu_info();
    CpuSupport { codename: smu::codename(&ci), supported: smu::supported(&ci), brand: ci.brand }
}

/// Folder CoTuner keeps its state in when started from `exe`: `cotuner-data` next to it.
pub fn data_dir(exe: &Path) -> PathBuf {
    exe.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from(".")).join("cotuner-data")
}

/// Estimated seconds of a full tuning with this preset ("quick" | "normal" | "thorough").
pub fn estimate_secs(cores: usize, preset: &str) -> Option<f64> {
    Some(tuner::estimate(cores, Preset::parse(preset)?))
}

pub struct Summary {
    pub done: bool,
    /// Human-readable stage, in the UI language set by [`set_lang`].
    pub stage: String,
    pub preset: &'static str,
    pub crashes: u32,
    pub active_secs: f64,
    /// Per-core tuning progress while searching: (confirmed limit, current best pass).
    pub cores: Vec<(Option<i32>, i32)>,
    /// Result columns once tuning reached them.
    pub reco: Option<Vec<i32>>,
    pub safe: Option<Vec<i32>>,
    pub max: Option<Vec<i32>>,
    /// Gains of the recommended profile: all-core FMA, NTT, single core; temps stock → profile.
    pub gains: Option<(f64, f64, f64, Option<f64>, Option<f64>)>,
    pub profile_tolerances: Option<[f64; 3]>,
    /// The full text report (same as report.txt) once done.
    pub report: Option<String>,
    pub effective_mhz: Vec<Option<f64>>,
    pub benchmarks: Vec<Vec<Benchmark>>,
    pub tolerances: Vec<Option<Tolerance>>,
    pub preference: Option<String>,
}

/// Pick the language for strings returned here: true = Russian.
pub fn set_lang(ru: bool) {
    crate::ui::init_lang(Some(if ru { "ru" } else { "en" }));
}

pub fn summary(dir: &Path) -> Option<Summary> {
    let st = State::load(&dir.join("state.json"))?;
    let l = crate::ui::l;
    let stage = match st.stage {
        Stage::Calibrate => l("калибровка", "calibration"),
        Stage::PboCheck => l("проверка PBO", "PBO check"),
        Stage::Screen => l("предварительный тест по ядрам", "per-core screening"),
        Stage::Search => l("поиск по ядрам", "per-core search"),
        Stage::Benchmark => l("бенчмарк CO по ядрам и на всех потоках", "per-core and all-thread CO benchmark"),
        Stage::Validate => l("общая проверка", "all-core validation"),
        Stage::FinalBench => l("финальный замер", "final benchmark"),
        Stage::Done => l("готово", "done"),
    }
    .to_string();
    let cols = tuner::columns(&st);
    Some(Summary {
        done: st.stage == Stage::Done,
        stage,
        preset: st.preset.name(),
        crashes: st.crashes,
        active_secs: st.active_secs,
        cores: st.cores.iter().map(|c| (c.limit, c.last_pass)).collect(),
        reco: cols.as_ref().map(|c| c.reco.clone()),
        safe: cols.as_ref().map(|c| c.safe.clone()),
        max: cols.as_ref().map(|c| c.max.clone()),
        gains: st.gains.as_ref().map(|g| (g.fma, g.ntt, g.single, g.temp_stock, g.temp_profile)),
        profile_tolerances: st.gains.as_ref().and_then(|g| g.tolerances),
        preference: st.preference.as_ref().map(|rank| rank.label()),
        effective_mhz: st.cores.iter().map(|c| c.validated.map(|k| k.effective)).collect(),
        report: (st.stage == Stage::Done).then(|| tuner::report(&st)),
        tolerances: st.cores.iter().map(|ct| ct.tolerance).collect(),
        benchmarks: st.cores.into_iter().map(|ct| ct.benchmarks).collect(),
    })
}

/// PawnIO (namazso's signed driver) is installed: needed for reading CPU registers.
pub fn pawnio_installed() -> bool {
    crate::pawnio::installed()
}

/// Install the embedded official PawnIO setup (only when the user asks for it).
pub fn pawnio_install(work_dir: &Path) -> Result<(), String> {
    crate::pawnio::install(work_dir)
}

/// Read AMD SMN registers (Zen memory controller, temperatures...) through PawnIO's AMDFamily17
/// module. Read-only: nothing is written to the hardware.
pub fn read_smn(addrs: &[u32]) -> Result<Vec<u32>, String> {
    if !crate::pawnio::installed() {
        return Err(crate::tr!("PawnIO не установлен", "PawnIO is not installed"));
    }
    let m = crate::pawnio::Module::load("AMDFamily17", crate::smu::AMD_F17_BIN)?;
    let _g = crate::pawnio::pci_lock()?;
    addrs.iter().map(|a| Ok(m.exec("ioctl_read_smn", &[*a as u64], 1)?[0] as u32)).collect()
}


/// The SMU's power/telemetry table (clocks, voltages) as floats, through PawnIO's RyzenSMU module.
/// `bytes_for(version)` says how much of the table to read for that table version (None = unknown
/// layout: nothing is read). Read-only: the SMU only copies its table to memory.
pub fn pm_table(bytes_for: impl Fn(u32) -> Option<usize>) -> Result<(u32, Vec<f32>), String> {
    if !crate::pawnio::installed() {
        return Err(crate::tr!("PawnIO не установлен", "PawnIO is not installed"));
    }
    let m = crate::pawnio::Module::load("RyzenSMU", crate::smu::RYZEN_SMU_BIN)?;
    let _g = crate::pawnio::pci_lock()?;
    let r = m.exec("ioctl_resolve_pm_table", &[], 2)?;
    let version = r[0] as u32;
    let bytes = bytes_for(version).ok_or_else(|| format!("power table 0x{version:X}: unknown layout"))?;
    m.exec("ioctl_update_pm_table", &[], 0)?;
    // Give the SMU a moment to finish the copy.
    std::thread::sleep(std::time::Duration::from_millis(20));
    let q = m.exec("ioctl_read_pm_table", &[], bytes.div_ceil(8))?;
    let mut f = Vec::with_capacity(q.len() * 2);
    for v in q {
        f.push(f32::from_bits(v as u32));
        f.push(f32::from_bits((v >> 32) as u32));
    }
    Ok((version, f))
}

static SMBUS_PIIX4_BIN: &[u8] = include_bytes!("../modules/SmbusPIIX4.bin");

/// The AMD chipset SMBus through PawnIO's SmbusPIIX4 module. The module is loaded on open and
/// unloaded when this is dropped; the bus mutex is held for its whole life.
pub struct Smbus {
    m: crate::pawnio::Module,
    _lock: crate::pawnio::SmbusLock,
}

const READ: u64 = 1;
const WRITE: u64 = 0;
const BYTE_DATA: u64 = 2;
const WORD_DATA: u64 = 3;

impl Smbus {
    pub fn open() -> Result<Smbus, String> {
        if !crate::pawnio::installed() {
            return Err(crate::tr!("PawnIO не установлен", "PawnIO is not installed"));
        }
        let m = crate::pawnio::Module::load("SmbusPIIX4", SMBUS_PIIX4_BIN)?;
        let _lock = crate::pawnio::smbus_lock()?;
        Ok(Smbus { m, _lock })
    }

    pub fn read_byte(&self, addr: u8, cmd: u8) -> Result<u8, String> {
        Ok(self.m.exec("ioctl_smbus_xfer", &[addr as u64, READ, cmd as u64, BYTE_DATA], 1)?[0] as u8)
    }

    pub fn read_word(&self, addr: u8, cmd: u8) -> Result<u16, String> {
        Ok(self.m.exec("ioctl_smbus_xfer", &[addr as u64, READ, cmd as u64, WORD_DATA], 1)?[0] as u16)
    }

    pub fn write_byte(&self, addr: u8, cmd: u8, value: u8) -> Result<(), String> {
        self.m.exec("ioctl_smbus_xfer", &[addr as u64, WRITE, cmd as u64, BYTE_DATA, value as u64], 0).map(|_| ())
    }
}

