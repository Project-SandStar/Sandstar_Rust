# CLI Commands (sandstar-cli)

## Overview
The CLI communicates with the running engine via IPC (TCP on Windows, Unix socket on Linux).

## Usage
```bash
cargo run -p sandstar-cli -- <command>
```

## Commands

### Status
```bash
# Engine status (uptime, channel count, poll count)
cargo run -p sandstar-cli -- status

# JSON output
cargo run -p sandstar-cli -- --json status
```

### Channels
```bash
# List all channels
cargo run -p sandstar-cli -- channels

# Read single channel (a polled channel returns the value of its last poll;
# run "poll" first for a fresh one)
cargo run -p sandstar-cli -- read 1113

# Write to channel
cargo run -p sandstar-cli -- write 360 1.0
```

### Polls
```bash
# List poll schedule
cargo run -p sandstar-cli -- polls
```

### Tables
```bash
# List lookup tables
cargo run -p sandstar-cli -- tables
```

### Engine Control
```bash
# Reload configuration (tables.csv, database.zinc, control.toml).
# Prints "ok", then a summary line that ends with what happened to the
# control loops, e.g. "...; control: unchanged".
cargo run -p sandstar-cli -- reload

# Graceful shutdown
cargo run -p sandstar-cli -- shutdown
```

## JSON Output Mode
Add `--json` before the command for machine-readable output:
```bash
cargo run -p sandstar-cli -- --json status
cargo run -p sandstar-cli -- --json channels
```

## IPC Connection
- **Windows**: TCP `127.0.0.1:9813`
- **Linux**: Unix domain socket. The installed service listens at `/var/run/sandstar/sandstar-engine.sock` (its unit passes `--socket`); a server started by hand listens at its default, `/tmp/sandstar-engine.sock`. The CLI tries them in that order and says on stderr when it takes the second; `--socket <path>` names one. While the service runs, a server started by hand beside it is reached only with `--socket /tmp/sandstar-engine.sock`: without it the command goes to the service.
- Protocol: Length-prefixed bincode over TCP
