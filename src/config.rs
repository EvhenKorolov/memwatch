//! Настройки: простой файл `ключ = значение` рядом с программой.

use std::path::{Path, PathBuf};
use std::{fs, io};

use crate::monitor::Sort;

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub auto_clean: bool,
    pub min_available_mb: u64,
    pub low_for_sec: u64,
    pub idle_sec: u64,
    pub min_process_mb: u64,
    pub clean_every_sec: u64,
    pub same_process_sec: u64,
    pub alert_every_sec: u64,
    pub interval_sec: u64,
    pub exclude: Vec<String>,
    /// auto, light или dark
    pub theme: String,
    pub sort: Sort,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            auto_clean: true,
            min_available_mb: 1000,
            low_for_sec: 15,
            idle_sec: 180,
            min_process_mb: 25,
            clean_every_sec: 300,
            same_process_sec: 1800,
            alert_every_sec: 900,
            interval_sec: 5,
            exclude: vec!["mstsc".into(), "anydesk".into(), "1cv8".into()],
            theme: "auto".into(),
            sort: Sort::default(),
        }
    }
}

impl Config {
    /// Неизвестные ключи и неверные значения пропускаются: остаётся умолчание.
    pub fn parse(text: &str) -> Self {
        let mut c = Self::default();
        for line in text.trim_start_matches('\u{feff}').lines() {
            let line = line.trim();
            if line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            let set = |field: &mut u64, min: u64| {
                if let Ok(n) = value.parse::<u64>() {
                    *field = n.clamp(min, 1_000_000);
                }
            };
            match key.trim() {
                "auto_clean" => c.auto_clean = matches!(value, "true" | "1" | "yes"),
                "min_available_mb" => set(&mut c.min_available_mb, 0),
                "low_for_sec" => set(&mut c.low_for_sec, 0),
                "idle_sec" => set(&mut c.idle_sec, 10),
                "min_process_mb" => set(&mut c.min_process_mb, 1),
                "clean_every_sec" => set(&mut c.clean_every_sec, 30),
                "same_process_sec" => set(&mut c.same_process_sec, 60),
                "alert_every_sec" => set(&mut c.alert_every_sec, 30),
                "interval_sec" => set(&mut c.interval_sec, 1),
                "theme" if ["auto", "light", "dark"].contains(&value) => c.theme = value.into(),
                "sort" => c.sort = Sort::parse(value).unwrap_or_default(),
                "exclude" => {
                    c.exclude = value
                        .split(',')
                        .map(|s| s.trim().to_lowercase())
                        .filter(|s| !s.is_empty())
                        .collect()
                }
                _ => {}
            }
        }
        c
    }

    pub fn to_text(&self) -> String {
        format!(
            "# Настройки MemWatch. Изменения применяются после перезапуска.\n\
             # Автоочистка при нехватке памяти\n\
             auto_clean = {}\n\
             # Нехватка: доступно меньше стольких МБ, столько секунд подряд\n\
             min_available_mb = {}\n\
             low_for_sec = {}\n\
             # Чистить только программы, простаивающие не меньше (с) и не мельче (МБ)\n\
             idle_sec = {}\n\
             min_process_mb = {}\n\
             # Не чаще: вся очистка, один и тот же процесс, уведомления (с)\n\
             clean_every_sec = {}\n\
             same_process_sec = {}\n\
             alert_every_sec = {}\n\
             # Как часто замерять (с)\n\
             interval_sec = {}\n\
             # Программы, которые автоочистка не трогает, через запятую, без .exe\n\
             exclude = {}\n\
             # Оформление: auto (как в Windows), light или dark\n\
             theme = {}\n\
             # Сортировка: ram (сейчас в ОЗУ), private (выделено) или gpu (видеоядро)\n\
             sort = {}\n",
            self.auto_clean,
            self.min_available_mb,
            self.low_for_sec,
            self.idle_sec,
            self.min_process_mb,
            self.clean_every_sec,
            self.same_process_sec,
            self.alert_every_sec,
            self.interval_sec,
            self.exclude.join(", "),
            self.theme,
            self.sort.name()
        )
    }

    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path).map_or_else(|_| Self::default(), |t| Self::parse(&t))
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        fs::write(path, self.to_text())
    }
}

/// Путь к файлу рядом с exe.
pub fn beside_exe(name: &str) -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(name)))
        .unwrap_or_else(|| name.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_config_reads_back() {
        let c = Config {
            auto_clean: false,
            idle_sec: 77,
            sort: Sort::Gpu,
            ..Config::default()
        };
        assert_eq!(Config::parse(&c.to_text()), c);
    }

    #[test]
    fn bad_values_keep_defaults_and_zero_interval_is_rejected() {
        let c = Config::parse("idle_sec = abc\nчушь\ninterval_sec = 0\nexclude = A, ,b");
        assert_eq!(c.idle_sec, Config::default().idle_sec);
        assert_eq!(c.interval_sec, 1);
        assert_eq!(c.exclude, ["a", "b"]);
    }
}
