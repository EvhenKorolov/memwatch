//! Откуда запущен процесс и чей он: путь к файлу, учётная запись, службы.
//! Всё это доступно без прав администратора и для системных процессов.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Security::*;
use windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW;
use windows_sys::Win32::System::RemoteDesktop::*;
use windows_sys::Win32::System::Services::*;

use crate::sys::{Key, NtQuerySystemInformation, Proc, wide};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Origin {
    /// Пусто у процессов ядра: файла у них нет.
    pub path: String,
    /// Пусто, если Windows не сообщила владельца.
    pub owner: String,
    pub services: Vec<String>,
}

/// Помнит сведения о процессах и запрашивает их только для новых.
#[derive(Default)]
pub struct Origins {
    known: HashMap<Key, Origin>,
}

impl Origins {
    pub fn get(&self, key: Key) -> Option<&Origin> {
        self.known.get(&key)
    }

    pub fn refresh(&mut self, procs: &[Proc]) {
        let mut old = std::mem::take(&mut self.known);
        let changed = old.len() != procs.len() || procs.iter().any(|p| !old.contains_key(&p.key()));
        if !changed {
            self.known = old;
            return;
        }
        let (drives, mut owners, mut services) = (drives(), owners(), services());
        for p in procs {
            let mut o = old.remove(&p.key()).unwrap_or_else(|| Origin {
                path: to_dos_path(&nt_path(p.pid), &drives),
                owner: owners.remove(&p.pid).unwrap_or_default(),
                services: vec![],
            });
            o.services = services.remove(&p.pid).unwrap_or_default();
            self.known.insert(p.key(), o);
        }
    }
}

unsafe fn from_wide(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe {
        let len = (0..).take_while(|&i| *p.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
    }
}

/// Путь вида `\Device\HarddiskVolume3\...`.
fn nt_path(pid: u32) -> String {
    #[repr(C)]
    struct ProcessIdInformation {
        pid: usize,
        len: u16,
        max: u16,
        buf: *mut u16,
    }
    const PROCESS_ID_INFORMATION_CLASS: u32 = 88;
    let mut buf = vec![0u16; 32 * 1024 - 1];
    let mut info = ProcessIdInformation {
        pid: pid as usize,
        len: 0,
        max: (buf.len() * 2) as u16,
        buf: buf.as_mut_ptr(),
    };
    let status = unsafe {
        NtQuerySystemInformation(
            PROCESS_ID_INFORMATION_CLASS,
            (&raw mut info).cast(),
            size_of::<ProcessIdInformation>() as u32,
            null_mut(),
        )
    };
    if status != 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..info.len as usize / 2])
}

/// Пары (`\Device\HarddiskVolume3`, `C:`).
fn drives() -> Vec<(String, String)> {
    ('A'..='Z')
        .filter_map(|letter| {
            let (name, mut buf) = (format!("{letter}:"), [0u16; 1024]);
            let n = unsafe { QueryDosDeviceW(wide(&name).as_ptr(), buf.as_mut_ptr(), 1024) };
            (n > 0).then(|| (unsafe { from_wide(buf.as_ptr()) }, name))
        })
        .collect()
}

fn to_dos_path(path: &str, drives: &[(String, String)]) -> String {
    for (device, letter) in drives {
        if let Some(rest) = path.strip_prefix(device.as_str())
            && rest.starts_with('\\')
        {
            return format!("{letter}{rest}");
        }
    }
    // У процессов ядра вместо пути просто имя, например MemCompression.
    if path.contains('\\') {
        path.to_owned()
    } else {
        String::new()
    }
}

fn account(sid: PSID) -> String {
    let (mut name, mut domain) = ([0u16; 256], [0u16; 256]);
    let (mut n, mut d, mut kind) = (256, 256, 0);
    let ok = unsafe {
        LookupAccountSidW(
            null(),
            sid,
            name.as_mut_ptr(),
            &mut n,
            domain.as_mut_ptr(),
            &mut d,
            &mut kind,
        )
    };
    if ok == 0 {
        return String::new();
    }
    unsafe { from_wide(name.as_ptr()) }
}

/// Учётная запись по pid.
fn owners() -> HashMap<u32, String> {
    let mut out = HashMap::new();
    let mut names: HashMap<Vec<u8>, String> = HashMap::new();
    unsafe {
        let (mut list, mut count) = (null_mut::<WTS_PROCESS_INFOW>(), 0u32);
        if WTSEnumerateProcessesW(null_mut(), 0, 1, &mut list, &mut count) == 0 {
            return out;
        }
        for p in std::slice::from_raw_parts(list, count as usize) {
            if p.pUserSid.is_null() {
                continue;
            }
            let len = GetLengthSid(p.pUserSid) as usize;
            let sid = std::slice::from_raw_parts(p.pUserSid as *const u8, len).to_vec();
            let name = names.entry(sid).or_insert_with(|| account(p.pUserSid));
            out.insert(p.ProcessId, name.clone());
        }
        WTSFreeMemory(list as *mut c_void);
    }
    out
}

/// Названия работающих служб по pid.
fn services() -> HashMap<u32, Vec<String>> {
    let mut out: HashMap<u32, Vec<String>> = HashMap::new();
    unsafe {
        let scm = OpenSCManagerW(null(), null(), SC_MANAGER_ENUMERATE_SERVICE);
        if scm.is_null() {
            return out;
        }
        let mut buf: Vec<u64> = vec![0; 32 * 1024];
        let mut resume = 0;
        loop {
            let (mut need, mut count) = (0, 0);
            let ok = EnumServicesStatusExW(
                scm,
                SC_ENUM_PROCESS_INFO,
                SERVICE_WIN32,
                SERVICE_ACTIVE,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as u32,
                &mut need,
                &mut count,
                &mut resume,
                null(),
            );
            let items = buf.as_ptr().cast::<ENUM_SERVICE_STATUS_PROCESSW>();
            for s in std::slice::from_raw_parts(items, count as usize) {
                out.entry(s.ServiceStatusProcess.dwProcessId)
                    .or_default()
                    .push(from_wide(s.lpDisplayName));
            }
            // Не поместились все сразу: продолжаем с места остановки.
            if ok != 0 || count == 0 {
                break;
            }
        }
        CloseServiceHandle(scm);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys;

    #[test]
    fn own_path_and_owner_are_exact() {
        let procs = sys::processes().unwrap();
        let mut all = Origins::default();
        all.refresh(&procs);
        let me = procs.iter().find(|p| p.pid == std::process::id()).unwrap();
        let o = all.get(me.key()).unwrap();
        let exe = std::env::current_exe().unwrap();
        assert_eq!(o.path.to_lowercase(), exe.to_string_lossy().to_lowercase());
        assert_eq!(
            o.owner.to_lowercase(),
            std::env::var("USERNAME").unwrap().to_lowercase()
        );
    }

    #[test]
    fn system_processes_are_described_without_admin_rights() {
        let procs = sys::processes().unwrap();
        let mut all = Origins::default();
        all.refresh(&procs);
        let hosts: Vec<_> = procs
            .iter()
            .filter(|p| p.name.eq_ignore_ascii_case("svchost"))
            .map(|p| all.get(p.key()).unwrap())
            .collect();
        assert!(!hosts.is_empty());
        assert!(
            hosts
                .iter()
                .all(|o| o.path.to_lowercase().ends_with(r"\system32\svchost.exe"))
        );
        assert!(hosts.iter().any(|o| !o.services.is_empty()));
    }

    #[test]
    fn kernel_process_has_no_file() {
        assert_eq!(to_dos_path("MemCompression", &[]), "");
    }

    #[test]
    fn device_names_are_not_confused() {
        let drives = [
            (r"\Device\HarddiskVolume1".to_owned(), "D:".to_owned()),
            (r"\Device\HarddiskVolume12".to_owned(), "C:".to_owned()),
        ];
        assert_eq!(
            to_dos_path(r"\Device\HarddiskVolume12\a.exe", &drives),
            r"C:\a.exe"
        );
        assert_eq!(
            to_dos_path(r"\Device\Mup\srv\a.exe", &drives),
            r"\Device\Mup\srv\a.exe"
        );
    }
}
