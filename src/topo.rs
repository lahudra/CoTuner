//! Core topology: Windows logical processors -> physical cores -> CCD + physical core slot.
//!
//! The SMU addresses cores by physical slot (0..7 inside a CCD), counting fused-off cores.
//! Windows (and the BIOS per-core list on most boards) count only enabled cores.
//! We read the fuse map and assign the k-th enabled slot to the k-th Windows core of that CCD.

use std::arch::x86_64::__cpuid;

use windows_sys::Win32::System::SystemInformation::{
    GetLogicalProcessorInformationEx, RelationCache, RelationProcessorCore,
    LOGICAL_PROCESSOR_RELATIONSHIP,
};

use crate::smu::Smu;

#[derive(Clone, Debug)]
pub struct Core {
    /// Windows / BIOS order (0..n-1).
    pub idx: usize,
    /// Logical processors (SMT siblings), group 0.
    pub lps: Vec<usize>,
    /// CCD index (order of L3 caches).
    pub ccd: u8,
    /// Physical slot in the CCD used by the SMU mask.
    pub slot: u8,
    /// Extended APIC IDs of the logical processors (for WHEA attribution).
    pub apic: Vec<u32>,
}

#[derive(Clone, Debug)]
pub struct Topology {
    pub cores: Vec<Core>,
    pub preference: Option<crate::preference::Ranking>,
    /// Raw fuse value per CCD (None in simulation).
    pub fuses: Vec<Option<u32>>,
    /// Warning text if the fuse map did not look as expected.
    pub map_note: Option<String>,
}

fn query(rel: LOGICAL_PROCESSOR_RELATIONSHIP) -> Result<Vec<u8>, String> {
    let mut len = 0u32;
    unsafe { GetLogicalProcessorInformationEx(rel, std::ptr::null_mut(), &mut len) };
    if len == 0 {
        return Err(crate::tr!("GetLogicalProcessorInformationEx вернул 0 байт", "GetLogicalProcessorInformationEx returned 0 bytes"));
    }
    // u64 backing for alignment.
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    let ok = unsafe { GetLogicalProcessorInformationEx(rel, buf.as_mut_ptr() as *mut _, &mut len) };
    if ok == 0 {
        return Err(crate::tr!("GetLogicalProcessorInformationEx: ошибка", "GetLogicalProcessorInformationEx: error"));
    }
    let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, len as usize) };
    Ok(bytes.to_vec())
}

fn rd_u16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn rd_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn rd_u64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

pub(crate) fn mask_bits(m: u64) -> Vec<usize> {
    (0..64).filter(|i| m >> i & 1 == 1).collect()
}

/// Group-0 affinity masks of each physical core, in Windows order.
pub(crate) fn core_masks() -> Result<Vec<u64>, String> {
    let b = query(RelationProcessorCore)?;
    let mut out = Vec::new();
    let mut o = 0usize;
    while o + 8 <= b.len() {
        let size = rd_u32(&b, o + 4) as usize;
        // PROCESSOR_RELATIONSHIP at +8: Flags, EfficiencyClass, Reserved[20], GroupCount(u16) @+30, GroupMask[] @+32
        let gc = rd_u16(&b, o + 30).max(1) as usize;
        for g in 0..gc {
            let ga = o + 32 + g * 16;
            let mask = rd_u64(&b, ga);
            let group = rd_u16(&b, ga + 8);
            if group == 0 && mask != 0 {
                out.push(mask);
            }
        }
        if size == 0 {
            break;
        }
        o += size;
    }
    Ok(out)
}

/// Group-0 masks of L3 caches (one per CCD on Zen 4).
fn l3_masks() -> Result<Vec<u64>, String> {
    let b = query(RelationCache)?;
    let mut out = Vec::new();
    let mut o = 0usize;
    while o + 8 <= b.len() {
        let size = rd_u32(&b, o + 4) as usize;
        // CACHE_RELATIONSHIP at +8: Level u8 @+8 ... GroupCount u16 @+38, GroupMask[] @+40
        let level = b[o + 8];
        if level == 3 {
            let gc = rd_u16(&b, o + 38).max(1) as usize;
            for g in 0..gc {
                let ga = o + 40 + g * 16;
                let mask = rd_u64(&b, ga);
                let group = rd_u16(&b, ga + 8);
                if group == 0 && mask != 0 {
                    out.push(mask);
                }
            }
        }
        if size == 0 {
            break;
        }
        o += size;
    }
    out.sort_by_key(|m| m.trailing_zeros());
    Ok(out)
}

fn apic_of(lp: usize) -> Result<u32, String> {
    std::thread::spawn(move || {
        crate::sys::pin_thread(lp)?;
        Some(__cpuid(0x8000_001E).eax)
    })
    .join()
    .ok().flatten().ok_or_else(|| crate::tr!("Не удалось прочитать APIC на LP {lp}", "Cannot read APIC on LP {lp}"))
}

pub fn build(smu: Option<&Smu>) -> Result<Topology, String> {
    let masks = core_masks()?;
    if masks.is_empty() {
        return Err(crate::tr!("не нашёл ядра процессора", "no CPU cores found"));
    }
    let l3 = l3_masks()?;
    let mut cores: Vec<Core> = masks
        .iter()
        .enumerate()
        .map(|(i, &m)| {
            let ccd = l3.iter().position(|l| l & m == m);
            if smu.is_some() && ccd.is_none() {
                return Err(crate::tr!("Не найден CCD ядра {i}", "Cannot identify CCD for core {i}"));
            }
            let lps = mask_bits(m);
            let apic = lps.iter().copied().map(apic_of).collect::<Result<_, _>>()?;
            Ok(Core { idx: i, lps, ccd: ccd.unwrap_or(0) as u8, slot: 0, apic })
        })
        .collect::<Result<_, String>>()?;
    if smu.is_some() {
        let mut ids = std::collections::HashSet::new();
        if cores.iter().flat_map(|c| &c.apic).any(|id| !ids.insert(*id)) {
            return Err(crate::tr!("Повторяющиеся APIC ID", "Duplicate APIC IDs"));
        }
    }
    let n_ccd = cores.iter().map(|c| c.ccd).max().unwrap_or(0) as usize + 1;
    let mut fuses = vec![None; n_ccd];
    let mut note = None;

    for ccd in 0..n_ccd as u8 {
        let members: Vec<usize> = cores.iter().filter(|c| c.ccd == ccd).map(|c| c.idx).collect();
        let n = members.len();
        let mut slots: Vec<u8> = (0..n as u8).collect();
        if let Some(smu) = smu {
            let raw = smu.core_fuse(ccd)?;
            fuses[ccd as usize] = Some(raw);
            let low = raw & 0xFF;
            let disabled_ok = 8 - low.count_ones() as usize == n;
            let enabled_ok = low.count_ones() as usize == n;
            if disabled_ok {
                slots = (0..8u8).filter(|s| low >> s & 1 == 0).collect();
            } else if enabled_ok {
                slots = (0..8u8).filter(|s| low >> s & 1 == 1).collect();
                note = Some(crate::tr!(
                    "CCD{ccd}: фьюз 0x{raw:08X} похож на маску включённых ядер, использую её",
                    "CCD{ccd}: fuse 0x{raw:08X} looks like an enabled-core mask, using it"
                ));
            } else {
                return Err(crate::tr!(
                    "CCD{ccd}: карта ядер не сходится (фьюз 0x{raw:08X}, ядер в Windows: {n}). \
                     Не рискую ставить CO не тому ядру — остановка.",
                    "CCD{ccd}: core map does not match (fuse 0x{raw:08X}, cores in Windows: {n}). \
                     Not risking CO on the wrong core, stopping."
                ));
            }
        }
        for (k, &ci) in members.iter().enumerate() {
            cores[ci].slot = slots[k];
        }
    }
    let first_lps: Vec<_> = cores.iter().map(|core| core.lps[0]).collect();
    let preference = crate::preference::Ranking::read(smu, &first_lps);
    Ok(Topology { cores, preference, fuses, map_note: note })
}

impl Topology {
    pub fn test_order(&self) -> Vec<usize> {
        match &self.preference {
            Some(rank) => rank.order(),
            None => (0..self.cores.len()).collect(),
        }
    }

    pub fn preference_label(&self) -> String {
        match &self.preference {
            Some(rank) => rank.label(),
            None => crate::tr!("Рейтинг ядер недоступен или одинаков. Проверка по номеру ядра.",
                "No distinct core ranking available. Testing in core number order."),
        }
    }

    pub fn core_of_lp(&self, lp: usize) -> Option<usize> {
        self.cores.iter().position(|c| c.lps.contains(&lp))
    }
    pub fn core_of_apic(&self, apic: u32) -> Option<usize> {
        self.cores.iter().position(|c| c.apic.contains(&apic))
    }
    pub fn all_lps(&self) -> Vec<usize> {
        self.cores.iter().flat_map(|c| c.lps.iter().copied()).collect()
    }
    pub fn first_lps(&self) -> Vec<usize> {
        self.cores.iter().map(|c| c.lps[0]).collect()
    }
}
