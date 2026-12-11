//! Minimal binding to PawnIOLib.dll (installed by the PawnIO setup).
//! API: pawnio_open / pawnio_load / pawnio_execute / pawnio_close, all return HRESULT.

use std::ffi::CString;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

use crate::sys::wide;

type FnOpen = unsafe extern "system" fn(*mut HANDLE) -> i32;
type FnLoad = unsafe extern "system" fn(HANDLE, *const u8, usize) -> i32;
type FnExec =
    unsafe extern "system" fn(HANDLE, *const u8, *const u64, usize, *mut u64, usize, *mut usize) -> i32;
type FnClose = unsafe extern "system" fn(HANDLE) -> i32;

struct Lib {
    open: FnOpen,
    load: FnLoad,
    exec: FnExec,
    close: FnClose,
}

static LIB: OnceLock<Result<Lib, String>> = OnceLock::new();

/// Official PawnIO 2.2.0 installer by namazso (signed), shipped so users need no extra step.
static SETUP: &[u8] = include_bytes!("../third_party/pawnio/PawnIO_setup.exe");
const SETUP_SHA256: &str = "1f519a22e47187f70a1379a48ca604981c4fcf694f4e65b734aaa74a9fba3032";

fn lib_path() -> std::path::PathBuf {
    crate::sys::program_files().join("PawnIO").join("PawnIOLib.dll")
}

pub fn installed() -> bool {
    lib_path().exists()
}

/// Runs the embedded official installer silently (`-install -silent`) and waits for it.
pub fn install(dir: &std::path::Path) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    use std::os::windows::process::CommandExt;
    let exe = dir.join("PawnIO_setup.exe");
    std::fs::write(&exe, SETUP).map_err(|e| format!("PawnIO setup: {e}"))?;
    let ok = std::fs::read(&exe)
        .map(|d| Sha256::digest(&d).iter().map(|b| format!("{b:02x}")).collect::<String>() == SETUP_SHA256)
        .unwrap_or(false);
    if !ok {
        let _ = std::fs::remove_file(&exe);
        return Err(crate::tr!("установщик PawnIO повреждён", "the PawnIO installer is corrupted"));
    }
    let st = std::process::Command::new(&exe)
        .args(["-install", "-silent"])
        .creation_flags(0x0800_0000)
        .status()
        .map_err(|e| format!("PawnIO setup: {e}"));
    let _ = std::fs::remove_file(&exe);
    st?;
    if installed() {
        Ok(())
    } else {
        Err(crate::tr!("установщик PawnIO не справился", "the PawnIO installer did not succeed"))
    }
}

fn lib() -> Result<&'static Lib, String> {
    LIB.get_or_init(|| unsafe {
        let path = lib_path().display().to_string();
        let h = LoadLibraryW(wide(&path).as_ptr());
        if h.is_null() {
            return Err(crate::tr!(
                "PawnIO не найден ({path}). Перезапусти CoTuner — он предложит установить драйвер.",
                "PawnIO not found ({path}). Restart CoTuner: it will offer to install the driver."
            ));
        }
        let sym = |name: &[u8]| GetProcAddress(h, name.as_ptr());
        let (Some(o), Some(l), Some(e), Some(c)) = (
            sym(b"pawnio_open\0"),
            sym(b"pawnio_load\0"),
            sym(b"pawnio_execute\0"),
            sym(b"pawnio_close\0"),
        ) else {
            return Err(crate::tr!("PawnIOLib.dll без нужных функций (старая версия PawnIO?)", "PawnIOLib.dll lacks required functions (old PawnIO version?)"));
        };
        Ok(Lib {
            open: std::mem::transmute::<_, FnOpen>(o),
            load: std::mem::transmute::<_, FnLoad>(l),
            exec: std::mem::transmute::<_, FnExec>(e),
            close: std::mem::transmute::<_, FnClose>(c),
        })
    })
    .as_ref()
    .map_err(|e| e.clone())
}

fn hr_text(what: &str, hr: i32) -> String {
    let u = hr as u32;
    let hint = match u {
        0x8007_0005 => crate::ui::l(" (нет прав администратора)", " (no administrator rights)"),
        0x8007_0002 | 0x8007_0003 => crate::ui::l(" (драйвер PawnIO не запущен или не установлен)", " (PawnIO driver not running or not installed)"),
        0xD000_00BB | 0xC000_00BB => crate::ui::l(" (не поддерживается этим процессором/модулем)", " (not supported by this CPU/module)"),
        _ => "",
    };
    crate::tr!("{what}: ошибка 0x{u:08X}{hint}", "{what}: error 0x{u:08X}{hint}")
}

/// One PawnIO executor with one module (blob) loaded.
pub struct Module {
    h: HANDLE,
    name: &'static str,
}

unsafe impl Send for Module {}
unsafe impl Sync for Module {}

impl Module {
    pub fn load(name: &'static str, blob: &[u8]) -> Result<Module, String> {
        let l = lib()?;
        let mut h: HANDLE = std::ptr::null_mut();
        let hr = unsafe { (l.open)(&mut h) };
        if hr < 0 {
            return Err(hr_text("pawnio_open", hr));
        }
        let hr = unsafe { (l.load)(h, blob.as_ptr(), blob.len()) };
        if hr < 0 {
            unsafe { (l.close)(h) };
            return Err(hr_text(&crate::tr!("загрузка модуля {name}", "loading module {name}"), hr));
        }
        Ok(Module { h, name })
    }

    pub fn exec(&self, func: &str, input: &[u64], out_len: usize) -> Result<Vec<u64>, String> {
        let l = lib()?;
        let cname = CString::new(func).map_err(|_| "bad fn name".to_string())?;
        let mut out = vec![0u64; out_len.max(1)];
        let mut ret = 0usize;
        let hr = unsafe {
            (l.exec)(
                self.h,
                cname.as_ptr() as *const u8,
                input.as_ptr(),
                input.len(),
                out.as_mut_ptr(),
                out_len,
                &mut ret,
            )
        };
        if hr < 0 {
            return Err(hr_text(&format!("{}::{func}", self.name), hr));
        }
        out.truncate(out_len);
        Ok(out)
    }
}

impl Drop for Module {
    fn drop(&mut self) {
        if let Ok(l) = lib() {
            unsafe { (l.close)(self.h) };
        }
    }
}

/// The system-wide PCI config-space mutex that HWiNFO, LibreHardwareMonitor etc. also use.
pub struct PciLock(HANDLE);

pub fn pci_lock() -> Result<PciLock, String> {
    static M: OnceLock<usize> = OnceLock::new();
    let h = *M.get_or_init(|| unsafe {
        CreateMutexW(std::ptr::null(), 0, wide("Global\\Access_PCI").as_ptr()) as usize
    });
    if h == 0 {
        return Err(crate::tr!("не удалось открыть мьютекс Global\\Access_PCI", "cannot open mutex Global\\Access_PCI"));
    }
    let r = unsafe { WaitForSingleObject(h as HANDLE, 3000) };
    if r == WAIT_OBJECT_0 || r == WAIT_ABANDONED {
        Ok(PciLock(h as HANDLE))
    } else {
        Err(crate::tr!("шина PCI занята другой программой дольше 3 с (закрой Ryzen Master / мониторинг)", "PCI bus held by another program for over 3 s (close Ryzen Master / monitoring tools)"))
    }
}

impl Drop for PciLock {
    fn drop(&mut self) {
        unsafe { ReleaseMutex(self.0) };
    }
}

/// The system-wide SMBus mutex (HWiNFO, ZenTimings, OpenRGB use the same name).
pub struct SmbusLock(HANDLE);

pub fn smbus_lock() -> Result<SmbusLock, String> {
    static M: OnceLock<usize> = OnceLock::new();
    let h = *M.get_or_init(|| unsafe {
        CreateMutexW(std::ptr::null(), 0, wide("Global\\Access_SMBUS.HTP.Method").as_ptr()) as usize
    });
    if h == 0 {
        return Err("cannot open mutex Global\\Access_SMBUS.HTP.Method".into());
    }
    let r = unsafe { WaitForSingleObject(h as HANDLE, 3000) };
    if r == WAIT_OBJECT_0 || r == WAIT_ABANDONED {
        Ok(SmbusLock(h as HANDLE))
    } else {
        Err(crate::tr!("шина SMBus занята другой программой дольше 3 с", "SMBus held by another program for over 3 s"))
    }
}

impl Drop for SmbusLock {
    fn drop(&mut self) {
        unsafe { ReleaseMutex(self.0) };
    }
}

