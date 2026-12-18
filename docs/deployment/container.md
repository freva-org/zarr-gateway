# Container and Kubernetes

Each release publishes `ghcr.io/freva-org/zarr-gateway` for `linux/amd64`
and `linux/arm64`, tagged with the version (`0.1.0`, `0.1`) and `latest`;
`nightly` follows `main`. The image holds the release binary on
[distroless](https://github.com/GoogleContainerTools/distroless) (glibc, no
shell), runs as user 65532 and listens on `0.0.0.0:8321`. Its default
command is `serve --config /etc/zarr-gateway/gateway.toml`.

## Trying it

```bash
docker run --rm -p 127.0.0.1:8321:8321 -v "$PWD/data:/data:ro" \
  ghcr.io/freva-org/zarr-gateway serve /data
```

That is local mode; the token is in the log. Files must be readable by
user 65532 (or pass `--user`).

## Kubernetes

A gateway in [service mode](../service-mode.md) behind the cluster's
ingress or a proxy pod, the same as on a host: the gateway never talks to
users' clients directly.

What changes compared to a host:

- **Secrets.** The config holds caller-token hashes and, with the link key
  and TLS key, must not be readable by anyone else: the gateway refuses
  secret files that are not 600 (its own) or at most 640 owned by root.
  Kubernetes mounts secret files as root, so give them `defaultMode: 0440`
  and set `fsGroup: 65532`. The default, 0644, is refused.
- **Who reads the data.** The gateway reads as user 65532 with the pod's
  groups: give it the data's groups with `supplementalGroups`, as you would
  give a service account on a host.
- **Users.** With `per_user = true` the gateway looks users up by name and
  checks their permissions, so it needs the site's user database. The image
  only knows its own users; mount the host's `/etc/passwd` and
  `/etc/group` read-only, or a copy kept in a ConfigMap. Users from LDAP or
  SSSD are not found this way; use callers without `per_user` there, or run
  the gateway on a host.
- **allow_from** is required in service mode, but sees pod IPs, which
  change. Allow the cluster's pod range and narrow it to the proxy and
  freva-rest with a NetworkPolicy (below).
- **Root mode** is not available in the image.

```yaml title="zarr-gateway.yaml"
apiVersion: v1
kind: Secret
metadata:
  name: zarr-gateway
stringData:
  gateway.toml: |
    dirs = ["/data"]
    allow_from = ["10.244.0.0/16"]     # the pod network; see NetworkPolicy
    [links]
    key_file = "/etc/zarr-gateway/link.key"
    [aggregates]
    dir = "/var/lib/zarr-gateway/aggregates"
    [callers.freva-ces]                 # zarr-gateway caller-token freva-ces
    hashes = ["<sha256 of its token>"]
    per_user = false
  link.key: "<openssl rand -hex 32>"
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: zarr-gateway
spec:
  replicas: 1
  selector:
    matchLabels: { app: zarr-gateway }
  template:
    metadata:
      labels: { app: zarr-gateway }
    spec:
      securityContext:
        runAsNonRoot: true
        runAsUser: 65532
        runAsGroup: 65532
        fsGroup: 65532
        supplementalGroups: [1234]     # the data's group
        seccompProfile: { type: RuntimeDefault }
      containers:
        - name: zarr-gateway
          image: ghcr.io/freva-org/zarr-gateway:0.1.0
          ports:
            - containerPort: 8321
          securityContext:
            allowPrivilegeEscalation: false
            readOnlyRootFilesystem: true
            capabilities: { drop: [ALL] }
          readinessProbe:
            tcpSocket: { port: 8321 }
          volumeMounts:
            - { name: config, mountPath: /etc/zarr-gateway, readOnly: true }
            - { name: data, mountPath: /data, readOnly: true }
            - { name: state, mountPath: /var/lib/zarr-gateway }
      volumes:
        - name: config
          secret: { secretName: zarr-gateway, defaultMode: 0440 }
        - name: data
          persistentVolumeClaim: { claimName: climate-data, readOnly: true }
        - name: state
          emptyDir: {}
---
apiVersion: v1
kind: Service
metadata:
  name: zarr-gateway
spec:
  selector: { app: zarr-gateway }
  ports:
    - port: 8321
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: zarr-gateway
spec:
  podSelector:
    matchLabels: { app: zarr-gateway }
  policyTypes: [Ingress]
  ingress:
    - from:                            # the proxy and freva-rest only
        - podSelector:
            matchLabels: { app: freva-rest }
        - namespaceSelector:
            matchLabels: { kubernetes.io/metadata.name: ingress-nginx }
      ports:
        - port: 8321
```

Aggregates and computed means live in `/var/lib/zarr-gateway`; with an
`emptyDir` they are rebuilt after a restart. Use a volume claim to keep
them. One replica: several gateways do not share that state yet.

Point the ingress at the `zarr-gateway` service with the settings from
[Reverse proxies](proxies.md) (only `GET` and `HEAD`, links kept out of
the access log).
