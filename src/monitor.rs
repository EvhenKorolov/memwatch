//! Замеры, группировка процессов по программам и правила очистки.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::origin::{Origin, Origins};
use crate::sys::{self, Gpu, Key, MB, Memory, Proc};

/// Системные процессы: не чистим, не закрываем, не считаем родителями программ.
const SYSTEM: &[&str] = &[
    "",
    "system",
    "registry",
    "secure system",
    "memory compression",
    "memcompression",
    "smss",
    "csrss",
    "wininit",
    "winlogon",
    "services",
    "lsass",
    "lsaiso",
    "svchost",
    "dwm",
    "explorer",
    "sihost",
    "taskhostw",
    "fontdrvhost",
    "conhost",
    "ctfmon",
    "dllhost",
    "runtimebroker",
    "spoolsv",
    "audiodg",
    "searchhost",
    "startmenuexperiencehost",
    "shellexperiencehost",
    "textinputhost",
    "applicationframehost",
    "userinit",
    "wudfhost",
    "msmpeng",
    "nissrv",
    "ekrn",
    "egui",
    "eguiproxy",
    "securityhealthservice",
    "securityhealthsystray",
];

pub fn is_system(p: &Proc) -> bool {
    p.session == 0 || SYSTEM.contains(&p.name.to_lowercase().as_str())
}

/// По какому столбцу упорядочен список. Самые большие всегда вверху.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Sort {
    #[default]
    Ram,
    Private,
    Gpu,
}

impl Sort {
    pub fn name(self) -> &'static str {
        match self {
            Self::Ram => "ram",
            Self::Private => "private",
            Self::Gpu => "gpu",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Self::Ram, Self::Private, Self::Gpu]
            .into_iter()
            .find(|v| v.name() == s)
    }
}

/// Программа вместе со всеми дочерними процессами.
#[derive(Clone, Debug, Default)]
pub struct App {
    pub name: String,
    pub system: bool,
    pub procs: Vec<Proc>,
    /// В ОЗУ без общих страниц, вместе с памятью видеоядра.
    pub ram: u64,
    pub private: u64,
    pub gpu: u64,
    pub gpu_ram: u64,
}

impl Proc {
    pub fn value(&self, by: Sort) -> u64 {
        match by {
            Sort::Ram => self.ram(),
            Sort::Private => self.private,
            Sort::Gpu => self.gpu,
        }
    }
}

impl App {
    /// Главный процесс: одноимённый с программой, запущенный раньше других.
    pub fn main(&self) -> Option<&Proc> {
        self.procs
            .iter()
            .filter(|p| p.name.eq_ignore_ascii_case(&self.name))
            .min_by_key(|p| p.created)
            .or(self.procs.first())
    }

    pub fn value(&self, by: Sort) -> u64 {
        match by {
            Sort::Ram => self.ram,
            Sort::Private => self.private,
            Sort::Gpu => self.gpu,
        }
    }

    pub fn id(&self) -> (String, bool) {
        (self.name.to_lowercase(), self.system)
    }
}

pub fn group_apps(procs: &[Proc]) -> Vec<App> {
    let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    let mut apps: HashMap<(String, bool), App> = HashMap::new();
    for p in procs {
        let mut root = p;
        if !is_system(p) {
            while let Some(&up) = by_pid.get(&root.ppid) {
                // Родитель обязан быть старше, иначе это повторно выданный pid.
                if up.pid == root.pid || is_system(up) || up.created >= root.created {
                    break;
                }
                root = up;
            }
        }
        let system = is_system(root);
        let app = apps
            .entry((root.name.to_lowercase(), system))
            .or_insert_with(|| App {
                name: root.name.clone(),
                system,
                ..App::default()
            });
        app.ram += p.ram();
        app.gpu_ram += p.gpu_ram;
        app.private += p.private;
        app.gpu += p.gpu;
        app.procs.push(p.clone());
    }
    apps.into_values().collect()
}

/// Куда делась физическая память.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Breakdown {
    pub gpu: u64,
    pub programs: u64,
    pub kernel: u64,
    pub other: u64,
    pub available: u64,
}

impl Breakdown {
    pub fn new(mem: &Memory, gpu: u64, procs: &[Proc]) -> Self {
        let programs = procs.iter().map(|p| p.ws_private).sum();
        Self {
            gpu,
            programs,
            kernel: mem.nonpaged,
            // Общие библиотеки, выгружаемый пул, таблицы страниц, драйверы.
            other: mem
                .total
                .saturating_sub(gpu + programs + mem.nonpaged + mem.available),
            available: mem.available,
        }
    }
}

struct Seen {
    cpu: u64,
    at: Instant,
    active: Instant,
}

pub struct Monitor {
    pub cfg: Config,
    pub mem: Memory,
    pub apps: Vec<App>,
    pub breakdown: Breakdown,
    gpu: Gpu,
    origins: Origins,
    seen: HashMap<Key, Seen>,
    trimmed: HashMap<Key, Instant>,
    low_since: Option<Instant>,
    last_clean: Option<Instant>,
}

fn passed(since: Option<Instant>, now: Instant, sec: u64) -> bool {
    since.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(sec))
}

impl Monitor {
    pub fn new(cfg: Config) -> Self {
        Self {
            cfg,
            mem: Memory::default(),
            apps: vec![],
            breakdown: Breakdown::default(),
            gpu: Gpu::new(),
            origins: Origins::default(),
            seen: HashMap::new(),
            trimmed: HashMap::new(),
            low_since: None,
            last_clean: None,
        }
    }

    pub fn sample(&mut self) -> Result<(), String> {
        let mut procs = sys::processes()?;
        let gpu_total = self.gpu.read(&mut procs);
        self.origins.refresh(&procs);
        self.update(Instant::now(), sys::memory(), gpu_total, &procs);
        Ok(())
    }

    fn update(&mut self, now: Instant, mem: Memory, gpu_total: u64, procs: &[Proc]) {
        self.mem = mem;
        let mut live = HashMap::with_capacity(procs.len());
        for p in procs {
            let active = match self.seen.get(&p.key()) {
                Some(old) => {
                    // Активна, если заняла больше 1% одного ядра. Время в единицах 100 нс.
                    let wall = now.duration_since(old.at).as_nanos() as u64 / 100;
                    if p.cpu.saturating_sub(old.cpu) > wall / 100 {
                        now
                    } else {
                        old.active
                    }
                }
                None => now,
            };
            live.insert(
                p.key(),
                Seen {
                    cpu: p.cpu,
                    at: now,
                    active,
                },
            );
        }
        self.trimmed.retain(|k, _| live.contains_key(k));
        self.seen = live;
        self.apps = group_apps(procs);
        self.sort();
        self.breakdown = Breakdown::new(&mem, gpu_total, procs);
        self.low_since =
            (mem.available < self.cfg.min_available_mb * MB).then(|| self.low_since.unwrap_or(now));
    }

    pub fn origin(&self, p: &Proc) -> Origin {
        self.origins.get(p.key()).cloned().unwrap_or_default()
    }

    /// Упорядочивает список по выбранному в настройках столбцу.
    pub fn sort(&mut self) {
        let by = self.cfg.sort;
        for a in &mut self.apps {
            a.procs
                .sort_by_key(|p| (std::cmp::Reverse(p.value(by)), p.key()));
        }
        self.apps.sort_by(|a, b| {
            b.value(by)
                .cmp(&a.value(by))
                .then_with(|| a.id().cmp(&b.id()))
        });
    }

    pub fn is_low(&self, now: Instant) -> bool {
        self.low_since.is_some() && passed(self.low_since, now, self.cfg.low_for_sec)
    }

    pub fn auto_clean_due(&self, now: Instant) -> bool {
        self.cfg.auto_clean
            && self.is_low(now)
            && passed(self.last_clean, now, self.cfg.clean_every_sec)
    }

    /// Простаивающие фоновые программы пользователя, которые можно ужать.
    pub fn candidates(&self, now: Instant, foreground: u32) -> Vec<Key> {
        let me = std::process::id();
        let skip: HashSet<&str> = self.cfg.exclude.iter().map(String::as_str).collect();
        let skipped = |name: &str| skip.contains(name.to_lowercase().as_str());
        self.apps
            .iter()
            .filter(|a| !a.system && !skipped(&a.name))
            .filter(|a| !a.procs.iter().any(|p| p.pid == foreground || p.pid == me))
            .flat_map(|a| &a.procs)
            .filter(|p| !skipped(&p.name) && p.ws >= self.cfg.min_process_mb * MB)
            .filter(|p| {
                self.seen
                    .get(&p.key())
                    .is_some_and(|s| passed(Some(s.active), now, self.cfg.idle_sec))
            })
            .filter(|p| {
                passed(
                    self.trimmed.get(&p.key()).copied(),
                    now,
                    self.cfg.same_process_sec,
                )
            })
            .map(Proc::key)
            .collect()
    }

    /// Возвращает число ужатых процессов и сколько байт у них вытеснено.
    ///
    /// Доступная память растёт с задержкой: изменённые страницы Windows сначала
    /// пишет в файл подкачки. Поэтому считаем по самим процессам.
    pub fn clean(&mut self) -> (usize, u64) {
        let now = Instant::now();
        self.last_clean = Some(now);
        let sizes: HashMap<Key, u64> = self
            .apps
            .iter()
            .flat_map(|a| &a.procs)
            .map(|p| (p.key(), p.ws_private))
            .collect();
        let (mut done, mut moved) = (0, 0);
        for key in self.candidates(now, sys::foreground_pid()) {
            if sys::trim(key) {
                self.trimmed.insert(key, now);
                done += 1;
                moved += sizes.get(&key).copied().unwrap_or(0);
            }
        }
        (done, moved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: u32, ppid: u32, name: &str, created: u64) -> Proc {
        Proc {
            pid,
            ppid,
            created,
            session: 1,
            name: name.into(),
            ws: 100 * MB,
            private: 100 * MB,
            ..Proc::default()
        }
    }

    fn monitor() -> Monitor {
        Monitor::new(Config {
            exclude: vec!["keep".into()],
            ..Config::default()
        })
    }

    #[test]
    fn children_belong_to_their_program() {
        let apps = group_apps(&[
            proc(1, 0, "explorer", 1),
            proc(2, 1, "ai", 2),
            proc(3, 2, "llama-server", 3),
            proc(4, 3, "helper", 4),
        ]);
        let ai = apps.iter().find(|a| a.name == "ai").unwrap();
        assert_eq!((ai.procs.len(), ai.private), (3, 300 * MB));
        assert_eq!(apps.len(), 2);
    }

    #[test]
    fn younger_parent_is_a_reused_pid() {
        let apps = group_apps(&[proc(2, 9, "old", 5), proc(9, 2, "young", 9)]);
        // young действительно порождён old, обратная ссылка ложная.
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].name, "old");
    }

    #[test]
    fn only_idle_background_programs_are_candidates() {
        let mut m = monitor();
        let t0 = Instant::now();
        let mut service = proc(7, 0, "service", 1);
        service.session = 0;
        let mut list = vec![
            proc(1, 0, "idle", 1),
            proc(2, 0, "busy", 1),
            proc(3, 0, "front", 1),
            proc(4, 0, "keep", 1),
            proc(5, 4, "keepchild", 2),
            proc(6, 0, "explorer", 1),
            service,
        ];
        m.update(t0, Memory::default(), 0, &list);
        assert!(m.candidates(t0, 3).is_empty());
        let t1 = t0 + Duration::from_secs(200);
        list[1].cpu = 100 * 10_000_000;
        m.update(t1, Memory::default(), 0, &list);
        assert_eq!(m.candidates(t1, 3), [(1, 1)]);
        // Недавно ужатый процесс повторно не трогаем.
        m.trimmed.insert((1, 1), t1);
        assert!(m.candidates(t1, 3).is_empty());
    }

    #[test]
    fn shortage_must_last_and_cleaning_has_a_pause() {
        let mut m = monitor();
        let t0 = Instant::now();
        let low = Memory {
            available: 10 * MB,
            ..Memory::default()
        };
        m.update(t0, low, 0, &[]);
        assert!(!m.auto_clean_due(t0));
        let t1 = t0 + Duration::from_secs(20);
        m.update(t1, low, 0, &[]);
        assert!(m.auto_clean_due(t1));
        m.last_clean = Some(t1);
        assert!(!m.auto_clean_due(t1 + Duration::from_secs(60)));
        assert!(m.auto_clean_due(t1 + Duration::from_secs(301)));
        m.update(
            t1,
            Memory {
                available: 9000 * MB,
                ..low
            },
            0,
            &[],
        );
        assert!(!m.is_low(t1 + Duration::from_secs(999)));
    }

    #[test]
    fn biggest_programs_come_first_in_the_chosen_column() {
        let make = |pid, name: &str, ws_private, private, gpu| Proc {
            ws_private,
            private,
            gpu,
            gpu_ram: gpu,
            ..proc(pid, 0, name, 1)
        };
        // Нейросеть почти не видна в рабочем наборе, но держит ОЗУ через видеоядро.
        let list = [
            make(1, "browser", 900, 1500, 10),
            make(2, "ai", 50, 7000, 6000),
            make(3, "leak", 5, 9000, 0),
        ];
        let mut m = monitor();
        m.update(Instant::now(), Memory::default(), 0, &list);
        let mut order = |by| {
            m.cfg.sort = by;
            m.sort();
            m.apps.iter().map(|a| a.name.clone()).collect::<Vec<_>>()
        };
        assert_eq!(order(Sort::Ram), ["ai", "browser", "leak"]);
        assert_eq!(order(Sort::Private), ["leak", "ai", "browser"]);
        assert_eq!(order(Sort::Gpu), ["ai", "browser", "leak"]);
    }

    #[test]
    fn breakdown_adds_up_to_total() {
        let mem = Memory {
            total: 1000,
            available: 100,
            nonpaged: 50,
            ..Memory::default()
        };
        let p = Proc {
            ws_private: 200,
            ..Proc::default()
        };
        let b = Breakdown::new(&mem, 400, &[p]);
        assert_eq!(b.gpu + b.programs + b.kernel + b.other + b.available, 1000);
        assert_eq!(b.other, 250);
    }
}
