# BACnet/IP Setup Guide

> **Status (2026-11-18)**: verified against `master` `b48484b`. Config fields, defaults (port 47808, discovery 2 s, COV renewal 240 s, foreign-device TTL 300 s, COV cache 600 s), write level 16 / 30 s and the log strings in §5 match the code. Corrections:
> - `GET /api/drivers` also returns `pollMode` per driver (fields: `id`, `driverType`, `status`, `pollMode`, `pollBuckets`, `pollPoints`).
> - `GET /api/drivers/{id}/learn` returns `{"driverId": …, "points": [...]}`, not a bare list.
> - The renewal log line is `COV subscription renewed` (no "BACnet" prefix). A write to a missing channel logs `BACnet engine write_channel failed — is point_id a configured virtual channel?` with `error=channel N not found`.
> - Logs: on the field device the systemd journal needs `sudo` and keeps well under an hour. The durable log is `/var/log/sandstar/sandstar-engine.log.YYYY-MM-DD` (newest 14 kept); read it instead of `journalctl` for anything older.
> - A systemd drop-in that sets `SANDSTAR_BACNET_CONFIGS` is not owned by the `.deb`; include it in the pre-deploy backup ([DEPLOYMENT_CHECKLIST.md](DEPLOYMENT_CHECKLIST.md)).
> - Known gaps: COV subscriptions never start in production (no production caller of `add_watch`; values arrive by the 5 s poll); a driver can be added only through `SANDSTAR_BACNET_CONFIGS` at startup (the REST create route was removed after 2.32.0, S-157); discovery through a BBMD finds no device that announces itself by broadcast (§4); the I-Ams received while the driver opens decide the device addresses, unchecked (the last one for a device wins). Since S-93 (R-34) a reply is taken only from the address its request went to and a COV notification only if it matches a subscription (§6). Since S-24 (R-5) a BVLL frame whose length field is below the 4-byte header is dropped as malformed instead of panicking; frames shorter than 4 bytes or with a length beyond the buffer were already dropped.

Sandstar v2.6.0+ supports BACnet/IP as a network driver: discovery (Who-Is / I-Am), ReadProperty, WriteProperty, ReadPropertyMultiple batching, SubscribeCOV notifications with 240s renewal, and BBMD foreign-device registration for multi-subnet deployments.

This guide covers:
1. Enabling the driver
2. Configuring points via `SANDSTAR_BACNET_CONFIGS`
3. Firewall requirements
4. BBMD (multi-subnet) setup
5. Verification
6. Troubleshooting

---

## 1. Enabling the driver

The BACnet driver is compiled into every Sandstar build. It is **quiescent** until you set the `SANDSTAR_BACNET_CONFIGS` environment variable via a systemd drop-in.

### Create the env file

```bash
sudo mkdir -p /etc/sandstar
sudo tee /etc/sandstar/bacnet.env > /dev/null <<'EOF'
SANDSTAR_BACNET_CONFIGS=[{"id":"bacnet-local","broadcast":"192.168.1.255","port":47808,"objects":[]}]
EOF
sudo chmod 644 /etc/sandstar/bacnet.env
```

Adjust the broadcast address to match your subnet (e.g. `10.0.0.255`). The port should stay at `47808` (BACnet default `0xBAC0`).

### Create the systemd drop-in

```bash
sudo mkdir -p /etc/systemd/system/sandstar-engine.service.d
sudo tee /etc/systemd/system/sandstar-engine.service.d/bacnet.conf > /dev/null <<'EOF'
[Service]
EnvironmentFile=-/etc/sandstar/bacnet.env
EOF
sudo systemctl daemon-reload
sudo systemctl restart sandstar-engine.service
```

The `-` prefix on `EnvironmentFile` makes it optional — if the file disappears the service still starts.

---

## 2. Configuring points

Each entry in `SANDSTAR_BACNET_CONFIGS` is a JSON object describing one BACnet driver instance. Most deployments only need one.

### Schema

```json
[
  {
    "id": "bacnet-local",
    "broadcast": "192.168.1.255",
    "port": 47808,
    "bbmd": null,
    "objects": [
      {
        "point_id": 3001,
        "device_id": 12345,
        "object_type": 0,
        "instance": 0,
        "unit": "degF",
        "scale": 1.0,
        "offset": 0.0
      }
    ]
  }
]
```

### Fields

| Field | Type | Required | Notes |
|---|---|---|---|
| `id` | string | yes | Unique per driver instance; shown in `/api/drivers`. |
| `broadcast` | string | no | Broadcast address for Who-Is. Default `255.255.255.255`. |
| `port` | u16 | no | UDP port. Default `47808`. |
| `bbmd` | string | no | `"host:port"` of a BBMD for multi-subnet discovery. See §4. |
| `objects` | array | yes | Points to poll. Can be empty; driver still does discovery. |

### `objects[]` fields

| Field | Type | Notes |
|---|---|---|
| `point_id` | u32 | Sandstar channel ID. Must match a channel in `points.csv`. |
| `device_id` | u32 | BACnet device instance number. |
| `object_type` | u16 | `0`=AI, `1`=AO, `2`=AV, `3`=BI, `4`=BO, `5`=BV. |
| `instance` | u32 | BACnet object instance number on that device. |
| `unit` | string? | Engineering unit label (informational). |
| `scale` | f64? | Multiplicative scale. Default `1.0`. |
| `offset` | f64? | Additive offset. Default `0.0`. |

The value flow is: **raw device value → × scale → + offset → Sandstar channel**. For write, the inverse is applied: **Sandstar value → − offset → ÷ scale → device**.

### What happens after config

On startup, for each driver:
1. The driver registers with the async driver actor.
2. UDP socket is bound to port 47808, broadcast is enabled.
3. (If `bbmd` is set) Foreign-device registration is attempted with 300s TTL.
4. Who-Is broadcast is sent. I-Am responses are collected for 2 seconds.
5. Every `point_id` in `objects[]` is registered with the actor and added to a 5-second poll bucket.
6. `sync_cur()` fires every 5s, using RPM when multiple points share a device.

Once `/api/drivers` shows `status: "Ok"` and `pollPoints > 0`, the driver is live.

---

## 3. Firewall requirements

BACnet uses UDP 47808. Broadcast Who-Is goes out, unicast I-Am and all reads/writes come back. Most systems' default firewalls drop inbound UDP.

### Linux (firewalld)

```bash
sudo firewall-cmd --permanent --zone=public --add-port=47808/udp
sudo firewall-cmd --reload
```

**Why this matters:** firewalld's stateful tracking records outbound flows, but when Sandstar sends Who-Is to the broadcast address (`192.168.1.255:47808`), the I-Am reply comes from a **different source** (`<dev-host>:47808`). Conntrack treats it as unrelated and the default REJECT rule drops it. Without an explicit allow rule, **discovery silently fails** — the driver's `collect_i_am` never sees any packets.

### Linux (iptables)

```bash
sudo iptables -I INPUT -p udp --dport 47808 -j ACCEPT
```

### Windows (PowerShell, elevated)

```powershell
netsh advfirewall firewall add rule name="BACnet UDP 47808" dir=in action=allow protocol=UDP localport=47808
```

---

## 4. BBMD setup (multi-subnet)

BACnet broadcasts only cross switches, not routers. If your BACnet devices are on a different subnet, register Sandstar as a **foreign device** with a BBMD that bridges the segments.

```json
{
  "id": "bacnet-remote",
  "bbmd": "192.0.2.1:47808",
  "broadcast": "192.168.1.255",
  "port": 47808,
  "objects": [ ... ]
}
```

On startup Sandstar will:
1. Send `Register-Foreign-Device` to the BBMD with 300s TTL.
2. Send Who-Is **both** locally AND via `Distribute-Broadcast-To-Network` through the BBMD.

Registration failure is **non-fatal** — the driver falls back to local-broadcast only and logs a warning.

> **Known gap (found 2026-12-07 by reading the code, not tried against a BBMD; R-71).** Registration and the Who-Is through the BBMD work as described, but the answers mostly do not arrive in a form Sandstar reads. A device on the other subnet normally sends its I-Am as a broadcast, and the BBMD passes a broadcast on to a foreign device as a `Forwarded-NPDU` (BVLL function `0x04`), which carries the sender's address in six bytes before the NPDU. `decode_packet` does not look at the BVLL function and reads those bytes as the NPDU, so the frame is dropped as malformed (`BACnet: dropped malformed frame` with `NPDU version <n> != 1` in its `error` field). Only a device that sends its I-Am straight to Sandstar's address is discovered. Until this is fixed, expect `Discovery finds zero devices` (§6) for devices behind a BBMD, with one malformed-frame warning a minute while they answer.

---

## 5. Verification

### Driver status

```bash
curl -s http://localhost:8085/api/drivers | jq .
```

Expect:
```json
[{
  "driverType": "bacnet",
  "id": "bacnet-local",
  "pollBuckets": 1,
  "pollPoints": <your object count>,
  "status": "Ok"
}]
```

- `status: "Pending"` → open() hasn't run or failed silently
- `pollPoints: 0` → you configured zero objects, or registration failed

### Discovered devices

```bash
# With auth configured, add: -H "Authorization: Bearer $TOKEN" (S-114)
curl -s http://localhost:8085/api/drivers/bacnet-local/learn | jq .
```

Returns all objects from all discovered devices (traverses Device.ObjectList + ObjectName for each). Empty response = no devices responded to Who-Is.

### Live values

**v2.7.0+ — fully wired end-to-end.**

```bash
curl -s "http://localhost:8085/api/read?id=102"
# [{"channel":102,"cur":72.5,"raw":72.5,"status":"Ok"}]
```

Replace `102` with your configured `point_id`. Values appear ~5s after a successful discovery, and refresh every 5s.

**Important: the `point_id` in `SANDSTAR_BACNET_CONFIGS` must correspond to an existing VirtualAnalog channel** defined in `database.zinc` / `points.csv`. The driver does NOT auto-create channels — writes to non-existent channels fail with `channel N not found` (logged as WARN).

To add a new BACnet-backed channel, define a VirtualAnalog entry in `database.zinc`:

```zinc
// In database.zinc:
id,dis,point,virtual,kind,unit
102,"Test Writable",M,M,Number,"°F"
```

BACnet writes use priority **16** (lowest — automatically relinquished) so operator manual writes at lower levels always take precedence. Write duration is 30s; the value expires if the driver stops polling. Use this to detect driver outages: a channel whose `cur` hasn't changed in >30s indicates either the device is offline or the driver stopped.

### Logs

```bash
sudo journalctl -u sandstar-engine.service -f | grep -iE 'bacnet'
```

Key log lines to look for:
- `BACnet driver registered driver=bacnet-local` — config loaded
- `BACnet poll bucket added (5s interval) driver=... points=N` — points enrolled
- `BACnet discovery: RX from=... bytes=...` — receiving Who-Is/I-Am traffic
- `BACnet discovery: decoded I-Am device=<id>` — a device answered
- `BACnet discovery complete devices=<n>` — final count of the discovery in `open()`
- `BACnet devices not found, Who-Is sent missing=N first=<id> next_in_secs=S` — a configured device did not answer; at the end of a poll a Who-Is goes out without waiting, first after 30 s, then 60 s, 120 s, … at most every 10 min, until every configured device is found. A Who-Is that could not be sent (`bacnet who-is send failed`) is tried again after 30 s (S-49)
- `BACnet device discovered device=<id>` — a configured device that was missing answered a later Who-Is; its points are read from then on. I-Am packets from unconfigured devices, or for a device already known, are ignored (`debug`); a known device's address is not replaced
- `BACnet poll tick task spawned (5s interval)` — tick task alive
- `BACnet poll tick complete ok=N err=0` — when the counts differ from the previous tick: `warn` if any point failed, otherwise `info`; repeated counts at `debug` (S-49)
- `BACnet sync_cur failed driver=... point_id=... error=...` — per-point failure, at `warn` when it starts or the error changes; repeats are `debug` (`sync_cur failed (repeat)`)
- `BACnet point recovered driver=... point_id=...` — a failing point reads again
- `BACnet device not responding; its points are not read until the retry device=<id> retry_in_secs=30` — a request to the device timed out (4 attempts × 3 s). Its points then fail at once with `BACnet device <id> not responding` instead of each waiting 12 s; no point-by-point fallback after a timed-out ReadPropertyMultiple. The device is tried again after 30 s, then 60 s, 120 s, … at most every 5 min; COV renewals and subscriptions to it wait for the retry too. Writes are always sent; a timed-out write reports `… not responding (the write may have been applied)` and restarts the wait without lengthening it. An I-Am from the device's known address ends the wait early (`BACnet device announced itself; trying it again`) (S-50)
- `BACnet device responding again device=<id>` — the device answered a retry; reads go back to every poll
- `BACnet poll: points still failing points=N for_secs=S` — `warn` every 10 min while points keep failing
- `BACnet COV subscribed process_id=<id>` — COV active
- `BACnet COV subscription renewed` — lifetime renewal working
- `BACnet: reply from an unexpected address ignored from=<addr> expected=<addr>` — `warn`, at most once a minute: an answer with the invoke ID of a waiting request came from an address other than the device's. See §6.
- `BACnet: COV notification that matches no subscription ignored` — `warn`, at most once a minute: a notification whose process ID, object, device or source address is not that of a subscription. See §6.

---

## 6. Troubleshooting

### `pollPoints=0` but I configured objects

The `objects[]` array in your JSON is empty, or JSON parse failed. Check:

```bash
sudo journalctl -u sandstar-engine.service --since '5 min ago' | grep -i SANDSTAR_BACNET_CONFIGS
```

If you see `failed to parse JSON`, fix the syntax. Test with `jq`:

```bash
grep SANDSTAR_BACNET_CONFIGS /etc/sandstar/bacnet.env | cut -d= -f2- | jq .
```

### `status: "Pending"` stays that way

`open()` never completed. Causes:
- UDP port 47808 already in use. `sudo ss -ulnp | grep 47808`
- JSON parse failed (see above)

### Discovery finds zero devices even though I have BACnet hardware

**First check the firewall** (§3). This is the #1 cause.

Then verify:
- Sandstar's broadcast reaches the device's subnet (same L2 segment, or BBMD configured).
- The device actually supports BACnet/IP (not MS/TP).
- The device is powered and on the network: `ping <device-ip>`.

Run the `tools/bacnet_sim.py` simulator on another machine on the same segment to verify the network path independently of vendor-specific quirks.

### Per-point errors in `/read`

If `sync_cur` succeeds for some points and fails for others:
- `CommFault("bacnet device N not in registry")` — configured `device_id` didn't respond to Who-Is. Check the device is online.
- `RemoteStatus("BACnet error class=2 code=31")` — device returned an Error PDU. `class=2 code=31` = write-access-denied (wrong property, read-only object, etc.).

### `/read` returns wrong value (not what the BACnet device reports)

The channel has a higher-priority writer overriding our level-16 BACnet write. Check the priority array:

```bash
curl -s 'http://localhost:8085/api/pointWrite?id=<channel>&channel=<channel>'
```

If a SOX/HVAC control component is writing at level 1-15, its value wins. Either pick a different channel for BACnet, or reconfigure the SOX logic.

Relevant log line: `BACnet sync_cur -> write_channel driver=X point_id=N value=V` shows the value we're pushing. If `cur` doesn't match, something else is writing at higher priority.

### `channel N not found` in logs

The `point_id` in your BACnet config doesn't correspond to a defined channel. Add a VirtualAnalog entry to `database.zinc` (see "Live values" section above) and restart the service.

### COV notifications not updating the cache

- Check the driver issued SubscribeCOV: log line `BACnet COV subscribed`.
- On a firewalld host you also need the firewalld rule (§3) — COV notifications arrive as unsolicited UDP with a source IP that doesn't match any outbound conntrack entry.
- COV cache entries expire after 600s. If the device isn't pushing notifications, the cache stays stale. `sync_cur` falls back to polling.
- A notification is stored only if it matches a subscription: the process ID Sandstar issued, the object, the device instance, and the address the device was discovered at. `BACnet: COV notification that matches no subscription ignored` means one did not; the fields of the line say which device and object it named.

### Points time out and the log says `reply from an unexpected address ignored`

Sandstar takes an answer only from the address and port the request went to, which is where the device's I-Am came from. A device that answers from another interface or port, or sits behind NAT, is not read.

- Compare `from` and `expected` in the log line with the device's network settings.
- A device behind a BACnet router is fine: its I-Am and its answers both come from the router's address.
- If neither address belongs to the device, something else on the network is answering BACnet requests.

This check is not authentication. BACnet/IP has none: a node on the same network that forges the source address is not stopped, and neither is one that answers the Who-Is as the device while the driver opens (the last I-Am received then decides the device's address). Keep BACnet devices on a network of their own.

---

## File reference

| Path | Purpose |
|---|---|
| `/etc/sandstar/bacnet.env` | `SANDSTAR_BACNET_CONFIGS` JSON |
| `/etc/systemd/system/sandstar-engine.service.d/bacnet.conf` | Loads the env file |
| `tools/bacnet_sim.py` | Hand-crafted BACnet/IP device simulator for testing |

## See also

- [`IMPLEMENTATION_PLAN_FILTER_AND_BACNET.md`](IMPLEMENTATION_PLAN_FILTER_AND_BACNET.md) — implementation phases B1-B10, B8.1, B8.2
- ASHRAE 135 — BACnet protocol spec
