# Service mode

A gateway that answers services, never users. freva-rest (and later other
services that manage user permissions) calls its API with a caller token
and hands users signed links; users' clients reach the gateway only
through a proxy, and only for those links.

```text
users' clients ──https──▶ nginx ──(TLS)──▶ zarr-gateway ──▶ Lustre, …
                          /s/, /healthz       ▲
freva-rest ─────────── Authorization: Bearer ─┘  /api
```

Any `[callers.<name>]` section in the config turns service mode on. Local
mode (one token, the portal) is unchanged; the two exclude each other.

## Trust model

A user may read a file only if both Freva's policy and the file system
allow it. freva-rest enforces the first. The gateway reads every file as
its own account, so it checks the second for the user a caller names.

1. **The gateway account's reach** is the one hard limit. It should read
   only what is meant to be shared through Freva: pool data, and project
   data whose owners agreed; not users' `/work` in general, and in as few
   groups as possible. A bug or a leaked caller token then leaks at most
   that.
2. **freva-rest asks only for what the user can see**: files from the
   user's search results or their own user data, never a path passed
   through as typed.
3. **The gateway checks the file system for the named user** (see
   [Permissions](#permissions)).

The weak point: the gateway believes its callers about who the user is. A
leaked caller token lets an attacker name any user, up to layer 1. Hence
per-instance, revocable caller tokens, `allow_from`, TLS and the audit
log. The alternative, forwarding users' own tokens and checking them in
the gateway, would bring OIDC into it; not done.

With a service account, files only their owner may read (a user's own
`/work`) are out of the central gateway's reach: run one as that user
instead (local mode), or run the central gateway as root.

## Running as root

Started as root (service mode only), the gateway reads every file as the
user a request is for: the calling thread takes the user's uid, primary
group and groups for the file system, opens and reads, and switches back.
The kernel decides, with every path step, mode bit and ACL, so the check
in [Permissions](#permissions) is no longer the gateway's own reckoning.

| | Service account | Root |
| --- | --- | --- |
| Who decides a user may read | the gateway, asking what the kernel would | the kernel |
| What a leaked caller token reaches | what the account can read (layer 1) | what any user it names can read |
| Users' private files | out of reach | served to their owner |
| Permission changes | apply when a link is made | also when a link is used, within `recheck` |

So root trades the hard limit of layer 1 for exact checks and reach into
users' own files. It makes the caller tokens, `allow_from`, TLS and the
audit log weigh more: they are all that stands between a leak and every
user's data. Callers that name no user (`per_user = false`) read as
`[root] public_user`, never as root.

```toml
[root]
public_user = "zarr-public"   # for callers that name no user
recheck = 60                  # seconds a confirmed access holds for a link
```

What still runs as root: the gateway's own bookkeeping (its config, keys
and aggregate documents, and noticing that an aggregate's input changed).
For that the unit keeps `CAP_DAC_READ_SEARCH`; with `CAP_SETUID` and
`CAP_SETGID` for switching, it is all root keeps. A thread switched to a
user loses the file-system capabilities, so reads for users are checked
as theirs.

Before relying on it on Lustre, test it with the HPC team: with
root squash, root's own bookkeeping may be refused.

## Callers

```toml
allow_from = ["10.50.1.12", "10.50.2.0/24"]   # proxies and services

[callers.freva-ces]
hashes = ["<sha256 of the token>", "<the next one, during a rotation>"]
# per_user = true                  # the default; see Permissions
[callers.freva-ces.links]          # default: [links] default_expiry, max_expiry
default = 1
max = 7
[callers.freva-ces.shared_links]   # absent: no shared links
default = 7
max = 30
```

- `zarr-gateway caller-token freva-ces` makes a token (`zgc_` and 64 hex
  digits) and prints the TOML with its SHA-256. The token goes to the
  caller's secrets, the hash into the config; the config never holds a
  token.
- Callers send `Authorization: Bearer zgc_...`. A `token` in the URL is
  refused (400), so tokens stay out of URLs and access logs.
- Rotation: add the new hash, switch the caller over, remove the old one,
  restarting the gateway after each config change. Removing a hash revokes
  that token only.
- In service mode `/z/`, `/a/`, the portal and `/api/patterns` are off
  (404): no URL handed out holds a token, and no directory is listed for
  anyone. Data is read only through signed links, so `[links]` needs a key.
- A config with callers must be private even though it holds no secret:
  owned by the service user with mode 600, or owned by root with mode 640
  and the service user's group. So are all files with secrets (link key,
  TLS key). The gateway refuses to start otherwise.

## Permissions

A caller works for users unless it says `per_user = false`. Then every
request that reads data names the user: `"user": "k204230"` on
`POST /api/links`, `/api/aggregates`, `/api/computed`, and `user=` on
`GET /api/computed/offer`. Callers with `per_user = false` (one serving
only public data) may name no user and reach everything in `dirs`.

For a named user the gateway asks what the kernel would:

- uid and groups from NSS (`getpwnam_r`, `getgrouplist`), the same
  FreeIPA/LDAP the file systems use, cached for a minute; users below
  `min_uid` (default 1000) are refused;
- search permission on every directory above the file, read permission on
  the file, along its canonical path (symlinks are resolved first and
  never followed in the check);
- by mode bits, or by the POSIX access ACL where there is one (named users
  and groups, the mask; an ACL that cannot be read refuses).

It runs when a link, aggregate or computed result is made, and again
whenever an existing aggregate or computed result is linked or computed by
id: ids are the same for everyone who asks for the same files. A missing
file is refused like an unreadable one (403), so the answer does not tell
whether a file the user cannot see exists. Requests naming a user cannot
use `patterns` (matching would list directories as the gateway's account);
they send `files`, with `!` exclusions if needed.

Not a kernel: the check is only as right as NSS on the gateway's host
(enroll it in the same IPA as the file systems), and a permission change
after a link was made applies when the link expires.

## Links

Links are bearer capabilities: whoever holds one can read until it
expires. Links of service mode (v2) carry the caller and the user, signed
under a domain of their own, so a local-mode link never opens on a service
gateway and the other way round.

- **User links** (the default) live as `[callers.X.links]` says.
- **Shared links** (`"shared": true`), meant to be passed on, live as
  `[callers.X.shared_links]` says; without it a caller makes none (403).
- A request over the maximum is refused with the limit in the message.
- A link that never expires (`"expires": -1`) is only made for data under
  a `public` prefix, and works only while it is.
- Every use checks the link against its caller's current config: lowering
  a maximum cuts off longer links made before (410), removing a caller
  ends all its links (403). A single link cannot be revoked otherwise;
  replacing the link key revokes all.

## Audit

One JSON line per link, aggregate, computed request and offer, and per
refusal of one (also of unknown callers and of peers outside
`allow_from`): time, event, outcome, status, caller, user, peer, path or
aggregate, the files (more than 100: their count and a SHA-256 of the
list), id, expiry, reason. Never tokens, links or keys. Status checks are
logged only when refused.

```console
$ journalctl -u zarr-gateway ZG_AUDIT=1 -o cat
{"audit":1,"time":"2026-12-17T17:41:28Z","event":"link","outcome":"ok","status":200,"peer":"10.50.1.12","caller":"freva-ces","user":"k204230","path":"/pool/data/…/tas.nc","expires_at":1798134088}
```

Under systemd the lines go to the journal (`ZG_AUDIT=1`,
`SYSLOG_IDENTIFIER=zarr-gateway`); without it to stderr. Retention is the
journal's: forward to a central syslog to keep them longer.

## Network

- `allow_from` is required in service mode and checked on the TCP peer
  before anything else; `X-Forwarded-For` is ignored. List the proxies,
  the services calling `/api`, and the monitoring host if it calls
  `/healthz` directly.
- `[tls]` (`cert`, `key`, PEM) serves HTTPS; optional, and strongly
  recommended for any hop that leaves the host (the gateway warns when
  service mode listens off loopback without it). `systemctl reload` (SIGHUP)
  loads both again after a renewal; if they don't load, the current ones
  stay.
- [Reverse proxies](deployment/proxies.md) has configs for nginx, Caddy,
  Apache, HAProxy, Traefik, Envoy and lighttpd: they forward only `/s/`
  (GET, HEAD, OPTIONS) and `/healthz`, verify the gateway's certificate,
  and keep links out of their access logs.

## Deployment

[systemd](deployment/systemd.md) has the units: for service mode a system
unit with a service user and one running as root, for local mode a system
unit per user and a user unit; each system unit for systemd 247 and later
(keys through `LoadCredential=`) and for systemd 239 (RHEL 8, Levante),
with what to ask an HPC team for when they run the service. The gateway
refuses to run as root in local mode.

Service mode, in short:

1. A system account for the gateway, with the groups that grant read
   access to the data it may serve (layer 1, decided with the data owners).
2. The binary in `/usr/local/bin`, the unit in `/etc/systemd/system/`.
3. `/etc/zarr-gateway/gateway.toml` (root:zarr-gateway, 640) with `dirs`,
   `allow_from`, `[callers]`, `[links]`, `[tls]` and `[aggregates]`.
4. The link key and the TLS key, private to root (systemd 247 and later)
   or root:zarr-gateway 640 (systemd 239).
5. One caller token per Freva instance: `zarr-gateway caller-token
   freva-ces`; the hash into the config, the token into that instance's
   secrets.
6. `systemctl enable --now zarr-gateway`, and a reverse proxy in front.
