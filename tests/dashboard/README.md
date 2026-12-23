# Dashboard checks

Run the frontend checks from the repository root with Node.js:

```sh
./dashboard/build-css.sh
for test in tests/dashboard/test_*.js; do node "$test" || exit; done
```

These checks exercise the shipped dashboard controllers and CSS. They stay
outside `dashboard/` because Tauri embeds that directory into every app build.

`test_host_card.js` drives the network service card (Settings › Network
service) through every host state: the controls each state offers (no Stop:
Turn off is in Settings), one action at a time, error copy, the gate that replaces every
view while the service is down, and
the single reload that reattaches views when it returns or when the shell sends
`host_resync` because it could not replay what the page missed. `test_host_clients.js` covers
the connected-apps list: payload validation, ordering, labels and escaping,
only connected apps listed, and the apps Turn off names.

The attachment picker, uploader and download checks live in Ratspeak with that
UI. The host side is here: `cargo test -p ratspeak-host --test
attachment_staging --locked` runs the staging commands against real private
files and image codecs. `test_voice_memos.js` likewise covers only the host,
runtime and native audio contract for voice messages.

`test_native_theme.js` exercises the shipped appearance controller against a
deterministic native-window/media-query model: System releases the override,
explicit modes stay explicit, rapid updates serialize, and failed saves can
return to System even when media events coalesce. It also protects the existing
Android and GTK paths. This does not replace a Windows/WebView2 OS-theme check.

`test_network_connections.js` runs the Network view's controllers (the map
and Connectivity): a connection that could not start says so on its row,
one entry per configured server with Local Network's devices and a server's
clients never rows of their own, and the tray's New Interface kinds
(`RS.networkView.openAdd`).

`test_host_routes.js` covers every route Ratspeak hands to this window with
`request_app_route` (`HOST_ROUTES` in nav.js; the tray forwards them on the
desktop, the host's `app_route` brings them on Android): setup and restore,
Identity and its phrase, Hosting, Network and each new interface kind,
Activity at a message, the connect step, and Settings at a section.

`test_identity_key_authorization.js` covers showing and exporting keys and
recovery phrases: a confirmation for an identity without a PIN, the PIN
sheet that keeps a wrong PIN inline for one with a PIN, and what each export
sends. `test_invoke_bridge.js` checks that copied secrets go to the shell,
which clears them, and never fall back to a copy that stays.

`test_diagnostic_log.js` covers Settings › System › Diagnostic Log: the row
appears only where the host keeps a log, a change goes through the host and a
refused one goes back, and the viewer shows the log's tail as text with Copy
and Save.

`test_login_item.js` covers Settings › Network › Start at login: the row shows
only where the shell offers it, one change goes through the shell at a time and
a refused one reads the real state back, and the copy and Open Login Items
button explain an agent turned off in System Settings or a copy run from a disk
image.

`test_tray.js` covers the menu-bar or tray menu's routes, Settings › Network
service › Stop on close, and Turn off: the page takes a waiting route once (at
load or on the shell's `app_route` nudge), opens a new interface through the
Network view's own way for it, ignores unknown views and kinds and anything
during onboarding, and the rows show only where the desktop shell answers, with a refused
change going back. Turn off names the apps that go offline, closes the desktop
app with the network or stops Android's service, and with the network already
off closes the app at once. The tray has no switch here.

`test_agreement.js` covers the first-run agreement: the kit's step
(`RS.kit.agreement`: the documents to read and one tick, Continue
`aria-disabled` until it, focus and a visible focus to the tick on an early press, the waiting button's colours and
the focused row's summary in CSS, Back waiting out a save, saving and its
failure, the update plan) and this app's use of it in the real setup view over
`fixtures/mini_dom.js`, a small DOM kept byte-identical with the messenger's:
"Your data" first of four between the welcome's choice and the chosen path, with
Back and Escape to that choice, Before you continue and Updated policies over a
profile in use, titles focused on phones too, Settings' policy names and order,
and on iOS the step before the first Start with Don't Allow's off step.

`test_setup_first_run.js` runs first run across the page's reloads with `host.js`
beside setup, over a host that keeps its state and sends `host_state` as a real
one does: setup holds the page (no reload under its steps or the start screen),
a setup status the host did not answer never opens the app, and a host that is
away leaves the page to the service gate. On iOS it also covers Get message
alerts at the end of each path, shown only while iOS has no answer.

`test_net_status.js` is the messenger's own check of the shared kit's status
component; `ui_kit.js` and `07-ui-components.css` are byte-identical to the
messenger's. `test_tray_status_words.js` holds the tray's status line
(`src-tauri/src/tray_status.rs`) to the kit's words through
`fixtures/net-status-words.json`, which the Rust test reads too.
`test_sidebar_reach.js` covers the ring and word in the sidebar foot.
`test_private_network_qr.js` covers private network sharing: the shipped
encoder loaded unchanged, a real encode and decode, import from an image or
pasted text, and no camera anywhere in this app.

`test_devices.js` covers Your devices (iPhone and iPad) and Hosting › Share
this device over the real `index.html`: each part shows only where the host's
gate allows it (`client_available`, `serve_available`; the VPN explainer on iOS
only), each device's line, Open page always through `bridge_page_login`, a
radio-only or removed computer opening its menu instead, Rename and Remove, Add
a device through the shared scanner to the computer's approval (and Cancel
cancelling it), Add a phone's code, a request with Approve and Refuse, the
phones list, and no visible "bridge" or "overlay".

Suites shared with Ratspeak keep only what this app shows (no conversations,
Channels, Games or Home): `test_activity_bootstrap.js`, `test_css_contract.js`,
`test_frontend_foundations.js`, `test_identity_switch.js`,
`test_locked_identity.js`, `test_mobile_sheet_navigation.js`,
`test_mobile_keyboard_sheets.js`, `test_progress_sheet_insets.js`,
`test_secret_copy.js`, `test_toast_design.js`, and
`test_update_release_notes.js`.

