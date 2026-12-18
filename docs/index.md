# zarr-gateway

Serve netCDF, HDF5 and GRIB files as Zarr, on demand, without converting
them and without precomputed reference files. Existing kerchunk references
(JSON or Parquet) are served the same way. Many files can be joined into
one store, and means over time and area computed next to the data.

A Zarr client (xarray, zarr-python, gridlook) asks for metadata and
chunks; the gateway answers by reading the original file. Chunk bytes pass
through untouched where the file's compression has a Zarr equivalent and
are decoded and re-encoded otherwise.

## Two modes

**Local mode**: one user, one token, any number of served directories. Run
it as yourself, on the machine with the data:

```console
$ zarr-gateway serve ~/data /work/bb1234
Listening: http://127.0.0.1:8321
Portal:  http://127.0.0.1:8321/?token=3f9c0e…
```

```python
import xarray as xr
ds = xr.open_zarr("http://127.0.0.1:8321/z/<token>/python/work/bb1234/run1/tas.zarr",
                  consolidated=True, zarr_format=2)
```

**Service mode**: a gateway behind Freva. Services call its API with
caller tokens and name the user each request is for; the gateway checks
that user's file permissions and hands out signed links, which users'
clients open through a reverse proxy. See [Service mode](service-mode.md).

## Installing

Linux only, x86_64 and aarch64. Every option is the same single binary.

=== "pip"

    ```bash
    pip install zarr-gateway        # or: pipx install zarr-gateway, uv tool install zarr-gateway
    ```

=== "conda"

    ```bash
    conda install -c conda-forge zarr-gateway
    ```

    Once the recipe is on conda-forge. This build links conda-forge's HDF5.

=== "Binary"

    Each [release](https://github.com/freva-org/zarr-gateway/releases)
    has `zarr-gateway-<version>-<arch>-linux-gnu.tar.gz` with the binary,
    the systemd units and proxy configs, and `SHA256SUMS`. The binary needs
    glibc 2.28 or later (RHEL 8 and newer). The `nightly` pre-release is
    built from `main`.

    ```bash
    curl -LO https://github.com/freva-org/zarr-gateway/releases/download/v0.1.0/zarr-gateway-0.1.0-x86_64-linux-gnu.tar.gz
    tar xzf zarr-gateway-0.1.0-x86_64-linux-gnu.tar.gz
    ```

=== "Container"

    ```bash
    docker pull ghcr.io/freva-org/zarr-gateway:0.1.0
    ```

    See [Container and Kubernetes](deployment/container.md).

## Running it

- [systemd](deployment/systemd.md): a user unit, a system unit with a
  service user, a system unit per user, for systemd 247 and later or
  systemd 239 (RHEL 8, Levante).
- [Reverse proxies](deployment/proxies.md): nginx, Caddy, Apache, HAProxy,
  Traefik, Envoy and lighttpd in front of a gateway in service mode.
- [Container and Kubernetes](deployment/container.md): the image and a
  Deployment in service mode.

The [README](https://github.com/freva-org/zarr-gateway#readme)
covers the URLs, kerchunk references, aggregates, computed means, the
config file and building from source.
