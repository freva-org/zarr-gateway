"""The deployment files in contrib/: systemd units and reverse proxies.

The proxies run for real in front of a gateway in service mode, each with
its config from contrib/proxy changed only where a test must differ
(ports, certificate and log paths, the gateway's address). A proxy whose
program is not installed is skipped, so these run where the programs are
and stay out of the way elsewhere.
"""

from __future__ import annotations

import getpass
import hashlib
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import time
from collections.abc import Callable, Iterator
from dataclasses import dataclass
from pathlib import Path

import pytest

from conftest import gateway_binary

ROOT = Path(__file__).resolve().parents[2]
CONTRIB = ROOT / "contrib"
TOKEN = "zgc_" + "d4" * 32
GONE = "Gone: Zarr URLs now come from freva-rest"


# -- systemd units ---------------------------------------------------------

# The version of systemd that brought each setting the units use. A setting
# not listed fails the test, so a new one gets checked against systemd 239.
SINCE = {
    "Description": 1, "Documentation": 1, "After": 1, "Wants": 1, "WantedBy": 1,
    "Type": 1, "User": 1, "Group": 1, "ExecStart": 1, "ExecReload": 1, "Restart": 1,
    "RestartSec": 1, "TimeoutStopSec": 1, "UMask": 1, "LimitNOFILE": 1,
    "PrivateTmp": 1, "CapabilityBoundingSet": 1, "NoNewPrivileges": 187,
    "SystemCallFilter": 187, "PrivateDevices": 209, "SystemCallArchitectures": 209,
    "SystemCallErrorNumber": 209, "RestrictAddressFamilies": 211, "ProtectSystem": 214,
    "ProtectHome": 214, "AmbientCapabilities": 229, "RestrictRealtime": 231,
    "MemoryDenyWriteExecute": 231, "ProtectKernelTunables": 232, "ProtectKernelModules": 232,
    "ProtectControlGroups": 232, "RemoveIPC": 232, "RestrictNamespaces": 233,
    "LockPersonality": 235, "StateDirectory": 235, "StateDirectoryMode": 235,
    "IPAddressAllow": 235, "IPAddressDeny": 235, "RestrictSUIDSGID": 242,
    "ProtectHostname": 242, "ProtectKernelLogs": 244, "ProtectClock": 245,
    "LoadCredential": 247, "ProtectProc": 247, "ProcSubset": 247,
}

UNITS = sorted((CONTRIB / "systemd").rglob("*.service")) + [
    ROOT / "demo/systemd/zarr-gateway@.service"
]


def settings(unit: Path) -> list[str]:
    return [
        line.split("=", 1)[0].strip()
        for line in unit.read_text().splitlines()
        if "=" in line and not line.lstrip().startswith(("#", ";"))
    ]


@pytest.mark.parametrize("unit", UNITS, ids=lambda p: str(p.relative_to(ROOT)))
def test_units_use_known_settings(unit):
    unknown = sorted(set(settings(unit)) - set(SINCE))
    assert not unknown, f"add these to SINCE: {unknown}"


@pytest.mark.parametrize(
    "unit",
    sorted((CONTRIB / "systemd/systemd-239").glob("*.service"))
    + [ROOT / "demo/systemd/zarr-gateway@.service"],
    ids=lambda p: p.name,
)
def test_systemd_239_units_need_nothing_newer(unit):
    newer = sorted(s for s in settings(unit) if SINCE.get(s, 0) > 239)
    assert not newer, f"not in systemd 239: {newer}"


def test_both_variants_differ_only_in_newer_settings():
    for name in ("zarr-gateway.service", "zarr-gateway-local@.service", "zarr-gateway-root.service"):
        new = settings(CONTRIB / "systemd" / name)
        old = settings(CONTRIB / "systemd/systemd-239" / name)
        assert [s for s in new if SINCE[s] <= 239] == old, name


@pytest.mark.skipif(shutil.which("systemd-analyze") is None, reason="no systemd-analyze")
@pytest.mark.parametrize("unit", UNITS, ids=lambda p: str(p.relative_to(ROOT)))
def test_units_verify(unit, tmp_path):
    name = unit.name.replace("@.service", "@k204230.service")
    text = re.sub(r"(ExecStart=)\S+", r"\1/bin/true", unit.read_text())
    (tmp_path / unit.name).write_text(text)
    if name != unit.name:
        (tmp_path / name).write_text(text)
    out = subprocess.run(["systemd-analyze", "verify", str(tmp_path / name)],
                         capture_output=True, text=True, cwd=tmp_path)
    problems = [line for line in out.stderr.splitlines()
                if name.split("@")[0] in line and "true" not in line]
    assert out.returncode == 0 and not problems, out.stderr


# -- reverse proxies -------------------------------------------------------

def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def make_cert(directory: Path, name: str, sans: str) -> tuple[Path, Path]:
    cert, key = directory / f"{name}.pem", directory / f"{name}.key"
    subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt",
                    "ec_paramgen_curve:prime256v1", "-nodes", "-days", "1",
                    "-subj", f"/CN={name}", "-addext", f"subjectAltName={sans}",
                    "-keyout", str(key), "-out", str(cert)],
                   check=True, capture_output=True)
    os.chmod(key, 0o600)
    return cert, key


@dataclass
class Site:
    dir: Path
    tls_port: int       # the gateway with [tls]
    plain_port: int     # the same gateway on loopback without TLS (lighttpd)
    gateway_ca: Path
    public_cert: Path
    public_key: Path
    link: str           # /s/<link>/python/tas.zarr


def start_gateway(config: Path, log: Path) -> subprocess.Popen:
    proc = subprocess.Popen([str(gateway_binary()), "serve", "--config", str(config)],
                            stdout=subprocess.PIPE, stderr=open(log, "w"), text=True)
    deadline = time.time() + 30
    while time.time() < deadline:
        line = proc.stdout.readline()
        if line.startswith("Listening:"):
            return proc
        if not line:
            break
    proc.kill()
    raise RuntimeError(log.read_text())


@pytest.fixture(scope="module")
def site(tmp_path_factory, fixture_dir) -> Iterator[Site]:
    if shutil.which("openssl") is None:
        pytest.skip("no openssl")
    base = tmp_path_factory.mktemp("proxies")
    (base / "data").mkdir()
    shutil.copy(fixture_dir / "nc4_shuffle_zlib.nc", base / "data" / "tas.nc")
    # localhost too: Apache checks the peer's name against the URL's host
    # and ignores IP addresses in certificates.
    gateway_ca, gateway_key = make_cert(base, "gateway",
                                        "DNS:zarr-gateway.internal,DNS:localhost,IP:127.0.0.1")
    public_cert, public_key = make_cert(base, "public", "DNS:data.example.org")
    tls_port, plain_port = free_port(), free_port()
    common = (
        f'dirs = ["{base / "data"}"]\nallow_from = ["127.0.0.1"]\n'
        f'[links]\nkey = "{"k" * 40}"\n'
        f'[callers.freva]\nhashes = ["{hashlib.sha256(TOKEN.encode()).hexdigest()}"]\n'
    )
    procs = []
    for name, port, tls in (("tls", tls_port, True), ("plain", plain_port, False)):
        config = base / f"{name}.toml"
        extra = f'[tls]\ncert = "{gateway_ca}"\nkey = "{gateway_key}"\n' if tls else ""
        config.write_text(f'bind = "127.0.0.1:{port}"\n' + common + extra)
        os.chmod(config, 0o600)
        procs.append(start_gateway(config, base / f"{name}.log"))
    out = subprocess.run(
        ["curl", "-sS", "--noproxy", "*", "--cacert", str(gateway_ca),
         "-H", f"Authorization: Bearer {TOKEN}",
         "-H", "Content-Type: application/json",
         "-d", json.dumps({"path": str(base / "data/tas.nc"), "user": getpass.getuser()}),
         f"https://127.0.0.1:{tls_port}/api/links"],
        capture_output=True, text=True, check=True)
    link = json.loads(out.stdout)["python"]
    yield Site(base, tls_port, plain_port, gateway_ca, public_cert, public_key, link)
    for proc in procs:
        proc.terminate()
        proc.wait(timeout=10)


@dataclass
class Proxy:
    name: str
    program: str
    gone: int            # status for /data-portal/...
    masked: str | None   # what replaces the link in the log, None: no path logged
    setup: Callable[[Site, Path, int], tuple[list[str], Path]]


def contrib(name: str) -> str:
    return (CONTRIB / "proxy" / name).read_text()


def replace(text: str, pairs: dict[str, str]) -> str:
    for old, new in pairs.items():
        assert old in text, f"{old!r} not in the config any more: update the test"
        text = text.replace(old, new)
    return text


def common(site: Site, work: Path) -> dict[str, str]:
    return {
        "/etc/ssl/zarr-gateway/ca.pem": str(site.gateway_ca),
        "/etc/ssl/data.example.org/fullchain.pem": str(site.public_cert),
        "/etc/ssl/data.example.org/privkey.pem": str(site.public_key),
    }


def nginx(site: Site, work: Path, port: int):
    conf = replace(contrib("nginx.conf"), {
        **common(site, work),
        "server zarr-gateway.internal:8321;": f"server 127.0.0.1:{site.tls_port};",
        "listen 443 ssl http2;": f"listen 127.0.0.1:{port} ssl http2;",
        "    listen [::]:443 ssl http2;\n": "",
        "/var/log/nginx/zarr-gateway.access.log": str(work / "access.log"),
    })
    (work / "site.conf").write_text(conf)
    temp = "".join(f"{t}_temp_path {work}/{t};\n" for t in
                   ("client_body", "proxy", "fastcgi", "uwsgi", "scgi"))
    (work / "nginx.conf").write_text(
        f"pid {work}/nginx.pid;\nerror_log {work}/error.log;\nevents {{}}\n"
        f"http {{\n{temp}access_log off;\ninclude {work}/site.conf;\n}}\n")
    return ["nginx", "-c", str(work / "nginx.conf"), "-g", "daemon off;"], work / "access.log"


def caddy(site: Site, work: Path, port: int):
    conf = replace(contrib("Caddyfile"), {
        **common(site, work),
        "https://zarr-gateway.internal:8321": f"https://127.0.0.1:{site.tls_port}",
        "data.example.org {": f"data.example.org:{port} {{",
        "/var/log/caddy/zarr-gateway.access.log": str(work / "access.log"),
    })
    # No admin endpoint and no listener on port 80 in a test.
    glob = f"{{\n\tadmin off\n\tauto_https disable_redirects\n\thttp_port {free_port()}\n}}\n"
    (work / "Caddyfile").write_text(glob + conf)
    return (["caddy", "run", "--config", str(work / "Caddyfile"), "--adapter", "caddyfile"],
            work / "access.log")


APACHE_MODULES = ("mpm_event", "authz_core", "ssl", "socache_shmcb", "proxy", "proxy_http",
                  "rewrite", "alias")


def apache(site: Site, work: Path, port: int):
    conf = replace(contrib("apache.conf"), {
        **common(site, work),
        "https://zarr-gateway.internal:8321": f"https://localhost:{site.tls_port}",
        "<VirtualHost *:443>": f"<VirtualHost *:{port}>",
    })
    (work / "site.conf").write_text(conf)
    mods = "".join(f"LoadModule {m}_module /usr/lib/apache2/modules/mod_{m}.so\n"
                   for m in APACHE_MODULES)
    (work / "httpd.conf").write_text(
        f"ServerRoot {work}\nServerName localhost\nListen 127.0.0.1:{port}\n"
        f"PidFile {work}/httpd.pid\nErrorLog {work}/error.log\n"
        f"Define APACHE_LOG_DIR {work}\n{mods}"
        'LogFormat "%h %l %u %t \\"%r\\" %>s %b \\"%{Referer}i\\" \\"%{User-Agent}i\\"" combined\n'
        f"Mutex file:{work}\nInclude {work}/site.conf\n")
    (work / "access.log").touch()
    return ["apache2", "-f", str(work / "httpd.conf"), "-DFOREGROUND"], work / "zarr-gateway.access.log"


def haproxy(site: Site, work: Path, port: int):
    pem = work / "public-combined.pem"
    pem.write_text(site.public_cert.read_text() + site.public_key.read_text())
    conf = replace(contrib("haproxy.cfg"), {
        "/etc/ssl/zarr-gateway/ca.pem": str(site.gateway_ca),
        "/etc/ssl/data.example.org/haproxy.pem": str(pem),
        "zarr-gateway.internal:8321": f"127.0.0.1:{site.tls_port}",
        "bind :443": f"bind 127.0.0.1:{port}",
        "log /dev/log local0": "log stdout format raw local0",
    })
    (work / "haproxy.cfg").write_text(conf)
    # It logs to stdout here; the runner keeps that as the log.
    return ["haproxy", "-db", "-f", str(work / "haproxy.cfg")], work / "stdout.log"


def lighttpd(site: Site, work: Path, port: int):
    conf = replace(contrib("lighttpd.conf"), {
        "/etc/ssl/data.example.org/fullchain.pem": str(site.public_cert),
        "/etc/ssl/data.example.org/privkey.pem": str(site.public_key),
        '"port" => 8321': f'"port" => {site.plain_port}',
        '$SERVER["socket"] == ":443"': f'$SERVER["socket"] == "127.0.0.1:{port}"',
        "/var/log/lighttpd/zarr-gateway.access.log": str(work / "access.log"),
    })
    (work / "site.conf").write_text(conf)
    (work / "docroot").mkdir()
    (work / "lighttpd.conf").write_text(
        f'server.document-root = "{work}/docroot"\nserver.port = {free_port()}\n'
        f'server.bind = "127.0.0.1"\nserver.errorlog = "{work}/error.log"\n'
        f'include "{work}/site.conf"\n')
    return ["lighttpd", "-D", "-f", str(work / "lighttpd.conf")], work / "access.log"


def traefik(site: Site, work: Path, port: int):
    static = replace(contrib("traefik/traefik.yml"), {
        'address: ":443"': f'address: "127.0.0.1:{port}"',
        "/etc/traefik/dynamic.yml": str(work / "dynamic.yml"),
        "/var/log/traefik/zarr-gateway.access.log": str(work / "access.log"),
    })
    dynamic = replace(contrib("traefik/dynamic.yml"), {
        **common(site, work),
        "https://zarr-gateway.internal:8321": f"https://127.0.0.1:{site.tls_port}",
    })
    (work / "traefik.yml").write_text(static)
    (work / "dynamic.yml").write_text(dynamic)
    return ["traefik", f"--configFile={work / 'traefik.yml'}"], work / "access.log"


def envoy(site: Site, work: Path, port: int):
    conf = replace(contrib("envoy.yaml"), {
        **common(site, work),
        "socket_address: { address: 0.0.0.0, port_value: 443 }":
            f"socket_address: {{ address: 127.0.0.1, port_value: {port} }}",
        "socket_address: { address: zarr-gateway.internal, port_value: 8321 }":
            f"socket_address: {{ address: 127.0.0.1, port_value: {site.tls_port} }}",
        "/var/log/envoy/zarr-gateway.access.log": str(work / "access.log"),
    })
    (work / "envoy.yaml").write_text(conf)
    return (["envoy", "-c", str(work / "envoy.yaml"), "--log-level", "warn",
             "--base-id", str(port)], work / "access.log")


PROXIES = [
    Proxy("nginx", "nginx", 410, "/s/-/python/tas.zarr/.zmetadata", nginx),
    Proxy("caddy", "caddy", 410, "/s/-/python/tas.zarr/.zmetadata", caddy),
    Proxy("apache", "apache2", 410, "/s/-/python/tas.zarr/.zmetadata", apache),
    Proxy("haproxy", "haproxy", 410, "/s/-/python/tas.zarr/.zmetadata", haproxy),
    Proxy("lighttpd", "lighttpd", 404, "/s/-/...", lighttpd),
    Proxy("traefik", "traefik", 404, None, traefik),
    Proxy("envoy", "envoy", 410, None, envoy),
]


def curl(port: int, path: str, *, method: str = "GET", ca: Path) -> tuple[int, str]:
    verb = {"HEAD": ["-I"], "GET": []}.get(method, ["-X", method, "-d", "{}"])
    out = subprocess.run(
        # --noproxy: never through an HTTP(S)_PROXY of the environment.
        ["curl", "-sS", "--noproxy", "*", "--max-time", "10", "-o", "-",
         "-w", "\n%{http_code}", *verb,
         "--resolve", f"data.example.org:{port}:127.0.0.1", "--cacert", str(ca),
         f"https://data.example.org:{port}{path}"],
        capture_output=True, text=True, timeout=30)
    body, _, status = out.stdout.rpartition("\n")
    return int(status or 0), body


@pytest.mark.parametrize("proxy", PROXIES, ids=lambda p: p.name)
def test_proxy_in_front_of_the_gateway(proxy: Proxy, site: Site, tmp_path):
    if shutil.which(proxy.program) is None:
        pytest.skip(f"{proxy.program} not installed")
    port = free_port()
    command, log = proxy.setup(site, tmp_path, port)
    stdout = open(tmp_path / "stdout.log", "w")
    proc = subprocess.Popen(command, stdout=stdout, stderr=open(tmp_path / "stderr.log", "w"))
    try:
        deadline = time.time() + 30
        while curl(port, "/healthz", ca=site.public_cert)[0] != 200:
            if proc.poll() is not None or time.time() > deadline:
                pytest.fail(f"{proxy.name} did not come up:\n"
                            + (tmp_path / "stderr.log").read_text()
                            + (tmp_path / "stdout.log").read_text())
            time.sleep(0.2)
        ca = site.public_cert
        status, body = curl(port, site.link + "/.zmetadata", ca=ca)
        assert status == 200 and "zarr_consolidated_format" in body, (status, body[:300])
        assert curl(port, site.link + "/.zmetadata", method="HEAD", ca=ca)[0] == 200
        assert curl(port, site.link + "/.zmetadata", method="POST", ca=ca)[0] in (403, 404, 405)
        assert curl(port, "/api/links", ca=ca)[0] == 404
        assert curl(port, "/api/links", method="POST", ca=ca)[0] == 404
        assert curl(port, "/docs", ca=ca)[0] == 404
        status, body = curl(port, "/data-portal/zarr/x.zarr", ca=ca)
        assert status == proxy.gone, status
        if proxy.gone == 410:
            assert GONE in body
    finally:
        proc.send_signal(signal.SIGTERM)
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
        stdout.close()
    text = log.read_text()
    secret = site.link.split("/")[2]
    assert text.strip(), f"{proxy.name} logged nothing"
    # In no log at all, error logs included.
    for path in tmp_path.rglob("*.log"):
        logged = path.read_text(errors="replace")
        assert secret[:24] not in logged, f"{proxy.name} logged the link in {path.name}"
    if proxy.masked:
        assert proxy.masked in text, text[-500:]
