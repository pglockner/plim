# Security

`plim` plays local audio files and exposes an optional local-only IPC interface
(`plim ctl` over user-private Unix sockets and `--stdio-ipc`). It never opens a
network port or fetches remote URLs.

The main security boundaries are:

- **Untrusted media files** decoded by Symphonia / `symphonia-opus` / `image`.
- **Local IPC sockets** created with `0600` permissions inside a `0700`
  user-owned directory that is verified, not repaired: a loose, foreign or
  symlinked directory is refused, including the parent of an `--ipc` path
  (64 KiB request cap, local filesystem paths only for `append`/`load`).
- **Text from media files** (tags, file names) has terminal escape sequences
  and control characters removed before it is printed.

If you find a security issue — such as a local privilege/socket-hijacking flaw,
unexpected network access, or a crash/DoS on crafted media input — please
**don't** open a public GitHub issue with exploit details. Instead report it
privately through GitHub:
<https://github.com/pglockner/plim/security/advisories/new>

Include enough detail to reproduce (command run, platform, expected vs. actual
behavior).

This is a personal, unfunded project maintained on a best-effort basis —
there's no SLA on response time, but reports are welcome and taken seriously.
