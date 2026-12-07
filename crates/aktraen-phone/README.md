# aktraen-phone

The Android phone daemon behind learn's phone window (Bliss OS 14 / Android 11 and Bliss OS 16 / Android 13,
x86_64, run in a KVM lab VM). Linux/Android only; built as one static `x86_64-unknown-linux-musl` binary with the
`ring` TLS backend.

## Commands

- `aktraen-phone trust-mount` — run by init `on post-fs-data`, before zygote. Seeds `/data/aktraen/cacerts`
  from the image's CA store once, mounts a tmpfs over `/system/etc/security/cacerts` and copies the cache in
  (root, 0644, `u:object_r:system_file:s0`). Then reads the `user-data` document of the `cidata` CD
  (`#aktraen-fixed-guest v1`, `hostname <name>`, optional `proxy auto|manual`) and saves it to
  `/data/aktraen/config`.
- `aktraen-phone serve` — the main service (root). Waits for `sys.boot_completed`, applies the first-boot
  settings once (lock screen off, stay awake, captive portal off, IME with a hard keyboard, auto-rotate off,
  density 320, default home), makes a self-signed TLS identity, creates the uinput touchscreen
  (`aktraen-touch`) and keyboard (`aktraen-keys`), then listens for RDP on 3389: TLS, any credentials,
  RemoteFX, MS-RDPEI touch, and the `AKTPHONE` dynamic channel. One session at a time: a new connection
  ends the current one (newest wins); TCP keepalive drops a peer that vanished. The hostname from the
  saved `cidata` document is applied on every boot (`net.hostname`, global `device_name`).
- `aktraen-phone selftest` — prints `AKTPHONE CAPTURE=… TOUCH=… KEYS=… HELPER=… TRUST=… ADB=…` and exits
  non-zero unless all are `ok`. The running daemon performs the checks; this command (root or shell) asks it.
- `aktraen-phone send '<json>'` — hands one `AKTPHONE` client message (header only) to the daemon, as if the
  browser had sent it. For checks over adb.

## Input

- MS-RDPEI contacts drive a protocol B touchscreen (10 slots, `INPUT_PROP_DIRECT`), always in panel
  coordinates: Android rotates direct touch itself.
- The RDP mouse is one finger (left button); the wheel is a short swipe; right button = Back, middle = Home.
- Scancodes go to the keyboard; Unicode key events go to the helper as text.

## The `AKTPHONE` channel

The format (`u32` LE header length, JSON header with `type`, raw body) is documented in
`web-client/iron-remote-desktop-rdp/src/phone.ts`.

- Browser → phone: `key {name: back|home|recents|volume_up|volume_down, action: press|down|up}`,
  `rotate {rotation}`, `clipboard_set {text}` or `{bytes}` + UTF-8 body, `text` (same), `apk_begin {name,
  size, sha256}`, `apk_chunk` (body), `apk_end`, `proxy_check` (answered with `state`).
- Phone → browser: `state {booted, rotation, release, sdk, proxy: {mode, linked, kind, trusted}}` (on open
  and on every change),
  `clipboard {text}`, `apk_progress {received, size}`, `apk_result {ok, message}`.

## Proxy (auto mode)

Every 3 s the daemon asks `127.0.0.1:8080`, used as an HTTP proxy, for `http://burp/cert`,
`http://mitm.it/cert/pem` and ZAP's `http://zap/OTHER/core/other/rootcert/`. A CA that answers is written as
`<subject_hash_old>.0` into the tmpfs store and the cache, and `http_proxy` is set to `127.0.0.1:8080`; after
two misses it is cleared. A listener that answers none of them is reported linked but not trusted, and the
proxy is not set.

## Helper

`android-helper/` (Java, `app_process`, shell user) does clipboard, text and rotation through the framework,
and talks to the daemon over the abstract unix socket `@aktraen-phone`. Build it with
`android-helper/build.sh` (javac `--release 8` against API 30 `android.jar`, then `d8`).

## Install

`aktraen-phone.rc` goes to `/system/etc/init/`, the binary to `/system/bin/aktraen-phone` (0755), the helper to
`/system/framework/aktraen-phone-helper.jar` (0644), all labelled `u:object_r:system_file:s0`. SELinux runs
permissive.
