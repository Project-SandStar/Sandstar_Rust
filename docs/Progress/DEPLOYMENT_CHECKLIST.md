# Sandstar Rust — Deploy and Rollback Runbook

**Rewritten:** 2026-11-18. This replaces the 2026-03 checklist, which covered a Linux VM build, a jump-host flow and C side-by-side validation; that version remains in git history.
**Applies to:** `sandstar` `.deb` 2.9.0 to 2.35.0 on a BeagleBone (Debian 9, kernel 4.9, armv7, systemd).

> **No site data in this file.** Host addresses, SSH users and ports, jump hosts, connection names and passwords live only in the machine-local connection files used by `tools/installSandstar.sh`. Those files are git-ignored. Examples below use placeholders such as `<device>` and `<hash>`.

---

## 0. Approval and scope

- **Approval:** a deploy, service restart, rollback or any write on the device needs explicit approval from the project owner. In one working session, approval covers read-only commands and writes inside the approved deploy (backup, install, restart). It does not cover new kinds of writes: device settings, GPIO/sysfs, package removal, rollback, deletion.
- **Never test against real equipment:** no BACnet/MQTT write tests against real equipment. Use `tools/bacnet_sim.py`, a local mosquitto or `cargo sim-run`.
- **Watchdog:** the board has an external TPL5010 watchdog on GPIO60, kicked by the engine. Keep the time the service is stopped short. If the watchdog is active, a long stop can reset the board.

## 1. Prerequisites (Windows build host)

| Need | Notes |
|---|---|
| Rust toolchain | Pinned by `rust-toolchain.toml` (1.99.1) |
| Cross environment | Machine-local `arm-env` script (PowerShell or Git Bash), which sets `CC`/`AR` for armv7. The linker is a Zig wrapper targeting glibc 2.24 (`.cargo/config.toml`). |
| `cargo-deb` | For `cargo arm-deb` |
| `shaystack` checkout | Sibling of the repo. The `.deb` bundles 16 lookup tables from it (`crates/sandstar-server/Cargo.toml`, `[package.metadata.deb]`). |
| MSYS2 with `expect` and `rsync` | `tools/installSandstar.sh` runs under MSYS2 bash |
| Connection file for the target | Machine-local and git-ignored. Never print its contents. |

## 2. Pre-flight

1. The branch is merged to `master` and CI on `master` is green.
2. `bash tools/gates.sh` prints all gates green on the commit you will build.
3. Note the short commit hash `<hash>`; it is embedded in the binary and shown by `/api/about`.

## 3. Build and check the package

```bash
source /c/czb/arm-env.sh        # or: . C:\czb\arm-env.ps1  (machine-local path)
cargo arm-build-svm
cargo arm-deb --no-strip
```

- The `.deb` is written under `target/armv7-unknown-linux-gnueabihf/debian/`.
- Check it with `dpkg-deb -I <deb>` (version, maintainer scripts) and `dpkg-deb -c <deb>` (binaries, unit files, `initialize.sh`, 16 tables).

**Package facts that matter for a deploy:**
- **`prerm`** stops `sandstar-engine`.
- **`postinst`:**
  - creates the directories;
  - runs `chown -R eacio:root /home/eacio/sandstar/`, `daemon-reload` and `enable`;
  - removes an old `/etc/systemd/system/sandstar-rust-validate.service` (retired in S-52) unless that unit is running;
  - **starts or restarts the engine itself**. `dpkg -i` alone brings the service back up.
- **`postrm purge` deletes `/var/log/sandstar`.** Never use `dpkg -P` / `--purge` on a device whose logs matter.
- **Conffiles:** `sandstar-engine.service`, `initialize.sh`, `/etc/logrotate.d/sandstar`. If the device copy differs from the packaged one, `dpkg -i` asks what to do. Compare first (§4).
- **Not package-owned** (survive upgrades; must be in the backup):
  - systemd drop-ins under `/etc/systemd/system/sandstar-engine.service.d/` (driver configs, file-root);
  - `/etc/sandstar`;
  - site configuration under `/home/eacio/sandstar/etc/`;
  - any device-only table files.
- **Monitoring scripts in the package (S-52):** `soak-monitor.sh` (run by hand for a soak; checks the `sandstar-engine` unit, `/health` on 8085, RSS, restarts (from changes of the unit start time: systemd 232 has no `NRestarts`) and new `ERROR` lines in the engine log file (the service user cannot read the journal); exit code 1 if any alert) and `health-monitor.sh` (cron, one line every 5 minutes: `OK fault= down= overruns= poll_ms= mem_kb= max_poll_ms=`, or `CRITICAL engine not healthy` / `WARNING diagnostics unreadable`). The C-era scripts (`cutover-to-rust.sh`, `rollback-to-c.sh`, `validate-engines.sh`) and the `sandstar-rust-validate` unit are no longer shipped; an upgrade removes them from the device. They are kept, unused, in `tools/kaldirilanlar/`.

## 4. Inspect the device (read-only)

- Installed version: `dpkg -s sandstar`, `curl -s http://localhost:8085/api/about` (`buildInfo`).
- Service: `systemctl status sandstar-engine`, `systemctl cat sandstar-engine` (shows drop-ins).
- Conffiles: compare `md5sum` of the four conffiles on the device with the files in `etc/` of the commit you build. Decide in advance whether to keep or replace each one that differs.
- Disk space: `df -h /home /var/log`.
- Directories the service reads and writes on request (`SECURITY.md`, hardening): `etc/manifests`, `etc/config` and `etc/kits` under `/home/eacio/sandstar`, and the `/file/*` root if the unit sets one. Another local user who can write into one of them, above it or below it can redirect a SOX or `/file/*` read or write.
  - `namei -l /home/eacio/sandstar/etc/config` (and the others): every part is a directory (`d`, no link) owned by root or by the unit's `User`, with no write bit for group or others.
  - `find /home/eacio/sandstar/etc/manifests /home/eacio/sandstar/etc/config /home/eacio/sandstar/etc/kits -type d -perm /022` prints nothing. (A link below one of them is not a fault: the service refuses to follow it out of the directory.)

## 5. Backup (mandatory, before every deploy)

On the device, create `~/sandstar-backups/<YYYY-MM-DD>_pre-<hash>/` containing:

| File | Content |
|---|---|
| `sandstar-home.tar.gz` | `/home/eacio/sandstar`, with permissions preserved (`tar -cpzf`) |
| `system-files.tar.gz` | The unit files and their drop-in directories, `/etc/sandstar`, `/etc/logrotate.d/sandstar` |
| `ROLLBACK_<installed-version>.deb` | A `.deb` whose binary md5 matches the **installed** binary (find it among earlier packages by md5) |
| `info.txt` | `dpkg -s sandstar`, `/api/about`, `systemctl cat sandstar-engine`, md5 of the installed binaries |
| `SHA256SUMS` | `sha256sum` of every file above |

Then copy the folder to the machine-local backup area on the build host and run `sha256sum -c SHA256SUMS` there. Do not continue until both copies verify.

If the deploy tooling touches any other directory, back that up too. Read every step of the script first.

## 6. Deploy

From MSYS2 bash, in `tools/`:

```bash
./installSandstar.sh <connection-name>
```

The script copies the package, then stops the service, installs it with `dpkg -i` and starts it again. Its output can echo connection details: show only what you need (filter for status lines) and never paste raw output into docs or tickets.

**SSH host key and the sudo password (S-165, R-22).** The script is machine-local and not in git, so check your own copy:
- **Host key:** it should pass `-o StrictHostKeyChecking=accept-new`, not `=no`. A device seen for the first time is accepted; a device whose key has changed stops the deploy. If it stops with `REMOTE HOST IDENTIFICATION HAS CHANGED`, do not turn the check off. Find out why the key changed (re-flashed board, another board on the same address), compare the fingerprint with the one read on the device (`ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub`), and only then drop the old entry with `ssh-keygen -R`.
- **Sudo password:** a command the script types that carries the password (`echo … | sudo -S …`) must start with a space. The device's shell then leaves it out of `~/.bash_history`; this needs `HISTCONTROL` to contain `ignorespace` (`ignoreboth` on the test device). After a deploy, `grep -c 'sudo -S' ~/.bash_history` on the device must print 0.

**Manual equivalent:**
1. Copy the `.deb` to the device.
2. `sudo dpkg -i <deb>`. `prerm` stops the service and `postinst` restarts it.
3. `systemctl status sandstar-engine`.

Do **not** run a recursive `chmod`/`chown` of your own; `postinst` already sets ownership. An extra recursive `chmod -R 755` once broke file permissions on a device.

## 7. Verify

Read the journal soon after the start: it is volatile and holds well under an hour.

1. **Build:** `curl -s http://localhost:8085/api/about` shows the new version with the new `<hash>` (for example `2.11.0+<hash>`).
   - `curl -sf http://localhost:8085/health` must succeed. Since S-21 it returns 503 (and `curl -f` fails) when the engine does not answer within 2 s; `tools/health-monitor.sh` and `tools/soak-monitor.sh` rely on this.
2. **Unit:** `systemctl status sandstar-engine` is `active (running)`. The device's systemd has no `NRestarts` property, so use `systemctl show -p ActiveEnterTimestamp` instead.
3. **`initialize.sh` output** (`journalctl -u sandstar-engine -b`, needs `sudo`): one GPIO60 line: `already exported`, `exported (attempt n)` or `export failed … ; pinmux`. It never fails the start.
4. **Engine log** `/var/log/sandstar/sandstar-engine.log.<UTC-date>`:
   - `tables loaded` with the expected count (17 on device 1-6), and `loaded tables … skipped=0`. From S-56 on, each table that was left out has its own `table not loaded at start-up` error line with the table name and the reason; the service still starts, and a channel whose `database.zinc` row names that table reads as fault and refuses writes of engineering values;
   - a watchdog line saying GPIO60 was opened, or why not (the engine retries for about 5 minutes);
   - no repeated `poll cycle exceeded`;
   - from S-43 on, a stop or restart ends the previous run with `shutdown signal received (SIGTERM)`, `engine stopped … reason="SIGTERM"` and `watchdog: /dev/watchdog closed (magic close)` when `/dev/watchdog` was open. On the first deploy of S-43 the old binary is stopped, so these lines appear from the next restart on. `magic close failed`, `HAL shutdown skipped` or `exiting without waiting for the stuck poll` need a look;
   - from 2.28.0 (S-133), with `--sox`: a stop or restart also logs `SOX: last save at shutdown` with `components` and `tags`, each `unchanged`, `saved` or `failed` (from 2.29.0 `components` can also be `off`, S-136: see the unreadable-file lines below). On the first deploy of S-133 the old binary is stopped, so the line appears from the next restart on. `failed`, `SOX: the server did not end at shutdown; what it had not saved is lost` or `exiting without waiting for the SOX server` need a look: a change made since the last save is not on disk;
   - from 2.30.0 (S-138, S-141), with `--sox`: `SOX: saved user components to disk`, `dyn_slots saved` and `SOX: last save at shutdown` carry `elapsed_ms`. The two files are flushed to the disk before they take their name, so the value is the time the storage needs; the save at shutdown is waited for 3 s, and a value near that needs a look (R-88). On the test device a client's save of the 24 kB component file logged `elapsed_ms=314` (2026-12-24). On the first deploy of 2.30.0 the old binary is stopped, so the shutdown line has the field from the next restart on. `saved file is in place, but its directory could not be flushed to disk` (WARN) is not expected: the save worked, but a power cut may bring back the file of the save before it;
   - from 2.31.0 (S-144): a stop or restart also logs `REST: connections closed at shutdown` with `open` (connections open at that moment; an editor's WebSocket is not counted here, it has its own line since S-149, below) and `waited_ms` (the time shutdown waited for them, at most about 2000). `REST: connections still open at shutdown; not waiting for them` (WARN) means a request did not finish, or a client did not read its answer, within 2 s: note which client was connected. On the first deploy of S-144 the old binary is stopped, so the line appears from the next restart on. On the test device, with no request in flight: `open=0 waited_ms=8` and `open=0 waited_ms=13`;
   - from 2.32.0 (S-149): a stop or restart also logs `REST: WebSocket sessions closed at shutdown` with `open` (sessions on `/live`, `/api/rows` and `/api/ws` open at that moment; `0` with no editor connected) and `waited_ms` (about 1000 when a client did not answer its close frame). An editor that was connected shows close code 1001, reason `server shutting down`, in its console instead of 1006. `REST: WebSocket sessions still open at shutdown; not waiting for them` (WARN) means a session did not end within 2 s. On the first deploy of 2.32.0 the old binary is stopped, so the line (and the 1001 in the editor) appears from the next restart on. On the test device, restarted with the editor and one more `/live` socket connected: `open=2 waited_ms=40`, the socket closed with 1001 and the editor reconnected by itself;
   - on the first deploy of 2.31.0 (S-146), with `--sox`: the XML parser changed (`quick-xml` 0.37 to 0.41), so compare `ManifestDb loaded` `total_types` with the value the previous release logged at its start; it has to be the same. A lower value or `XML parse error in manifest` (WARN) means a kit manifest is read differently. On the test device 2.30.0 and 2.31.0 both logged `total_types=186`, with no parse error;
   - with `--cluster` and no mTLS certificates (the packaged unit): `roxWarp: no mTLS configured, cluster listener disabled` and `cluster listener not started`, so port 7443 is not listening (S-36). With certificates expect `starting mTLS listener`; `mTLS config failed` means the certificate files need fixing.
5. **Warnings:** count ERROR and WARN lines from the start time and compare them with the known types for this device (for example BACnet `comm fault` when a BACnet drop-in is active). Investigate anything new.
   - Expected from 2.14.0: one `control loop input unusable; holding outputs at their last value` line at start-up for a loop whose setpoint is written by a control component (loops run before components, so the setpoint is not written yet in the first cycle; S-75). The loop runs from the next cycle. The same line later, or for another loop, needs a look.
   - Expected from 2.14.0: `SOX: channel bridge held` for a SOX component bridged (`ch<NNNN>`, `ChannelRead`) to a channel that is not `ok` at that moment, and `SOX: channel bridge resumed` when the channel is back (S-76). A bridge that stays held means the component is working from an old value: check the channel. `SOX: channel link held` / `SOX: channel link resumed` are the same for a link drawn from a channel component's `out` slot (S-77).
   - Expected from 2.15.0, only after a reload that removes or adds a virtual channel: one `SOX: channels are no longer in the engine` warning naming the removed channels, and one `SOX: channels have no component` line naming the added ones (they get a component at the next restart).
   - Expected from 2.16.0, only when `dyn_slots.json` has tags on channel components: `dyn_slots: tags on channel components come from a file that did not record their channels` once, at the first start with a version 1 file; `dyn_slots: tags wait for channels the engine does not have` at every start while a tagged channel is not configured.
   - Expected from 2.16.0, only when SOX logic is linked or bridged to an output and one of the sensors it rests on has not read since the start: `SOX: channel write withheld` (source component, channel component) 15 s after the start, and `SOX: channel write is no longer withheld` once the sensor reads. While it is withheld SOX does not write that output: check the sensor named by the `SOX: channel bridge held` / `SOX: channel link held` lines (S-85).
   - Expected from 2.17.0, only where they apply: `SOX: link into a channel component carries nothing` / `SOX: channel bridge carries nothing` (once per link or bridge; the reason is in the line: a slot the engine owns, or a value that is not a finite number, which is never written to the channel), `SOX: output bridge takes the channel's new value; the value it held was not written` when an output changed in the engine while its bridge component held a value SOX could not write (a stall, an unfed input), and `SOX: slot keeps a value from an input that had no reading` after a link or component was removed while its input was unfed (what rests on that slot is not written to a channel until the slot is written or linked again) (S-87).
   - Expected from 2.26.0, only where it applies: `SOX: link carries nothing: the value is not one the target slot's type can hold` (once per link between two components, with `value_type` and `slot_type` as SOX type ids). The link's ends differ in type, or an integer is outside a `byte` or `short` target's range; the target keeps its value and nothing is converted (S-127). On a device whose links all join slots of one type it is not expected: investigate it, because a link that carried before the upgrade has stopped.
   - Not expected, from 2.27.0: `SOX: saved components cannot be read; a copy is kept` at ERROR. The saved component file could not be parsed; the service runs without the user's components, and the file as it was is in `sox_components.json.unreadable` beside it. Do not save from an editor before the copy is taken off the device: the next save writes the file anew (S-129).
   - Expected from 2.29.0 (S-135), with `--sox`: `DASP transport bound` and `SOX/DASP server listening` carry `addr`, `0.0.0.0:1876` with the packaged unit; with `--cluster` the roxWarp lines carry `addr` too (`0.0.0.0:7443`). Another address means `--sox-bind` / `--cluster-bind` or their environment variables are set on the device; a listener whose address is not on the host at start-up logs an ERROR and stays off until a restart.
   - Not expected, from 2.29.0 (S-136, R-86), each at ERROR and each followed by `SOX: failed to load persisted components`: `SOX: saved components cannot be read; the file is kept under another name` (the file's bytes could not be read; it is now `sox_components.json.unreadable`, the service runs without the user's components and saves into a new file), and `SOX: saved components cannot be read and could not be kept; the user's components are not saved in this run, so that the file stays as it is` with `why` (the file is still in place; nothing writes `sox_components.json` until the next restart, a client's save gets `save failed`, and the shutdown line reads `components="off"`). In the second case changes made in an editor are lost at the restart: take `sox_components.json` and `sox_components.json.unreadable` off the device, repair or remove them, then restart. Take `dyn_slots.json` with them: components added in such a run reuse the ids of the ones that did not load and can pick up their tags. While `sox_components.json.unreadable` is on the device every start logs `SOX: a saved component file that could not be read is kept from an earlier start; the components it held are not loaded` at WARN; a restart does not bring a moved file back. A SOX client's file transfer can still replace these files; it is not held back.
   - Not expected, from 2.28.0 (S-132): `SOX: a save of user components has not ended; nothing more is saved until it does` or `dyn_slots: a save has not ended; nothing more is saved until it does` at WARN, with `secs`. A write of `sox_components.json` or `dyn_slots.json` has been on its way to the disk for 30 s or more; changes made meanwhile stay in memory only. Look at the disk (`dmesg`, free space). A client that asks for a save in that state gets `save failed` after 30 s, with `SOX: saving user components failed` at ERROR.
   - Expected from 2.18.0, at INFO, once per component: `SOX: component keeps its state until its inputs have a reading` for a `Tstat`, `Hysteresis`, `SRLatch`, `DlyOn`, `DlyOff`, `Count`, `Ramp` or `UpDn` that rests on an input with no reading since the start. Its output stays at the saved value until that input reads; where the input reads within the first passes the line can still appear once (S-89).
   - Expected from 2.18.0, at INFO, only after someone writes such a slot: `SOX: slot written by the user; it no longer keeps a value from an unfed input` (S-90).
   - Not expected from 2.19.0 on a device without timed SOX components and without the BACnet driver: `SOX: timed component was not evaluated for a long time` (S-92; a `DlyOn`, `DlyOff`, `Ramp` or `UpDn` after a gap of more than an hour) and any line that starts with `BACnet:` (S-93). `GET /api/formats` lists `text/zinc` with `receive` false (S-95).
   - Expected from 2.20.0, once at start-up, on a device with enabled PWM outputs that have no `low`/`high`: `<n> PWM output channel(s) have no low/high range: writes are limited only by the hardware range …` with the channel ids (S-99).
   - From 2.20.0, only where they apply, once per channel until it ends: `write refused: output unchanged` (channel, level, writer and reason: the engine refused a value, e.g. out of range or a channel that cannot be written) followed by `write accepted again`; and `output write failed in the hardware layer: value NOT applied, channel marked Down` followed by `output write reaches the hardware again` (S-101). Either line means an output is not following its writer: check the channel named in it. From 2.21.0 the engine writes a failed output again (10 polls, then every 30 s): at start-up a `output write failed … gpio set direction failed: Permission denied` line followed within seconds by `output write reaches the hardware again` for the same channel is the udev permission delay and is expected (R-79); without the second line the output is not driven.
   - From 2.33.0 (S-151), only where they apply: `priority level holds a value the output cannot take any more` after a reload that changed the range or conversion of a PWM output (one line per level; the reload summary counts them in `errors`), and `priority level dropped: the output cannot take its value; the other levels of the channel stay` when such a level would have become the effective one. Both name the channel, the level, the writer and the value: either correct the configuration and reload, or have the writer write a value the output takes. Neither is expected on a device whose PWM outputs are not written.
   - From 2.21.0, only where they apply: `SOX: nothing feeds the channel any more; the level its bridge wrote is to be released` followed by `SOX: released the level of a channel bridge that is gone` when a `ch<N>` component that wrote an output is deleted or renamed (S-107); and one `SOX: timed component does not step: a slot it computes from is not a number` per `Ramp` or `UpDn` with such a slot, until `SOX: timed component steps again` (S-106). `SOX: saving user components failed` (`ERROR`) or `SOX: failed to save user components, will try again` means the components file cannot be written: check the disk and the file's owner.
   - Not expected, from 2.16.0: `SOX: no channel refresh from the engine` means the engine did not answer the SOX loop for 5 s; all channel components read `Stale` and SOX logic holds its inputs (and, from 2.17.0, writes nothing to a channel) until `SOX: channel refresh resumed` (which gives the length of the stall). One pair around a heavy reload is harmless; repeated pairs, or a warning with no resume line, mean the engine loop is stuck: check `/health` and the poll overruns (S-84).
   - Expected from 2.15.0, at a start after the set of channels changed: one `SOX: saved components were fitted to the channels of this start` warning (moved components, renumbered references, links set aside or back, dropped links), and `sox_components.json.bak` beside the state file (`copy_kept=true` on that line; with `false` the copy could not be written and the state file was left as it was). `SOX: saved links wait for channels the engine does not have` names channels that saved links point to and the engine lacks; it repeats at every start until the channel is configured again or the component is deleted. `SOX: saved links to channel components come from a file that did not record their channels` means links that must be checked and drawn again; it repeats at every start until then.
   - After 2.35.0 (unreleased, S-169), with `--sox`: `SOX: output channel has more than one bridge; only the one with the lowest id writes` at WARN with `comp_id`, `channel_id` and `writer`, once per component that is held back. It needs a saved file with two bridge components for one output (`ch<N>` and `ch_<N>`, or one name twice); the field file has none, so the line is not expected. It is logged again when the writer is another component, and `SOX: output bridge that was held back writes now: the bridge with the lower id is gone` (WARN, `comp_id`, `channel_id`) when a held-back bridge takes over. `SOX: rename refused` and `SOX: add refused` can also carry the reason `OutputBridgeTaken`.
   - After 2.35.0 (unreleased, S-168), with `--sox`, only after a client asks for it: `SOX: rename refused` at INFO with `comp_id` and `reason` (`System` or `Channel`), and `SOX: add refused` with `parent_id` and `reason` (`ChannelParent`). A rename of a system or channel component, or an add below a channel component, was refused; the tree is unchanged and nothing is saved.
   - From 2.33.0 (S-158), with `--sox`, only after a client asks for it: `SOX: delete refused` at INFO with `comp_id` and `reason` (`System`, `Channel` or `HoldsChannel`). A delete request for a system component or a channel component was refused; the component, its links and its tags are unchanged and nothing is saved. On the test device, a delete of a channel component from the editor: the editor showed `cannot delete a channel component` and deleted nothing, the log had one line with `reason=Channel`, and no save followed.
6. **Data:** `curl -s http://localhost:8085/api/status` and spot-read a few channels with `/api/read`.
   - From 2.35.0 (S-166, R-3), with `--sox`, optional: five empty DASP HELLOs sent on the device to UDP 1876 on the loopback address, each from its own port, are each answered with a CHALLENGE (up to 2.34.0 the fifth got `CLOSE(Busy)`). No credentials are needed and no session is opened; the five handshakes are forgotten after 15 s, and the log gets no line for them (a HELLO is logged at `debug`).
   - From 2.34.0 (S-163, R-89): `ls /var/run/sandstar/` shows `sandstar-engine.sock` beside the PID file and `sandstar-cli status` answers without a `note:` line. `/tmp/sandstar-engine.sock` is gone: the old service removes it when it is stopped for the upgrade. One that is still there was left by a service that was killed; nothing removes it, so remove it by hand (`rm /tmp/sandstar-engine.sock`) once the new service answers. A `note: no engine socket at /var/run/sandstar/…; using /tmp/…` from the CLI means there is no socket in the runtime directory. Check `systemctl is-active sandstar-engine` first: systemd removes the directory when the service stops, and the CLI then finds a leftover in `/tmp`. If the service is active, it runs without the unit's `--socket` (a unit dpkg kept, or a drop-in that sets `ExecStart`). The unit's `--socket` takes precedence over a `SANDSTAR_SOCKET` set in a drop-in. On the test device (systemd 232), after the upgrade from 2.33.0: dpkg replaced the unit without asking, the socket was in `/var/run/sandstar/` (mode 660), `/tmp/sandstar-engine.sock` was gone, the log had `IPC listener ready socket=/var/run/sandstar/sandstar-engine.sock`, and `sandstar-cli status` answered with nothing on stderr.
   - From 2.33.0 (S-157): `curl -s -o /dev/null -w '%{http_code}\n' -X POST http://localhost:8085/api/drivers` prints `405` and the same with `-X DELETE` on `/api/drivers/x` prints `404`. The two routes are gone, so the answer does not depend on credentials and nothing changes on the device. On the test device: `405` and `404`, and `GET /api/drivers` listed the same single `localIo` driver before and after.
7. **Reload (optional; an unchanged configuration changes nothing):** `sandstar-cli reload` prints `ok` and exits 0. From 2.12.0 the summary is printed on a second line, so the log is only needed for the first item below. In the engine log:
   - `loaded tables count=<n> skipped=0`;
   - `config reloaded via IPC` with a summary that says `0 modified` for an unchanged configuration (from 2.11.0; 2.10.0 counts the auto-detected sensor channels as modified, 2 on device 1-6);
   - from 2.11.0 the summary ends with what happened to the control loops: `control: unchanged`, `control: reloaded <n> loops, <m> components`, `control: no control file` or `control: disabled`. `control: reloaded` on a file nobody edited needs a look: in 2.11.0 every loop restarted from its initial state. From 2.12.0 the summary adds `(state kept: <a> loops, <b> components)`; a loop or component that is not counted there restarted, and the log names it (`control definition changed, state starts fresh`). `; released <k> control outputs` at the end means the file no longer writes k outputs it wrote before (a removed loop, a dropped output channel, another write level) and their priority levels were released (`released the level of a removed control output channel=<id> level=<n>`); expect it only after such an edit. `(<n> output writes failed)` or `; could not release <m> control outputs` in the reply needs a look at the `WARN` lines that name the channel and level.
   - The channel status counts are the same before and after, and the service did not restart.
8. **Next day:** confirm that log pruning kept at most 14 dated files in `/var/log/sandstar/`.

## 7a. Turning REST auth on or off

The packaged unit starts with no auth. Auth is a device-local setting: an
`EnvironmentFile` drop-in, so the password is not in the unit file or in
`systemctl show`. Needs explicit approval (new kind of device write). Back up
`/etc/systemd/system/sandstar-engine.service.d` and `/etc/sandstar` first.

1. `/etc/sandstar/auth.env`, owner `root:root`, mode `0600` (write it with
   `umask 077`; never print it):
   - `SANDSTAR_AUTH_USER=<user>` and `SANDSTAR_AUTH_PASS=<password>`: SCRAM login (editor);
   - optional `SANDSTAR_AUTH_TOKEN=<token>`: bearer for scripts;
   - `SANDSTAR_WS_ALLOWED_ORIGINS=<origin>[,...]`: page origins allowed besides
     the device itself, e.g. the editor dev server `http://localhost:8091`.
2. `/etc/systemd/system/sandstar-engine.service.d/auth.conf` (0644):
   `[Service]` / `EnvironmentFile=/etc/sandstar/auth.env`.
3. `systemctl daemon-reload && systemctl restart sandstar-engine`.
4. Verify on the device (no credentials, no real write):
   - `/api/about`, `/api/read`, `/health`, `/api/cluster/status`: 200;
   - `POST /api/pointWrite`, `HEAD /live/sedonaState`, `GET /api/sox/tree`,
     `PUT /file/x`: 401;
   - log: one `SCRAM-SHA-256 auth configured` line, no new ERROR;
   - `systemctl show sandstar-engine -p Environment` does not contain the password;
   - the editor logs in (`bash tools/editor-dev.sh`) and loads the tree.
5. Off: remove both files, `daemon-reload`, restart.

Clients that write without credentials get 401 once auth is on. Reads listed
above stay open. `health-monitor.sh` (cron) only reads `/health` and
`/api/diagnostics`.

## 8. Rollback

Rolling back is a write outside the deploy scope and needs its own approval.

1. `sudo dpkg -i ~/sandstar-backups/<folder>/ROLLBACK_<version>.deb`. `postinst` restarts the service.
2. If permissions or site files were damaged, restore them from `sandstar-home.tar.gz` (`sudo tar -xpzf … -C /`) and, if needed, `system-files.tar.gz`. Then run `sudo systemctl daemon-reload` and restart the service.
3. Verify as in §7.

## 9. After the deploy

- Record the deploy in the internal progress notes: the package hash, the backup folder name and the verification evidence (log lines, `/api/about`).
- A risk or fix moves to "on device" only after the deploy, and to "verified in the field" only with evidence from the device.
- Schedule any next-day checks (log pruning, watchdog behaviour).

## Reference: paths on the device

| Path | What |
|---|---|
| `/home/eacio/sandstar/bin/` | `sandstar-engine-server`, `sandstar-cli` |
| `/home/eacio/sandstar/etc/EacIo/` | Config directory (`--config-dir`) |
| `/home/eacio/sandstar/etc/config/` | Lookup tables, and the state the server writes: `sox_components.json` (components added over SOX) and `dyn_slots.json` (dynamic tags). See the note below |
| `/home/eacio/sandstar/etc/init/initialize.sh` | `ExecStartPre` hardware init (conffile) |
| `/etc/systemd/system/sandstar-engine.service` | Unit (conffile); drop-ins in `sandstar-engine.service.d/` |
| `/var/log/sandstar/sandstar-engine.log.YYYY-MM-DD` | Daily engine log, newest 14 kept |
| `/var/run/sandstar/sandstar-engine.pid` | PID file |
| `/var/run/sandstar/sandstar-engine.sock` | CLI IPC socket, from the unit's `--socket` (from 2.34.0, S-163; up to 2.33.0 it was `/tmp/sandstar-engine.sock`, the server's default, which a server started by hand still uses) |

**The state directory is not the config directory** (decision 2026-12-03, R-19). `--config-dir` names where `database.zinc`, `tables.csv`, `control.toml` and `alerts.json` are read. The two state files do not follow it:
- `sox_components.json`: `SANDSTAR_SOX_PERSIST_PATH` if set, else `/home/eacio/sandstar/etc/config/sox_components.json` when that directory exists, else the working directory.
- `dyn_slots.json`: `$SANDSTAR_CONFIG_DIR/dyn_slots.json` if the variable is set, else `/home/eacio/sandstar/etc/config/dyn_slots.json`.
- `dyn_slots.json.bak` (from 2.16.0): the version 1 tag file as it was, written once before the file is first rewritten as version 2 (tags of channel components by channel id, R-68). Include it in the backup. `dyn_slots.json.corrupt` is a tag file that could not be read at a start, kept before the store wrote over it (the log has `dyn_slots: corrupt persistence file`). On a rollback to 2.15.0 or earlier restore `dyn_slots.json` from the backup: an older version drops the channel tags of a version 2 file at its next save.
- `sox_components.json.bak` (from 2.15.0): written beside `sox_components.json` when a start had to change saved component ids to fit the channels (R-66, R-67). It is the file as it was before that start; the copy before it is kept as `sox_components.json.bak.1`. Include both in the backup.

The unit passes `--config-dir` as a flag and sets neither variable, so both files live in `etc/config/`. `SANDSTAR_CONFIG_DIR` is also the environment form of `--config-dir`: setting it in the unit or a drop-in would move where `dyn_slots.json` is looked for and leave the existing file behind. Use the flag. A backup must include `etc/config/`.
