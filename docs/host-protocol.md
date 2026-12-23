# Ratspeak Core host protocol

Ratspeak Core runs one long-lived host process, `ratspeakd`, per profile.
The host owns the profile: the database, the identities and the network
interfaces. Apps are clients of it: Ratspeak (the messenger), Ratspeak Core
(the network app) and `ratspeakctl`. They talk to the host over a local socket
with the protocol below.

Rust clients should use the crates rather than speak the wire themselves:

- `ratspeak-api`: the typed contract. Every command is a type with its wire
  name, its arguments and its reply; every event names its payload.
- `ratspeak-ipc-client`: `HostClient` (connect, call, subscribe) and
  `HostLink`, which reconnects and resubscribes on its own.

## Endpoint

The host listens on one endpoint per data root:

- Unix: the socket `<data root>/.ratspeak-host.sock`, mode 0600. When that path
  is too long for a socket address, `ratspeak-host-<hash>.sock` in
  `$XDG_RUNTIME_DIR` (or the temporary directory).
- Windows: the named pipe `\\.\pipe\ratspeak-host-<user SID>-<hash>`, open to
  the current user only, so another user's host never holds its name.

- Android, across apps: Ratspeak Core's service hands the caller one end
  of a socket pair over binder (`IRatspeakHost.openConnection`) and the host
  serves the other end as an adopted connection. The binder's signature check
  is the trust, so neither end checks the peer's user, and the service picks
  the one client kind the caller's package may use: a hello naming another is
  refused `forbidden`. Rust clients connect with `Endpoint::Handoff`, which
  asks the process's handoff connector for a fresh socket on every connect.

`<hash>` is the 64-bit FNV-1a hash of the data root path, in 16 hex digits.
The data root is `RATSPEAK_DATA_DIR` when set, else Ratspeak's directory in
the platform data directory. Both ends of a socket or pipe refuse a peer
running as another user.

## Frames

Every frame is a 4-byte big-endian length, then the body: one kind byte and
its payload. The length counts the body. A body is at most 4 MiB.

| Kind | Payload |
|---|---|
| `1` | One JSON message (below). |
| `2` | A binary reply: the call id as a big-endian `u64`, then the bytes. |
| `3` | A stream frame, either direction, protocol 1.1: the stream id as a big-endian `u32`, then the data. |

A malformed frame closes that connection, and only that one. A peer sends
kind 3 only after a welcome at protocol 1.1 or later; the host ignores a
stream id it did not open on that connection.

## Handshake

The client speaks first:

```json
{"type": "hello", "protocol": {"major": 1, "minor": 1}, "app_version": "0.1.0",
 "client": "cli", "api": {"min": {"major": 1, "minor": 0}, "max": {"major": 1, "minor": 0}}}
```

- `protocol`: majors must match; both sides then speak the lower minor. 1.1
  adds stream frames; a 1.0 peer never sees one.
- `api`: the contract versions the client works with, both ends included; a
  client names the version it was built against. From 1.0 every change within
  a major is additive, and a host also serves clients of the minor before its
  own (N-1), so the two apps can update in either order. A break bumps the
  major. 0.x versions promised each other nothing.
- `client`: `messenger`, `network_app` or `cli`. `browser` and `third_party`
  are refused until scoped access exists.
- `token`: a host started with app-token trust (iOS, where every app runs
  as one user) makes a 32-byte token per run, sent as 64 hex characters, and
  admits `network_app` and `cli` only with it (`forbidden` otherwise). Only
  Ratspeak Core can read it. The messenger needs none; a connection
  handed over for one kind (`adopt`) needs none either. Other hosts read no
  token.
- `capabilities` is optional, a list of names. The host reads two and ignores
  the rest: `alerts_only` (a messenger that only posts its alerts is sent only
  what those need) and `stretches_passcodes` (see [Passcodes](#passcodes)).

The host answers with a welcome, or a rejection and a closed connection:

```json
{"type": "welcome", "protocol": {"major": 1, "minor": 1}, "api": {"major": 1, "minor": 0},
 "host_version": "1.0.0", "epoch": "…", "igen": 4, "rgen": 2,
 "identity": {"locked": false, "active": "…"}}
{"type": "rejected", "error": {"code": "version_mismatch", "message": "…", "update": "network"}}
```

On a version mismatch, `update` names what to update: `app`, `network` or
`both`.

## Calls

```json
{"type": "call", "id": 7, "name": "api_version", "payload": {}, "igen": 4}
{"type": "reply", "id": 7, "result": {"version": "0.1.0"}, "igen": 4}
{"type": "reply", "id": 8, "error": {"code": "not_found", "message": "…"}}
```

- `name` is a command's wire name and `payload` its arguments, with the
  camelCase keys the contract gives them. `api/wire-contract.json` lists every
  command's arguments and reply as JSON Schema.
- Ids are the client's; replies can arrive in any order.
- A command whose reply is bytes answers with a binary frame for the id.
- `igen` is the identity session. The welcome, every reply and every event
  carry the newest one; send it back with each call. A call from a session
  that has ended gets `conflict` and changes nothing.
- Replies that carry a secret (a recovery phrase, a key) go only to the
  network app and the CLI; other clients get `forbidden`.
- A wrong passcode or PIN is `unauthorized`. After several in a row, counted
  across restarts, each next try has a longer wait. Nothing is erased. Hosts
  before 1.1 could send `tries_left` in an error; no host does now.
- The messenger may call only `ratspeak_api::MESSENGER_COMMANDS`; anything
  else this host has answers `forbidden`. Its network controls switch, pause
  and resume connections (never a server this device hosts), set Bluetooth
  Peer's time, turn Local Network on with its defaults (no `options`), and
  announce. Adding, editing, hosting, keys and identities are the network
  app's.

### Passcodes

Checking a passcode or PIN takes one Argon2id run: 19 MiB for a moment on a
phone. iOS ends Core's tunnel at 50 MiB, so there the app that sent the
passcode does the run. An app that names `stretches_passcodes` must handle
this answer to any call that carries one:

```json
{"type": "reply", "id": 9, "error": {"code": "passcode_unchecked", "message": "…",
 "stretch": [{"at": "/secret", "trimmed": false, "salt": "…",
              "m_cost": 19456, "t_cost": 2, "p_cost": 1}]}}
```

For each entry, run Argon2id (version 0x13, 32 bytes out, `m_cost` in KiB)
over the UTF-8 string at the JSON pointer `at` in the payload, without its
outer whitespace when `trimmed`, with `salt` from hex. Then make the same call
again with every answer so far in the payload's `stretched`: each entry as it
came, plus `key`, the output in hex. A call can ask more than once, for a
current passcode and then a new one; stop after five calls.

- Nothing has happened and no try is counted until the host has what it asked
  for. It then judges the passcode, counts the try, and holds the waits itself.
- `ratspeak_vault::assist::answer` does the work for a Rust app.
- A `key` opens what the passcode opens. Never store or log one.
- An app without the capability is never asked: the host does the run when it
  has the memory, and answers `passcode_unchecked` or a retry message when it
  has not. Hosts outside iOS never ask.

Error codes of the protocol itself:

| Code | Meaning |
|---|---|
| `version_mismatch` | The versions do not suit each other; see `update`. |
| `unknown_command` | This host has no such command; it is older than the client. |
| `conflict` | The identity session ended or is switching; reload, then retry. |
| `not_ready` | The host is starting. |
| `locked` | The active identity is locked; its data waits for the unlock. |
| `core_off` | The offline host cannot do this while Ratspeak Core is off: "Turn on Ratspeak Core for this." (API 1.1) |
| `bad_request`, `unauthorized`, `forbidden`, `not_found`, `internal_error` | As named. |

Commands return their own codes besides these, such as
`database_unavailable` or `service_unavailable`.

## Events

```json
{"type": "subscribe"}
{"type": "subscribe", "after": {"epoch": "…", "igen": 4, "seq": 120}}
{"type": "event", "epoch": "…", "seq": 121, "igen": 4, "rgen": 2, "name": "stats_update", "payload": {}}
{"type": "resync", "epoch": "…", "igen": 5, "reason": "identity_changed"}
```

- `subscribe` starts the event stream, replaying what came after `after`. A
  new `subscribe` replaces the stream.
- `epoch` changes each time the host starts; `seq` counts events within it.
  For periodic full-state events, such as `stats_update`, only the latest of
  each is replayed. `attention`, `app_route`, `identity_error`,
  `path_index_delta` and Activity events carry `seq` 0 and are never
  replayed. `stats_update` and `network_reach` come while some client is
  visible or a CLI client is subscribed.
- Paths: `get_path_index` returns `{revision, entries}`, every known path by
  destination. `path_index_delta` (`{base, revision, upsert, remove}`) goes to
  a kind of client only while one of that kind is visible (the CLI always);
  apply it only to an index at `base`. `stats_update` and `network_reach`
  carry `path_index_revision`: an index at another revision reads
  `get_path_index` again, a hidden client once it is shown. Revisions never
  repeat, across host restarts too.
- `attention` reports what may want the user's attention for the active
  identity: a stored message, a game action that applied, channel activity a
  room's notification level allows, a ringing call. The host shows no alert
  itself; a client decides whether and how to.
- `app_route` asks one app to open a place (`{"app", "route", "arg"}`), sent
  when the other app calls `request_app_route`. Only clients of the named kind
  (`messenger` or `network_app`) and the CLI receive it; the reply's
  `delivered` says whether one was attached. It needs no identity session and
  answers while an identity is locked. Ratspeak Core's routes are
  `identity`, `hosting`, `connections`, `connections_new` (optional `tcp` opens the public server picker),
  `message_activity` (64-hex message ID with optional `/retryable`), `connection` (arg: interface
  key), `overview` and `path` (arg: destination hash); the desktop app opens
  the nearest view for each. Ratspeak's welcome adds `setup` (arg `restore`:
  setup without Create), `identity` (arg `backup`: the recovery phrase, behind
  its confirmation) and `tour_connect` (the tour's connect step). Ratspeak's
  route is `tour` (arg `announce` once a server was chosen, `skipped`).
- Client alerts: an app that cannot post its own alerts while away (Ratspeak
  on iPhone and iPad) calls `register_client_alerts` with a `message`
  (`{text, tap, plural?, tap_many?}`) and a `call` (`{text, hint?, tap, answer?, decline,
  sound?, missed?: {text, tap, title?, call_back?, message?}}`). Message and
  missed-call text and a call's `hint` (its second line, shown under the
  text) take no placeholders; call text and a missed call's `title` may name
  `{name}` (a missed call the host cannot name keeps the app's name). Links
  use the app's own scheme, at most 512 bytes, and may name `{source}` and
  `{thread}` (messages), `{call}`, `{source}` and `{name}` (a call's `tap`
  and `answer`; the name percent-encoded, at most 64 characters, empty when
  it holds control characters), `{call}` and `{source}` (a missed call's
  `tap`) or `{source}` (its `call_back` and `message`, the links of its Call
  back and Message actions). A registration belongs to the caller's
  kind and is kept across restarts; `unregister_client_alerts` removes it.
  Ratspeak Core posts an app's message alert for a stored message in a
  conversation that is not muted; with `plural` (which may name `{count}`)
  the app has one message alert (`<app>.messages`) that counts the messages
  since the person last saw them, `text` for one and `plural` for more, and
  opens the newest message's conversation, or `tap_many` once more than one
  conversation is in the count; a tap or a swipe (`client_alert_action` with
  `seen`), the app on screen or the app attaching withdraws it and starts the
  count over. It posts its call alert once for a ringing call
  (its sound plays once; the alert stays silent until ringing ends), only
  while notifications are on and none of the app's windows is visible. When
  ringing ends unanswered and undeclined (the caller hung up or the ring timed
  out), the call alert gives way to the `missed` alert (kind `missed`, id
  `<app>.missed.<link>`); an answer or a decline only withdraws it. Alerts are
  withdrawn when the app comes on screen, a switch begins, the identity locks,
  notifications go off, the conversation is muted (messages), or ringing ends
  (calls). `api_client_alerts` and the
  `client_alerts_changed` event are the network app's (and the CLI's), and so
  is `client_alert_action` (`{alertId, decline, seen?}`), which rejects the call
  while it still rings, or takes a counted message alert away as seen. Only a
  host with somewhere to post (iOS's tunnel) posts.
- Hand-over (iPhone and iPad): standalone Ratspeak stops its own host and
  stages its whole profile under Ratspeak Core's data root in
  `.handover-incoming/`, by renames (`profile_move::move_into`); `.complete`,
  written last, makes it the offer. `api_handover` lists it for the network
  app: per identity its hash, LXMF address, name, message and contact counts,
  whether Ratspeak was using it, whether it is already here and what a merge
  adds, and whether a PIN or a security key holds it. With no identity here
  (`takes_whole`), the host takes the whole profile when it next starts.
  Otherwise `import_handover` (`{switchTo}`) imports every staged identity
  beside this host's own, a duplicate merged (messages by message hash,
  contacts by address with this host's row kept, outbound tickets with the
  later expiry, the copy's ratchet keys kept for decryption; keys, PIN, name
  and stamp cost unchanged), with `handover_progress` per identity. One that
  fails stays staged for another call. Once everything is taken the host
  writes `.handover-received` (`{whole, identities}`) in its data root and
  removes the staged profile; Ratspeak waits for that receipt before it
  deletes what is left of its own copy. Both commands are the network app's.
- `api_setup_create` (`{"displayName"}`) creates the first identity for a
  client that may not see secrets: a name of at least 2 characters, refused
  once an identity exists, and a reply shaped as `api_setup_complete`'s
  without the recovery phrase, which only Ratspeak Core reveals.
- `resync` means the client's view is stale: the host restarted
  (`epoch_changed`), the identity session changed (`identity_changed`), or the
  client fell behind (`gap`). Reload what you show; live events keep coming.
- `api/wire-contract.json` lists every event's payload. Each client kind gets
  the events meant for it: the messenger does not receive Activity, the
  clients list, `stats_update`, `hub_interfaces_update`,
  `client_alerts_changed` or `handover_progress`.
- `host_clients` (the call and the event) lists the attached apps, each with
  its display `name` and `attached: true`, then each app that attached in the
  last 30 days and is not attached now (`attached: false`, `connected_at` its
  last visit), so Turn off can name the apps going offline. The CLI is never
  remembered. The messenger may call it but does not receive the event.
- `network_status` (and `api_network_status`) is the network in brief: each
  way of connecting (`tcp`, `ble`, `local`, `lora`) with its connections and
  their states, Bluetooth Peer, pause, the last announce and reach. Servers
  this device hosts are left out. It is sent when it changes, at most once a
  second, and again in each new identity session.

## Audio device

A host without a microphone and speaker of its own (Ratspeak Core on
Android) records and plays through an app's audio device; desktop hosts use
their own. The device's app attaches over a protocol 1.1 connection:

- `audio_attach` (`{}`): this connection is the audio device. The latest
  attach wins; closing the connection releases it. A 1.0 connection gets
  `bad_request`.
- `audio_detach` (`{}`): release it, if this connection holds it.
- `audio_played` (`{"stream", "frames"}`): the 20 ms frames of an output
  stream the device has played in all since its `audio_open`. Voice-message
  playback keeps about 1.5 s ahead of it, and ends once every frame sent is
  played.
- `audio_interrupted` (`{"stream"}`): the device's system took its audio
  (a phone call, another app). A voice message's recording on that stream
  ends and the host sends `voice_memo_interrupted` with its `session_token`;
  its playback ends as if finished. A call carries on.
- `audio_stats` (`{"stats": {"stream_in", "stream_out", "received",
  "played", "underruns", "dropped", "captured", "unsent", "restarts",
  "closed"}}`): what the device counted for a call's streams since their
  `audio_open`, in 20 ms frames, every few seconds and once as they close.
  The host folds the latest into the call audio summary it logs every 5 s
  and when the call's audio stops (`call audio`).
- `voice_set_external_busy` (`{"busy"}`): the device is on another call (a
  phone or FaceTime call). While any connection says so, a call that arrives
  meets a busy line; a closed connection's word goes with it.

These answer for the connection that sends them, whatever its identity
session or lock. The host then sends two events to the attached connection
alone, outside the event stream (`seq` 0, never replayed):

```json
{"type": "event", "name": "audio_open", "seq": 0, "payload": {"stream_in": 4, "stream_out": 5,
 "purpose": "call", "sample_rate": 48000, "channels": 1, "frame_ms": 20}, …}
{"type": "event", "name": "audio_close", "seq": 0, "payload": {"stream_in": 4, "stream_out": 5,
 "reason": "ended"}, …}
```

- `purpose` is `call`, `memo_record` or `memo_play`. The device records into
  `stream_in` and plays `stream_out`, as kind 3 frames of signed 16-bit
  little-endian PCM, mono, 48 kHz, 20 ms (960 samples, 1920 bytes).
- `reason` is `ended` (the call or message is over), `replaced` (another
  connection attached) or `detached`. A connection that closed hears nothing.
- With no device attached, recording a voice message fails as an unavailable
  microphone, and playback cannot start. A call waits for a device muted, and
  when its device goes it carries on muted until the next attach opens new
  streams.
- `HostLink` keeps a paused connection while streams are open on it, so a
  call or a message playing in the background is not cut off.

## Other messages

- `{"type": "set_visibility", "visible": true}`: whether this client is on
  screen. A messenger on screen counts as the device being in the foreground
  (an inbox check is due when it comes forward). The host starts with no
  window: it polls its network every 15 s until a client reports one on
  screen, then every 2.5 s. With `"visible": false`, an optional
  `"picking": true` says the app opened a file picker or camera itself, so
  its lock waits longer.
- `{"type": "shutdown", "reason": "…"}`: stop the network for every app.
  Honoured from the network app, the messenger (its Shut down) and the CLI;
  the host exits with success, so no supervisor restarts it.

## The profile beside the host

- `<data root>/.ratspeak-host.lock`: the owner lock. Every host holds it, and
  so does Ratspeak 1.0.35 and later, so a profile never has two writers.
- `.ratspeak-host.owner`: `{app, version, pid, phase}` written right after the
  lock is taken and removed when the host stops; `phase` is `starting` (with
  `stage` `encrypt` and the database's `bytes` while it encrypts a plain one),
  `adopting` (with `stage`: `copy`, `update`, `check`, and the database's
  `bytes`), `serving` or `offline` (the offline host, which a full host may
  displace). A held lock with no live record is Ratspeak 1.x.
- `.ratspeak-host.off`: the person turned Ratspeak Core off on a computer. A
  host stopped by a client with reason `turn off` or `shut_down` writes it;
  `ratspeakd --core-agreement` (Core's own launches, the login agent included)
  then exits 8 (success when supervised) without touching the profile. Only
  Turn on clears it.
- `.ratspeak-host.failure`: `{reason, schema?, short_by?, detail?}`, left by a
  host that could not open the profile and cleared by the next start:
  `newer_schema` (exit 4), `legacy_profile` (exit 5), `no_space` or
  `adoption_failed` (exit 6; `short_by` is the free space still needed),
  `key_lost` (exit 10; this device's keystore has no key for an encrypted
  profile), or `keystore_unavailable` (it did not answer; a later start may
  work).
- `.ratspeak/profile.key` (and `.copy`): the key the profile is encrypted
  under, wrapped by a secret in the device's keystore and by each software
  identity's key. A host with no keystore keeps the secret in
  `.ratspeak/device.key`, and copying the folder then copies the key. Without
  them an encrypted profile cannot be read; back them up with it.
- `ratspeakd --recover` opens a `key_lost` profile again, with no host running:
  it reads `{"secret": …, "pin"?: …}` on standard input, `secret` being the
  recovery phrase or an exported key of any software identity in the profile
  and `pin` a protected export's, and prints `{"ok", "reason"}`,
  the reason null or one of `not_a_key`, `backup_pin`,
  `no_such_identity`, `keystore_unavailable`, `busy`, or `failed`. A refusal
  changes nothing.
- `.ratspeak/device.restored`: the keystore's secret, as an Android backup
  encrypted end to end or a direct transfer between phones brings it. The next
  host moves it into the keystore and deletes the file.
- A profile below schema 100 is Ratspeak 1.x data. `ratspeakd --adopt` (Ratspeak
  Core's own launches, or a terminal app after the person agreed) adopts it
  once: free space checked, a verified copy in `.ratspeak/backups/before-2/`
  (removed once the profile is encrypted, else kept 7 days), one transaction, `.ratspeak/adoption.json`. Without `--adopt`
  it exits 5 and changes nothing. Under `--supervised` exits 4 to 6 and 10 end with
  success, so no supervisor restarts a host that cannot help.
- `host_info` adds `encryption`: `{"on": true}`, or `{"on": false, "reason",
  "short_by"}` for a profile served plain because it could not be encrypted
  this time (`keystore`, `no_space` with the bytes still to free, or
  `failed`); the next start tries again. Absent from an older host.
- `host_info` adds `core_version`, `schema` and `adoption`: `{"state": "none"}`
  or `{"state": "done", "from_schema", "at", "copy_until", "notice"}`;
  `api_adoption_notice_seen` sets `notice` false for every app.

## The offline host (API 1.1)

While Ratspeak Core is off, Ratspeak may open its messages through the
offline host: Ratspeak Core's host on `Profile::Offline`, at the profile's own
endpoint. It opens the database and the identity's files and nothing else:
no Reticulum, LXMF router, voice, interfaces, announces or configuration
writes, and it never migrates, adopts or takes a hand-over.

- `host_info` adds `"mode": "offline"` (absent from a full host) and reports
  `stage` `offline`; the owner record's `phase` is `offline`.
- `ratspeak_host::offline` classifies every command as storage (served) or
  network; a network command answers `core_off`, ahead of the messenger's own
  refusals. A command added later is network until it is classified.
- A send is kept, not sent: its history row and outbox record are written,
  and `lxmf_step` says `{"step": "waiting", "reason": "core_off"}`. The next
  full host's outbox resume signs and sends it as the same message. A retry
  with the same `client_msg_id` answers with that message.
- `api_network_status` answers `{"core": "off", "connected": false, …}`; the
  offline host never emits `network_reach`.
- An active identity with a PIN or a hardware key stays `locked`: unlocking
  needs Ratspeak Core.
- `ratspeakd --offline [--data-dir PATH]` serves until 30 s after its last
  messenger leaves (from its start too). It refuses with exit 9, writing
  nothing, a profile with no identity, a locked identity, a schema not exactly
  this build's, or Ratspeak Core's agreement not accepted; exit 3 when the
  profile is in use. It takes no `--adopt`, `--core-agreement` or
  `--supervised`.
- `ratspeakd --offline --probe` prints `{"ok": bool, "reason": "…"}` (`ok`,
  `agreement`, `no_identity`, `locked`, `busy`, `schema`) and writes nothing.
- A full host that finds the profile held by an offline one connects as the
  CLI, sends `{"type": "shutdown", "reason": "yield"}`, and waits at least 5 s
  for the lock.

## `ratspeakctl`

`ratspeakctl` is the CLI client, built with `ratspeakd`:

```sh
ratspeakctl [--data-dir PATH] <command> [JSON arguments]
ratspeakctl [--data-dir PATH] events
ratspeakctl [--data-dir PATH] stop
ratspeakctl [--data-dir PATH] pair [--minutes N] [--approve-automatically]
ratspeakctl commands
ratspeakctl help <command>
```

A call prints the reply as JSON; `help <command>` lists its arguments.
`events` prints one event per line, `<name> <payload>`, and a line
`resync <reason>` where events were missed. `stop` returns once the host
process has exited, which it tells by the profile's owner lock,
`<data root>/.ratspeak-host.lock`, coming free. `pair` shares the device's
page (Your devices), prints a pairing QR code in the terminal, and asks
whether to approve the phone that scans it; `--minutes` keeps the code open
up to 43,200 minutes, and `--approve-automatically` pairs every phone that
scans it without asking, for an unattended host.
