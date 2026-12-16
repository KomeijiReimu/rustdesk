# Optional LAN policy service (Debian 12)

This companion only answers LAN authorization challenges. It does not register peers,
receive candidates or change hbbs/hbbr. Keep the existing connection as the fallback.

* Require `/usr/bin/python3 -I` with `cryptography`, `libseccomp.so.2`, Linux pidfds
  and `rustdesk-hbbs.service` running `/usr/bin/hbbs` without arguments in
  `/var/lib/rustdesk-server`. Keep the root-owned identity pair there, private mode
  `0600`. No `.env` or mask/port/key/config override is supported.
* Provisioning checks the contiguous startup block for stock OSS 1.1.16 or the
  matching Fork hbbs build in
  `/var/log/rustdesk-server/hbbs.log` (root-owned file and directory, neither
  group- nor world-writable) from systemd's microsecond start time through `Start`,
  including the public key and `mask: None`. It never searches subsequent
  peer traffic for replacement evidence. Missing, rotated or inconsistent evidence
  disables issuance. Do not restart hbbs just to recover it.
* For the Fork, first verify the binary against the intended build digest. The
  log check is not a binary signature. The companion accepts either the default
  startup or `SECURE_SIGNAL=Y`, `SIGNAL_BUILDS=1.5.5-8` and `SIGNAL_DEVICES`
  containing exactly two comma-separated `ID:base64-public-key` pairs. Verify
  each device's signing public key independently; never copy its private key.
  A mismatched pin also blocks ordinary ID requests for that device. Do not
  apply these environment variables to stock hbbs.
* Keep legacy UDP/IPv6 punching disabled. Legacy WebRTC forwarding is disabled
  even with `--webrtc=Y`. The new paths require both devices to approve the
  server and enable a common method. Public STUN requires separate approval
  when no ICE server is configured. No new inbound port is needed for signaling.
  The optional LAN grant still uses TCP 21121.
* Install `policy.py` at `/usr/local/lib/rd-lan-policy/policy.py` and the unit at
  `/etc/systemd/system/rd-lan-policy.service`, root-owned and not writable by others.
  Run `systemctl daemon-reload`, then `systemctl start rd-lan-policy.service`.
  Verify a complete signed challenge against the pinned hbbs public key on
  `127.0.0.1:21121` before exposing it. An active unit alone is not proof of success.
* To opt into public IPv4, set `[Service]` / `Environment=RDLP_BIND=0.0.0.0` in
  an `rd-lan-policy.service.d/listen.conf` drop-in under `/etc/systemd/system`,
  reload systemd and restart **only** the companion. Permit only the additional
  TCP port 21121 for the intended clients. Verify from a client before enabling
  the companion at boot. Do not expose the loopback admin interface.

The root pre-command issues a 12-hour delegation. The dynamic-user signer unlinks
its private `/run` handoff before starting the listener. For each digest it checks
the same hbbs process and sends only `aur` to `127.0.0.1:21115`; anything other
than the exact false line and EOF denies signing. The listener cannot initiate
connections. At most 32 challenges are pending and checks are capped at 20/s.

TCP 21121 has its own per-source IPv4 limits. Up to eight requests from one IP
may wait for data at once; excess connections close without a penalty. In a
rolling 60 seconds, the fifth oversized request or the 61st complete 32-byte
challenge starts a 10-minute ban. A policy denial is not a malformed request.
Timeouts, disconnects and incomplete messages do not count. Rejected attempts
do not extend the ban. Devices behind a shared NAT share these quotas.

Inspect `journalctl -u rd-lan-policy.service -g 'LAN policy ban'` for the IP,
reason and duration. Counters are local to the listener and reset on restart.
At most 8192 source records are kept; if full, new sources are declined until
space is reclaimed. No firewall rules or hbbs/hbbr sessions are changed. An
unavailable grant leaves the client on its original relay.

`RuntimeMaxSec=11h` and `Restart=always` renew via a companion restart, with a
10-second retry gap; there is no separate timer. A stopped/replaced hbbs closes
the signer via pidfd. Only the companion retries; it never starts hbbs. After
three starts in five minutes, systemd refuses further starts and stops retrying.
After correcting the cause, run `systemctl reset-failed rd-lan-policy.service`
and `systemctl start rd-lan-policy.service`.

**Rendezvous rollback:** Before a pilot, keep an independent administrative
session, the original hbbs binary, service definition, identity and a consistent
database backup. Verify a timed rollback in isolation first. Leave hbbr running.
If the pilot fails, remove the three pilot variables, restore stock hbbs and
its original unit, and verify registration, an encrypted ID session and a new
signed LAN grant. Do not overwrite a live database or regenerate keys.

**Remove only the companion:** `systemctl disable --now rd-lan-policy.service`. Remove only its
added ingress rule, drop-in, unit and script, then `systemctl daemon-reload`.
No identity, database, hbbs or hbbr restore/restart is required. Stopping the
service does not revoke a copied delegation before its signed expiration.
