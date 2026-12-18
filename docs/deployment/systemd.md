# systemd

Three ways to run the gateway under systemd. Pick by who starts it and as
whom it reads files:

| Setup | Started by | Runs as | Mode |
| --- | --- | --- | --- |
| User unit | the user, `systemctl --user` | that user | local |
| System unit, service user | root | a dedicated account (`User=`, `Group=`) | service |
| System unit per user | root | the user named by the instance | local |
| System unit as root | root | root, reading each file as the request's user | service |

The system units come for **systemd 247 and later**, which passes the keys
with `LoadCredential=`, and for **systemd 239 to 246** (RHEL 8, Levante),
which has no `LoadCredential=` and reads the keys from `/etc`. Check with
`systemctl --version`. Pick the version once; every tab on this page
follows.

The gateway refuses to run as root in local mode, where it would serve
anything on the machine. In service mode it may: it then reads every file
as the user a request is for, and the kernel decides. See
[Running as root](../service-mode.md#running-as-root) for what that trades.

All setups start from the binary:

```bash
install -m 755 target/release/zarr-gateway /usr/local/bin/   # system units
install -m 755 target/release/zarr-gateway ~/.local/bin/     # user unit
```

## Units

=== "User unit"

    Local mode, started by the user without root, for example on a node
    with the data. The instance name picks the config:
    `zarr-gateway@demo` reads `~/.config/zarr-gateway/demo.toml`.

    ```bash
    mkdir -p ~/.config/zarr-gateway ~/.config/systemd/user
    cp zarr-gateway@.service ~/.config/systemd/user/
    install -m 600 demo.toml ~/.config/zarr-gateway/demo.toml
    systemctl --user daemon-reload
    systemctl --user enable --now zarr-gateway@demo
    journalctl --user -u zarr-gateway@demo
    ```

    The config holds the token, so it is mode 600; the gateway refuses a
    config with a secret that others can read. To keep it running after
    you log out: `loginctl enable-linger` (if the site allows it).

    User units cannot use most sandboxing options without unprivileged
    user namespaces, so this unit sets only what works everywhere,
    systemd 239 included.

    ```ini title="~/.config/systemd/user/zarr-gateway@.service"
    --8<-- "demo/systemd/zarr-gateway@.service"
    ```

=== "System unit, service user"

    Service mode, the central gateway behind Freva. Started by root,
    running as a system account that never logs in. What that account can
    read is the one hard limit on what the gateway can hand out, so give
    it the groups for the data meant to be shared through Freva and
    nothing more.

    ```bash
    useradd --system --no-create-home --shell /sbin/nologin zarr-gateway
    usermod -aG <data groups> zarr-gateway
    install -d -m 750 -g zarr-gateway /etc/zarr-gateway /etc/zarr-gateway/tls
    ```

    === "systemd 247 and later"

        The keys stay root-only; systemd hands the service a private copy
        (owned by it, mode 400) in `$CREDENTIALS_DIRECTORY`.

        ```bash
        (umask 077; openssl rand -hex 32 > /etc/zarr-gateway/link.key)
        install -m 600 key.pem /etc/zarr-gateway/tls.key
        install -m 644 cert.pem /etc/zarr-gateway/tls/cert.pem
        install -m 640 -g zarr-gateway gateway.toml /etc/zarr-gateway/gateway.toml
        cp zarr-gateway.service /etc/systemd/system/
        systemctl daemon-reload
        systemctl enable --now zarr-gateway
        ```

        ```toml title="/etc/zarr-gateway/gateway.toml"
        dirs = ["/pool/data", "/work/project/shared"]
        allow_from = ["10.50.1.12", "10.50.1.13"]   # proxy, freva-rest
        bind = "0.0.0.0:8321"

        [links]
        key_file = "${CREDENTIALS_DIRECTORY}/link.key"

        [tls]
        cert = "/etc/zarr-gateway/tls/cert.pem"
        key = "${CREDENTIALS_DIRECTORY}/tls.key"

        [aggregates]
        dir = "/var/lib/zarr-gateway/aggregates"

        [callers.freva-ces]                 # zarr-gateway caller-token freva-ces
        hashes = ["<sha256 of its token>"]
        ```

        ```ini title="/etc/systemd/system/zarr-gateway.service"
        --8<-- "contrib/systemd/zarr-gateway.service"
        ```

    === "systemd 239 (Levante)"

        No `LoadCredential=`: the keys are read from `/etc`, owned by root
        and readable by the service's group only (mode 640), so the
        service can read them but not change them. The gateway accepts
        that layout for secrets.

        ```bash
        (umask 027; openssl rand -hex 32 > /etc/zarr-gateway/link.key)
        install -m 640 -g zarr-gateway key.pem /etc/zarr-gateway/tls/key.pem
        install -m 644 cert.pem /etc/zarr-gateway/tls/cert.pem
        chgrp zarr-gateway /etc/zarr-gateway/link.key
        install -m 640 -g zarr-gateway gateway.toml /etc/zarr-gateway/gateway.toml
        cp systemd-239/zarr-gateway.service /etc/systemd/system/zarr-gateway.service
        systemctl daemon-reload
        systemctl enable --now zarr-gateway
        ```

        ```toml title="/etc/zarr-gateway/gateway.toml"
        dirs = ["/pool/data", "/work/project/shared"]
        allow_from = ["10.50.1.12", "10.50.1.13"]   # proxy, freva-rest
        bind = "0.0.0.0:8321"

        [links]
        key_file = "/etc/zarr-gateway/link.key"

        [tls]
        cert = "/etc/zarr-gateway/tls/cert.pem"
        key = "/etc/zarr-gateway/tls/key.pem"

        [aggregates]
        dir = "/var/lib/zarr-gateway/aggregates"

        [callers.freva-ces]                 # zarr-gateway caller-token freva-ces
        hashes = ["<sha256 of its token>"]
        ```

        The unit lacks what systemd 239 does not have: `LoadCredential=`
        (247), `ProtectKernelLogs=` (244), `ProtectClock=` (245),
        `ProtectHostname=` and `RestrictSUIDSGID=` (242), `ProtectProc=`
        and `ProcSubset=` (247). Everything else is the same.

        ```ini title="/etc/systemd/system/zarr-gateway.service"
        --8<-- "contrib/systemd/systemd-239/zarr-gateway.service"
        ```

=== "System unit per user"

    Local mode for one real user, set up by root, for example by a
    deployment playbook on a data node. `zarr-gateway-local@k204230` runs
    as k204230 with `/etc/zarr-gateway/local/k204230.toml`, with that
    user's permissions and nothing more. The config holds the user's
    token, so it is root-owned and readable by the user's group only.

    === "systemd 247 and later"

        ```bash
        install -d -m 755 /etc/zarr-gateway/local
        install -m 640 -g <group of k204230> k204230.toml /etc/zarr-gateway/local/k204230.toml
        (umask 077; openssl rand -hex 32 > /etc/zarr-gateway/local/k204230.key)
        cp zarr-gateway-local@.service /etc/systemd/system/
        systemctl daemon-reload
        systemctl enable --now zarr-gateway-local@k204230
        ```

        ```toml title="/etc/zarr-gateway/local/k204230.toml"
        dirs = ["/work/bb1234"]
        token = "<the user's token>"
        bind = "127.0.0.1:8321"

        [links]
        allow_public = true
        key_file = "${CREDENTIALS_DIRECTORY}/link.key"

        [aggregates]
        dir = "/var/lib/zarr-gateway-k204230/aggregates"
        ```

        Without links, remove the `LoadCredential=` line from the unit:
        systemd refuses to start a unit whose credential file is missing.

        ```ini title="/etc/systemd/system/zarr-gateway-local@.service"
        --8<-- "contrib/systemd/zarr-gateway-local@.service"
        ```

    === "systemd 239 (Levante)"

        ```bash
        install -d -m 755 /etc/zarr-gateway/local
        install -m 640 -g <group of k204230> k204230.toml /etc/zarr-gateway/local/k204230.toml
        (umask 027; openssl rand -hex 32 > /etc/zarr-gateway/local/k204230.key)
        chgrp <group of k204230> /etc/zarr-gateway/local/k204230.key
        cp systemd-239/zarr-gateway-local@.service /etc/systemd/system/zarr-gateway-local@.service
        systemctl daemon-reload
        systemctl enable --now zarr-gateway-local@k204230
        ```

        ```toml title="/etc/zarr-gateway/local/k204230.toml"
        dirs = ["/work/bb1234"]
        token = "<the user's token>"
        bind = "127.0.0.1:8321"

        [links]
        allow_public = true
        key_file = "/etc/zarr-gateway/local/k204230.key"

        [aggregates]
        dir = "/var/lib/zarr-gateway-k204230/aggregates"
        ```

        ```ini title="/etc/systemd/system/zarr-gateway-local@.service"
        --8<-- "contrib/systemd/systemd-239/zarr-gateway-local@.service"
        ```

=== "System unit as root"

    Service mode, started as root and reading every file as the user each
    request is for (the kernel checks, ACLs included). Root keeps only
    `CAP_SETUID` and `CAP_SETGID` to switch, and `CAP_DAC_READ_SEARCH` for
    the gateway's own bookkeeping. Callers that name no user read as
    `public_user`, an unprivileged account of its own.

    ```bash
    useradd --system --no-create-home --shell /sbin/nologin zarr-public
    install -d -m 700 /etc/zarr-gateway /etc/zarr-gateway/tls
    ```

    === "systemd 247 and later"

        ```bash
        (umask 077; openssl rand -hex 32 > /etc/zarr-gateway/link.key)
        install -m 600 key.pem /etc/zarr-gateway/tls.key
        install -m 644 cert.pem /etc/zarr-gateway/tls/cert.pem
        install -m 600 gateway.toml /etc/zarr-gateway/gateway.toml
        cp zarr-gateway-root.service /etc/systemd/system/zarr-gateway.service
        systemctl daemon-reload
        systemctl enable --now zarr-gateway
        ```

        ```toml title="/etc/zarr-gateway/gateway.toml"
        dirs = ["/pool/data", "/work"]
        allow_from = ["10.50.1.12", "10.50.1.13"]   # proxy, freva-rest
        bind = "0.0.0.0:8321"

        [root]
        public_user = "zarr-public"
        recheck = 60

        [links]
        key_file = "${CREDENTIALS_DIRECTORY}/link.key"

        [tls]
        cert = "/etc/zarr-gateway/tls/cert.pem"
        key = "${CREDENTIALS_DIRECTORY}/tls.key"

        [aggregates]
        dir = "/var/lib/zarr-gateway/aggregates"

        [callers.freva-ces]                 # zarr-gateway caller-token freva-ces
        hashes = ["<sha256 of its token>"]
        ```

        ```ini title="/etc/systemd/system/zarr-gateway.service"
        --8<-- "contrib/systemd/zarr-gateway-root.service"
        ```

    === "systemd 239 (Levante)"

        ```bash
        (umask 077; openssl rand -hex 32 > /etc/zarr-gateway/link.key)
        install -m 600 key.pem /etc/zarr-gateway/tls/key.pem
        install -m 644 cert.pem /etc/zarr-gateway/tls/cert.pem
        install -m 600 gateway.toml /etc/zarr-gateway/gateway.toml
        cp systemd-239/zarr-gateway-root.service /etc/systemd/system/zarr-gateway.service
        systemctl daemon-reload
        systemctl enable --now zarr-gateway
        ```

        ```toml title="/etc/zarr-gateway/gateway.toml"
        dirs = ["/pool/data", "/work"]
        allow_from = ["10.50.1.12", "10.50.1.13"]   # proxy, freva-rest
        bind = "0.0.0.0:8321"

        [root]
        public_user = "zarr-public"
        recheck = 60

        [links]
        key_file = "/etc/zarr-gateway/link.key"

        [tls]
        cert = "/etc/zarr-gateway/tls/cert.pem"
        key = "/etc/zarr-gateway/tls/key.pem"

        [aggregates]
        dir = "/var/lib/zarr-gateway/aggregates"

        [callers.freva-ces]                 # zarr-gateway caller-token freva-ces
        hashes = ["<sha256 of its token>"]
        ```

        ```ini title="/etc/systemd/system/zarr-gateway.service"
        --8<-- "contrib/systemd/systemd-239/zarr-gateway-root.service"
        ```

## The sandbox

The system units make everything read-only except the state directory
(aggregates and computed means), drop all capabilities (the root unit
keeps three), allow only the system calls of `@system-service` without
`@privileged` and `@resources` (the root unit allows back the three that
switch to a user), and forbid new privileges. The gateway's system calls,
traced through its whole test suite (as root too), are all within those
sets; a call blocked all the same fails with `EPERM` instead of killing
the gateway.

They do not set `PrivateUsers=`: it would show other users' files as owned
by `nobody`, and the gateway checks owners and groups for the users that
callers name.

```bash
systemd-analyze verify /etc/systemd/system/zarr-gateway.service
systemd-analyze security zarr-gateway      # what the sandbox leaves open
```

## Running it

```bash
systemctl reload zarr-gateway                   # reload the TLS certificate (SIGHUP)
systemctl restart zarr-gateway                  # after changing the config
journalctl -u zarr-gateway ZG_AUDIT=1 -o cat    # the audit log of service mode
journalctl -u zarr-gateway -p warning           # problems
```

A reload only loads the TLS certificate and key again; changes to callers,
links or directories need a restart. If the new certificate does not load,
the gateway keeps the old one and logs why.

## On an HPC service host

Where the HPC team runs the service, ask for:

- a system account for the gateway and the groups it may read with
  (decided with the data owners), or, to run it as root, an unprivileged
  account for callers that name no user, and a test of root's bookkeeping
  on the data file systems (Lustre's root squash);
- the unit for the host's systemd version, as above;
- a fixed port, open only from the reverse proxy and the Freva services
  (their addresses go into `allow_from`);
- a TLS certificate for the host's name, renewed with
  `systemctl reload zarr-gateway` afterwards;
- the host enrolled in the same IPA as the file systems, with sssd, so the
  gateway sees the users and groups the file systems enforce;
- the data file systems mounted (read-only is enough);
- local disk for `/var/lib/zarr-gateway` (aggregates; a few GB);
- the journal kept long enough for the audit lines, or forwarded to a
  central syslog.
