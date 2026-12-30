//! Обращения к Windows: процессы, память, видеоядро, очистка и закрытие.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::Performance::*;
use windows_sys::Win32::System::ProcessStatus::*;
use windows_sys::Win32::System::SystemInformation::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub const MB: u64 = 1024 * 1024;

#[link(name = "ntdll")]
unsafe extern "system" {
    pub fn NtQuerySystemInformation(class: u32, buf: *mut c_void, len: u32, need: *mut u32) -> i32;
}

/// pid может быть выдан повторно, поэтому процесс опознаётся вместе со временем запуска.
pub type Key = (u32, u64);

#[derive(Clone, Debug, Default)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub session: u32,
    pub name: String,
    pub created: u64,
    /// Процессорное время в единицах по 100 нс.
    pub cpu: u64,
    pub ws: u64,
    pub ws_private: u64,
    pub private: u64,
    /// Выделено видеодрайвером.
    pub gpu: u64,
    /// Из этого лежит в обычном ОЗУ, а не в памяти отдельной видеокарты.
    pub gpu_ram: u64,
}

impl Proc {
    /// Сколько ОЗУ держит только этот процесс, вместе с памятью видеоядра.
    pub fn ram(&self) -> u64 {
        self.ws_private + self.gpu_ram
    }

    pub fn key(&self) -> Key {
        (self.pid, self.created)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Memory {
    pub total: u64,
    pub available: u64,
    pub commit: u64,
    pub commit_limit: u64,
    pub nonpaged: u64,
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

pub fn memory() -> Memory {
    unsafe {
        let mut m: MEMORYSTATUSEX = zeroed();
        m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        GlobalMemoryStatusEx(&mut m);
        let mut p: PERFORMANCE_INFORMATION = zeroed();
        GetPerformanceInfo(&mut p, size_of::<PERFORMANCE_INFORMATION>() as u32);
        Memory {
            total: m.ullTotalPhys,
            available: m.ullAvailPhys,
            commit: m.ullTotalPageFile.saturating_sub(m.ullAvailPageFile),
            commit_limit: m.ullTotalPageFile,
            nonpaged: (p.KernelNonpaged * p.PageSize) as u64,
        }
    }
}

/// Все процессы одним системным вызовом: права администратора не нужны.
pub fn processes() -> Result<Vec<Proc>, String> {
    const PROCESS_INFORMATION_CLASS: u32 = 5;
    const LENGTH_MISMATCH: i32 = 0xC000_0004u32 as i32;
    let mut buf: Vec<u64> = vec![0; 128 * 1024];
    loop {
        let bytes = (buf.len() * 8) as u32;
        let mut need = 0;
        let status = unsafe {
            NtQuerySystemInformation(
                PROCESS_INFORMATION_CLASS,
                buf.as_mut_ptr().cast(),
                bytes,
                &mut need,
            )
        };
        match status {
            0 => break,
            LENGTH_MISMATCH => buf.resize((need.max(bytes) as usize + 256 * 1024) / 8, 0),
            s => return Err(format!("NtQuerySystemInformation: {s:#x}")),
        }
    }
    let base = buf.as_ptr().cast::<u8>();
    let mut out = Vec::with_capacity(512);
    let mut off = 0usize;
    loop {
        // Смещения полей SYSTEM_PROCESS_INFORMATION для 64-битной Windows.
        // SAFETY: ядро заполнило буфер записями, off указывает на начало одной из них.
        unsafe {
            let u32_at = |o: usize| base.add(off + o).cast::<u32>().read_unaligned();
            let u64_at = |o: usize| base.add(off + o).cast::<u64>().read_unaligned();
            let name_ptr = u64_at(64) as *const u16;
            let mut name = if name_ptr.is_null() {
                String::new()
            } else {
                let len = base.add(off + 56).cast::<u16>().read_unaligned() as usize / 2;
                String::from_utf16_lossy(std::slice::from_raw_parts(name_ptr, len))
            };
            if name.to_ascii_lowercase().ends_with(".exe") {
                name.truncate(name.len() - 4);
            }
            let pid = u64_at(80) as u32;
            if pid != 0 {
                out.push(Proc {
                    pid,
                    ppid: u64_at(88) as u32,
                    session: u32_at(100),
                    name,
                    created: u64_at(32),
                    cpu: u64_at(40) + u64_at(48),
                    ws: u64_at(144),
                    ws_private: u64_at(8),
                    private: u64_at(200),
                    gpu: 0,
                    gpu_ram: 0,
                });
            }
            match u32_at(0) {
                0 => return Ok(out),
                next => off += next as usize,
            }
        }
    }
}

/// Память видеоядра. На встроенной графике это обычная оперативная память.
pub struct Gpu {
    query: PDH_HQUERY,
    per_process: PDH_HCOUNTER,
    per_process_shared: PDH_HCOUNTER,
    shared: PDH_HCOUNTER,
    ok: bool,
}

impl Gpu {
    pub fn new() -> Self {
        unsafe {
            let mut g = Self {
                query: null_mut(),
                per_process: null_mut(),
                per_process_shared: null_mut(),
                shared: null_mut(),
                ok: false,
            };
            let a = wide(r"\GPU Process Memory(*)\Total Committed");
            let b = wide(r"\GPU Adapter Memory(*)\Shared Usage");
            let c = wide(r"\GPU Process Memory(*)\Shared Usage");
            g.ok = PdhOpenQueryW(null(), 0, &mut g.query) == 0
                && PdhAddEnglishCounterW(g.query, a.as_ptr(), 0, &mut g.per_process) == 0
                && PdhAddEnglishCounterW(g.query, c.as_ptr(), 0, &mut g.per_process_shared) == 0
                && PdhAddEnglishCounterW(g.query, b.as_ptr(), 0, &mut g.shared) == 0;
            g
        }
    }

    fn values(counter: PDH_HCOUNTER) -> Vec<(String, u64)> {
        unsafe {
            let (mut size, mut count) = (0u32, 0u32);
            PdhGetFormattedCounterArrayW(counter, PDH_FMT_LARGE, &mut size, &mut count, null_mut());
            if size == 0 {
                return vec![];
            }
            let mut buf: Vec<u64> = vec![0; size as usize / 8 + 1];
            let items = buf.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
            if PdhGetFormattedCounterArrayW(counter, PDH_FMT_LARGE, &mut size, &mut count, items)
                != 0
            {
                return vec![];
            }
            std::slice::from_raw_parts(items, count as usize)
                .iter()
                .filter(|i| i.FmtValue.CStatus <= 1 && !i.szName.is_null())
                .map(|i| {
                    let len = (0..).take_while(|&n| *i.szName.add(n) != 0).count();
                    let name = String::from_utf16_lossy(std::slice::from_raw_parts(i.szName, len));
                    (name, i.FmtValue.Anonymous.largeValue.max(0) as u64)
                })
                .collect()
        }
    }

    fn by_pid(counter: PDH_HCOUNTER) -> HashMap<u32, u64> {
        let mut by_pid = HashMap::new();
        for (name, value) in Self::values(counter) {
            // Имя экземпляра: pid_1234_luid_...
            if let Some(pid) = name.split('_').nth(1).and_then(|s| s.parse().ok()) {
                *by_pid.entry(pid).or_default() += value;
            }
        }
        by_pid
    }

    /// Заполняет память видеоядра у процессов и возвращает, сколько ОЗУ оно занимает всего.
    pub fn read(&self, procs: &mut [Proc]) -> u64 {
        if !self.ok || unsafe { PdhCollectQueryData(self.query) } != 0 {
            return 0;
        }
        let committed = Self::by_pid(self.per_process);
        let shared = Self::by_pid(self.per_process_shared);
        let total = Self::values(self.shared).iter().map(|v| v.1).sum();
        assign_gpu(procs, &committed, &shared, total);
        total
    }
}

/// Диспетчеру окон Windows приписывает и чужие поверхности: занято у него больше,
/// чем он выделил. Таким процессам достаётся только то, что осталось от остальных.
fn assign_gpu(
    procs: &mut [Proc],
    committed: &HashMap<u32, u64>,
    shared: &HashMap<u32, u64>,
    total: u64,
) {
    let get = |m: &HashMap<u32, u64>, pid| m.get(&pid).copied().unwrap_or(0);
    let mut rest = total;
    for p in procs.iter_mut() {
        p.gpu = get(committed, p.pid);
        p.gpu_ram = get(shared, p.pid);
        if p.gpu_ram <= p.gpu {
            rest = rest.saturating_sub(p.gpu_ram);
        }
    }
    for p in procs.iter_mut().filter(|p| p.gpu_ram > p.gpu) {
        p.gpu_ram = p.gpu.min(rest);
        rest -= p.gpu_ram;
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        if !self.query.is_null() {
            unsafe { PdhCloseQuery(self.query) };
        }
    }
}

pub fn foreground_pid() -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut pid) };
    pid
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// Открывает именно тот процесс, который видели, а не новый с тем же pid.
fn open(key: Key, access: u32) -> Option<Handle> {
    unsafe {
        let h = OpenProcess(access | PROCESS_QUERY_LIMITED_INFORMATION, 0, key.0);
        if h.is_null() {
            return None;
        }
        let h = Handle(h);
        let mut t: [FILETIME; 4] = zeroed();
        let [created, exit, kernel, user] = &mut t;
        let ok = GetProcessTimes(h.0, created, exit, kernel, user) != 0;
        let start = (created.dwHighDateTime as u64) << 32 | created.dwLowDateTime as u64;
        (ok && start == key.1).then_some(h)
    }
}

/// Вытесняет страницы процесса из ОЗУ. Данные не теряются.
pub fn trim(key: Key) -> bool {
    open(key, PROCESS_SET_QUOTA | PROCESS_QUERY_INFORMATION)
        .is_some_and(|h| unsafe { EmptyWorkingSet(h.0) != 0 })
}

pub fn terminate(key: Key) -> bool {
    open(key, PROCESS_TERMINATE).is_some_and(|h| unsafe { TerminateProcess(h.0, 1) != 0 })
}

struct CloseRequest<'a> {
    pids: &'a [u32],
    sent: usize,
}

/// Как нажатие на крестик: программа сама предложит сохранить документы.
/// Возвращает число окон, получивших команду.
pub fn ask_close(pids: &[u32]) -> usize {
    unsafe extern "system" fn each(hwnd: HWND, param: LPARAM) -> i32 {
        unsafe {
            let req = &mut *(param as *mut CloseRequest);
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if req.pids.contains(&pid)
                && IsWindowVisible(hwnd) != 0
                && PostMessageW(hwnd, WM_CLOSE, 0, 0) != 0
            {
                req.sent += 1;
            }
        }
        1
    }
    let mut req = CloseRequest { pids, sent: 0 };
    unsafe { EnumWindows(Some(each), &mut req as *mut _ as LPARAM) };
    req.sent
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    fn find(pid: u32) -> Option<Proc> {
        processes().unwrap().into_iter().find(|p| p.pid == pid)
    }

    fn wait_exit(child: &mut Child) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            if child.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        false
    }

    #[test]
    fn own_process_is_described_correctly() {
        let me = find(std::process::id()).unwrap();
        assert!(me.name.starts_with("memwatch"), "{}", me.name);
        assert!(me.ws >= me.ws_private && me.private > 0 && me.created > 0);
        let m = memory();
        assert!(m.available < m.total && m.commit < m.commit_limit && m.nonpaged > 0);
    }

    #[test]
    fn window_manager_gets_only_the_remaining_video_memory() {
        let proc = |pid| Proc {
            pid,
            ..Proc::default()
        };
        let mut list = [proc(1), proc(2), proc(3)];
        let committed = HashMap::from([(1, 1300), (2, 600)]);
        let shared = HashMap::from([(1, 18000), (2, 500)]);
        assign_gpu(&mut list, &committed, &shared, 800);
        assert_eq!(list.each_ref().map(|p| p.gpu_ram), [300, 500, 0]);
        assert_eq!(list[0].gpu, 1300);
    }

    #[test]
    fn trim_frees_memory_and_keeps_data() {
        let data = vec![7u8; 80 * MB as usize];
        let before = find(std::process::id()).unwrap();
        assert!(trim(before.key()));
        let after = find(std::process::id()).unwrap();
        assert!(
            after.ws + 40 * MB < before.ws,
            "{} -> {}",
            before.ws,
            after.ws
        );
        assert!(std::hint::black_box(&data).iter().all(|&b| b == 7));
    }

    #[test]
    fn terminate_refuses_reused_pid() {
        let mut child = Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let key = find(child.id()).unwrap().key();
        assert!(!terminate((key.0, key.1 + 1)));
        assert!(!trim((key.0, key.1 + 1)));
        assert!(child.try_wait().unwrap().is_none());
        assert!(terminate(key));
        assert!(wait_exit(&mut child));
    }

    #[test]
    fn ask_close_closes_a_window_politely() {
        let script = "Add-Type -AssemblyName System.Windows.Forms; \
                      [void](New-Object Windows.Forms.Form).ShowDialog(); exit 42";
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-Command", script])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap();
        let start = Instant::now();
        while ask_close(&[child.id()]) == 0 && start.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(wait_exit(&mut child));
        // Код 42 означает, что скрипт дошёл до конца сам, а не был убит.
        assert_eq!(child.wait().unwrap().code(), Some(42));
    }
}
