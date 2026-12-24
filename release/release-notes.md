## v1.0.3

### Added

- Messages, attachments, contacts, identity keys, and recovery phrases are encrypted on this device. Data you already have is encrypted once, the first time this version starts.
- If a restored backup or a new device brings your data without its key, your recovery phrase, a Ratspeak backup, or an identity key opens it.
- On iPhone, Settings › Privacy can keep a copy of the key in iCloud Keychain, so a new iPhone restored from a backup opens your data by itself. It’s off until you turn it on.
- Identity reminds you to save your recovery phrase until you do, or close the reminder.
- One passcode locks both apps, if you want one, and Face ID, Touch ID, or your fingerprint opens them. After a restart, type it once.
- Radios can use a network name and passphrase, for private networks. They’re in the radio’s settings.
- If a Ratspeak 1.x database is damaged, the update keeps everything that still reads, saves the original, and tells you what couldn't be read.

### Fixed and improved

- Ratspeak Core on iPhone handles busier networks, with hundreds of connections and thousands of destinations.
- Unlocking on iPhone works no matter how busy the network is.
- Radios and Local Network keep a network name and passphrase from the config file when you pause, resume, or edit them.
- Photos and files attach right away after Ratspeak restarts.
- Agreeing to the policies takes one checkbox, and what you agreed to in Ratspeak isn’t asked again.
- On phones, the “Tap and hold to announce” tip no longer floats over the app.
- On phones, short notices appear at the top and never cover a sheet.

### Build and compatibility

- SQLCipher, with ciphers from the Rust crates the network already uses, replaces SQLite. Earlier versions can't open a profile this one has encrypted.
- Built with rsReticulum 1.6.2 and rsLXMF 1.6.2.
