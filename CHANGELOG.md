# Changelog

All notable changes per minor version. Patch-level commits within a version (build fixes, doc tweaks) are rolled up.

Format loosely follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
This project uses a single workspace version — bumps apply to every crate.

---

## [Unreleased]

## [2.36.0] — 2026-12-30

### Fixed
- **An output channel has one bridge** (R-18, S-169). A user component named `ch<N>` or `ch_<N>` is the bridge to output N. Two components could be bridges to one output (the same name twice, or one of each form); which of them drove the output depended on the order of a hash map and could differ from one start to the next, and the engine's value of the output went back to one of them only (never to a `ch_<N>` bridge). Now a rename or an add whose name would make a second bridge to an output is refused and changes nothing (REST 403, `/api/rows` `FORBIDDEN`, `/live` error envelope, SOX error; reason `another component is already the bridge to this output channel`). A file saved earlier that holds two still loads: the bridge with the lowest id writes, the other does not, and `SOX: output channel has more than one bridge; only the one with the lowest id writes` is logged once at WARN. When the bridge that writes is deleted or renamed away, the one that was held back writes the value it held, and `SOX: output bridge that was held back writes now` is logged at WARN. The engine's value goes back to the bridge that writes, under either name: a single `ch_<N>` bridge to an output now follows the engine's value as a `ch<N>` bridge always did. A component with no value slot (a folder) that carries a bridge name is not a bridge to an output. Bridges to inputs are not limited. Not covered: while a channel is absent from the engine's list or is not an output (after a reload), a second bridge name for it is accepted; if it comes back as an output, the lowest id writes and the WARN is logged. Clients affected: the Sedona editor, the built-in editor page and SOX clients get an error for such a name.
- **A system or channel component can no longer be renamed, and nothing can be added below a channel component** (R-18, S-168). A save holds the user's components only; the system components and the components that stand for engine channels are built again at every start. A rename of one of them was answered as done and was gone after the next start. A channel component renamed to the name of an output bridge (`ch<N>`) also took the bridge's place in the name index, and the bridge stopped following the engine's value of that output until the next start. Both requests are now refused and change nothing, with the answers a refused delete gives (`/live`: error envelope with the reason in `cause`; `/api/rows`: `FORBIDDEN`; REST: 403; SOX: error). A component added below a channel component is refused the same way: it moved with the channel's id at a later start and went to the control folder when the channel was gone. A saved file that already holds such a component loads as before.
  - Over UDP SOX, an add that was refused (for this reason or for a bad name) was still followed by a tree event for the parent, and the first bytes of the reason were read as the id of the new component. The events are now sent only after an add that was done.
  - Clients: the Sedona editor and a SOX client (Workbench) that rename a system or channel component, or add below a channel component, now get an error where they got a success. User components are renamed and added as before, also below a user component that hangs below a channel component.

## [2.35.0] — 2026-12-29

### Security
- **SOX/DASP handshake: packets from someone who never logs in can no longer keep clients out or end their sessions** (R-3, S-166). The wire format is unchanged.
  - The limit of 4 sessions counts authenticated sessions only. A HELLO that was never followed by a login used to hold one of the four places for 60 s, so four packets closed SOX to everyone. Handshakes now wait in their own table (8 places, 15 s from the HELLO, a KEEPALIVE does not extend it); when it is full, a new HELLO takes the place of the one that has waited longest.
  - A KEEPALIVE or CLOSE is acted on only when it comes from the session's own address. Session ids are handed out in sequence, and a CLOSE from any address used to end the session it named.
  - A HELLO from an address that holds a session no longer ends that session. The new session takes its place when it has logged in.
  - The login digest is compared without stopping at the first wrong byte. An AUTHENTICATE with a wrong digest for a session that is already open is ignored; it used to end the session.
  - The SOX loop takes up to 16 packets a round whatever they are. A handshake step, a keepalive or a close used to end the round, and a round ends in a 10 ms wait, so such packets were handled about a hundred a second and a client's login queued behind other people's HELLOs.
  - A session that the client closes, or that is replaced, gives up its subscriptions; they used to stay.
  - A HELLO is logged at `debug`, not `info`. A refused HELLO, a refused login, a handshake pushed out of a full table, a failed login, a HELLO of another DASP version and a socket error write one `warn` of their kind per 10 s with the number held back. Each of them used to write a line per packet.
  - A session that times out is released in one step; a session that crossed the limit between the two steps kept its subscriptions.
  - Still open: DASP has no authentication per packet, so a sender that forges a client's address and port can still end that client's session or cancel its handshake, and a flood of HELLOs from many addresses, faster than the loop takes them, can still push a client's handshake out before its login arrives. The default SOX credentials are unchanged.

## [2.34.0] — 2026-12-27

### Changed
- **The installed service keeps its IPC socket in its runtime directory** (R-89, S-163). The unit now passes `--socket /var/run/sandstar/sandstar-engine.sock`, beside the PID file; it was the server's default, `/tmp/sandstar-engine.sock`. Every local user can write into `/tmp`: a file put at that name before the service started could not be removed by the service, the bind failed and the service did not start. `/var/run/sandstar` is made by systemd for the service (`RuntimeDirectory`) and only the service user can write into it. The server's own default is unchanged, for a server started by hand. The flag in the unit takes precedence over a `SANDSTAR_SOCKET` set in a drop-in.
- **`sandstar-cli` looks for the engine at `/var/run/sandstar/sandstar-engine.sock` first** and takes `/tmp/sandstar-engine.sock` only when there is no socket there, saying so on stderr (`note: no engine socket at …; using …`). `--socket` is used as given. With the service running, a server started by hand beside it is reached only with `--socket /tmp/sandstar-engine.sock`; before, it was the service's socket that such a server took over. A script that names the socket in `/tmp` itself has to be changed to the new path, or to no `--socket` at all.
- A file at the socket path that cannot be removed is now logged (`IPC: cannot remove what is at the socket path`, WARN) before the bind fails; the bind's own error only says that the address is in use.
- **`/tmp` is no longer a place SOX can write to** (R-15, S-162). A SOX `fileOpen` put, `fileClose` and `fileRename` took `/tmp` beside `etc/manifests` and `etc/config`. Every local user can write into `/tmp`, which is what swapping a directory for a link between the check of a path and its use needs, and the engine's IPC socket (`/tmp/sandstar-engine.sock` by default) is there: an authenticated SOX session could write over it and cut `sandstar-cli` off until the next restart. A put or a rename with a target under `/tmp` is now answered `invalid path`; no client that writes there is known. Off Linux the temp directory is still taken, for development.
- **The directories the service reads and writes on request must be out of the reach of other local users** (R-15, accepted). The `/file/*` root, the SOX write directories and `etc/kits` are checked before the file is opened, by path; a local process that can write into such a directory, into one below it or into one above it can put a link in the place of a part of the path and have the service read or write elsewhere. With `/tmp` out of the write list and these directories as the condition asks, that needs the rights of the service user or root, which need no such trick. The condition (real directories owned by the service user; no write bit for group or others on them, above them or below them) is in `SECURITY.md` and in the deploy runbook (§4, with the commands that check it); nothing in the code enforces it.

### Fixed
- **`/file/*` no longer follows a link out of its root** (R-15, S-160). The path was checked as written (`..`, absolute paths and NUL refused) but not where it really led, so a symbolic link placed inside the file root opened the rest of the disk: `GET` read the file the link pointed at, and `PUT` created directories and wrote there, or wrote over the target of a link. Now the root and the target are resolved first. A `GET` that ends outside the root answers 404, like a missing file; a `PUT` is checked before any directory is created and answers 400 (`path escapes root`). A link that stays inside the root is still read through. A `PUT` is refused when its target is a link (`target is a link`) or a directory, when a file stands where a directory is needed, or when a directory on the way is a link that leads nowhere; a `GET` of a directory answers 404 instead of 500. A request path longer than 1024 bytes, or with a segment longer than 255 bytes, answers 400.
- **`PUT /file/*` writes the whole file or nothing.** It wrote in place, so a power cut, a full disk or a crash during the write left a truncated file. It now writes a temporary file in the same directory and renames it over the target, as SOX file transfer does. A file that is replaced keeps its permission bits; it is a new file, so it belongs to the service user, and a file the service could not write but whose directory it can is now replaced instead of refused.
- **A SOX file transfer no longer stops the rest of the service** (R-15, S-161). The three SOX file requests that go to the disk (`fileOpen`, which reads the whole file for a get; `fileClose`, which writes and flushes a put of up to 10 MiB; `fileRename`) ran on the service's only runtime thread and under the lock of the component tree, so REST, `/live`, the drivers and the poll waited until the disk answered. They now end the packet round they come in, as a client's `save` does (S-132): the lock is let go, the handler runs on a blocking thread, and the answer is sent when it is done. The answers and their order are the same; `fileRead`, `fileWrite` and the chunks of a put only touch the memory and stay in the round. The SOX loop itself still takes no other packet while it waits, so the wait is bounded: a handler that has not ended in 30 s (a disk that does not answer) is answered `timed out`, with `SOX: file request has not ended and is not waited for any longer` at ERROR. It cannot be stopped; what it does when the disk answers still happens and is logged at WARN.

## [2.33.0] — 2026-12-26

### Removed
- **`POST /api/drivers` and `DELETE /api/drivers/{id}`** (R-26, S-157). A driver created over REST was registered but never polled, so its values did not reach the engine; it was lost at restart; and the host and port it would connect to were not checked, so with no authentication configured anyone on the network could make the device open a connection to a target of their choice. Drivers are created from the startup configuration (`SANDSTAR_BACNET_CONFIGS`, `SANDSTAR_MQTT_CONFIGS`) only. `POST /api/drivers` now answers 405 and `DELETE /api/drivers/{id}` 404. The other driver routes (`open`, `close`, `ping`, `message`, `write`, `learn`, `status`) are unchanged. No known client used the two routes.

### Fixed
- **A channel component can no longer be deleted** (R-18, S-158). The delete requests (the editor's `/live` and `/api/rows` operations, `DELETE /api/sox/comp/{id}` and the SOX `d` command) refused only the system components (`id < 7`). A component that stands for an engine channel could be deleted: it came back at the next start, but the links to and from it were removed from the other end and the tree was saved without them, so logic fed by that channel stayed disconnected. Components the user had added below it went with it. The delete is now refused and changes nothing (`/live`: error envelope with the reason in `cause`; `/api/rows`: `FORBIDDEN`; REST: 403; SOX: error); user components, also those below a channel component, are deleted as before.
- **A write level the output cannot take any more no longer blocks the other levels of its channel** (R-77, S-151). A level of the priority array could hold a value that had become unwritable: a reload changed the range or the conversion of a PWM output under it. Once that level became the effective one, every release and every write on the channel was refused (`write refused: output unchanged`), so the level above it could never be released, and after a timed write expired the array named a value the output never got. Such a level is now dropped when it would become the effective one (on a release, on an expiry, or when a level below it is written), with the WARN `priority level dropped: the output cannot take its value; the other levels of the channel stay` (channel, level, writer, value, reason); the next level is written, or with none left the output keeps its last hardware value. A reload drops nothing: it logs each such level with `priority level holds a value the output cannot take any more` and counts them in its summary (`errors=`), so a typing error in `database.zinc` that the next reload corrects costs no level. No level is dropped either when the output takes none of the channel's known values (the configuration is what is wrong) or when the refusal is not about the value (invalid limits, a table that is not loaded); the request is refused as before. A value that is being written is still refused to its writer, unchanged. In practice this concerns PWM outputs; digital and triac outputs do not refuse a value for its range. A request that used to fail in this state now succeeds: `pointWrite` and the other writers get the effective level after the drop.
- A channel removed by a reload is no longer kept in the engine's bookkeeping of refused and failed writes.

## [2.32.0] — 2026-12-25

### Changed
- **A WebSocket session is closed with a close frame when the service stops** (S-149). A session on `/live`, `/api/rows` or `/api/ws` was cut with the process, which a client sees as close code 1006 (no close frame); the editor then asks the login gate over HTTP why, while the service is down. At shutdown each session on the plain REST port is now sent a close frame with code 1001 and the reason `server shutting down`, after the answer to what it was working on: a `/live` or `/api/rows` message being handled, or an `/api/ws` request the engine already has (if the engine answers within 1 s; at process shutdown its loop has ended and it does not). No further message is read once the session has seen the stop. A client that does not read, or does not answer the close frame, keeps its session for at most 1 s. The sessions are waited for in the same 2 s as the HTTP connections, so a stop takes no longer than before unless such a client is connected. The log has `REST: WebSocket sessions closed at shutdown` with `open` and `waited_ms`, or the WARN `REST: WebSocket sessions still open at shutdown; not waiting for them`. The messages of the three endpoints are unchanged; a client that reconnects on any close code other than 1000 (the editor does) needs no change. Not covered: `/roxwarp`, the TLS listener, a handler that does not return.

## [2.31.0] — 2026-12-25

### Security
- **No known advisory is left in the dependencies** (S-146, R-72). `cargo audit` reported nothing only because nine advisories were on its ignore list; the list is now empty. `rumqttc` is built without its default TLS feature, which takes `rustls 0.22.4` and `rustls-webpki 0.102.8` (seven advisories) out of the binary: the MQTT driver refuses `tls: true` and never used them. `quick-xml` goes from 0.37.5 to 0.41.0 (two advisories). From 0.38 on it refuses a `&` in text that starts no reference; the two parsers that use it (kit manifests, `.sax` conversion) keep taking such text as they did. Both versions were run over the 64 XML and `.sax` files of the repository and gave the same elements and attributes. Four "unmaintained" notices remain (`bincode`, `chrono`, `pin-utils`, `rustls-pemfile`).

### Fixed
- **A binary SOX client that watches a component is told when an action changes it** (S-145, R-16). After an `invoke` (for example `set` on a `ConstFloat`) the component's config slots were not sent to the clients subscribed to it, although they were after a `write`: the code compared the command with the letter `k`, and the parser turns both `k` and `i` into one command whose value is `i`. The event has the form it always had (`e`, what `c`); it is now also sent after an invoke. An invoke is also logged at `info` (`SOX write/invoke received`), as a write is. The Vue editor uses `/live` and is not affected.
- **A request in flight when the service stops gets its response** (S-144). The REST port was served until the process exited, so a request whose answer was being written at that moment was cut, and the client did not learn whether its write had been done. At shutdown the port now stops accepting connections, connections between two requests are closed, and a request in flight sends its response (with `Connection: close`) before its connection is closed. This is waited for at most 2 s, at the same time as the last SOX save; after that the process leaves as before. The log has `REST: connections closed at shutdown` with `open` and `waited_ms`, or the WARN `REST: connections still open at shutdown; not waiting for them`. A request that reaches the engine after the loop has ended is answered with an error (500) and was not carried out, as before; the client now receives that answer. Not covered: WebSocket connections (cut as before; the editor reconnects), the TLS listener, and a client that does not read its response or has sent only part of a request (cut when the wait runs out).

## [2.30.0] — 2026-12-24

### Fixed
- **The saved component and tag files are flushed to the disk before they take their name** (S-138). `sox_components.json` and `dyn_slots.json` were written to a `.tmp` file and renamed, with no flush: a power cut shortly after a save could leave the name on a file with no content or a part of it, which the next start keeps as `.unreadable` and starts without the user's components. The new file is now flushed (`fsync`) before the rename and its directory after it, and so are the `.bak` copies and the `.unreadable` copy of a file that could not be understood. A flush of the file that fails fails the save and leaves the old file, and the part that was written is removed; a flush of the directory that fails is logged as a warning. A save takes longer by the time the storage needs for the flush.
- **A saved alert configuration and a file put over SOX survive a power cut once they are in place** (S-140). Both were flushed before the rename already; the directory is now flushed after it as well, so the rename itself is on the disk. A flush of the directory that fails is logged as a warning.

### Changed
- **The log says how long a save took** (S-141). `SOX: saved user components to disk`, `dyn_slots saved` and `SOX: last save at shutdown` carry `elapsed_ms`. For the first two it is the time of the write to the disk with its flushes; for the last it is the whole of the last save, with the wait for a save that was under way. The save at shutdown is waited for 3 s, so a value near that needs a look.

## [2.29.0] — 2026-12-23

### Fixed
- **A saved component file that cannot be read is never written over** (S-136, R-86). Only a file that was read and was not valid JSON was kept (S-129). A file whose bytes could not be read (an I/O error, a permission error, bytes that are not UTF-8, a directory in its place) was not kept, and a file that could not even be looked at counted as no file; the server then started without the user's components and the next save, 5 s after the first change or at shutdown, wrote an empty tree over it. Now only a missing file is a fresh start. A file that cannot be read is moved to `sox_components.json.unreadable` (`SOX: saved components cannot be read; the file is kept under another name` at ERROR), and saving goes on into a new file. If the file cannot be kept, because the move or the copy fails or an earlier `.unreadable` file is already there, the component file is not written for the rest of the run: the save every 5 s and the save at shutdown write nothing (`SOX: last save at shutdown` says `components="off"`), and a client's `save` or `hibernate` is answered with `save failed`. One line at ERROR says so: `SOX: saved components cannot be read and could not be kept; the user's components are not saved in this run, so that the file stays as it is`. Changes made in such a run are lost at the next restart; take the two files off the device and restart. `SOX: failed to load persisted components` is now at ERROR (was WARN). While a `.unreadable` file is on the device, every start says so at WARN (`SOX: a saved component file that could not be read is kept from an earlier start; the components it held are not loaded`): a moved file is not brought back by a restart. The dynamic tag file is unchanged.

### Added
- **The address the SOX server and the roxWarp listener bind to can be set** (S-135). Both were fixed to `0.0.0.0`. `--sox-bind` / `SANDSTAR_SOX_BIND` sets the address of the SOX/DASP UDP socket and `--cluster-bind` / `SANDSTAR_CLUSTER_BIND` that of the roxWarp cluster listener. Each takes an IPv4 or IPv6 address, not an interface name; anything else stops the server at start-up with the option named. Both default to `0.0.0.0`, and the packaged unit does not set them, so an installed device listens as before. The start-up log lines of the two listeners now carry the address (`addr`) next to the port. The BACnet socket is unchanged. Three limits of a specific address: the address must be on the host when the service starts (a listener that cannot bind is logged at ERROR and stays off until a restart; nothing retries); a SOX socket bound to one address does not get broadcast discovery packets, so clients must connect by address; an IPv6 link-local address (`fe80::…`) cannot be used, as no scope is taken. With cluster mDNS on (`enable_mdns`) the advertisement is not narrowed to the bind address.

## [2.28.0] — 2026-12-18

### Fixed
- **A slot's value always goes out in the form of the slot's type** (S-131). Only a null and a `byte` or `short` slot were written by the slot's type; any other value went out in its own form. A `double` slot that held a float was sent as four bytes instead of eight, and a client, which reads a component by the types of its slots, then read every later slot from the wrong place. The value is now turned into the slot's type: a `bool` is 0, 1 or 2 (null), a whole-number type takes the whole number (an `int` is held at the ends of its range), a `float` or `double` takes the number or NaN, a `Buf` takes the bytes or the text, cut to what its two-byte length can say (longer text was written whole under a length that had wrapped). Frames whose slots already held a value of their own type do not change.
- **The `set` action reads its value by the type of the slot** (S-131). Over SOX it read a float for every type but `int` and `bool`, so `set` on a `double`, `long`, `byte`, `short` or `Buf` slot stored the wrong value in the wrong width. A value that is too short is refused, and so is `set` on a slot whose type has no value.
- **A value that is not a finite number is not sent to a channel** (S-131). A write from a client or from a link into a channel's `out` that held NaN or an infinity went on to the write queue, which refused it; it is now stopped where it starts, with `SOX: channel write not sent: the value is not a finite number` in the log.
- **`appName` and `platformId` are declared as text** (S-131). In the component tree built without kit manifests the two were declared `float` while holding text. They are sent as before.
- **Saving the user's components no longer holds up the rest of the server** (S-132). The component file and the dynamic tag file were written on the server's only runtime thread, the component file with the component tree locked: while a write lasted, REST, SOX, the drivers and the poll loop all waited for the disk. Both files are now written on a separate thread, from a copy taken under the lock. This holds for the save every 5 s and for a `save` or `hibernate` a client asks for over SOX, `/live`, RoWS or REST; the client is still answered only once the file is on disk, or with `save failed`. Saves of the component file are written one at a time and in the order they were taken, so an older copy cannot replace a newer one. A save is waited for at most 30 s: after that a client is answered with `save failed` (the write itself is not stopped and may still reach the disk), and for the save every 5 s one warning says that a save has not ended and that nothing more is saved until it does. The file format, the paths and the other log lines are unchanged.
- **What changed in the last seconds before a stop is saved** (S-133, R-85). The user's components and the dynamic tags were saved every 5 s and on a client's `save`; a change made after the last of these was lost when the service stopped or restarted, a deploy included. The SOX server now writes what is not on disk yet when the process is told to stop, and logs `SOX: last save at shutdown` with what it did for each file (`unchanged`, `saved` or `failed`). The engine's own shutdown is not held up by it. The server is waited for at most 3 s; after that the process leaves without the save, with `SOX: the server did not end at shutdown; what it had not saved is lost` at ERROR. Without `--sox` nothing is saved at shutdown, as nothing is saved every 5 s.

## [2.27.0] — 2026-12-17

### Fixed
- **A saved component file that holds a float that is not a number loads again** (S-129). JSON has no NaN or infinity, so such a float was saved as `null`, and the whole file was then refused at the next start: every user component and link was missing until the file was repaired by hand, and the next save wrote the file without them. `null` in a `float` or `double` slot is now read back as NaN (an infinity is not kept apart from it).
- **A slot that holds no value keeps its width on the wire** (S-129). `setNull` left a typeless null in the slot, which was sent as no bytes at all, so a client read every later slot of that component from the wrong place. `setNull` now puts the null of the slot's own type there, as Sedona has it: NaN in a `float` or `double`, the null `bool` (2 on the wire). On a slot of a type with no null (`byte`, `short`, `int`, `long`, `Buf`) it is refused on all three invoke paths. A `bool` written or `set` as 2 is taken as null, not as `true`. A link carries a null `bool` only into a `bool` slot. A slot that keeps holding the null float does not count as changed at every pass. Logic still reads a null `bool` as `false`; what a component does with a null input is not changed here beyond a null float now being NaN where it was read as 0.
- **A saved component file that cannot be read is kept** (S-129). The server then starts without the user's components and the next save writes the file anew, which lost the saved program for good. The unreadable file is now copied to `sox_components.json.unreadable` beside it first (an earlier copy is not replaced), with a `SOX: saved components cannot be read; a copy is kept` error in the log.

## [2.26.0] — 2026-12-17

### Fixed
- **A link no longer puts a value into a slot of another type** (R-83, S-127). A link copied its source value into the target slot as it was, whatever the target's type: a `bool` wired to a `float` input left a boolean in a float slot, and an `int` wired to a `byte` or `short` input could leave a value outside the slot's range, which a client then read as another number (the value is cut to the slot's width on the wire). A link between two components now carries a value only when it is of the target slot's own type, and for a `byte` or `short` target only inside 0 to 255 or 0 to 65535. Otherwise the target keeps its value and one `SOX: link carries nothing: the value is not one the target slot's type can hold` warning is logged for that link. A link from a channel's `out` that never fits never counts as having fed its target, so what rests on that target stays away from channels, as for any input that has not read yet (R-65). Nothing is converted (an `int` does not go into a `float`). The link itself is still accepted and saved. `Null` is carried as before, links into a channel keep their own rule, and a slot whose type id is not a SOX value type is not checked.
- **The saved component file keeps the same order between saves** (S-126). `sox_components.json` listed the user components and `user_added_ids` in the order of a hash set, which changed on every start and often on every save, so two copies with the same content could not be compared by checksum. Both are now written in component id order. The file loads as before; an existing file is rewritten in the new order at the next save.

## [2.25.0] — 2026-12-16

### Fixed
- **A write to a `byte` or `short` slot outside its range is refused** (R-83, S-124). Both are unsigned (`byte` 0 to 255, `short` 0 to 65535) and are kept as integers. A JSON or REST write took any 32-bit value, while on the wire the value is cut to the slot's width (2.24.0): 300 written to a `byte` read as 300 over REST and in the saved file and as 44 in the editor and Sedona Workbench. `PUT /api/sox/comp/{id}/slot/{idx}`, REST `invoke set` and the JSON slot write (`/live`, `/api/rows`) now answer 400 / `BAD_REQUEST` and leave the slot as it was. Binary SOX writes already carry one or two bytes and are unchanged.
- **An action the server does not carry out is refused instead of being answered as done** (R-74, S-123). Only `set`, `setNull`, `setTrue`, `setFalse`, `save` and `hibernate` have a handler. Any other action a kit declares (`restart`, `reboot`, `quit` on the app and the platform service since 2.24.0, `reset`, `query` and the like on other types) was answered as done with nothing run. On binary SOX an unknown action that came with four bytes wrote them as a float to the component's `out` or `in`; on REST a value sent with one was written to the action slot itself. All three paths (binary SOX, `/live` and `/api/rows`, REST `invoke`) now answer with an error and change nothing; invoking a slot that is not an action is refused the same way. `setTrue` and `setFalse` write the first bool property on every path (binary SOX wrote `out` or `in` whatever its type) and are refused on a component that has none. Affected clients: the editor, Sedona Workbench, REST callers. The editor's kit install and uninstall call `restart` on the app and report the failure, as they did before 2.24.0.

## [2.24.0] — 2026-12-16

### Fixed
- **The values of the system components now match their kit types** (R-83, S-121). The app, the service, io and control folders and the sox, users and plat services were built with a short hand-written slot list (the app had `appName` only). A client decodes a component's values in the order of the kit manifest, so the editor ran off the end of the app's 11-byte config event on every connect ("eof"). These components now take the full slot list of their type from the manifest, with its defaults, and keep the values the server sets (`appName`, `port`, `platformId`). Without a manifest for the type the short list is kept.
  - Side effect: the actions of `sys::App` and `sys::PlatformService` are now slots of those components. `save` and `hibernate` on the app save the user components (S-119). `quit`, `restart` and `reboot` are answered as done and do nothing, like every action without a handler.
- **`byte` and `short` slots are written in one and two bytes** (R-83, S-121). Their values are kept as integers and were written as four bytes in every config or runtime payload, single-slot read and change event, while a write from a client was already read in the slot's own width. Any component with such a slot (`SoxService.port`, a schedule, a web service) shifted every later value for the client. The width now follows the slot's type whatever value the slot holds. Affected clients: the editor (`/live`), `/api/rows`, Sedona Workbench.

## [2.23.0] — 2026-12-16

### Fixed
- **An action that did nothing is no longer answered as done** (R-74, S-119). There are three ways to invoke a component action and each answered "done" in cases where nothing had run.
  - Sedona Workbench (binary SOX): `set` without its value, an action on a component or slot that does not exist, and `set` / `setNull` on a component with neither `out` nor `in` are now answered with an error.
  - Editor and `/api/rows` (JSON `invoke`): `save` and `hibernate` now write the user components at once and report a failed write (`INTERNAL`); before, they did nothing and the 5 s periodic save was the only one. `setNull` now clears the component's `out` (or `in`). `set` is answered with `BAD_REQUEST`, because this message carries no reliable value; write the slot instead.
  - REST `POST /api/sox/comp/{id}/invoke/{slot}`: `save` and `hibernate` write at once (500 when the write fails). `set` writes its value to `out` (or `in`); it used to write it into the action slot itself. `set` without a body is 400. `setNull` clears the target.
  - Unchanged: actions with other names (`restart`, `reset`, …) are still answered as done without running.

### Security
- **The REST port closes a connection whose request headers do not arrive within 30 s** (R-72, S-118). A client that connected to port 8085 and never finished its request headers, or sent nothing at all, kept the socket open for ever. The listener now gives each request head 30 s. This closes that one variant only: a slow request body, a client that does not read its response and the number of connections are still not limited (open in R-72). The same limit closes a keep-alive connection that has been idle for 30 s; a client opens a new connection for its next request. An upgraded WebSocket (`/live`, `/api/ws`, `/api/rows`) is not affected. The TLS and cluster listeners are unchanged. Affected clients: any client that keeps an idle HTTP connection open for more than 30 s and does not reconnect by itself.

### CI
- **`cargo audit` runs in CI in warning mode** (R-72, S-116). A new job, `Audit (warning only)`, scans `Cargo.lock` on every push and pull request. An advisory that is not listed in `.cargo/audit.toml` gives a warning annotation and a job summary; the job stays green and is not a required check. The nine advisories that were already known and open (quick-xml 0.37.5; rustls 0.22.4 and rustls-webpki 0.102.8 through rumqttc 0.24) are listed in that file with the reason.

### Security
- **Alert config, recipient list and driver `learn` need a credential** (R-76, S-114). `GET /api/alerts/config`, `GET /api/alerts/recipients` and `GET /api/drivers/{id}/learn` answered without a credential: the first two name the SMTP server, the account and the recipient addresses, and `learn` starts a discovery in the driver. With auth configured they now answer `401` without a bearer token or SCRAM session. `GET /api/alerts/active`, `/history`, `/api/drivers` and `/api/drivers/{id}/status` stay public. Nothing changes when no auth is configured. Affected clients: any script that read these three without a token.

### Fixed
- **A refused write to an input channel stayed in the priority array** (S-113). A level write to an input channel was refused with `WriteNotSupported`, but the level was stored first and stayed, so `write-levels` showed a write that never applied. The write is now refused before the array is touched. A release on an input channel is still accepted, so a level left by an older version can be cleared. Output channels are unchanged, including the Analog output type, where a refused write still stores the level.

## [2.22.0] — 2026-12-13

### Fixed
- **`/live` did not push runtime slot values** (R-82, S-108). The event loop noticed a changed runtime slot (`Add2.out`, `Tstat.cv`, `WriteFloat.out`) but only sent an `e` / `what:"c"` frame, which carries config slots, so the editor kept showing the value it read when the page was opened. A changed runtime slot now gives an `e` / `what:"r"` frame with the runtime slots; a changed config slot still gives the `c` frame, unchanged in format. A change in an action slot no longer causes a frame. Affected client: the Vue editor, which already decodes `r` events.
- **`/live` stayed silent after a subscribe until the next change** (R-82, S-108). A subscribe stored a snapshot of the current values, so a client that subscribed again after a reconnect and did not read the components kept the values from before the outage. The first tick after a subscribe now sends the current config and runtime values of the subscribed components once.

## [2.21.0] — 2026-12-12

### Fixed
- **Digital and Triac outputs could not be driven on the BeagleBone** (R-80, S-103). The GPIO layer wrote a pin's number to `export` on every first write, also when the pin was already exported; on the device's kernel that fails with `Operation not permitted` and removes the pin from sysfs. An exported pin is now used as it is.
- **A failed output write is written again** (R-79, S-103). A pin exported by the server gets its group permissions from udev a moment later, so the direction write that follows the export can fail; a writer that writes once (SOX logic at start-up) then never drove the output. The engine now writes the value of the failed write again on each of the next 10 polls, then every 30 s, until the hardware takes it; a channel that was disabled or reconfigured meanwhile is dropped from the retries. `output write reaches the hardware again` is logged when it does.
- **A SOX `Ramp` or `UpDn` no longer sticks at NaN** (R-74, S-106). With a `min`, `max`, `step` or `out` slot that is not a number (a float NaN is a Sedona null and can be written) the component does not step and keeps its output; one `WARN` names the component and the slot, one `INFO` says when it steps again. The time it could not step is not made up afterwards. Writing such a value to a slot is still accepted.
- **A SOX `save` or `hibernate` that cannot write the components file is answered with an error** and logged as `ERROR` (R-74, S-106); the client used to get a success. The periodic save tries again at its next pass after a failure; it used to give up until the next edit. An `invoke` request too short to name a component and a slot is answered with an error; it used to be run on component 0, slot 0.
- **The level of a channel bridge that is gone is released** (R-81, S-107). A `ch<N>` component that had written an output kept its level 17 on the channel after it was deleted or renamed, until the next restart: the priority array went on naming `sox-logic` as a writer and the channel kept the status of that last write. The level is now released once nothing in the SOX tree feeds the channel: no `ch<N>` bridge for it and no link into its `out`. It is released only if `sox-logic` still holds it, which the engine checks and does in one step. Level 17 is the lowest, so no other level takes over: a hardware output keeps the value it has, a virtual output reads `Unknown`. A release the engine does not answer is sent again. Log: `SOX: released the level of a channel bridge that is gone`.
- **A SOX `Count` at the top of its range stays there** instead of wrapping to a negative count (R-74, S-106).

## [2.20.0] — 2026-12-09

### Security

- **The REST port accepted HTTP/2 from anyone, and several dependencies had published advisories** (R-72, S-98). `cargo audit` listed 31 advisories. Two were reachable without a credential on the device build: `h2` (RUSTSEC-2026-0258) and `serde_json` (RUSTSEC-2026-0650, -0649).
  - The plain REST listener (port 8085 by default) now serves HTTP/1.1 only (`rest/http1.rs`). A client that opens the port with the HTTP/2 preface, or asks for an `h2c` upgrade, is no longer switched to HTTP/2. WebSocket upgrades (`/api/ws`, `/live`, `/api/rows`) work as before. Browsers do not use HTTP/2 without TLS, and SkySpark and the editor speak HTTP/1.1 on this port. **Upgrade note:** a client that connected with HTTP/2 "prior knowledge" on the plain port can no longer connect.
  - The TLS listener (`--tls-cert`) and the cluster listeners still accept HTTP/2; they run the patched `h2`.
  - Updated in `Cargo.lock`, no manifest version changed: `h2` 0.4.21, `serde_json` 1.0.157, `rustls` 0.23.48, `rustls-webpki` 0.103.17, `webpki-roots` 1.0.12, `tokio` 1.51.6, `rand` 0.9.5, `url` 2.5.9, `anyhow`, `rustix`, `openssl` (the last four are not part of the device build), and the yanked `pin-project-lite` and `spin`. They pulled newer `libc`, `mio`, `socket2` and `tokio-macros`. Every new version declares a Rust version of 1.80 or lower (MSRV stays 1.82).
  - `hyper` and `hyper-util` are now direct dependencies of the server; both were already in the tree through `axum`.
  - **Still open:** 9 advisories remain. `rustls` 0.22.4 and `rustls-webpki` 0.102.8 come with `rumqttc` 0.24 (MQTT over TLS only); `quick-xml` 0.37.5 parses kit manifests, which come from disk or from an authenticated upload. `cargo audit` is run by hand; it is not in CI.

### Fixed

- **A PWM output took any finite number** (R-73, S-99). A write of `1e308` to a PWM channel without `low`/`high` was answered 200 and stored; on the device the hardware layer refuses such a duty, the channel goes `Down`, and the caller is not told.
  - The engine now refuses a PWM duty below 0 or above 4,294,967,295 ns (the range the hardware layer takes) before it reaches the hardware. REST `pointWrite` answers 400 with `invalid value for channel N: V is outside the output range 0 to 4294967295`; the value is not stored and the priority array is left as it was. The same holds for every writer that goes through the engine (WebSocket, IPC, control loops, Sedona).
  - A channel with `low` and `high` is unchanged: a value outside them is clamped into the range, as before.
  - At start-up, enabled PWM outputs without `low`/`high` are listed in one warning: `N PWM output channel(s) have no low/high range …`.
  - Digital, triac and virtual channels are unchanged.
  - **Not covered:** the engine does not know the PWM period, so a duty longer than the period but under 4.29 s is still passed to the hardware layer.

- **Caller mistakes were answered 500, and a negative write duration made a write permanent** (R-75, S-100).
  - `pointWrite` with a negative `duration` is refused with 400. It used to be taken as "no expiry", so a typo could hold an output for good. `0`, or no `duration` at all, is still the way to write without expiry. **Upgrade note:** a client that sends a negative duration now gets 400.
  - `pointWrite` to a channel that cannot be written (an input) answers 400, not 500.
  - `GET /api/drivers/{id}/learn` with an unknown driver id answers 404, not 500.
  - `POST /api/reload` with no configuration directory (demo mode) answers 409, not 500.
  - The "invalid write duration" message prints the number in short form instead of up to 300 digits.

- **A write that did not reach the output left no line in the log** (R-77, S-101). Two cases are now logged, each once when it starts and once when it ends; repeats in between go to `debug`.
  - The hardware layer fails a write (for example a missing sysfs file): `output write failed in the hardware layer: value NOT applied, channel marked Down`, then `output write reaches the hardware again`. The caller still gets a success answer, as before; the channel status is `Down`.
  - The engine refuses a write (out of range, not finite, channel not writable): `write refused: output unchanged` with the channel, level, writer and reason, then `write accepted again`. Control loops and the Sedona bridge logged this only at `debug`, so a frozen output had no line in an `info` journal.
  - No change to what is written or to any answer.

---

## [2.19.0] — 2026-12-07

### Fixed

- **`/api/formats` said the server accepts Zinc request bodies; it does not** (R-46, S-95). Every POST op takes JSON. The `text/zinc` entry now has `receive` false (`send` stays true: `Accept: text/zinc` still gets a Zinc answer). A Haystack client that chooses its request format from this list now sends JSON, where before it would send Zinc and get a 4xx. No op behaves differently.

- **The BACnet client took any packet for what it said, wherever it came from** (R-34, S-93). An answer was matched to a request by its invoke ID alone, and invoke IDs count up from 0; a COV notification from any address went into the value cache, which a read then used in place of the device for up to 600 s, subscription or not. Any node that could reach the BACnet port could set the value of a point. The cache was also keyed by object type and number without the device, so two devices with the same object (both with an AI 1) overwrote each other's value.
  - An answer is taken only from the address the request went to, and only if it is an answer (an ack, an error, a reject or an abort): a request the device itself starts is no longer handed to a waiting read as its answer. Others are dropped: `BACnet: reply from an unexpected address ignored`.
  - A COV notification is taken only if it matches a subscription of ours: the process ID we issued, the object, the device, and that device's address. Others are dropped: `BACnet: COV notification that matches no subscription ignored`. The cache is keyed by device, object type and number.
  - Foreign-device registration counts only a result that comes from the BBMD's address. A packet from elsewhere, or one that is not a result, no longer ends an attempt: before, three stray packets used up the three attempts at once.
  - A COV subscription is known from the moment its request goes out, so a notification the device sends before its acknowledgement is taken.
  - Both warnings are written at most once a minute; the rest go to `debug`.

  **Read before upgrading.** A device that answers from another address or port than the one it was discovered at (several interfaces, NAT) is no longer read: its points time out and the warning above names both addresses. This is a check of the source address, not authentication: BACnet/IP has none, and a node on the same network that forges the source address still gets through. Keep BACnet on a network of its own. Discovery is unchanged, and every check above rests on the address it finds: while the driver opens, the last I-Am received for a device decides its address (later ones do not replace it), so a single forged I-Am in that window is enough to be taken for the device.

- **SOX timers and ramps ran fast while someone worked in the editor** (R-70, S-92). `DlyOn`, `DlyOff`, `Ramp` and `UpDn` took one step at every evaluation and took an evaluation for a second. The SOX loop evaluates once a second, but every `/live` operation that changes the tree (a write, a link, an add, a delete, a rename, a reorder) runs one more pass, so each such operation moved these components one more step: a 30 s delay ran out early during an editing session. They now count seconds on the monotonic clock. A pass that comes less than a second after a component's last step moves it nothing; the part of a second left over counts toward the next step. An input that resets a delay (`in` false for `DlyOn`, true for `DlyOff`) still acts at once, at any pass.
  - After a gap in which the loop did not run (the engine did not answer), a component takes the steps of the whole gap at the next pass, at most 3600 (an hour); beyond that a `SOX: timed component was not evaluated for a long time` warning for each such component says the rest was dropped.
  - The time a component waits for an input that has had no reading (2.18.0) is not counted: it goes on from the moment it runs again.
  - The SOX loop evaluates when the engine has answered, so a pass can come a little under a second after the last. That pass is then no step and the next one is two: a ramp can stand for one pass and move two steps at the next. Over time no step is lost or gained.

  **Read before upgrading.** Delays and ramps that seemed to run short while the editor was in use now take their configured time. After a stall of the SOX loop a delay can complete, and a ramp can move by many steps, in one pass; before, the time of the stall was not counted at all. `Count` is not affected (it counts edges).

---

## [2.18.0] — 2026-12-07

### Fixed

- **A SOX component that keeps state no longer builds that state from an input that has no reading** (R-65, S-89). Since 2.16.0 a value that rests on an input with no reading since the start is kept away from channels, but the components still computed from it. For most that is harmless: they right themselves in one pass once the input reads. A component whose output depends on what it held before did not: a latch set from a saved or default input stayed set, a delay timer had already run out, a counter had counted an edge that never happened. These types are now not evaluated while an input they rest on has had no reading, directly or through a chain of links: `Count`, `DlyOff`, `DlyOn`, `Hysteresis`, `Ramp`, `SRLatch`, `Tstat`, `UpDn`. Their outputs and their state stay as the state file has them, and they go on from there at the first reading. One `SOX: component keeps its state until its inputs have a reading` line (INFO) names each such component.
  - A component whose inputs come from no channel is not affected. A component that has had its readings keeps running while the engine does not answer the refresh (the last readings are readings); one that never had them stays held through such a stall.
  - On a healthy start a component of these types that rests on a `ch<NNNN>` bridge or a chain of links waits for the first two or three passes (seconds), until the readings have come through; the line above can appear once then.
  - A slot that kept its value after its link was removed while unfed (2.17.0) makes such a component wait until the slot is written or linked again.
  - Removing a component now also drops what its timer or counter held, so a new component that gets the same id starts clean.

  **Read before upgrading.** After a restart a thermostat, latch, timer, counter or ramp wired to a sensor that is broken, disabled or not configured shows its saved output and does not move until that sensor reads. Before, it moved, from a value that was not a reading.

- **Writing a slot now ends its wait also when the value written is the one it held** (R-69, S-90). A slot that kept a value from an input with no reading (2.17.0) was released only when its value changed. Setting it to the value it already had did nothing, and what rested on it stayed held with no line saying why. A write by the user now releases the slot whatever the value, by every way a user sets a slot: the editor over `/live` (write, and the `setTrue` / `setFalse` actions), a SOX write or `set` action, and `PUT /api/sox/comp/{id}/slot/{idx}` / `POST /api/sox/comp/{id}/invoke/{slot}`. A write that is refused releases nothing; one `SOX: slot written by the user; it no longer keeps a value from an unfed input` line (INFO) says so. A slot that is still linked is not released by a write (its link writes it again), and slots of channel components are not affected.

---

## [2.17.0] — 2026-12-04

### Fixed

- **Gaps in the SOX holds of 2.16.0** (R-69, S-87). Found by a second review; none needs anything the field device has.
  - *While the engine does not answer the refresh, nothing is written to a channel from the SOX tree.* In 2.16.0 only links from a channel component and input bridges held; a value already on its way through a chain of logic components kept moving, and each `/live` operation ran a pass that could carry it to a channel. Now links into a channel and output bridges carry nothing while channel components read `Stale`, and no write is collected. This includes a value set by hand on an output bridge: it is written at the first pass after `SOX: channel refresh resumed`, unless the engine's value of that output changed during the stall: then the engine's newer value wins, the bridge component takes it, and one `SOX: output bridge takes the channel's new value; the value it held was not written` warning says so. A stall does not end or repeat the `withheld` and `carries nothing` log lines.
  - *Removing a link, or the component it came from, no longer releases a held value.* A slot that took its value from an input with no reading since the start keeps that value when the link goes, so what is computed from it now stays away from channels until the slot is written with another value or linked again. One `SOX: slot keeps a value from an input that had no reading` warning names the slot. Writing the same value again does not release it.
  - *A status change of an output channel no longer takes a bridge component back to the engine's value.* The bridge component (`ch<NNNN>` on an output) is set from the channel only when the channel's value itself changed. Before, the end of a stall did it too and dropped what the bridge held. This also holds at a start: where the first refresh changes only the status of an output, the bridge component keeps its saved value and it is written at level 17, as it already was when nothing changed at the first refresh.
  - *A link into a slot of a channel component other than `out` carries nothing.* Those slots are the engine's; such a link could start a write of the channel's own value. One `SOX: link into a channel component carries nothing` warning per link.
  - *A value that is not a finite number is not put into a channel component.* A Bool or Str linked or bridged to a channel was dropped without a line, and NaN or infinity was shown in the channel component before the write queue refused it; the same warning, or `SOX: channel bridge carries nothing`, now says so once. None of these was ever written, and still is not.
  - *A bridge name is exactly `ch`, one optional `_`, and digits.* `chch12`, `ch+12` and `ch__12` were bridges to channel 12; they are plain names now.

  **Read before upgrading.** A user component bridged by a name outside that exact form stops being a bridge. A Bool wired to a digital output through SOX was never written; the warning now shows where.

---

## [2.16.0] — 2026-12-04

### Fixed

- **SOX logic wrote to a channel from an input that had no reading yet** (R-65, S-85). A bridge (`ch<NNNN>`, `ChannelRead`) or a link from a channel component holds its target's value while the channel is not `ok`. After a start that value is not a reading: it is what the state file saved, or the slot's default (mostly 0.0). Logic computed from it, and where its result was linked to a channel or went through an output bridge, the result was written at level 17. Now a value that rests, directly or through links, on an input that has carried nothing since this start does not go to a channel: the channel component keeps what it has and no write is made. It goes by itself once the input has its first reading, one pass per link later, so a value from before the start is not written at a healthy start either (the first write of a linked output comes one to three seconds later than before). A value saved in the state file does not count as a reading. Where links form a loop, the value goes one pass per logic component after the first reading. Logic still runs and the editor shows what it computes. An input that had a reading and then breaks keeps the last-value hold as before, and writes go on. A value that rests on no channel input, and a value set by hand on an output bridge, are written as before. The log has `SOX: channel write withheld` once a value has been kept from a channel for 15 s, and `SOX: channel write is no longer withheld` when it goes.

  **Read before upgrading.** A logic output whose sensor is broken, disabled or not configured is no longer written by SOX after a restart, until that sensor reads. The channel stays at what the engine has for it. A user component named `ch<digits>` is a bridge to the channel of that number: if that channel does not exist or never reads, everything computed from the component is held, where it was written from the saved value before. Check the saved components for such names before the upgrade. Known limit: a component that keeps state (latch, hysteresis, counter, ramp, delay) computes while its input is unfed, and what it latched then is still in its output when the hold ends.

- **SOX logic could run on old channel values while the engine did not answer** (R-65, S-84). The SOX component tree takes channel values and statuses from the engine every second. When the engine did not answer, the tree kept the last values with their last `ok` status; the SOX loop ran no logic then, but a write from the editor over `/live` did, from those values, and could queue a channel write computed from them. The editor also showed the channels as `ok`. Now, when the last good refresh is 5 s old, every channel component reads `Stale` (its value stays for display). Bridges and links from it hold, as for any channel that is not `ok`, so logic keeps the inputs it had and no write is computed from the old values. The first refresh that succeeds writes the engine's statuses back and the bridges and links carry again. The log has one `SOX: no channel refresh from the engine` warning per stall and one `SOX: channel refresh resumed` line with its length. Outputs are not pulled to a safe value during a stall: they stay where they were last written. A write the user makes to an output over `/live` during a stall is still queued.

- **Dynamic tags on a channel's SOX component moved to another channel when the set of channels changed** (R-68, S-83). Tags were saved by component id, and a channel component gets its id anew at every start. `dyn_slots.json` is now `version: 2`: tags of channel components are saved by channel id (`channel_slots`), all others by component id as before. Tags of a channel the engine does not have are kept in the file and come back with the channel; every start logs `dyn_slots: tags wait for channels the engine does not have` until then. `/api/read?filter=` takes a channel's tags from the same binding the component tree uses, so it also agrees with the tree after a reload that added a channel.

  **Read before upgrading.** A version 1 file loads. Tags it has under a channel component's id are taken as the tags of the channel at that id at the first start, with one `dyn_slots: tags on channel components come from a file that did not record their channels` warning; check them. Before the file is first rewritten it is copied to `dyn_slots.json.bak`; without the copy it is not rewritten and the save is tried again. A file that cannot be read still starts the store empty, but is now copied to `dyn_slots.json.corrupt` before anything is written over it. A failed save of the tags is tried again at the next pass instead of waiting for the next change. A version before this one reads a version 2 file but does not see `channel_slots` and drops them at its next save: on a rollback, put the backed-up file back.

## [2.15.0] — 2026-12-04

### Fixed

- **A value written over `/live` to a component bridged to an output channel reached neither the output nor stayed in the component** (R-65, S-79). The web editor writes over `/live`. After such a write the server ran the logic at once and dropped the list of what had changed, so no engine write was made; on the next refresh the component was set back to the engine's old value. The same write over SOX/DASP worked. Now the `/live` path hands the resulting channel writes to the same write queue the SOX loop uses (level 17, "sox-logic").
  - This also applies to a link made, or a component added or removed, over `/live` when the change reaches a channel.
  - Read before upgrading: values written from the editor to such components now move the outputs. Check what those components hold before the upgrade.
  - A component renamed to `ch<NNNN>` of an output channel, or a link drawn to a channel, over `/live` now writes its current value at once and no longer on the next one-second pass.
  - Known limit: if the one-second refresh was already reading the engine when the write was queued, the component shows the old value for one pass and then the new one. The write itself is not lost.
  - Without the SOX server (`--sox` not given) nothing writes logic values to channels, as before.
  - No route or auth change: `/live` stays behind the upgrade auth gate.
- **A SOX channel component could come to stand for another channel, and a logic write could go to that other channel** (R-66, S-80). Each engine channel has a component in the SOX tree. The tree matched components to channels by their place in the engine's channel list. That list is in no fixed order, and a reload that adds or removes a virtual channel changes it, while the tree is built once at start. After such a reload a component took the slots of another channel; a link drawn to it then read the other channel, or wrote to it at level 17. Now a channel is found by its id.
  - Channel components are numbered in channel id order. They used to be numbered in an order that changed with every start, so a saved link to a channel component could point at another channel after a restart. With the same set of channels the numbers now stay the same.
  - A channel that a reload removes keeps its component, which reads `Unknown` and keeps its last value. Bridges and links hold on it (as for any channel that is not `ok`) and nothing is written through it. A write from a SOX client to that component is not sent either. The log has one `SOX: channels are no longer in the engine` warning naming them, and `SOX: channels are back in the engine` if they return.
  - A channel that a reload adds gets its component at the next start, as before; the log has one `SOX: channels have no component` line.
  - Whether a channel is an output is taken from every refresh, not only from the list at start.
  - A SOX write counts as a channel write only for a channel component; a user component with a high id that carries a channel number is no longer taken for one.
  - `GET /api/read?filter=…` looked up the dynamic tags of a channel by its place in the list as well; it now uses the same numbering as the tree.
  - Read before upgrading: the component ids of the channel components change once with this version. A saved link to or from a channel component should be checked after the upgrade. Bridges by name (`ch<NNNN>`) and `ChannelRead` are not affected.
  - Links to channel components are saved with their channel from S-81 on (next item); a file saved before that cannot say which channel its links meant.
- **Saved SOX components are fitted to the channels of each start** (R-66, R-67, S-81). `sox_components.json` holds the user components and their links by component id; the channel components are rebuilt from the channel list at every start. Two things went wrong at load:
  - A saved link **into** a channel component did nothing after a restart. The logic works a link from the copy on its target, the target was a channel component, and those are not saved. The editor still showed the wire; the output was not written.
  - When channels had been added, a saved user component whose id now belonged to a channel component replaced that channel component. The channel had no component, and the refresh then overwrote the user component's slots with the channel's.

  Now the file also records which channel each channel component stood for (`channel_comps`), and the load:
  - translates every link end that names a channel component to the id that channel has now;
  - gives a user component whose id is taken by a channel component a free id; its parent, children, links and dynamic tags follow;
  - puts the copy of a link back on its channel end, so a saved link into a channel writes again;
  - sets aside a link whose channel the engine does not have at this start. Such a link is kept in the file by channel id (`parked_links`) and is back on its components at the first start that has the channel. A start without any channel (the engine did not answer) costs no wiring. A returning link meets the rules of a drawn one; if its target slot got another source while it waited, the later one stands and the returning link is dropped (counted in the warning).
  - drops only a link that names an id which was nothing when the file was saved, or a component that is not in the file.

  When the load changed anything, the log has one `SOX: saved components were fitted to the channels of this start` warning with the counts, the file as it was is kept as `sox_components.json.bak` (the copy before it as `.bak.1`), and the file is rewritten at the next save. If the copy cannot be written the file and the older copies are left as they are (`copy_kept=false` on the warning). While links are set aside, every start logs `SOX: saved links wait for channels the engine does not have` with the channels.
  - Read before upgrading: a link into a channel that was saved by this version starts writing after a restart, where it used to stop. Check the saved links before the upgrade.
  - A file written before this version does not say which channel its links meant. Its links to channel components are kept as they are and are not made to write; the log has `SOX: saved links to channel components come from a file that did not record their channels` at every start until they are removed or drawn again.
  - An older version can still read a file written by this one.
  - A user component whose saved parent is gone is put under the `control` folder. Entries of the channel record that cannot be right (an id outside the channel range, an id or channel listed twice) are ignored and counted in the warning.
  - Removing a link that exists only on its source now reports success (it was removed before as well, but reported as not found).
  - Not covered: dynamic tags attached to **channel** components are stored by component id and do not follow their channel when the set of channels changes.

---

## [2.14.0] — 2026-12-03

A channel without a value is not taken for 0.0: steps S-75, S-76 and S-77 (R-50, R-64).

### Behavior changes (read before upgrading)

- **A virtual channel nobody has written reads `Unknown`, not 0.0 `Ok`** (R-50, S-75). A virtual channel has a value only while a level of its priority array holds one. Before any write, and after every level is released (a reload that drops a control output does this), it reads status `Unknown` with `cur` 0.0. It used to read `Ok`, as the C engine does; this is a deliberate difference.
  - REST, `/live` and the CLI show `Unknown` for such a channel, from the moment of the release. SOX has no code for `Unknown` and sends it as fault (1), as it already does for every `Unknown` channel.
  - A SOX logic component bridged to such a channel keeps its last value (next item).
  - A control loop or component that takes such a channel as an input is held until the channel is written, and logs one warning. At start-up a loop whose setpoint is written by a component is held for its first cycle, because loops run before components.
  - A written value of 0.0 still reads `Ok`.
- **A SOX component bridged to a channel no longer copies from a channel that is not `ok`** (R-64, S-76). The bridge (a component named `ch<NNNN>`, or a `ChannelRead`) copied the channel value whatever its status, so a dropped sensor reached the logic as a reading of 0.0. Now the value is copied only while the channel is `ok` and the value is finite; otherwise the component keeps the value it has.
  - This applies to every channel type and to every status other than `ok`: fault, down, disabled, stale, unknown.
  - The log has one `SOX: channel bridge held` warning when a bridge stops copying and one `SOX: channel bridge resumed` line when it copies again.
  - After a restart the value a held component keeps is the one saved in `sox_components.json`, which can be old. There is no time limit on a hold.
  - A bridge whose channel does not exist is held and logged the same way.
  - A sensor that changes between `ok` and not `ok` logs one line at each change.
  - Unchanged: the write direction (a bridge named after an output channel writes at level 17), the copy of an output channel's value back to its bridge, and the SOX wire format.
- **A SOX link drawn from a channel component's `out` slot carries nothing while the channel is not `ok`** (R-64, S-77). The same rule as the bridge above, for a link drawn in the editor from a channel straight to a logic input or to another channel. Before, a dropped sensor linked to an output channel wrote its 0.0 to that output at level 17.
  - The target slot keeps the value it has. An output that such a link drives keeps the last value written to it; it is not moved to a safe value.
  - After a restart, a held input that was never fed holds its saved or default value (often 0.0), and the logic computes from it. The same is true of a held bridge.
  - The log has one `SOX: channel link held` warning and one `SOX: channel link resumed` line per link.
  - Unchanged: links between logic components, links from a channel's other slots (`curStatus`, `enabled`), and the SOX wire format.

### Removed

- A read of a virtual channel no longer follows the channel's source link. Nothing in the server ever set that link.

---

## [2.13.0] — 2026-12-03

Sensor read path: steps S-71 and S-72 (R-30).

### Behavior changes (read before upgrading)
- The spike detectors follow a real change of level. Both the `spikeFilter` tag filter and the built-in SDP810 detector (channels 610 to 614) returned the old baseline for every rejected reading and never updated it, so a lasting step beyond the spike ratio (differential pressure when a fan starts, or its drop to zero when the fan stops) left the channel at its old value until the reading came back within the ratio. Now 3 rejected readings in a row that agree with the first of them (same sign and within the detector's ratio of it, or both below 1.0 in magnitude) are taken as the new level: the third is returned and becomes the baseline. A glitch of one or two readings is rejected as before. **A fault that lasts 3 readings is now accepted as a value**, and a real step reaches the output at its third reading (two readings late); on an SDP810 channel that also carries the `spikeFilter` tag the two detectors run one after the other and the step arrives at the fifth reading. A garbage I2C raw reading (bus error) and a non-finite value end the run, so repeated bus errors are not taken for a level; a failed read does not end it. For a polled input the poll is the reading that counts (next item, with its exceptions); a channel that is not polled counts every read (R-30, S-71).
- A read of a polled hardware input returns the value of its last poll and no longer reads the hardware. This applies to `GET /api/read?id=`, `watchSub` and `watchPoll`, `sandstar-cli read`, the `local_io` driver and the inputs of control loops and components. The value is at most one poll interval old (default 1 s); `sandstar-cli poll` runs a poll cycle at once. Before, each such read went to the hardware: it put an extra sample into the channel's spike, smoothing and rate-limit filters, advanced the retry cooldown of a failed channel, and blocked the engine for the time of a bus read (about 45 ms for an SDP810). A failed channel now leaves its retry cooldown on poll cycles only; reads used to shorten it. Still read from the hardware on every read: a channel that is not polled, an output (a write shows at once), a channel the poll has not read yet or not since the last reload, and a channel whose last poll ended in an error. A virtual channel is unchanged (R-30, S-72).
- A non-finite value no longer becomes the baseline of either spike detector. Before, one NaN switched the detector off until restart. It is returned unchanged; before, an infinite value was replaced by the baseline (R-30, S-71).

### Removed
- `CONSECUTIVE_FAIL_THRESHOLD` (engine): reaching it only reset the failure counter of a polled channel and had no other effect. The counter now counts poll errors in a row (R-30, S-72).

## [2.12.0] — 2026-12-03

Control reload release: steps S-66 to S-68.

### Behavior changes (read before upgrading)
- A reload with a changed `control.toml` no longer resets every loop and component. A loop or component whose name is unique and whose definition is the same as before keeps its state (PID integral, sequencer and timer state, enabled flag); one whose definition changed in any field, or whose name occurs twice, starts fresh and is named in the log (`control definition changed, state starts fresh`). A comment or a new order of the entries therefore resets nothing. The reply says how many kept their state: `control: reloaded <n> loops, <m> components (state kept: <a> loops, <b> components)` (R-29, S-67).
- A reload releases the priority level of a control output that the new `control.toml` no longer writes: the outputs of a removed loop or component, an output channel dropped from a loop, or the old level after `write_level` changed. Before, that level stayed set until the service restarted and kept every lower-priority writer off the output. **The output can move at the reload:** if a lower-priority level is set, the output goes to its value; if none is set, the output keeps its last value. Only a level written by the control runner is released; a level someone else wrote (for example over SOX) is left alone. The reply ends with `; released <k> control outputs` when any was released, with `(<n> output writes failed)` if the value of the next level could not be written to an output, and with `; could not release <m> control outputs` if a level is still set; the log names each channel and level (R-29, S-68).

### Changed
- `sandstar-cli reload` prints the reload summary on a second line after `ok` (for example `channels: 0 added, 0 removed, 0 modified, 16 unchanged | tables=17 | polls: … | errors=0; control: unchanged`); with `--json` the reply has a `message` field. Before, the summary was only in the engine log (S-66).
- IPC: new reply variant `EngineResponse::Done(String)`, appended to the enum. `sandstar-cli` and the engine are installed from the same package; a 2.11.0 or older `sandstar-cli` talking to a newer engine cannot decode the reply to `reload` and prints an error although the reload ran.

## [2.11.0] — 2026-11-27

Reload and control-loop release: steps S-58 to S-64.

### Behavior changes (read before upgrading)
- **A sensor channel whose table is not loaded reads as fault.** For analog inputs 1100-1723 the channel number stands for a sensor table. When tables are loaded but that one is not, the channel used to convert without a table and report a good value; it now reads as fault and logs one warning. Unchanged: a set-up with no tables at all (demo, simulator), and a row that gives `low` and `high` itself (R-63, S-60).
- **A `database.zinc` row can name `thermistor20K4` and `thermistor10K2_wts`.** These two tables were loaded but no channel could use them; a marker with the table's tag now binds it (S-60).
- **Every reload path reloads `control.toml`, and only when it changed.** `sandstar-cli reload` and `POST /api/reload` used to leave `control.toml` alone; they now reload it like SIGHUP does. On all three paths a `control.toml` with unchanged text no longer rebuilds the control loops, so a reload does not reset PID integrals, sequencer and timer state. A changed file still rebuilds all of them. A `control.toml` that cannot be parsed makes the reload reply an error (tables and channels are reloaded, the loaded loops keep running). When the tables or channels fail to reload, SIGHUP no longer reads `control.toml` (R-29, S-64).

### Fixed
- A reload of an unchanged configuration no longer reports auto-detected sensor channels as modified (S-59).
- A SIGHUP that arrives while a poll cycle is running is no longer lost. The log said the reload was deferred, but it never ran; now it runs when the poll returns (R-29, S-63).

### Internal
- The main event loop and its shutdown steps moved from `main()` to `run_loop.rs`, and are tested there. No behavior change (R-36, R-33, S-61).

### Tests
- Log capture in unit tests goes through one global subscriber; a log-counting test failed about twice in fifteen runs (S-58).

---

## [2.10.0] — 2026-11-25

Hardening release: 73 commits since the `v2.9.1` tag (maintenance steps S-5 to S-52). All of them were deployed to the field device as `2.9.0+<git hash>` builds while they were made; this entry gives them a version number. IDs in parentheses refer to the risk register and step log kept with the project notes.

### Behavior changes (read before upgrading)
- **Deleting a component deletes everything below it.** Children used to stay in the tree with a parent that was gone. The links and tags of every removed component go too. Applies to `/live`, RoWS, `/api/sox` and UDP SOX (R-61, S-55).
- **A failed configuration reload is reported as failed and changes nothing.** `sandstar-cli reload`, `POST /api/reload` and SIGHUP used to report success when the config directory was missing or `tables.csv` / `database.zinc` could not be read, and a bad `tables.csv` left the engine without tables. Now the reply is an error and the tables, channels and poll list stay as they were (R-62, S-55).
- **Links to nothing are refused.** Both components must exist; for a type the manifest knows, the slot must be one of its slots. `/live` and RoWS reorder accepts only the component's current children in a new order (R-60, S-55).
- **A reload with a table that cannot be loaded fails and changes nothing.** A malformed `tables.csv` line, a missing data file, a range column that is not a number or a data file with a line that is not a number used to cost only a warning; the reload went on with the tables that were left. A reload of a directory with neither `tables.csv` nor `database.zinc` is an error too. At start-up the service still starts and logs each table it left out as an error (R-63, S-56).
- **A table data file with a line that is not a number is not loaded.** The line used to be dropped and the shorter table loaded, which moved every point of the curve (R-63, S-56).
- **A channel whose conversion table is not loaded reads as fault and refuses writes of engineering values.** This covers a `database.zinc` row that names a table which is not loaded (at start-up and after a reload) and a channel whose table is gone after a reload. The input used to fall back to range scaling, or to a table picked by channel number, with a good status; the output used to get the engineering value written as a raw value. A raw write is passed on as before (R-63, S-56).
- **A reload with a `tables.csv` that lists no table, or lists a tag twice, fails.** The second table of a repeated tag could never be used (R-63, S-56).
- **HTTP writes need authentication when auth is configured.** Every HTTP write route is behind the auth layer (R-2, S-31). Editor WebSockets (`/live`, `/api/ws`, `/api/rows`) need a bearer token or the session cookie, and browsers must send an allowed `Origin` (R-52, S-32). The SOX tree and `/file/*` reads are behind the same editor gate (R-55, S-33); `PUT /file` accepts the session cookie only with an `Origin` (R-56, S-37). Auth stays off until it is configured per device (`DEPLOYMENT_CHECKLIST.md` §7).
- **The roxWarp cluster transport is fail-closed.** Without mTLS it does not listen or connect (R-54, S-36).
- **Non-finite values are refused.** NaN and ±inf are rejected on writes, bad channel limits are rejected at load, non-finite readings fault the channel, and driver reads and writes follow the same rule (R-9, R-10, R-49; S-25, S-27, S-28). roxWarp does not replicate non-finite values (R-45, S-14).
- **Control loops hold their outputs** when a setpoint or a component input is not `Ok` (R-35, S-29).
- **Dynamic tags are bounded:** Haystack tag names up to 63 bytes, values up to 4 KiB, 2 MiB in total; a batch is applied completely or not at all (R-48, S-46).
- **SOX channel writes go through one bounded queue** (capacity 64, one writer). When it is full a write is dropped and counted (`SOX: channel writes dropped`) (R-40, S-47).
- **BACnet:** a device missing at start is looked for again (30 s, doubling to 10 min); a device that stops answering backs off (30 s, doubling to 5 min) instead of being waited on at every poll; point failures are logged on change, with a reminder every 10 min, not on every tick (R-25; S-49, S-50).
- **MQTT:** the driver reconnects after an error (1 s, doubling to 60 s) and subscribes again; while the broker is not connected the driver is `Down`, reads fail and writes are refused; a config with `tls: true` is refused (TLS is not implemented) (R-25, S-51).
- **SIGTERM runs the graceful shutdown** (`systemctl stop` logs `engine stopped … reason="SIGTERM"`) (R-13, S-43).
- **Package contents:** the C-era scripts (`cutover-to-rust.sh`, `rollback-to-c.sh`, `validate-engines.sh`) and the `sandstar-rust-validate` unit are no longer installed; an upgrade removes the old unit file. `health-monitor.sh` is now shipped (R-22, R-23, S-52).

### Security
- Auth layering: HTTP write routes, editor WebSockets, SOX tree and file reads, late-merged routers inside the global layers (R-2, R-52, R-53, R-55, R-56; S-31 to S-37).
- SOX file transfer: path validation, session ownership of open transfers, chunk bounds (R-15, S-45).
- SMTP and MQTT passwords are masked in logs and API replies; `alerts.json` is written `0600` and atomically (R-14, S-48).
- Malformed network input is rejected in the BACnet, MQTT and Modbus drivers instead of panicking; dropped BACnet frames are logged, rate-limited (R-5 to R-8, S-24).
- roxWarp: peer timestamps are bounded and cluster timer intervals are validated at load (R-27, R-39; S-7, S-15).
- Credential-bearing tool scripts are ignored by git (S-6, S-9).

### Fixed
- `/live`, RoWS and the SOX REST API refuse numbers that do not fit their field instead of wrapping or cutting them: a component id above 65535 no longer reaches another component, an integer outside `i32` or a number too large for `f32` is not stored, a reorder list with an invalid id is rejected, and REST `invoke` answers 400 when the value was not written (R-33, S-54).
- Poisoned locks are recovered instead of aborting the process (REST, SOX, roxWarp, alerts) (R-4; S-16 to S-19).
- Engine calls from REST, WebSocket, driver and SOX paths have a 10 s reply timeout; WS push polls and the SOX refresh no longer block their loops; each WS connection uses one engine slot (R-28; S-20 to S-23).
- IPC connections are served off the main loop with total deadlines (R-28, S-42).
- SOX name intern tables no longer abort or fill up (R-47, S-26).
- Daily log files are pruned by the date in their name; the previous retention setting deleted nothing on the device's file system (R-41, S-7).
- Watchdog: the reason a watchdog device cannot be opened is logged; GPIO60 export is logged and retried in `initialize.sh`, and the engine retries opening it for about 5 minutes (R-42; S-7, S-8).
- Table files fall back to the path given in `tables.csv` (S-7).
- `soak-monitor.sh` and `health-monitor.sh` work on the device as installed (systemd 232, service user) and report real values (R-23, S-52).

### Changed
- MSRV 1.82; toolchain pinned to 1.99.1 in `rust-toolchain.toml` and CI; the stale ARM `--sysroot` flag is gone (R-21, R-38; S-5).
- CI runs on `develop` pushes and on pull requests; `tools/gates.sh` runs the local quality gates and a documentation reminder (S-9, S-11, S-12).
- Driver tick delivery is a separate function, for testing (S-22).
- Documentation brought up to date: research status blocks, overview, roadmap, deployment runbook, BACnet and MQTT setup guides (R-32, R-44; S-10).

### Removed
- Retired scripts moved to `tools/kaldirilanlar/` (kept for reference; not packaged) (S-52).

### Tests
- Tests for IPC command dispatch, the shared SOX operation layer and the `/live` write, link and event flows (R-33, S-54).
- 2,998 tests pass (`cargo test --workspace --no-fail-fast`), 0 clippy warnings.

## [2.9.1] — 2026-04-29

Phase 14.0G fix-pack, tagged `v2.9.1` (`44de90b`). The workspace version in `Cargo.toml` was not raised for this tag.

### Fixed
- `writeFloat` slot ordering on `/live`.
- Adding a link replaces an existing link to the same input.
- Dataflow runs after a mutation made over `/live`.

## [2.9.0] — 2026-04-25

Phase 14.0G: native editor backend, tagged `v2.9.0` (`03b4979`).

### Added
- The external Vue editor is served directly from the Rust binary, replacing the SkySpark + Fantom pod bridge: shared SOX op dispatcher with 5 editor-parity ops, `/live` WebSocket (Fantom dialect), `/live/sedonaState` bulk loader, `/file/*` kit and manifest endpoints.
- Editor integration test suite.

### Fixed
- End-to-end fixes found during production bring-up on the field device.

## [2.8.10] — 2026-04-20

### Added
- **Prometheus `/metrics` endpoint** (Option 1 observability pass). Text exposition format v0.0.4, zero new dependencies.
  - 18 counters and 5 gauges covering poll cycles, HAL errors, REST/IPC traffic, WS/RoWS activity.
  - `sandstar_build_info{version,git_hash}` gauge carrying build metadata as labels.
  - 3 new driver-framework counters wired into the actor's `sync_all` path: `sandstar_driver_sync_total`, `sandstar_driver_sync_errors_total`, `sandstar_driver_cov_events_total` (Phase 12.0B + 12.0D metrics).
  - Legacy `/api/metrics` JSON endpoint preserved.
  - 3 unit + 3 HTTP integration tests. Operator docs in `DRIVER_REST_API.md` §7.
- Deployed to production; `sandstar_hal_errors_total` immediately surfaced the known-bad SDP810 I2C sensor.

## [2.8.9] — 2026-04-18

### Added
- **Phase 14.0Aj** — `PUT /api/sox/comp/{id}/reorder` for child-order editing through the Web DDC REST surface.
- **Phase 14.0Ak** — `tests/sox_api_integration.rs`, 13 HTTP round-trip tests covering every `/api/sox/*` endpoint.
- **Phase 9.0b** — mDNS peer discovery for roxWarp clusters via `mdns-sd`. Opt-in through `ClusterConfig.enable_mdns`; static peer list preserved.

### Changed
- Deployed to production BeagleBone (new DHCP IP <device-ip>).
- ROADMAP audit pass 2: reconciled every `<100%` research-doc row; research coverage ~72% → ~99.75%. Only Doc 04 retains `<100%` (Xeto/Commit/Root Haystack ops, deferred).

## [2.8.8] — 2026-04-17

### Added
- **Phase 12.0F** — `LocalIoDriver` migrated to `AsyncDriver` with optional `EngineHandle` delegation. Production instance registered in `rest/mod.rs`. Engine's own poll loop untouched — pure façade.
- 3 engine-backed unit tests (mock `EngineCmd` responder).

### Removed
- Legacy sync `DriverManager` + stub `drivers::LocalIoDriver` — ~800 LOC of parallel-path test-only code deleted. `Driver` trait preserved for `AnyDriver::Sync` + mock fixtures.

### Deployed
- v2.8.2 → v2.8.8 on device; Phase 12 validated end-to-end with BACnet simulator + `ws_latency_test.py`.

## [2.8.7] — 2026-04-17

### Added
- **Phase 12.0D.WS** — bridged `CovEvent`s into the Haystack `/api/ws`. Each session subscribes to the broadcast, and matching watches force-poll on next push-timer tick (~200 ms latency bound). `RecvError::{Lagged,Closed}` handled defensively.

## [2.8.6] — 2026-04-17

### Added
- **Phase 12.0E** — `DriverMessage{id, payload}` + `on_receive` trait method (default `NotSupported`). `AnyDriver` dispatch, `DriverCmd::SendMessage`, `DriverHandle::send_message`, `POST /api/drivers/{id}/message` (auth-gated, 501 for un-overridden drivers).

## [2.8.5] — 2026-04-17

### Added
- **Phase 12.0G** — runtime driver lifecycle REST: create / open / close / ping / delete, plus batch `POST /api/syncCur`. Auth-gated; factory dispatches `bacnet`/`mqtt` by string.
- `check_auth` promoted to `pub(crate)`; closed a pre-existing gap where `POST /api/drivers/{id}/write` was unprotected.

## [2.8.4] — 2026-04-17

### Added
- **Phase 12.0D** — `CovEvent` broadcast channel. `DriverHandle::subscribe_cov()` returns a fresh `tokio::sync::broadcast::Receiver`. `sync_all` emits on first-read + change-of-value (bit-level `to_bits()` compare; NaN retriggers). Errors don't emit. Late subscribers get no backlog.
- `DEFAULT_COV_CAPACITY = 512`. 6 unit tests.

## [2.8.3] — 2026-04-17

### Changed
- **Phase 12.0C** — `sync_cur`/`write` trait methods switched from returning `Vec<(u32, Result<_>)>` to taking `&mut SyncContext` / `&mut WriteContext`. `AnyDriver` wrapper drains contexts for backward-compat — actor + REST callers unchanged. Four drivers migrated.

## [2.8.2] — 2026-04-17

### Added
- **Phase 12.0B** — `PointStatus::{RemoteDisabled, RemoteDown, RemoteFault(String)}` variants. `from_driver_error(&DriverError)` maps comm faults to the right remote variant. `sync_all` populates per-point status so `/api/drivers/{id}/status` shows real remote health.

## [2.8.1] — 2026-04-17

### Added
- **Phase 12.0A** — generic `DriverLoader<L>` trait. Replaced ~417 lines of `load_bacnet_drivers` + `load_mqtt_drivers` duplication with one helper.

## [2.8.0] — 2026-04-17

### Added
- **Project C (Phases M1–M4)** — pure-Rust MQTT v3.1.1 driver via `rumqttc` 0.24. `MqttValueCache` (600 s max age), publish on write (plain `f64` or `{"value":N}` envelope iff `value_path` set), shared 5 s tick task pattern from BACnet. Value-flow verified against local mosquitto (`mqtt_pub` → `/api/read`).

## [2.7.0] — 2026-04-16

### Added
- BACnet Stage 2 — sync results wired to `engine.write_channel` at level 16, duration 30 s. BACnet values now flow end-to-end; `/api/read?id=N` returns the polled value.

## [2.6.x] — 2026-04-15

### Added
- **v2.6.1** — shared driver tick task; `handle.sync_all()` every 5 s with `MissedTickBehavior::Skip`.
- **v2.6.0** — `load_bacnet_drivers()` calls `register_point` + `add_poll_bucket` for each configured object.
- BACnet operator guide (`BACNET_SETUP.md`).

## [2.5.x] — 2026-04-14

### Added
- **v2.5.1** — **Phase B8.2** — COV subscription renewal at 240 s (80% of 300 s lifetime) piggybacked onto `sync_cur`, no background task.
- **v2.5.0** — **Phase B10** — BVLL Register-Foreign-Device + Forwarded-NPDU + BVLL-Result. Auto-registration in `open()` (non-fatal on failure). Who-Is over local broadcast + BBMD distribute.
- **Phase B8.1** — `CovCache` with `max_age`-based expiry processed inline on all 6 recv loops as a side-effect.

## [2.3.0] — 2026-04-13

### Added
- **Phase B9** — ReadPropertyMultiple. `RpmRequestSpec` + `RpmResult` structs, APDUs, `BacnetDriver::read_properties_multiple`, `sync_cur` refactored to batch by device with fallback to individual reads on error.

## [2.2.0] — 2026-04-12

### Added
- **Phase B7** — BACnet WriteProperty. `encode_write_property`, `BacnetDriver::write_property`, `AsyncDriver::write()` dispatcher (Real for AI/AO/AV, Enumerated for BI/BO/BV, priority 16). Validated end-to-end against `bacnet_sim.py`.

## [2.1.x] — 2026-04-11

### Added
- **Phase B5** — REST integration via `DriverHandle` (replaced legacy `SharedDriverManager`). `SANDSTAR_BACNET_CONFIGS` env var. E2E test.
- **Phase B4** — `learn()`, `read_object_list`, `read_object_name`, `BacnetValue::Array`.

## [2.0.0] — 2026-04-10

### Changed
- **Pure Rust VM completion.** Deleted `csrc/` (27 C files, 6,839 lines). `ffi.rs` + `runner.rs` deleted. `build.rs` became a no-op. **Zero C code in the repository.** 88 native methods active. Binary fully static (no `.so` dependencies). Deployed to BeagleBone as 1.8 MB `.deb`.

## [1.x] — 2026-03

Initial Rust migration run (Phase 0–10). Channel model, HAL, REST, WebSocket, SOX/DASP, SCRAM auth, TLS, visual DDC programming, control engine (PID + sequencer + 35 components), SimulatorHal, security hardening, ARM cross-compile. Details in `docs/Progress/ROADMAP_v2.md`.
