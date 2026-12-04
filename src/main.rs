use std::{
    env,
    io::{self, BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process,
    sync::{LazyLock, PoisonError},
};

use serde::Deserialize;
use systemd::sd_journal_log;

use crate::boost::{ActiveClient, Op, PREVIOUS_CLIENT, WRITE_OPERATIONS, next_generation, write_cgroup};
use crate::config::CONFIG;

mod boost;
mod config;

fn main() {
    LazyLock::force(&CONFIG);
    sd_journal_log!(5, "Using config:\n{}", (*CONFIG)).unwrap_or(());

    // Initialize enabled write operations and enabled booster values with it
    LazyLock::force(&WRITE_OPERATIONS);

    if let Err(err) = ctrlc::set_handler(move || {
        next_generation();
        let prev_lock = PREVIOUS_CLIENT.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(previous) = prev_lock.as_ref() {
            write_cgroup(previous, Op::Revert);
        }
        process::exit(0);
    }) {
        sd_journal_log!(3, "Failed to register interrupt handler: {err}").unwrap_or(());
        process::exit(1);
    }

    let (cmd_sock, event_sock) = match hyprland_sockets() {
        Ok(paths) => paths,
        Err(err) => {
            sd_journal_log!(3, "{err}").unwrap_or(());
            process::exit(1);
        }
    };

    if let Err(err) = listen_active_window_events(&event_sock, &cmd_sock) {
        sd_journal_log!(3, "Event listener stopped: {err}").unwrap_or(());
        let prev_lock = PREVIOUS_CLIENT.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(prev) = prev_lock.as_ref() {
            write_cgroup(prev, Op::Revert);
        }
        process::exit(1);
    }

    let prev_lock = PREVIOUS_CLIENT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(prev) = prev_lock.as_ref() {
        write_cgroup(prev, Op::Revert);
    }
    process::exit(0);
}

#[derive(Deserialize)]
struct ActiveWindow {
    pid: Option<i32>,
    #[serde(rename = "initialTitle", default)]
    initial_title: Option<String>,
}

fn hyprland_sockets() -> io::Result<(PathBuf, PathBuf)> {
    let runtime_dir = env::var("XDG_RUNTIME_DIR")
        .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "XDG_RUNTIME_DIR is not set"))?;
    let sig = env::var("HYPRLAND_INSTANCE_SIGNATURE").map_err(|_| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "HYPRLAND_INSTANCE_SIGNATURE is not set (is Hyprland running?)",
        )
    })?;
    let base = Path::new(&runtime_dir).join("hypr").join(sig);
    Ok((base.join(".socket.sock"), base.join(".socket2.sock")))
}

fn parse_active_client(raw: &str) -> Result<Option<ActiveClient>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return Ok(None);
    }

    let active: ActiveWindow = serde_json::from_str(trimmed).map_err(|e| e.to_string())?;
    Ok(active.pid.filter(|&pid| pid > 0).map(|pid| ActiveClient {
        pid,
        initial_title: active.initial_title.unwrap_or_default(),
    }))
}

fn get_active_client(cmd_sock: &Path) -> Result<Option<ActiveClient>, String> {
    let mut stream = UnixStream::connect(cmd_sock).map_err(|e| e.to_string())?;
    stream.write_all(b"j/activewindow").map_err(|e| e.to_string())?;
    let _ = stream.shutdown(Shutdown::Write);

    let mut response = String::new();
    stream.read_to_string(&mut response).map_err(|e| e.to_string())?;

    parse_active_client(&response)
}

fn target_unchanged(previous: Option<&ActiveClient>, current: Option<&ActiveClient>) -> bool {
    match (previous, current) {
        (None, None) => true,
        (Some(previous), Some(current)) => previous.pid == current.pid,
        _ => false,
    }
}

fn sync_active_boost(cmd_sock: &Path) {
    let mut prev_lock = PREVIOUS_CLIENT.lock().unwrap_or_else(PoisonError::into_inner);

    let current = match get_active_client(cmd_sock) {
        Ok(current) => current,
        Err(err) => {
            if prev_lock.is_some() {
                next_generation();
            }
            if let Some(previous) = prev_lock.take() {
                write_cgroup(&previous, Op::Revert);
            }
            sd_journal_log!(4, "Failed to get active window: {err}").unwrap_or(());
            return;
        }
    };

    // A repeated event for the window already boosted must not cancel an in-flight
    // `dmem.low` retry: that is the one window whose boost is still pending.
    if target_unchanged(prev_lock.as_ref(), current.as_ref()) {
        return;
    }

    next_generation();

    if let Some(previous) = prev_lock.as_ref() {
        write_cgroup(previous, Op::Revert);
    }
    match current {
        Some(client) => {
            write_cgroup(&client, Op::Boost);
            *prev_lock = Some(client);
        }
        None => *prev_lock = None,
    }
}

fn listen_active_window_events(event_sock: &Path, cmd_sock: &Path) -> io::Result<()> {
    let stream = UnixStream::connect(event_sock)?;
    // Subscribe first, then sync: any focus change that happens while the one-shot
    // query is in flight still arrives through the socket, so none is lost.
    sync_active_boost(cmd_sock);
    let mut reader = BufReader::new(stream);
    let mut line = String::new();

    loop {
        line.clear();
        let bytes = reader.read_line(&mut line)?;
        if bytes == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Hyprland event socket closed",
            ));
        }
        if line.starts_with("activewindowv2>>") {
            sync_active_boost(cmd_sock);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_active_client;
    use crate::boost::ActiveClient;
    use crate::target_unchanged;

    #[test]
    fn parse_active_client_handles_valid_empty_and_null() {
        assert_eq!(parse_active_client(""), Ok(None));
        assert_eq!(parse_active_client("   \n"), Ok(None));
        assert_eq!(parse_active_client("{}"), Ok(None));
        assert_eq!(parse_active_client(r#"{"pid": null}"#), Ok(None));
        assert_eq!(parse_active_client(r#"{"pid": -1}"#), Ok(None));
        assert_eq!(parse_active_client(r#"{"pid": 0}"#), Ok(None));
        assert_eq!(
            parse_active_client(r#"{"pid": 4242, "initialTitle": "kitty"}"#),
            Ok(Some(ActiveClient {
                pid: 4242,
                initial_title: "kitty".to_string(),
            }))
        );
    }

    #[test]
    fn parse_active_client_rejects_invalid_json() {
        assert!(parse_active_client("{not-json").is_err());
    }

    #[test]
    fn target_unchanged_only_when_pid_matches() {
        let kitty = ActiveClient {
            pid: 4242,
            initial_title: "kitty".to_string(),
        };
        let other = ActiveClient {
            pid: 4343,
            initial_title: "zen".to_string(),
        };

        assert!(target_unchanged(None, None));
        assert!(target_unchanged(Some(&kitty), Some(&kitty)));
        assert!(!target_unchanged(Some(&kitty), Some(&other)));
        assert!(!target_unchanged(Some(&kitty), None));
        assert!(!target_unchanged(None, Some(&kitty)));
    }
}
