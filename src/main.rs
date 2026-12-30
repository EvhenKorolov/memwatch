#![windows_subsystem = "windows"]
//! MemWatch: монитор оперативной памяти для Windows.

#[cfg(not(target_pointer_width = "64"))]
compile_error!("MemWatch рассчитан только на 64-битную Windows");

mod config;
mod draw;
mod gui;
mod monitor;
mod origin;
mod sys;

use config::{Config, beside_exe};
use monitor::Monitor;
use sys::MB;
use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};

pub fn gb(n: u64) -> String {
    format!("{:.1}", n as f64 / (1024 * MB) as f64).replace('.', ",")
}

pub fn mb(n: u64) -> String {
    let s = (n / MB).to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push('\u{a0}');
        }
        out.push(c);
    }
    out
}

pub fn summary(m: &Monitor) -> (String, String) {
    let b = m.breakdown;
    (
        format!(
            "Доступно {} из {} ГБ   |   выделено с файлом подкачки {} из {} ГБ",
            gb(m.mem.available),
            gb(m.mem.total),
            gb(m.mem.commit),
            gb(m.mem.commit_limit)
        ),
        format!(
            "Занято, ГБ:  видеоядро {}  ·  программы {}  ·  ядро и драйверы {}  ·  общее и прочее {}",
            gb(b.gpu),
            gb(b.programs),
            gb(b.kernel),
            gb(b.other)
        ),
    )
}

fn report(cfg: Config) -> Result<(), String> {
    let mut m = Monitor::new(cfg);
    m.sample()?;
    let (a, b) = summary(&m);
    println!("{a}\n{b}\n");
    println!(
        "{:32}{:>6}{:>9}{:>11}{:>9}",
        "Программа, МБ", "Проц.", "В ОЗУ", "Выделено", "Видео"
    );
    for a in m.apps.iter().take(20) {
        let name: String = a.name.chars().take(31).collect();
        println!(
            "{name:32}{:>6}{:>9}{:>11}{:>9}{}",
            a.procs.len(),
            mb(a.ram),
            mb(a.private),
            mb(a.gpu),
            if a.system { "  система" } else { "" }
        );
        if let Some(o) = a.main().map(|p| m.origin(p)) {
            println!("    {}  [{}]", o.path, o.owner);
        }
    }
    Ok(())
}

const HELP: &str = "MemWatch - монитор памяти
  memwatch            открыть окно
  memwatch --tray     запустить свёрнутым в трей
  memwatch --no-auto  запустить с выключенной автоочисткой
  memwatch --once     напечатать отчёт и выйти, ничего не меняя";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |a: &str| args.iter().any(|x| x == a);
    let path = beside_exe("memwatch.ini");
    let mut cfg = Config::load(&path);
    if has("--once") || has("--help") {
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
        if has("--help") {
            println!("{HELP}");
        } else if let Err(e) = report(cfg) {
            eprintln!("Ошибка: {e}");
            std::process::exit(1);
        }
        return;
    }
    if !path.exists() {
        let _ = cfg.save(&path);
    }
    if has("--no-auto") {
        cfg.auto_clean = false;
    }
    gui::run(cfg, has("--tray"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_grouped() {
        assert_eq!(mb(7 * MB), "7");
        assert_eq!(mb(1234567 * MB), "1\u{a0}234\u{a0}567");
        assert_eq!(gb(1536 * MB), "1,5");
    }
}
