package org.ratspeak.core.client;

/**
 * Ratspeak's side of moving its profile to Ratspeak Core, once. Paths are
 * relative to Ratspeak's data directory.
 */
interface IRatspeakProfileHandover {
    const int STATE_NONE = 0;
    const int STATE_HOLDING = 1;
    const int STATE_HANDED_OVER = 2;
    /** Ratspeak's own host serves the profile right now; ask again shortly. */
    const int STATE_BUSY = 3;

    /**
     * Asked by Ratspeak Core only: once it answers STATE_HOLDING or STATE_BUSY,
     * Ratspeak's own host never starts on the profile again.
     */
    int state();
    /** Regular files under `relativeDir`, recursively; a file lists itself, a missing path nothing. Refused while busy. */
    String[] list(String relativeDir);
    /** Read-only; refuses absolute paths and "..". */
    ParcelFileDescriptor open(String relativePath);
    /** The shared-instance credentials, id to plaintext (`getByteArray`). */
    Bundle credentials();
    /** Deletes them and records STATE_HANDED_OVER. */
    void release(in String[] relativePaths);
    /**
     * What Ratspeak holds, never claiming it (STATE_NONE, STATE_HOLDING or
     * STATE_HANDED_OVER): Ratspeak Core's first run asks it before its
     * agreement, while Ratspeak's own host may still serve.
     */
    int peek();

    // New calls go last: their order is the wire's.

    /**
     * The newest hand-over this Ratspeak speaks: 2, from Ratspeak 2.0.1, adds
     * `manifest`, and 3 `profileSecrets`. Ratspeak 2.0.0 knows no such call:
     * it answers 0, or the call fails.
     */
    int handoverVersion();
    /**
     * Every folder and regular file under `relativeDir`, recursively and
     * never through a link, streamed on a pipe in `RatspeakHandoverManifest`'s
     * format, so no reply size limits it. Refused while busy.
     */
    ParcelFileDescriptor manifest(String relativeDir);
    /**
     * What opens the encrypted profile on this phone, its name to the secret
     * (`getByteArray`); empty for one that is not encrypted or that Ratspeak
     * cannot open either. Refused while busy.
     */
    Bundle profileSecrets();
}
