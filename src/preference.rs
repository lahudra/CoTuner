//! Preferred-core order. Scores are indexed by BIOS core number, never by rank.
use crate::{smu::Smu, sys};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use windows_sys::Win32::System::SystemInformation::{
    CpuSetInformation, GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Source {
    Cppc,
    Windows,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Ranking {
    source: Source,
    scores: Vec<u8>,
}

// AMD CPPC Capabilities 1, HighestPerf [31:24]. The register is local to the LP.
fn highest_perf(cap1: u64) -> Option<u8> {
    let value = (cap1 >> 24) as u8;
    (value != 0).then_some(value)
}

fn cppc(smu: &Smu, lp: usize) -> Option<u8> {
    let old = sys::pin_thread(lp)?;
    let cap1 = smu.read_msr(0xc001_02b0);
    sys::restore_affinity(old);
    highest_perf(cap1?)
}

// Use the same Windows scheduling classes as FerroTune's AutoAffinity.
// An incomplete table cannot be compared with CPPC scores on other cores.
fn scheduling_classes(first_lps: &[usize]) -> Option<Vec<u8>> {
    let mut len = 0;
    unsafe {
        GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut len, std::ptr::null_mut(), 0)
    };
    if len == 0 {
        return None;
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    let ok = unsafe {
        GetSystemCpuSetInformation(
            buf.as_mut_ptr().cast(),
            len,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 || len as usize > buf.len() * 8 {
        return None;
    }
    let mut classes = vec![None; first_lps.len()];
    let mut offset = 0;
    while offset < len as usize {
        let remaining = len as usize - offset;
        if remaining < std::mem::size_of::<SYSTEM_CPU_SET_INFORMATION>() {
            return None;
        }
        // CPU set records carry a variable byte size. Do not assume alignment or a fixed stride.
        let item = unsafe {
            buf.as_ptr()
                .cast::<u8>()
                .add(offset)
                .cast::<SYSTEM_CPU_SET_INFORMATION>()
                .read_unaligned()
        };
        let size = item.Size as usize;
        if size < std::mem::size_of::<SYSTEM_CPU_SET_INFORMATION>() || size > remaining {
            return None;
        }
        if item.Type == CpuSetInformation {
            let cs = unsafe { item.Anonymous.CpuSet };
            if cs.Group == 0 {
                if let Some(c) = first_lps
                    .iter()
                    .position(|&lp| lp == cs.LogicalProcessorIndex as usize)
                {
                    classes[c] = Some(unsafe { cs.Anonymous2.SchedulingClass });
                }
            }
        }
        offset += size;
    }
    classes.into_iter().collect()
}

impl Ranking {
    fn distinct(source: Source, scores: Vec<u8>) -> Option<Self> {
        scores
            .windows(2)
            .any(|w| w[0] != w[1])
            .then_some(Self { source, scores })
    }

    pub fn read(smu: Option<&Smu>, first_lps: &[usize]) -> Option<Self> {
        smu.and_then(|s| {
            first_lps
                .iter()
                .map(|&lp| cppc(s, lp))
                .collect::<Option<Vec<_>>>()
        })
        .and_then(|scores| Self::distinct(Source::Cppc, scores))
        .or_else(|| Self::distinct(Source::Windows, scheduling_classes(first_lps)?))
    }

    pub fn score(&self, c: usize) -> u8 {
        self.scores.get(c).copied().unwrap_or_default()
    }

    pub fn order(&self) -> Vec<usize> {
        let mut indices: Vec<_> = (0..self.scores.len()).collect();
        indices.sort_by_key(|&i| Reverse(self.scores[i]));
        indices
    }

    pub fn label(&self) -> String {
        let mut text = String::from(match self.source {
            Source::Cppc => "CPPC",
            Source::Windows => "Windows",
        });
        let mut prev = None;
        for i in self.order() {
            text.push_str(match prev {
                None => " · ",
                Some(v) if v == self.scores[i] => " = ",
                _ => " > ",
            });
            text.push_str(&format!("C{i}"));
            prev = Some(self.scores[i]);
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_only_highest_perf() {
        assert_eq!(highest_perf(0xffff_ffff_ab12_3456), Some(0xab));
        assert_eq!(highest_perf(0xff00_00ff_ffff), None);
    }

    #[test]
    fn keep_ties_and_physical_core_numbers() {
        let ranking = Ranking::distinct(Source::Cppc, vec![150, 170, 160, 170]).unwrap();
        assert_eq!(ranking.order(), [1, 3, 2, 0]);
        assert_eq!(ranking.label(), "CPPC · C1 = C3 > C2 > C0");
        assert!(Ranking::distinct(Source::Cppc, vec![255; 4]).is_none());
        assert!(Ranking::distinct(Source::Windows, vec![0; 4]).is_none());
    }
}
