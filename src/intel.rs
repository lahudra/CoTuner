//! Intel diagnostics. No SMU, driver, voltage writes or inference of firmware permissions.
use crate::{
    runner, say, sayl, sys, topo, tr, whea,
    work::{Golden, Kind},
    Args,
};
use std::{arch::x86_64::__cpuid, sync::Arc, time::Instant};

pub fn detected() -> bool {
    let id = __cpuid(0);
    [
        id.ebx.to_le_bytes(),
        id.edx.to_le_bytes(),
        id.ecx.to_le_bytes(),
    ]
    .concat()
        == b"GenuineIntel"
}

fn class(code: u32) -> &'static str {
    match code {
        0x20 => "E (Atom)",
        0x40 => "P (Core)",
        _ => "unknown",
    }
}

fn core_type(lp: usize) -> Result<&'static str, String> {
    let mask =
        sys::pin_thread(lp).ok_or_else(|| tr!("Недоступен CPU {lp}", "Cannot access CPU {lp}"))?;
    let max = __cpuid(0).eax;
    let ty = if max >= 0x1a && __cpuid(7).edx & (1 << 15) != 0 {
        class(__cpuid(0x1a).eax >> 24)
    } else {
        "no hybrid ID"
    };
    sys::restore_affinity(mask);
    Ok(ty)
}

fn firmware() {
    use std::os::windows::process::CommandExt;
    let script = r#"
[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false)
(Get-CimInstance Win32_Processor).Name
(Get-CimInstance Win32_BIOS).SMBIOSBIOSVersion | ForEach-Object {"BIOS $_"}
Get-CimInstance Win32_BaseBoard | ForEach-Object {"Board $($_.Manufacturer) $($_.Product)"}
Get-CimInstance Win32_PnPEntity -Filter "PNPClass='System'" | Where-Object { $_.Name -match 'LPC|eSPI|PCH' } | ForEach-Object {"Chipset device $($_.Name)"}
$r = (Get-ItemProperty 'HKLM:\HARDWARE\DESCRIPTION\System\CentralProcessor\0').'Update Revision'
if ($r) {"CPU0 Update Revision (raw) $([BitConverter]::ToString($r))"}
"#;
    match std::process::Command::new(sys::sys_tool(r"WindowsPowerShell\v1.0\powershell.exe"))
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(0x08000000)
        .output()
    {
        Ok(o) if !o.stdout.is_empty() => say!("{}", String::from_utf8_lossy(&o.stdout).trim()),
        _ => say!("BIOS / chipset / microcode ?"),
    }
}

pub(super) fn run(a: &Args) -> Result<(), String> {
    let stress =
        match a.cmd.as_str() {
            "info" | "menu" => false,
            "stress" if a.test == "all" && a.minutes.is_finite() => true,
            _ => return Err(tr!(
                "Intel поддерживает только info и встроенный stress. Запись напряжения недоступна.",
                "Intel supports only info and built-in stress. Voltage writes unavailable."
            )),
        };
    firmware();
    sayl!(
        "UVP, CEP, Offset и V/F не определены. Напряжение не меняется.",
        "UVP, CEP, Offset and V/F unknown. No voltage changes."
    );
    if unsafe { windows_sys::Win32::System::Threading::GetActiveProcessorGroupCount() } != 1 {
        return Err(tr!(
            "Несколько групп процессоров пока не поддерживаются",
            "Multiple processor groups unsupported"
        ));
    }
    let cores = topo::core_masks()?;
    if cores.is_empty() {
        return Err("No cores".into());
    }
    let mut first = Vec::new();
    for (i, mask) in cores.into_iter().enumerate() {
        let lps = topo::mask_bits(mask);
        let lp = lps[0];
        say!("Core {i} · {} · CPU {lps:?}", core_type(lp)?);
        first.push(lp);
    }
    if !stress {
        sayl!("Для проверки запусти stress", "Run stress for validation");
        return Ok(());
    }
    if !is_x86_feature_detected!("avx2") || !is_x86_feature_detected!("fma") {
        return Err("AVX2 + FMA required".into());
    }
    sys::install_ctrl_handler();
    let result = test(first, a.minutes);
    sys::mark_cleaned();
    result
}

fn test(first: Vec<usize>, minutes: f64) -> Result<(), String> {
    sayl!(
        "Встроенный тест по ядрам и совместная нагрузка. Ctrl+C для остановки.",
        "Built-in per-core and combined test. Ctrl+C to stop."
    );
    whea::query(1000)?;
    let start = Instant::now();
    let golden = Arc::new(Golden::compute());
    if !golden.same_as(&Golden::compute()) {
        return Err("Golden mismatch".into());
    }
    let mut jobs = Vec::new();
    for &lp in &first {
        for kind in [Kind::Scalar, Kind::Bursty, Kind::Fma256, Kind::NttL2] {
            jobs.push(runner::SegSpec {
                kind,
                lps: vec![lp],
                secs: minutes * 15.0,
            });
        }
    }
    jobs.push(runner::SegSpec {
        kind: Kind::NttL2,
        lps: first,
        secs: minutes * 15.0,
    });
    for spec in jobs {
        say!(
            "{} · CPU {:?} · {:.1}s",
            spec.kind.name(),
            spec.lps,
            spec.secs
        );
        let r = runner::run(&spec, &golden, sys::now_unix(), |_| {});
        if r.aborted {
            return Err(tr!("Тест остановлен", "Test stopped"));
        }
        if let Some((lp, msg)) = r.error {
            return Err(format!("CPU {lp} · {msg}"));
        }
        if r.rate <= 0.0 {
            return Err("No progress".into());
        }
        say!("{:.2} units/s", r.rate);
        if let Some(e) = whea::query(start.elapsed().as_millis() as u64 + 1)?
            .iter()
            .find(|e| whea::relevant(e.id))
        {
            return Err(format!("WHEA {} · APIC {:?} · {}", e.id, e.apic, e.time));
        }
    }
    sayl!(
        "Тест завершён без обнаруженных ошибок",
        "Test finished without detected errors"
    );
    Ok(())
}

#[test]
fn core_ids() {
    assert_eq!(class(0x20), "E (Atom)");
    assert_eq!(class(0x40), "P (Core)");
    assert_eq!(class(0), "unknown");
}
