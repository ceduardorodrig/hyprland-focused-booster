![AUR Version](https://img.shields.io/aur/version/hyprland-focused-booster)

# Hyprland-focused-booster

VRAM, CPU and RAM prioritization for Hyprland using cgroups.

VRAM prioritization is done using dmemcg-booster based on
https://pixelcluster.github.io/VRAM-Mgmt-fixed/ and inspired by
https://github.com/1Naim/niri-focused-booster.

## Requirements

### Kernel

You'll need one of these kernel versions:

- linux-cachyos
- [linux-dmemcg](https://aur.archlinux.org/packages/linux-dmemcg)
- Linux kernel 7.3+

### dmemcg-booster

- [dmemcg-booster](https://aur.archlinux.org/packages/dmemcg-booster)

Remember to start the dmemcg-booster systemd service.

### Running apps as systemd units

You also need to use [runapp](https://github.com/c4rlo/runapp) or similar tool
to launch applications as systemd units for this to work properly.

For games you could launch each game as systemd unit too but this requires you
to set launch arguments for separately for every game. Launching Steam, Heroic,
etc. as systemd unit via runapp or similar tool should work well enough as VRAM
is prioritized to closest systemd cgroup and all it's subprocesses including the
active game window.

## Installation

### AUR

https://aur.archlinux.org/packages/hyprland-focused-booster

```bash
paru -S hyprland-focused-booster
```

### Manual

```bash
cargo build --release
cp target/release/hyprland-focused-booster /usr/bin/hyprland-focused-booster
cp hyprland-focused-booster.service /usr/lib/systemd/user/hyprland-focused-booster.service

systemctl --user enable --now hyprland-focused-booster.service # For current user
# OR
sudo systemctl --user --global enable hyprland-focused-booster.service # For all users
```

## Configuration

Configuration is optional and default values will be used if configuration file
does not exist.

`$XDG_CONFIG_HOME/hyprland-focused-booster.toml` (usually
`~/.config/hyprland-focused-booster.toml`). Missing file or keys fall back to
defaults below. Restart the service after editing
(`systemctl --user restart hyprland-focused-booster.service`). Out-of-range
values and malformed files cause default values to be used.

### Default values

To keep same behavior as 0.1 only VRAM boosting is enabled by default.
Furthermore CPU and RAM boosting are considered experimental as I have not yet
tested them extensively. These might be enabled by default in the future or
dropped entirely.

```toml
vram_boost = true # Enable VRAM prioritization for focused application
vram_boost_value = 100.0 # Percentage of VRAM priorized for focused application. Values between 0.0 and 100.0 (inclusive)
cpu_boost = false # Enable CPU prioritization for focused application
cpu_boost_value = 10000 # CPU weight value. Higher means more prioritization. Values between 100 and 10000 (inclusive)
ram_boost = false # Enable RAM prioritization for focused application.
ram_boost_value = 100.0 # Percentage of RAM prioritized for focused application. Values between 0.0 and 100.0 (inclusive)
debug_logs = false # Enables debug logs (priority 7) to systemd journal. Defaults to true in debug builds
```

## Fork Changes

This fork includes several stability, compatibility, and robustness improvements:

- **Direct Unix Socket IPC:** Interacts directly with Hyprland's event (`.socket2.sock` via `activewindowv2>>`) and command (`.socket.sock` via `j/activewindow`) Unix sockets instead of a `hyprland` crate, and deserializes only `pid` and `initialTitle`. Workspace events are never parsed, so a named or `special:*` workspace cannot crash the daemon. Upstream 0.2.1 reached the same behaviour by switching to `hyprland-rs-next`, an unpublished git revision that still aborts the process on any event line it cannot parse (fixed 4096-byte read, `.expect("Failed to start event listener")`); this fork has no such dependency and no such limit.
- **Startup Sync & Clean Shutdown:** Subscribes to the event socket first, then synchronizes the already-focused window (`sync_active_boost`), so no focus change falls between the two, and handles `SIGINT`/`SIGTERM` cleanly by reverting the boosted cgroup before exiting.
- **Non-blocking Retries with Generation Cancellation:** Retries `dmem.low` writes on a spawned thread with an `AtomicU64` generation counter, cancelled only when the boost target really changes, plus poisoned-mutex recovery — so focus handling never blocks for the ~2 s a retry can take, and a repeated event for the same window does not drop its pending boost.
- **Panic-Free Runtime Paths & Unit Tests:** No `.unwrap()` or `.expect()` on runtime paths; initialization still aborts deliberately when the GPU or `MemTotal` cannot be read rather than boosting a cgroup it cannot size. Covered by unit tests (`cargo test`).

<div align="center">

### 🛡️ Human-in-the-Loop Agentic Engineering

Developed by [Carlos Eduardo Rodrigues](https://github.com/ceduardorodrig) with AI coding agents.
Every change is verified by the deterministic quality gate [StenioSentinel](https://github.com/ceduardorodrig/STENIO-SENTINEL).

</div>
