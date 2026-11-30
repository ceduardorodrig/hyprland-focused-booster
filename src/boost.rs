use std::fmt::Display;
use std::str::Lines;
use std::{
    fs, io,
    sync::{
        LazyLock, Mutex,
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
const RETRY_COUNT: i32 = 5;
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

pub fn next_generation() -> u64 {
    BOOST_GENERATION.fetch_add(1, Ordering::SeqCst).wrapping_add(1)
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
    let values: &'static [String] = match op {
        Op::Boost => &DMEM_VALUES.boost,
        Op::Revert => &DMEM_VALUES.revert,
    };

    let first_write = values.iter().try_for_each(|value| fs::write(&path, value));
    if first_write.is_ok() {
        if CONFIG.debug_logs {
            let joined = values.join(", ");
            let values_str = joined.trim();
            sd_journal_log!(7, "{op} VRAM for {name} with values: {values_str}.").unwrap_or(());
        }
        return;
    }

    let retryable = first_write
        .as_ref()
        .is_err_and(|error| ACCEPTED_ERRORS.contains(&error.kind()));

    match op {
        Op::Revert => {
            let res = if retryable {
                thread::sleep(RETRY_DURATION);
                values.iter().try_for_each(|value| fs::write(&path, value))
            } else {
                first_write
            };
            if let Err(err) = res {
                sd_journal_log!(3, "Error {op} VRAM: {err} for path: {path}.").unwrap_or(());
            } else if CONFIG.debug_logs {
                let joined = values.join(", ");
                let values_str = joined.trim();
                sd_journal_log!(7, "{op} VRAM for {name} with values: {values_str}.").unwrap_or(());
            }
        }
        Op::Boost => {
            if !retryable {
                if let Err(err) = first_write {
                    sd_journal_log!(3, "Error {op} VRAM: {err} for path: {path}.").unwrap_or(());
                }
                return;
            }
            let name = name.to_string();
            thread::spawn(move || {
                let mut res = first_write;
                for retry in 1..RETRY_COUNT {
                    if BOOST_GENERATION.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    sd_journal_log!(5, "Could not write to dmem.low. Retrying {retry} / {RETRY_COUNT}.").unwrap_or(());
                    thread::sleep(RETRY_DURATION);
                    if BOOST_GENERATION.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    res = values.iter().try_for_each(|value| fs::write(&path, value));
                    if res.is_ok() || !res.as_ref().is_err_and(|error| ACCEPTED_ERRORS.contains(&error.kind())) {
                        break;
                    }
                }
                if let Err(err) = res {
                    sd_journal_log!(3, "Error {op} VRAM: {err} for path: {path}.").unwrap_or(());
                } else if CONFIG.debug_logs {
                    let joined = values.join(", ");
                    let values_str = joined.trim();
                    sd_journal_log!(7, "{op} VRAM for {name} with values: {values_str}.").unwrap_or(());
                }
            });
        }
    }
}

pub fn write_cgroup(client: &ActiveClient, op: Op) {
    let pid = client.pid;
    let name = &client.initial_title;

    match systemd::login::get_cgroup(Some(pid)) {
        Ok(service) => {
            let path = format!("/sys/fs/cgroup{}", service);
            if path.contains("app.slice") {
                WRITE_OPERATIONS.iter().for_each(|wo| {
                    wo(&path, name, op);
                });
            }
        }
        Err(e) => {
            // Skip writing to journal when previous process no longer exists.
            if !e.to_string().contains("No such process") {
                sd_journal_log!(4, "Error when trying to find cgroup by pid: {pid} with error: {e}").unwrap_or(());
            }
        }
    }
}

#[cfg(test)]
mod test {
    use crate::{
        boost::{DmemValueStrings, MemValueStrings, parse_dmem_lines, parse_mem_lines},
        config::Config,
    };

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
}
