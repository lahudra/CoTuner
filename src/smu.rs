//! AMD SMU access for Curve Optimizer on Zen 4 desktop (Raphael).
//!
//! Sources (cross-checked): ZenStates-Core Zen4Settings / Cpu.cs, PawnIO.Modules RyzenSMU.p.
//! - RSMU mailbox on Raphael: CMD 0x3B10524, RSP 0x3B10570, ARGS 0x3B10A40 (PawnIO picks it itself).
//! - SetDldoPsmMargin (per core) = 0x06, GetDldoPsmMargin = 0xD5.
//! - Core mask (family > 17h): (ccd << 28) | ((core % 8) << 20), margin in the low 16 bits.
//! - Core fuse (disabled cores) for Raphael: SMN 0x30081CD0 + ccd * (1 << 25), bits 0..7.

use std::arch::x86_64::__cpuid;

use crate::pawnio::{pci_lock, Module};

pub(crate) static RYZEN_SMU_BIN: &[u8] = include_bytes!("../modules/RyzenSMU.bin");
pub(crate) static AMD_F17_BIN: &[u8] = include_bytes!("../modules/AMDFamily17.bin");

const CMD_SET_CO: u64 = 0x06;
const CMD_GET_CO: u64 = 0xD5;
const CORE_FUSE_ZEN4: u32 = 0x3008_1CD0;
const CCD_STRIDE: u32 = 1 << 25;

pub const CO_MIN: i32 = -50;
pub const CO_MAX: i32 = 30;

#[derive(Clone, Debug)]
pub struct CpuInfo {
    pub brand: String,
    pub family: u32,
    pub model: u32,
    pub pkg: u32,
    pub avx512: bool,
}

pub fn cpu_info() -> CpuInfo {
    let l1 = __cpuid(1);
    let base_fam = (l1.eax >> 8) & 0xF;
    let ext_fam = (l1.eax >> 20) & 0xFF;
    let family = if base_fam == 0xF { base_fam + ext_fam } else { base_fam };
    let model = (((l1.eax >> 16) & 0xF) << 4) | ((l1.eax >> 4) & 0xF);
    let e1 = __cpuid(0x8000_0001);
    let pkg = (e1.ebx >> 28) & 0xF;
    let mut brand = Vec::with_capacity(48);
    for leaf in 0x8000_0002u32..=0x8000_0004 {
        let r = __cpuid(leaf);
        for v in [r.eax, r.ebx, r.ecx, r.edx] {
            brand.extend_from_slice(&v.to_le_bytes());
        }
    }
    let brand = String::from_utf8_lossy(&brand).trim_matches(char::from(0)).trim().to_string();
    CpuInfo { brand, family, model, pkg, avx512: is_x86_feature_detected!("avx512f") }
}

pub fn codename(ci: &CpuInfo) -> &'static str {
    match (ci.family, ci.model) {
        (0x19, 0x61) if ci.pkg == 1 => crate::ui::l("Dragon Range (мобильный Zen 4)", "Dragon Range (mobile Zen 4)"),
        (0x19, 0x61) => "Raphael (Ryzen 7000, Zen 4)",
        (0x19, 0x21) => "Vermeer (Ryzen 5000, Zen 3)",
        (0x19, 0x50) => "Cezanne (Ryzen 5000G, Zen 3)",
        (0x19, 0x74) | (0x19, 0x75) => "Phoenix (Ryzen 8000G, Zen 4)",
        (0x1A, 0x44) => "Granite Ridge (Ryzen 9000, Zen 5)",
        _ => crate::ui::l("неизвестный", "unknown"),
    }
}

/// Only Raphael desktop is verified for the command IDs, mask and fuse address used here.
pub fn supported(ci: &CpuInfo) -> bool {
    ci.family == 0x19 && ci.model == 0x61 && ci.pkg != 1
}

pub struct Smu {
    rsmu: Module,
    f17: Module,
}

fn core_mask(ccd: u8, slot: u8) -> u32 {
    ((ccd as u32) << 28) | (((slot as u32) & 7) << 20)
}

/// The SMU answers with the margin in the low 16 bits (two's complement).
fn decode_margin(v: u64) -> i32 {
    ((v as u32) & 0xFFFF) as u16 as i16 as i32
}

impl Smu {
    pub fn open() -> Result<Smu, String> {
        let rsmu = Module::load("RyzenSMU", RYZEN_SMU_BIN)?;
        let f17 = Module::load("AMDFamily17", AMD_F17_BIN)?;
        Ok(Smu { rsmu, f17 })
    }

    pub fn smu_version(&self) -> Result<u32, String> {
        let _g = pci_lock()?;
        Ok(self.rsmu.exec("ioctl_get_smu_version", &[], 1)?[0] as u32)
    }

    fn send(&self, cmd: u64, arg0: u32) -> Result<[u32; 6], String> {
        let input = [cmd, arg0 as u64, 0, 0, 0, 0, 0];
        let out = {
            let _g = pci_lock()?;
            self.rsmu.exec("ioctl_send_smu_command", &input, 6)?
        };
        let mut r = [0u32; 6];
        for (i, v) in out.iter().take(6).enumerate() {
            r[i] = *v as u32;
        }
        Ok(r)
    }

    pub fn read_smn(&self, addr: u32) -> Result<u32, String> {
        let _g = pci_lock()?;
        Ok(self.f17.exec("ioctl_read_smn", &[addr as u64], 1)?[0] as u32)
    }

    /// Tctl in °C from SMN 0x59800 (same decoding as Linux k10temp for Zen).
    pub fn tctl(&self) -> Result<f64, String> {
        let v = self.read_smn(0x0005_9800)?;
        let mut t = ((v >> 21) & 0x7FF) as f64 * 0.125;
        if v & (1 << 19) != 0 || (v >> 16) & 3 == 3 {
            t -= 49.0;
        }
        Ok(t)
    }

    pub fn core_fuse(&self, ccd: u8) -> Result<u32, String> {
        self.read_smn(CORE_FUSE_ZEN4 + ccd as u32 * CCD_STRIDE)
    }

    pub fn read_msr(&self, id: u64) -> Option<u64> {
        self.f17.exec("ioctl_read_msr", &[id], 1).ok()?.first().copied()
    }

    pub fn get_co(&self, ccd: u8, slot: u8) -> Result<i32, String> {
        let r = self.send(CMD_GET_CO, core_mask(ccd, slot))?;
        Ok(decode_margin(r[0] as u64))
    }

    /// Set per-core CO and read it back. Volatile: a reboot returns the BIOS values.
    pub fn set_co(&self, ccd: u8, slot: u8, value: i32) -> Result<(), String> {
        if !(CO_MIN..=CO_MAX).contains(&value) {
            return Err(crate::tr!("CO {value} вне диапазона {CO_MIN}..{CO_MAX}", "CO {value} out of range {CO_MIN}..{CO_MAX}"));
        }
        let arg = core_mask(ccd, slot) | ((value as u32) & 0xFFFF);
        self.send(CMD_SET_CO, arg)?;
        let back = self.get_co(ccd, slot)?;
        if back != value {
            return Err(crate::tr!(
                "SMU не применил CO: CCD{ccd} слот {slot}: записал {value}, прочитал {back}",
                "SMU did not apply CO: CCD{ccd} slot {slot}: wrote {value}, read back {back}"
            ));
        }
        Ok(())
    }
}

pub fn fmt_smu_version(v: u32) -> String {
    format!("{}.{}.{}", (v >> 16) & 0xFF, (v >> 8) & 0xFF, v & 0xFF)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_and_margin() {
        assert_eq!(core_mask(0, 0), 0);
        assert_eq!(core_mask(0, 5), 5 << 20);
        assert_eq!(core_mask(1, 3), (1 << 28) | (3 << 20));
        assert_eq!(core_mask(0, 3) | ((-30i32 as u32) & 0xFFFF), 0x0030_FFE2);
        assert_eq!(decode_margin(0xFFE2), -30);
        assert_eq!(decode_margin(0xFFFF_FFE2), -30);
        assert_eq!(decode_margin(15), 15);
        assert_eq!(decode_margin(0), 0);
    }
}
