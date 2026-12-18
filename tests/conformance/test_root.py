"""Root mode: a gateway in service mode started as root reads as users.

Runs only as root (`sudo -E ... pytest tests/conformance/test_root.py`); the
rest of the suite must run as a normal user. Needs two accounts: the one
that called sudo (SUDO_USER, or ZG_TEST_USER) and `nobody`.
"""

from __future__ import annotations

import hashlib
import json
import os
import pwd
import shutil
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

import pytest

from conftest import gateway_binary

pytestmark = pytest.mark.skipif(os.geteuid() != 0, reason="root mode needs root")

KEY = "r" * 40
A = "zgc_" + "a7" * 32   # works for users
P = "zgc_" + "c7" * 32   # names no user: reads as public_user
OTHER = "nobody"


def me() -> str:
    name = os.environ.get("ZG_TEST_USER") or os.environ.get("SUDO_USER")
    if not name or name == "root":
        pytest.skip("set ZG_TEST_USER (or run through sudo) to a normal account")
    return name


def sha(token: str) -> str:
    return hashlib.sha256(token.encode()).hexdigest()


def call(base, path, token=None, body=None):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(base + path, headers=headers,
                                 data=None if body is None else json.dumps(body).encode(),
                                 method="POST" if body is not None else "GET")
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()


def serve(config: Path, log: Path):
    return subprocess.Popen([str(gateway_binary()), "serve", "--bind", "127.0.0.1:0",
                             "--config", str(config)],
                            stdout=subprocess.PIPE, stderr=open(log, "w"), text=True)


def started(proc, log: Path) -> tuple[str, list[str]]:
    lines = []
    deadline = time.time() + 30
    while time.time() < deadline:
        line = proc.stdout.readline()
        lines.append(line)
        if line.startswith("Listening:"):
            url = line.split()[1]
        if line.startswith("API:"):
            return url, lines
        if not line:
            break
    proc.kill()
    raise RuntimeError(log.read_text())


def write_config(path: Path, base: Path, extra: str = "", public: str | None = OTHER):
    root = "[root]\nrecheck = 1\n" + (f'public_user = "{public}"\n' if public else "")
    path.write_text(
        f'dirs = ["{base / "data"}"]\nallow_from = ["127.0.0.1"]\n'
        f'[links]\nkey = "{KEY}"\n[aggregates]\ndir = "{base / "agg"}"\n{root}'
        f'[callers.freva]\nhashes = ["{sha(A)}"]\n'
        f'[callers.plain]\nhashes = ["{sha(P)}"]\nper_user = false\n{extra}')
    os.chmod(path, 0o600)
    return path


@pytest.fixture(scope="module")
def site(fixture_dir):
    user = pwd.getpwnam(me())
    base = Path(tempfile.mkdtemp(prefix="zg-root-", dir="/tmp"))
    os.chmod(base, 0o755)
    data = base / "data"
    data.mkdir(mode=0o755)
    source = fixture_dir / "nc4_shuffle_zlib.nc"
    shutil.copy(source, data / "shared.nc")
    os.chmod(data / "shared.nc", 0o644)
    # Only the test user: its directory and file.
    (data / "mine").mkdir(mode=0o700)
    shutil.copy(source, data / "mine" / "tas.nc")
    os.chmod(data / "mine" / "tas.nc", 0o600)
    for p in (data / "mine", data / "mine" / "tas.nc"):
        os.chown(p, user.pw_uid, user.pw_gid)
    # root's, 600, but nobody named in an ACL.
    shutil.copy(source, data / "acl.nc")
    os.chmod(data / "acl.nc", 0o600)
    acl = None
    if shutil.which("setfacl"):
        acl = subprocess.run(["setfacl", "-m", f"u:{OTHER}:r", str(data / "acl.nc")],
                             capture_output=True).returncode == 0
    config = write_config(base / "gateway.toml", base)
    log = base / "gateway.log"
    proc = serve(config, log)
    url, lines = started(proc, log)
    yield url, base, user, acl, lines, log
    proc.terminate()
    proc.wait(timeout=10)
    shutil.rmtree(base, ignore_errors=True)


def link(url, user, path, token=A):
    body = {"path": str(path)}
    if user:
        body["user"] = user
    return call(url, "/api/links", token, body)


def test_starts_as_root_in_service_mode(site):
    _, _, _, _, lines, _ = site
    assert any("reading files as each request's user" in line for line in lines), lines


def test_the_kernel_decides(site):
    url, base, user, acl, _, _ = site
    data = base / "data"
    assert link(url, user.pw_name, data / "mine/tas.nc")[0] == 200
    status, msg = link(url, OTHER, data / "mine/tas.nc")
    assert status == 403 and b"cannot read this file" in msg
    # A missing file in a directory the user cannot enter looks the same.
    assert link(url, OTHER, data / "mine/nope.nc")[0] == 403
    assert link(url, OTHER, data / "shared.nc")[0] == 200
    if acl:
        assert link(url, OTHER, data / "acl.nc")[0] == 200
        assert link(url, user.pw_name, data / "acl.nc")[0] == 403


def test_callers_without_users_read_as_the_public_user(site):
    url, base, _, _, _, _ = site
    data = base / "data"
    assert link(url, None, data / "shared.nc", token=P)[0] == 200
    assert link(url, None, data / "mine/tas.nc", token=P)[0] == 403


def test_links_follow_the_files_permissions(site):
    url, base, user, _, _, _ = site
    path = base / "data" / "mine" / "tas.nc"
    status, body = link(url, user.pw_name, path)
    python = json.loads(body)["python"]
    assert call(url, python + "/.zmetadata")[0] == 200
    os.chmod(path, 0o000)
    try:
        time.sleep(1.5)  # recheck = 1
        status, msg = call(url, python + "/.zmetadata")
        assert status == 403 and b"can no longer read" in msg, (status, msg)
    finally:
        os.chmod(path, 0o600)
    time.sleep(1.5)
    assert call(url, python + "/.zmetadata")[0] == 200


def wait_ready(url, answer, token=A):
    deadline = time.time() + 60
    while answer["status"] in ("building", "computing"):
        assert time.time() < deadline, answer
        time.sleep(0.2)
        answer = json.loads(call(url, answer["status_url"], token)[1])
    assert answer["status"] == "ready", answer
    return answer


def test_builds_and_computations_read_as_the_user(site):
    url, base, user, _, _, _ = site
    mine = str(base / "data" / "mine" / "tas.nc")
    status, body = call(url, "/api/aggregates", A, {"files": [mine], "user": user.pw_name})
    assert status in (200, 201), body
    agg = wait_ready(url, json.loads(body))["id"]
    status, _ = call(url, "/api/links", A, {"aggregate": agg, "user": OTHER})
    assert status == 403
    status, body = call(url, "/api/computed", A, {"aggregate": agg, "variables": ["tas"],
                                                  "time": "all", "user": user.pw_name})
    assert status in (200, 201), body
    cid = wait_ready(url, json.loads(body))["id"]
    # Read as the user, written as root, into root's own directory.
    data_files = list((base / "agg").glob("*.data"))
    assert data_files and all(f.stat().st_uid == 0 for f in data_files)
    status, body = call(url, "/api/links", A, {"aggregate": cid, "user": user.pw_name})
    assert status == 200
    python = json.loads(body)["python"]
    assert call(url, python + "/.zmetadata")[0] == 200
    assert call(url, "/api/links", A, {"aggregate": cid, "user": OTHER})[0] == 403


def test_audit_names_the_users(site):
    _, _, user, _, _, log = site
    lines = [json.loads(line) for line in log.read_text().splitlines()
             if line.startswith('{"audit":')]
    refused = [line for line in lines if line["outcome"] == "refused"]
    assert any(line.get("user") == OTHER for line in refused)
    assert any(line.get("user") == user.pw_name and line["outcome"] == "ok" for line in lines)


def test_root_only_in_service_mode(tmp_path):
    (tmp_path / "data").mkdir()
    out = subprocess.run([str(gateway_binary()), "serve", "--bind", "127.0.0.1:0",
                          "--token", "x", str(tmp_path / "data")],
                         capture_output=True, text=True, timeout=30)
    assert out.returncode != 0, out.stderr
    assert "refusing to run as root in local mode" in out.stderr, out.stderr


def test_callers_without_users_need_a_public_user(tmp_path):
    (tmp_path / "data").mkdir()
    config = write_config(tmp_path / "gw.toml", tmp_path, public=None)
    out = subprocess.run([str(gateway_binary()), "serve", "--bind", "127.0.0.1:0",
                          "--config", str(config)], capture_output=True, text=True, timeout=30)
    assert out.returncode != 0 and "public_user" in out.stderr, out.stderr
