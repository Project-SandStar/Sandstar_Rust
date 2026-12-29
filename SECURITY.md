# Security policy

## Supported versions

Sandstar is deployed as a single-binary `.deb` to embedded BeagleBone devices. Security fixes are applied to the latest released minor version; older versions may remain running on production hardware but are not patched in-place — upgrade is the supported recovery path.

| Version | Supported |
|---------|-----------|
| 2.35.x  | ✅ Latest; all security fixes land here |
| 2.0.x – 2.34.x | ❌ No backports; upgrade to 2.35.x (2.10.0 carries the auth, input-validation and secret-handling fixes; see `CHANGELOG.md`) |
| 1.x     | ❌ End of life (pre-`csrc/` removal) |

## What counts as a security issue

- Remote code execution, memory-safety bugs in the shipped Rust binary, or ways to bypass the auth middleware without valid credentials
- Denial-of-service attacks that the existing rate limiter does not mitigate (the documented limit is 100 req/s by default)
- Information disclosure (config leakage, cross-tenant data bleed, timing attacks on the SCRAM challenge)
- Network-side protocol attacks (SOX/DASP, roxWarp, BACnet/IP, MQTT) that lead to priority-array override, actuator drive, or credential exposure
- Privilege escalation through the installed systemd unit or the deploy script

Issues in **research code** (not yet deployed, marked "Not started" or `#[ignore]` in the roadmap) are welcome bug reports but are not treated as security issues until the code reaches production.

## Reporting

Open a GitHub issue on <https://github.com/Project-SandStar/Sandstar_Rust> and tag it `security`. For issues that should not be public until a fix ships, contact the repository maintainer directly; issues are acknowledged within a few business days and an initial assessment is shared within a week.

Please include:

- Affected version (output of `/api/about` or `dpkg -l | grep sandstar` on the device)
- Reproduction steps or PoC
- What access level is assumed (network-adjacent, local LAN, authenticated user, unauthenticated)
- Your expected impact

## Response

1. Acknowledge — within a few business days.
2. Triage — we reproduce and classify severity (informational / low / medium / high / critical).
3. Fix — for accepted issues, a patch lands on master with a CHANGELOG entry. Timing depends on severity: critical issues typically patched within a week, lower-severity fixes folded into the next minor release.
4. Credit — with your permission, the reporter is credited in the CHANGELOG entry.

## Hardening defaults (production baseline)

Every deployment should at minimum:

- Run with `--http-bind 127.0.0.1` (default) behind a reverse proxy; expose HTTP externally only when TLS + auth are configured.
- Set `--auth-token` **or** `--auth-user`/`--auth-pass` (SCRAM). Bearer-only is accepted but SCRAM is preferred on modern deployments.
- Leave `--rate-limit` at the default 100 req/s unless there is a specific reason to widen it.
- For cluster nodes: populate `ClusterConfig.{cert_path, key_path, ca_path}` to require mTLS. Plain WS cluster traffic is allowed only for local-testing setups.
- Keep the directories the service reads and writes on request out of the reach of other local users: the `/file/*` root if one is set, the SOX write directories `/home/eacio/sandstar/etc/manifests` and `/home/eacio/sandstar/etc/config`, and `/home/eacio/sandstar/etc/kits`, which SOX reads from. For each of them:
  - the directory is a real directory, not a link, owned by the service user;
  - neither it, nor any directory above it up to `/`, nor any directory below it has a write bit for group or others.

  A request's path is checked (no `..`, no link out of the directory) before the file is opened, and both steps go by path. A local user who can write into one of these directories, into one below it or into one above it can put a link in the place of a part of the path, between the two steps or before them, and have the service read or write elsewhere. This is accepted rather than closed (the device's kernel, 4.9, has no `openat2`); a directory that every user can write into, such as `/tmp`, is therefore never in a write list.
- Keep the engine's IPC socket in a directory only the service can write into. The socket takes commands (channel writes, reload, shutdown) from whoever can open it, with no credentials; the installed unit puts it in `/var/run/sandstar` (`--socket`), mode 660. A server started without `--socket` listens at `/tmp/sandstar-engine.sock`: in a directory every local user can write into, a file put at that name by another user stops the server from starting.
- Give SOX (`--sox`, UDP 1876) its own credentials (`--sox-user`, `--sox-pass`) and, where the editor reaches the device over one interface, bind it there (`--sox-bind`). Both have defaults that are public, and the installed unit sets neither. The handshake holds up against packets from senders that never log in (4 authenticated sessions, 8 waiting handshakes, KEEPALIVE and CLOSE only from the session's address; from 2.35.0, S-166), but DASP carries no authentication per packet: a sender that can forge a client's address and port can end that client's session or cancel its handshake, and a fast flood of HELLOs from many addresses can still keep a new client from logging in.
- Keep `dpkg` updated to apply the latest minor version.

See `README.md` §"Security" for the full list of middleware in force.

## Cryptography notes

- TLS: `rustls` 0.23 with the `ring` provider.
- SCRAM: RFC 5802 with SHA-256 + PBKDF2 (default iteration count in `auth.rs`; configurable per-user).
- No OpenSSL link. The production binary is statically linked (no `.so` dependencies); see `ldd /home/eacio/sandstar/bin/sandstar-engine-server` on a deployed device — "not a dynamic executable".

## What's not in scope

- Physical security of the BeagleBone (local serial console, bootloader tampering).
- Supply-chain security of the build host itself (`cargo audit` runs in CI in warning mode since S-116: an advisory that is not listed in `.cargo/audit.toml` gives a warning on the run and does not fail it; the accepted advisories and the reason for each are in that file and in `CHANGELOG.md`).
- Denial-of-service via saturating the serial/I2C/GPIO hardware at the electrical layer.
