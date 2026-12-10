//! WHEA hardware error events from the Windows System log (via wevtutil).
//! IDs that indicate CPU instability: 18 (fatal), 19 (corrected machine check — the classic
//! Curve Optimizer symptom), 20, 46, 47. ID 17 (PCIe) is ignored.

use std::os::windows::process::CommandExt;
use std::process::Command;

#[derive(Clone, Debug)]
pub struct Event {
    pub id: u32,
    pub apic: Option<u32>,
    pub time: String,
}

pub fn relevant(id: u32) -> bool {
    matches!(id, 18 | 19 | 20 | 46 | 47)
}

fn after<'a>(s: &'a str, pat: &str) -> Option<&'a str> {
    s.find(pat).map(|i| &s[i + pat.len()..])
}

fn parse_num(s: &str) -> Option<u32> {
    let s = s.trim();
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(h, 16).ok()
    } else {
        s.parse().ok()
    }
}

fn data_field(ev: &str, name: &str) -> Option<u32> {
    for q in ['\'', '"'] {
        let pat = format!("Name={q}{name}{q}>");
        if let Some(rest) = after(ev, &pat) {
            let end = rest.find('<')?;
            return parse_num(&rest[..end]);
        }
    }
    None
}

pub fn parse(xml: &str) -> Vec<Event> {
    let mut out = Vec::new();
    for chunk in xml.split("<Event ").skip(1) {
        let Some(rest) = after(chunk, "<EventID") else { continue };
        let Some(gt) = rest.find('>') else { continue };
        let digits: String = rest[gt + 1..].chars().take_while(|c| c.is_ascii_digit()).collect();
        let Ok(id) = digits.parse() else { continue };
        let time = after(chunk, "SystemTime=")
            .map(|r| r.chars().skip(1).take(19).collect())
            .unwrap_or_default();
        out.push(Event { id, apic: data_field(chunk, "ApicId"), time });
    }
    out
}

/// WHEA events from the last `window_ms` milliseconds.
pub fn query(window_ms: u64) -> Result<Vec<Event>, String> {
    let q = format!(
        "/q:*[System[Provider[@Name='Microsoft-Windows-WHEA-Logger'] and TimeCreated[timediff(@SystemTime) <= {window_ms}]]]"
    );
    let out = Command::new(crate::sys::sys_tool("wevtutil.exe"))
        .args(["qe", "System", &q, "/f:xml", "/c:100"])
        .creation_flags(0x0800_0000)
        .output()
        .map_err(|e| format!("wevtutil: {e}"))?;
    if !out.status.success() {
        return Err(format!("wevtutil: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(parse(&String::from_utf8_lossy(&out.stdout)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_event() {
        let x = "<Event xmlns='x'><System><Provider Name='Microsoft-Windows-WHEA-Logger'/><EventID>19</EventID>\
                 <TimeCreated SystemTime='2026-12-09T10:11:12.123Z'/></System><EventData>\
                 <Data Name='ErrorSource'>1</Data><Data Name='ApicId'>0x6</Data></EventData></Event>";
        let e = parse(x);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].id, 19);
        assert_eq!(e[0].apic, Some(6));
        assert_eq!(e[0].time, "2026-12-09T10:11:12");
    }
}
