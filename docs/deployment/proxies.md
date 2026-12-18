# Reverse proxies

In service mode the gateway talks only to its proxies and services, never
to users' clients. The proxy is the only way in for users, and only for
signed links.

```text
users' clients ──https──▶ proxy ──TLS──▶ zarr-gateway ──▶ Lustre, …
                          /s/, /healthz       ▲
freva-rest ───────── Authorization: Bearer ───┘  /api
```

Every config below does the same:

- serves HTTPS to users and forwards only `/s/` (GET, HEAD, OPTIONS) and
  `/healthz`; everything else, `/api` above all, is a 404;
- talks TLS to the gateway and checks its certificate against the name
  `zarr-gateway.internal` (replace it with the gateway host's name);
- answers the old `/data-portal/` of Freva with a 410 and one sentence
  where it can;
- keeps signed links, which are bearer credentials, out of its access log.

On the gateway's side:

```toml
allow_from = ["10.50.1.12", "10.50.1.13"]   # the proxy and freva-rest

[tls]
cert = "/etc/zarr-gateway/tls/cert.pem"     # for zarr-gateway.internal
key = "/etc/zarr-gateway/tls/key.pem"
```

The proxy needs the certificate (or the CA that signed it) of the gateway
as `/etc/ssl/zarr-gateway/ca.pem`.

| Proxy | Tested with | `/data-portal/` | In the access log, for a link |
| --- | --- | --- | --- |
| nginx | 1.24 | 410 | `/s/-/python/tas.zarr/…` |
| Caddy | 2.6 | 410 | `/s/-/python/tas.zarr/…` |
| Apache httpd | 2.4.58 | 410 | `/s/-/python/tas.zarr/…` |
| HAProxy | 2.8 | 410 | `/s/-/python/tas.zarr/…` |
| lighttpd | 1.4.74 | 404 | `/s/-/...` |
| Traefik | not yet | 404 | no path |
| Envoy | not yet | 410 | no path |

"Tested" means run in front of a gateway in service mode by the test suite
(`tests/conformance/test_contrib.py`): a link opens through the proxy,
writes to links, `/api` and `/docs` are refused, and no log file, error
logs included, contains the link. The Traefik and Envoy configs follow
their documentation but have not been run yet.

## Configs

=== "nginx"

    nginx 1.20 and later (EL8, EL9). Include it in the `http` block:

    ```bash
    cp nginx.conf /etc/nginx/conf.d/zarr-gateway.conf
    nginx -t && systemctl reload nginx
    ```

    ```nginx title="/etc/nginx/conf.d/zarr-gateway.conf"
    --8<-- "contrib/proxy/nginx.conf"
    ```

=== "Caddy"

    Caddy 2.6 and later. Leave out the `tls` line for Caddy's automatic
    certificates.

    ```bash
    cp Caddyfile /etc/caddy/Caddyfile
    caddy validate --config /etc/caddy/Caddyfile && systemctl reload caddy
    ```

    ```caddy title="/etc/caddy/Caddyfile"
    --8<-- "contrib/proxy/Caddyfile"
    ```

=== "Apache"

    Apache httpd 2.4 with mod_ssl, mod_proxy, mod_proxy_http and
    mod_rewrite.

    ```bash
    # Debian, Ubuntu
    a2enmod ssl proxy proxy_http rewrite
    cp apache.conf /etc/apache2/sites-available/zarr-gateway.conf
    a2ensite zarr-gateway && apachectl configtest && systemctl reload apache2
    # RHEL, Alma: dnf install mod_ssl; logs/ in place of ${APACHE_LOG_DIR}/
    cp apache.conf /etc/httpd/conf.d/zarr-gateway.conf
    apachectl configtest && systemctl reload httpd
    ```

    ```apache title="zarr-gateway.conf"
    --8<-- "contrib/proxy/apache.conf"
    ```

=== "HAProxy"

    HAProxy 2.4 and later. A whole `haproxy.cfg`; merge the frontend and
    backend into an existing one. The PEM in `bind` holds the certificate
    chain and the key.

    ```bash
    cat fullchain.pem privkey.pem > /etc/ssl/data.example.org/haproxy.pem
    haproxy -c -f /etc/haproxy/haproxy.cfg && systemctl reload haproxy
    ```

    ```haproxy title="/etc/haproxy/haproxy.cfg"
    --8<-- "contrib/proxy/haproxy.cfg"
    ```

=== "Traefik"

    Traefik v3 with the file provider: the static configuration and the
    routes in a file of their own. Traefik cannot rewrite a logged path,
    so its access log leaves out the path; and it has no built-in 410.

    === "traefik.yml"

        ```yaml title="/etc/traefik/traefik.yml"
        --8<-- "contrib/proxy/traefik/traefik.yml"
        ```

    === "dynamic.yml"

        ```yaml title="/etc/traefik/dynamic.yml"
        --8<-- "contrib/proxy/traefik/dynamic.yml"
        ```

=== "Envoy"

    Envoy 1.28 and later, a whole bootstrap configuration. Envoy cannot
    rewrite a logged path, so its access log leaves out the path.

    ```bash
    envoy --mode validate -c /etc/envoy/envoy.yaml
    ```

    ```yaml title="/etc/envoy/envoy.yaml"
    --8<-- "contrib/proxy/envoy.yaml"
    ```

=== "lighttpd"

    lighttpd 1.4.56 and later. Its proxy module cannot speak TLS to a
    backend, so this only works with the gateway on the same host,
    listening on loopback without TLS (`bind = "127.0.0.1:8321"`, no
    `[tls]`, `127.0.0.1` in `allow_from`). For a gateway on another host,
    use one of the others.

    ```bash
    cp lighttpd.conf /etc/lighttpd/conf.d/zarr-gateway.conf
    echo 'include "conf.d/zarr-gateway.conf"' >> /etc/lighttpd/lighttpd.conf
    lighttpd -tt -f /etc/lighttpd/lighttpd.conf && systemctl reload lighttpd
    ```

    ```lighttpd title="/etc/lighttpd/conf.d/zarr-gateway.conf"
    --8<-- "contrib/proxy/lighttpd.conf"
    ```

## Error logs

The access logs never hold a link. Error logs may: nginx and Apache name
the request when the gateway cannot be reached, and cannot be told to mask
it there. Keep error logs readable by administrators only. The configs
avoid the avoidable cases: writes to links are refused without an error
log entry (nginx's `limit_except` and Apache's `<LimitExcept>` would log
the URL, so the configs use `return 405` and a rewrite rule instead).

## Behind a prefix

To serve links under a path on a shared host
(`https://data.example.org/zarr/s/...`), forward that prefix to `/s/` and
let freva-rest put the prefix in front of the links it hands out. Nothing
the gateway answers contains URLs, so nothing else changes. The nginx
config has the variant as a comment; in the others, strip the prefix the
same way.
