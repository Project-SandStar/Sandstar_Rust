# ARM Cross-Compile & BeagleBone Deployment

## Prerequisites

- Rust 1.93+ with `armv7-unknown-linux-gnueabihf` target
- Zig compiler (via `pip install ziglang`)
- Zig CC wrappers at `C:\czb\` (zigcc-arm.bat, zigcc-arm-cc.bat, zigar-arm.bat)

## Cross-Compile

### Set Environment
```bash
export PATH="$HOME/.cargo/bin:$PATH"
export CC_armv7_unknown_linux_gnueabihf="C:\\czb\\zigcc-arm-cc.bat"
export AR_armv7_unknown_linux_gnueabihf="C:\\czb\\zigar-arm.bat"
```

### Build ARM Binary
```bash
# Pure Rust (no Sedona VM)
rtk cargo arm-build

# With Sedona VM C code
rtk cargo arm-build-svm
```

### Package as .deb
```bash
rtk cargo arm-deb --no-strip
# Output: target/debian/sandstar_1.6.0-1_armhf.deb
```

## Deploy to BeagleBone

The current runbook is [`docs/Progress/DEPLOYMENT_CHECKLIST.md`](../docs/Progress/DEPLOYMENT_CHECKLIST.md): pre-check, mandatory backup, install and verification. The commands below are the manual equivalent of its install step.

Device addresses, SSH ports, users and passwords are not kept in this repository. They live in the machine-local connection files, which are git-ignored (see the checklist).

### Manual install
```bash
# Transfer
scp -P <ssh-port> -o StrictHostKeyChecking=no \
  target/debian/sandstar_1.6.0-1_armhf.deb \
  <user>@<device-ip>:/home/<user>/

# Install (stops service, installs, restarts)
ssh -p <ssh-port> <user>@<device-ip> \
  "echo 'PASSWORD' | sudo -S dpkg -i /home/<user>/sandstar_1.6.0-1_armhf.deb"

# Verify
ssh -p <ssh-port> <user>@<device-ip> \
  "echo 'PASSWORD' | sudo -S systemctl status sandstar-engine.service"
```

### Using Deploy Script
```bash
bash tools/installSandstar.sh <connection-name>
```
The script and the connection files are machine-local and not in git.

### Validate Deployment
Follow the verification step of the checklist (§7). The older `tools/validate-engines.sh` compared the Rust engine with the C engine, which is no longer on the device.

## Systemd Service

Located at `/etc/systemd/system/sandstar-engine.service`:
```ini
[Service]
Type=simple
ExecStart=/home/eacio/sandstar/bin/sandstar-engine-server \
    --config-dir /home/eacio/sandstar/etc/EacIo \
    --log-file /var/log/sandstar/sandstar-engine.log \
    --log-level info --http-bind 0.0.0.0 --sox
User=eacio
Group=root
MemoryLimit=128M
Restart=on-failure
```

### Service Commands (on device)
```bash
sudo systemctl start sandstar-engine
sudo systemctl stop sandstar-engine
sudo systemctl restart sandstar-engine
sudo systemctl status sandstar-engine
journalctl -u sandstar-engine -f
```

## Key Paths on BeagleBone

| Path | Purpose |
|------|---------|
| `/home/eacio/sandstar/bin/` | Binaries |
| `/home/eacio/sandstar/etc/EacIo/` | Config (points.csv, tables.csv) |
| `/home/eacio/sandstar/etc/config/` | Lookup tables (*.txt) |
| `/home/eacio/sandstar/etc/manifests/` | Kit manifest XMLs |
| `/var/log/sandstar/` | Log files |
| `/home/eacio/sandstar/etc/config/sox_components.json` | Persisted SOX components |

## BeagleBone Devices

Device names, addresses, SSH ports and users are not kept in this repository. Use the machine-local connection files (see `docs/Progress/DEPLOYMENT_CHECKLIST.md`).
