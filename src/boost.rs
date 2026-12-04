use std::collections::HashMap;
use std::fmt::Display;
use std::str::Lines;
use std::{
    fs, io,
    sync::{
        LazyLock, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

use systemd::sd_journal_log;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveClient {
    pub pid: i32,
    pub initial_title: String,
}

use crate::config::{CONFIG, Config};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Boost,
    Revert,
}

impl Display for Op {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Op::Boost => "boosting",
                Op::Revert => "reverting",
            }
        )
    }
}

#[derive(PartialEq, Debug)]
pub struct DmemValueStrings {
    pub boost: Vec<String>,
    pub revert: Vec<String>,
}
#[derive(PartialEq, Debug)]
pub struct MemValueStrings {
    pub boost: String,
    pub revert: String,
}
pub struct CpuValueStrings {
    pub boost: String,
    pub revert: String,
}

const VRAM_CGROUP_NAMES: [&str; 2] = ["vram", "vidmem"];
const MAX_RETRIES: i32 = 4;
const RETRY_DURATION: Duration = Duration::from_millis(500);
const ACCEPTED_ERRORS: [io::ErrorKind; 2] = [io::ErrorKind::NotFound, io::ErrorKind::PermissionDenied];

static DMEM_VALUES: LazyLock<DmemValueStrings> = LazyLock::new(|| {
    let raw = match fs::read_to_string("/sys/fs/cgroup/dmem.capacity") {
        Ok(content) => content,
        Err(err) => {
            sd_journal_log!(3, "Could not read GPU devices: {err}").unwrap_or(());
            std::process::exit(1);
        }
    };
    parse_dmem_lines(raw.lines(), &CONFIG)
});

fn parse_dmem_lines(lines: Lines, config: &Config) -> DmemValueStrings {
    let (boost, revert): (Vec<String>, Vec<String>) = lines
        .filter_map(|line| {
            if !VRAM_CGROUP_NAMES.into_iter().any(|name| line.contains(name)) {
                return None;
            }

            let [gpu, capacity] = line.split_whitespace().collect::<Vec<&str>>()[..] else {
                return None;
            };
            let capacity = capacity.parse::<u64>();
            if let Ok(capacity) = capacity {
                Some((
                    format!("{gpu} {}\n", (capacity as f64 * config.vram_boost_value * 0.01) as u64),
                    format!("{gpu} 0\n"),
                ))
            } else {
                sd_journal_log!(4, "Failed to get capacity for device: {gpu}").unwrap_or(());
                None
            }
        })
        .collect();

    if boost.is_empty() || revert.is_empty() {
        sd_journal_log!(3, "Could not find any GPUs").unwrap_or(());
        panic!();
    }
    DmemValueStrings { boost, revert }
}

static MEM_VALUES: LazyLock<MemValueStrings> = LazyLock::new(|| {
    let mem_file = match fs::read_to_string("/proc/meminfo") {
        Ok(content) => content,
        Err(err) => {
            sd_journal_log!(3, "Could not read meminfo: {err}").unwrap_or(());
            std::process::exit(1);
        }
    };
    parse_mem_lines(&mem_file, &CONFIG)
});

fn parse_mem_lines(mem_file: &str, config: &Config) -> MemValueStrings {
    let mem_capacity = mem_file
        .lines()
        .find(|line| line.contains("MemTotal"))
        .and_then(|line| line.split_whitespace().nth(1));

    if let Some(Ok(capacity_kb)) = mem_capacity.map(str::parse::<f64>) {
        MemValueStrings {
            revert: "0".to_string(),
            boost: ((capacity_kb * 1024.0 * config.ram_boost_value * 0.01).ceil() as u64).to_string(),
        }
    } else {
        sd_journal_log!(3, "Could not read memory capacity").unwrap_or(());
        panic!()
    }
}

static CPU_VALUES: LazyLock<CpuValueStrings> = LazyLock::new(|| CpuValueStrings {
    boost: CONFIG.cpu_boost_value.to_string(),
    revert: "100".to_string(),
});

type WriteFunctions = Vec<fn(&str, &str, Op)>;
pub static WRITE_OPERATIONS: LazyLock<WriteFunctions> = LazyLock::new(|| {
    let mut ops: WriteFunctions = vec![];
    if CONFIG.vram_boost {
        LazyLock::force(&DMEM_VALUES);
        ops.push(write_cgroup_dmem);
    }
    if CONFIG.cpu_boost {
        LazyLock::force(&CPU_VALUES);
        ops.push(write_cgroup_cpu);
    }
    if CONFIG.ram_boost {
        LazyLock::force(&MEM_VALUES);
        ops.push(write_cgroup_mem)
    }
    ops
});

pub static PREVIOUS_CLIENT: Mutex<Option<ActiveClient>> = Mutex::new(None);
pub static BOOST_GENERATION: AtomicU64 = AtomicU64::new(0);
static PATH_OP_SEQ: AtomicU64 = AtomicU64::new(0);
static PATH_GENERATIONS: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn next_generation() -> u64 {
    BOOST_GENERATION.fetch_add(1, Ordering::SeqCst).wrapping_add(1)
}

fn record_path_op(path: &str) -> u64 {
    let seq = PATH_OP_SEQ.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
    let mut map = PATH_GENERATIONS.lock().unwrap_or_else(PoisonError::into_inner);
    map.insert(path.to_string(), seq);
    seq
}

fn current_path_op(path: &str) -> Option<u64> {
    let map = PATH_GENERATIONS.lock().unwrap_or_else(PoisonError::into_inner);
    map.get(path).copied()
}

fn is_dmem_superseded(op: Op, path: &str, generation: u64, path_seq: u64) -> bool {
    if current_path_op(path) != Some(path_seq) {
        return true;
    }
    matches!(op, Op::Boost) && BOOST_GENERATION.load(Ordering::SeqCst) != generation
}

/// A refused `Revert` is not a defect: at login UWSM spawns the whole session at
/// once and dmemcg-booster may not have chowned `dmem.low` yet, so the write is
/// denied for a scope we never boosted. Its `dmem.low` is still 0, so the revert
/// is a no-op and the line only poisons `stenio --gaming` IPC health.
fn should_log_dmem_error(op: Op, err: &io::Error) -> bool {
    !(op == Op::Revert && matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied))
}

fn log_dmem_result(op: Op, path: &str, name: &str, values: &[String], res: &io::Result<()>) {
    if let Err(err) = res {
        if should_log_dmem_error(op, err) {
            sd_journal_log!(3, "Error {op} VRAM: {err} for path: {path}.").unwrap_or(());
        }
    } else if CONFIG.debug_logs {
        let joined = values.join(", ");
        let values_str = joined.trim();
        sd_journal_log!(7, "{op} VRAM for {name} with values: {values_str}.").unwrap_or(());
    }
}

fn retry_dmem_write(
    path: &str,
    op: Op,
    values: &[String],
    generation: u64,
    path_seq: u64,
    first_write: io::Result<()>,
    retry_delay: Duration,
) -> Option<io::Result<()>> {
    let mut res = first_write;
    for retry in 1..=MAX_RETRIES {
        if is_dmem_superseded(op, path, generation, path_seq) {
            return None;
        }
        sd_journal_log!(5, "Could not write to dmem.low. Retrying {retry} / {MAX_RETRIES}.").unwrap_or(());
        thread::sleep(retry_delay);
        if is_dmem_superseded(op, path, generation, path_seq) {
            return None;
        }
        res = values.iter().try_for_each(|value| fs::write(path, value));
        if res.is_ok() || !res.as_ref().is_err_and(|error| ACCEPTED_ERRORS.contains(&error.kind())) {
            break;
        }
    }
    Some(res)
}

pub fn write_cgroup_cpu(path: &str, name: &str, op: Op) {
    let path = format!("{path}/cpu.weight");
    let value = match op {
        Op::Boost => &CPU_VALUES.boost,
        Op::Revert => &CPU_VALUES.revert,
    };
    let res = fs::write(&path, value);
    // There are some cases where cpu.weight does not exist for some applications
    if let Err(err) = res {
        if !ACCEPTED_ERRORS.contains(&err.kind()) {
            sd_journal_log!(3, "Error {op} CPU: {err} for path: {path}.").unwrap_or(());
        }
    } else if CONFIG.debug_logs {
        sd_journal_log!(7, "{op} CPU for {name} with value: {value}.").unwrap_or(());
    }
}

pub fn write_cgroup_mem(path: &str, name: &str, op: Op) {
    let path = format!("{path}/memory.low");
    let value = match op {
        Op::Boost => &MEM_VALUES.boost,
        Op::Revert => &MEM_VALUES.revert,
    };
    let res = fs::write(&path, value);
    // There are some cases where memory.low does not exist for some applications
    if let Err(err) = res {
        if !ACCEPTED_ERRORS.contains(&err.kind()) {
            sd_journal_log!(3, "Error {op} RAM: {err} for path: {path}.").unwrap_or(());
        }
    } else if CONFIG.debug_logs {
        sd_journal_log!(7, "{op} RAM for {name} with value: {value}.").unwrap_or(());
    }
}

pub fn write_cgroup_dmem(path: &str, name: &str, op: Op) {
    let path = format!("{path}/dmem.low");
    let generation = BOOST_GENERATION.load(Ordering::SeqCst);
    let path_seq = record_path_op(&path);
    let values: &'static [String] = match op {
        Op::Boost => &DMEM_VALUES.boost,
        Op::Revert => &DMEM_VALUES.revert,
    };

    let first_write = values.iter().try_for_each(|value| fs::write(&path, value));
    if first_write.is_ok() {
        log_dmem_result(op, &path, name, values, &first_write);
        return;
    }

    let retryable = first_write
        .as_ref()
        .is_err_and(|error| ACCEPTED_ERRORS.contains(&error.kind()));
    if !retryable {
        log_dmem_result(op, &path, name, values, &first_write);
        return;
    }

    let name = name.to_string();
    thread::spawn(move || {
        if let Some(res) = retry_dmem_write(&path, op, values, generation, path_seq, first_write, RETRY_DURATION) {
            log_dmem_result(op, &path, &name, values, &res);
        }
    });
}

/// Extracts the unified cgroup-v2 path from a `/proc/<pid>/cgroup` body.
///
/// cgroup v2 writes exactly one line, `0::<path>`. Anything else (cgroup v1,
/// or an empty file) yields `None` so the caller can fall back to systemd.
fn parse_proc_cgroup(content: &str) -> Option<String> {
    content
        .lines()
        .find_map(|line| line.strip_prefix("0::").filter(|path| path.starts_with('/')))
        .map(ToString::to_string)
}

fn cgroup_from_proc(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .ok()
        .and_then(|content| parse_proc_cgroup(&content))
}

pub fn write_cgroup(client: &ActiveClient, op: Op) {
    let pid = client.pid;
    let name = &client.initial_title;

    // The process's own cgroup is authoritative: `systemd::login::get_cgroup`
    // resolves a Hyprland-spawned window (app.slice/app-graphical.slice/…scope)
    // up to the slice root, which protects every app under it instead of the
    // focused one. Fall back to systemd only when /proc is unreadable.
    let path = match cgroup_from_proc(pid) {
        Some(service) => format!("/sys/fs/cgroup{service}"),
        None => match systemd::login::get_cgroup(Some(pid)) {
            Ok(service) => format!("/sys/fs/cgroup{service}"),
            Err(e) => {
                // Skip writing to journal when previous process no longer exists.
                if !e.to_string().contains("No such process") {
                    sd_journal_log!(4, "Error when trying to find cgroup by pid: {pid} with error: {e}").unwrap_or(());
                }
                return;
            }
        },
    };

    if path.contains("app.slice") {
        WRITE_OPERATIONS.iter().for_each(|wo| {
            wo(&path, name, op);
        });
    }
}

#[cfg(test)]
mod test {
    use crate::{
        boost::{DmemValueStrings, MemValueStrings, parse_dmem_lines, parse_mem_lines, parse_proc_cgroup},
        config::Config,
    };

    #[test]
    fn parses_unified_cgroup_path_only() {
        let scope =
            "/user.slice/user-1000.slice/user@1000.service/app.slice/app-graphical.slice/app-Hyprland-kitty-1.scope";
        assert_eq!(parse_proc_cgroup(&format!("0::{scope}\n")), Some(scope.to_string()));
        assert_eq!(parse_proc_cgroup(""), None);
        assert_eq!(parse_proc_cgroup("12:cpu,memory:/legacy\n"), None);
        assert_eq!(parse_proc_cgroup("0::relative"), None);
    }

    #[test]
    fn test_valid_dmem_parsing_with_default_config() {
        let valid = DmemValueStrings {
            boost: vec![
                "drm/0000:03:00.0/vram 17095983104\n".to_string(),
                "drm/000:02:00.0/vidmem 17095983104\n".to_string(),
            ],
            revert: vec![
                "drm/0000:03:00.0/vram 0\n".to_string(),
                "drm/000:02:00.0/vidmem 0\n".to_string(),
            ],
        };
        let valid_lines = "drm/0000:03:00.0/vram 17095983104\ndrm/000:02:00.0/vidmem 17095983104\n";
        assert_eq!(parse_dmem_lines(valid_lines.lines(), &Config::default()), valid);
    }

    #[test]
    fn test_valid_dmem_parsing_with_half_config() {
        let config = Config {
            vram_boost_value: 50.0,
            ..Config::default()
        };
        let valid = DmemValueStrings {
            boost: vec![
                "drm/0000:03:00.0/vram 8547991552\n".to_string(),
                "drm/000:02:00.0/vidmem 8547991552\n".to_string(),
            ],
            revert: vec![
                "drm/0000:03:00.0/vram 0\n".to_string(),
                "drm/000:02:00.0/vidmem 0\n".to_string(),
            ],
        };
        let valid_lines = "drm/0000:03:00.0/vram 17095983104\ndrm/000:02:00.0/vidmem 17095983104\n";
        assert_eq!(parse_dmem_lines(valid_lines.lines(), &config), valid);
    }

    #[test]
    #[should_panic]
    fn test_invalid_dmem_parsing() {
        let invalid_lines = "drm/0000:03:00.0/vram 17095983104 drm/000:02:00.0/vidmem\n";
        parse_dmem_lines(invalid_lines.lines(), &Config::default());
    }

    #[test]
    fn test_valid_mem_parsing_with_default_config() {
        let valid = MemValueStrings {
            boost: "67079962624".to_string(),
            revert: "0".to_string(),
        };
        let valid_lines = r#"MemTotal:       65507776 kB
                                   MemFree:        28732308 kB
                                   MemAvailable:   54073044 kB
                                   Buffers:         1458896 kB
                                   Cached:         26073504 kB"#;
        assert_eq!(parse_mem_lines(valid_lines, &Config::default()), valid);
    }
    #[test]
    fn test_valid_mem_parsing_with_half_config() {
        let config = Config {
            ram_boost_value: 50.0,
            ..Config::default()
        };
        let valid = MemValueStrings {
            boost: "33539981312".to_string(),
            revert: "0".to_string(),
        };
        let valid_lines = r#"MemTotal:       65507776 kB
                                   MemFree:        28732308 kB
                                   MemAvailable:   54073044 kB
                                   Buffers:         1458896 kB
                                   Cached:         26073504 kB"#;
        assert_eq!(parse_mem_lines(valid_lines, &config), valid);
    }
    #[test]
    #[should_panic]
    fn test_invalid_mem_parsing() {
        let invalid_lines = r#"MemFree:        28732308 kB
                                   MemAvailable:   54073044 kB
                                   Buffers:         1458896 kB
                                   Cached:         26073504 kB"#;
        parse_mem_lines(invalid_lines, &Config::default());
    }

    #[test]
    fn test_should_log_dmem_error_ignores_refusals_on_revert() {
        let not_found = std::io::Error::from(std::io::ErrorKind::NotFound);
        let perm_denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);

        // Boot race: the scope is not ours yet and its dmem.low is still 0.
        assert!(!super::should_log_dmem_error(super::Op::Revert, &not_found));
        assert!(!super::should_log_dmem_error(super::Op::Revert, &perm_denied));
        // A refused boost means the boost did not land: always logged.
        assert!(super::should_log_dmem_error(super::Op::Boost, &not_found));
        assert!(super::should_log_dmem_error(super::Op::Boost, &perm_denied));
    }

    #[test]
    fn test_revert_retry_succeeds_across_generation_bump_for_other_path() {
        let dir = std::env::temp_dir().join(format!("hfb-test-revert-{}", std::process::id()));
        if std::fs::create_dir_all(&dir).is_err() {
            panic!("failed to create temp test dir");
        }
        let dmem_path = dir.join("dmem.low");
        let path_str = dmem_path.to_string_lossy().to_string();

        let generation = super::next_generation();
        let path_seq = super::record_path_op(&path_str);

        // Simulate focus moving to another window while this revert is pending.
        super::next_generation();
        super::record_path_op("/sys/fs/cgroup/other/dmem.low");

        // Create the file so retry succeeds (simulates dmemcg-booster finishing setup).
        if std::fs::write(&dmem_path, "old").is_err() {
            panic!("failed to create temp dmem.low");
        }
        let values = vec!["drm/0000:03:00.0/vram 0\n".to_string()];
        let initial_err = Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        let outcome = super::retry_dmem_write(
            &path_str,
            super::Op::Revert,
            &values,
            generation,
            path_seq,
            initial_err,
            std::time::Duration::from_millis(1),
        );

        let _ = std::fs::remove_dir_all(&dir);
        assert!(matches!(outcome, Some(Ok(()))));
    }

    #[test]
    fn test_revert_retry_aborts_when_same_path_reboosted() {
        let path_str = "/tmp/hfb-nonexistent-reboosted/dmem.low";
        let generation = super::next_generation();
        let path_seq = super::record_path_op(path_str);

        // Same path gets a new operation (e.g. Op::Boost).
        super::record_path_op(path_str);

        let values = vec!["drm/0000:03:00.0/vram 0\n".to_string()];
        let initial_err = Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        let outcome = super::retry_dmem_write(
            path_str,
            super::Op::Revert,
            &values,
            generation,
            path_seq,
            initial_err,
            std::time::Duration::from_millis(1),
        );

        assert!(outcome.is_none());
    }
}
