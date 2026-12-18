"""Service mode: named callers with Bearer tokens, data only through links."""

from __future__ import annotations

import base64
import getpass
import hashlib
import json
import os
import shutil
import subprocess
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

from pathlib import Path

import pytest
import xarray as xr

from conftest import _start, gateway_binary

KEY = "s" * 40
A1, A2, B = "zgc_" + "a1" * 32, "zgc_" + "a2" * 32, "zgc_" + "b0" * 32
P = "zgc_" + "c0" * 32  # a caller that does not work for users
ME = getpass.getuser()


def sha(token: str) -> str:
    return hashlib.sha256(token.encode()).hexdigest()


def write_config(path, callers: dict[str, list[str]], mode=0o600, extra="", data="data",
                 plain=("plain",), top="", tail="", allow='allow_from = ["127.0.0.1"]'):
    sections = "".join(
        f"\n[callers.{name}]\nhashes = {json.dumps([sha(t) for t in tokens])}\n"
        + ("per_user = false\n" if name in plain else "")
        for name, tokens in callers.items()
    )
    path.write_text(f'dirs = ["{data}"]\n{allow}\n{top}\n{extra}\n[links]\nkey = "{KEY}"\n'
                    f'{sections}\n{tail}')
    os.chmod(path, mode)
    return path


def start(config, log=None):
    if log is None:
        return _start(gateway_binary(), [], ["--config", str(config)])
    # stderr (logs and audit lines) to a file, stdout for the start-up lines.
    proc = subprocess.Popen(
        [str(gateway_binary()), "serve", "--bind", "127.0.0.1:0", "--config", str(config)],
        stdout=subprocess.PIPE, stderr=open(log, "w"), text=True,
    )
    deadline = time.time() + 30
    while time.time() < deadline:
        line = proc.stdout.readline()
        if line.startswith("Listening:"):
            return proc, line.split()[1]
        if not line:
            break
    proc.kill()
    raise RuntimeError("gateway did not start: " + Path(log).read_text())


def audit_lines(base) -> list[dict]:
    return [json.loads(line) for line in (base / "gateway.log").read_text().splitlines()
            if line.startswith('{"audit":')]


def stop(proc):
    proc.terminate()
    proc.wait(timeout=10)


def call(base, path, token=None, body=None, method=None, context=None):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(
        base + path,
        data=None if body is None else json.dumps(body).encode(),
        headers=headers,
        method=method or ("POST" if body is not None else "GET"),
    )
    try:
        with urllib.request.urlopen(req, timeout=30, context=context) as r:
            return r.status, dict(r.headers), r.read()
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers), e.read()


OTHER = "nobody"  # another user, uid 65534, in none of our groups
# freva-a: user links 1 day (at most 2), shared links 7 (at most 30);
# the others: user links as [links] says (7, at most 30), no shared links.
LIFETIMES = """
[callers.freva-a.links]
default = 1
max = 2
[callers.freva-a.shared_links]
default = 7
max = 30
"""


@pytest.fixture(scope="module")
def site(fixture_dir):
    # Not under pytest's own temporary directory, which only its owner may
    # enter: the permission tests need a path other users can reach.
    base = Path(tempfile.mkdtemp(prefix="zg-service-", dir="/tmp"))
    os.chmod(base, 0o755)
    (base / "data").mkdir(mode=0o755)
    shutil.copy(fixture_dir / "nc4_shuffle_zlib.nc", base / "data" / "tas.nc")
    os.chmod(base / "data" / "tas.nc", 0o644)
    # Readable by us only: its directory has no search for others.
    (base / "data" / "private").mkdir(mode=0o700)
    shutil.copy(fixture_dir / "nc4_shuffle_zlib.nc", base / "data" / "private" / "tas.nc")
    # Readable by us only: the file itself.
    shutil.copy(fixture_dir / "nc4_shuffle_zlib.nc", base / "data" / "mine.nc")
    os.chmod(base / "data" / "mine.nc", 0o600)
    (base / "data" / "pub").mkdir(mode=0o755)
    shutil.copy(fixture_dir / "nc4_shuffle_zlib.nc", base / "data" / "pub" / "tas.nc")
    config = write_config(base / "gateway.toml",
                          {"freva-a": [A1, A2], "freva-b": [B], "plain": [P]},
                          top=f'public = ["{base / "data/pub"}"]',
                          extra=f'[aggregates]\ndir = "{base / "agg"}"',
                          tail=LIFETIMES)
    proc, url = start(config, log=base / "gateway.log")
    yield url, base
    stop(proc)
    shutil.rmtree(base, ignore_errors=True)


def test_caller_token_command():
    out = subprocess.run([str(gateway_binary()), "caller-token", "freva-ces", "--json"],
                         capture_output=True, text=True, timeout=30)
    assert out.returncode == 0, out.stderr
    made = json.loads(out.stdout)
    assert made["caller"] == "freva-ces"
    assert made["token"].startswith("zgc_") and len(made["token"]) == 68
    assert made["hash"] == sha(made["token"])
    text = subprocess.run([str(gateway_binary()), "caller-token", "freva-ces"],
                          capture_output=True, text=True, timeout=30)
    assert "[callers.freva-ces]" in text.stdout
    bad = subprocess.run([str(gateway_binary()), "caller-token", "no spaces"],
                         capture_output=True, text=True, timeout=30)
    assert bad.returncode != 0


def test_both_callers_make_links_that_open(site):
    url, base = site
    for token in (A1, A2, B):
        status, _, body = call(url, "/api/links", token,
                               {"path": str(base / "data/tas.nc"), "user": ME})
        assert status == 200, body
        python = json.loads(body)["python"]
        assert python.startswith("/s/")
        status, _, _ = call(url, python + "/.zmetadata")
        assert status == 200
    ds = xr.open_zarr(url + python, consolidated=True, zarr_format=2)
    assert "tas" in ds


def claims(link: str) -> dict:
    payload = link.split("/")[2].split(".")[0]
    return json.loads(base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4)))


def test_links_name_caller_and_user(site):
    url, base = site
    path = str(base / "data/tas.nc")
    _, _, body = call(url, "/api/links", B, {"path": path, "user": ME})
    made = claims(json.loads(body)["python"])
    assert (made["v"], made["k"], made["u"]) == (2, "freva-b", ME)
    # A caller that does not work for users: no user, and none allowed.
    _, _, body = call(url, "/api/links", P, {"path": path})
    made = claims(json.loads(body)["python"])
    assert (made["v"], made["k"], made.get("u")) == (2, "plain", None)
    status, _, msg = call(url, "/api/links", P, {"path": path, "user": ME})
    assert status == 400 and b"per_user = false" in msg
    # One that does must name the user, and a real-looking name.
    status, _, msg = call(url, "/api/links", A1, {"path": path})
    assert status == 400 and b"name the user" in msg
    status, _, _ = call(url, "/api/links", A1, {"path": path, "user": "../etc"})
    assert status == 400
    for route in ("/api/aggregates", "/api/computed"):
        status, _, msg = call(url, route, A1, {"files": [path], "path": path,
                                                "variables": ["tas"]})
        assert status == 400 and b"name the user" in msg, msg


def link(url, token, user, **body):
    if user is not None:
        body["user"] = user
    return call(url, "/api/links", token, body)


def test_users_get_only_what_they_may_read(site):
    url, base = site
    public = str(base / "data/tas.nc")
    private_dir = str(base / "data/private/tas.nc")
    private_file = str(base / "data/mine.nc")
    assert link(url, A1, ME, path=public)[0] == 200
    assert link(url, A1, OTHER, path=public)[0] == 200
    for path in (private_dir, private_file):
        assert link(url, A1, ME, path=path)[0] == 200
        status, _, msg = link(url, A1, OTHER, path=path)
        assert status == 403 and b"user nobody cannot read this file" in msg, msg
    # A missing file looks the same to a user as an unreadable one ...
    status, _, msg = link(url, A1, OTHER, path=str(base / "data/private/nope.nc"))
    assert status == 403 and b"cannot read this file" in msg
    # ... but not to a caller without users, which reaches everything.
    assert link(url, P, None, path=str(base / "data/nope.nc"))[0] == 404
    assert link(url, P, None, path=private_dir)[0] == 200
    # Unknown users and system accounts.
    status, _, msg = link(url, A1, "no-such-user-zg", path=public)
    assert status == 403 and b"unknown user" in msg
    status, _, msg = link(url, A1, "root", path=public)
    assert status == 403 and b"system accounts" in msg


def acl(entries):
    """The stored form of a POSIX access ACL: version 2, then (tag, perm, id)."""
    import struct
    return struct.pack("<I", 2) + b"".join(struct.pack("<HHI", *e) for e in entries)


def test_acls_decide_where_files_have_them(site):
    url, base = site
    path = base / "data" / "acl.nc"
    shutil.copy(base / "data" / "tas.nc", path)
    os.chmod(path, 0o600)
    assert link(url, A1, OTHER, path=str(path))[0] == 403
    nobody = 65534
    none = 0xFFFFFFFF
    try:
        os.setxattr(path, "system.posix_acl_access", acl([
            (0x01, 6, none), (0x02, 4, nobody), (0x04, 0, none), (0x10, 4, none), (0x20, 0, none),
        ]))
    except OSError as e:
        pytest.skip(f"no POSIX ACLs here: {e}")
    # Named in the ACL: readable, though the mode bits say owner only.
    assert link(url, A1, OTHER, path=str(path))[0] == 200
    # The mask takes it away again.
    os.setxattr(path, "system.posix_acl_access", acl([
        (0x01, 6, none), (0x02, 4, nobody), (0x04, 0, none), (0x10, 0, none), (0x20, 0, none),
    ]))
    assert link(url, A1, OTHER, path=str(path))[0] == 403
    assert link(url, A1, ME, path=str(path))[0] == 200


def build(url, token, user, files):
    status, _, body = call(url, "/api/aggregates", token,
                           {"files": files, "user": user})
    answer = json.loads(body)
    assert status in (200, 201), answer
    deadline = time.time() + 60
    while answer["status"] == "building":
        assert time.time() < deadline, answer
        time.sleep(0.2)
        status, _, body = call(url, answer["status_url"], token)
        answer = json.loads(body)
    assert answer["status"] == "ready", answer
    return answer["id"]


def test_aggregates_are_checked_for_every_user(site):
    url, base = site
    private = str(base / "data/private/tas.nc")
    # Building names the files: refused for a user who cannot read one.
    status, _, body = call(url, "/api/aggregates", A1,
                           {"files": [private], "user": OTHER})
    assert status == 403, body
    assert json.loads(body)["errors"][0]["file"] == private
    # Patterns would list directories: refused whenever a user is named.
    status, _, msg = call(url, "/api/aggregates", A1,
                          {"patterns": [str(base / "data/*.nc")], "user": ME})
    assert status == 400 and b"patterns" in msg
    # Built for us; the id is the same for anyone asking for these files,
    # so linking or computing it checks the user again.
    agg = build(url, A1, ME, [private])
    assert link(url, A1, ME, aggregate=agg)[0] == 200
    status, _, body = link(url, A1, OTHER, aggregate=agg)
    assert status == 403 and json.loads(body)["errors"][0]["file"] == private
    computed = {"aggregate": agg, "variables": ["tas"], "time": "all"}
    status, _, body = call(url, "/api/computed", A1, {**computed, "user": OTHER})
    assert status == 403, body
    status, _, body = call(url, "/api/computed", A1, {**computed, "user": ME})
    assert status in (200, 201), body
    cid = json.loads(body)["id"]
    deadline = time.time() + 60
    while json.loads(body)["status"] == "computing":
        assert time.time() < deadline
        time.sleep(0.2)
        status, _, body = call(url, f"/api/computed/{cid}", A1)
    # A computed result carries its inputs: same rule.
    assert link(url, A1, ME, aggregate=cid)[0] == 200
    assert link(url, A1, OTHER, aggregate=cid)[0] == 403
    # The offer of a file or an aggregate, too.
    q = urllib.parse.urlencode({"aggregate": agg, "user": OTHER})
    assert call(url, f"/api/computed/offer?{q}", A1)[0] == 403
    q = urllib.parse.urlencode({"path": private, "user": ME})
    assert call(url, f"/api/computed/offer?{q}", A1)[0] == 200
    q = urllib.parse.urlencode({"path": private})
    assert call(url, f"/api/computed/offer?{q}", A1)[0] == 400


def test_local_mode_links_are_refused(tmp_path, site):
    url, base = site
    local = tmp_path / "local.toml"
    local.write_text(f'dirs = ["{base / "data"}"]\n[links]\nallow_public = true\n'
                     f'key = "{KEY}"\n')
    os.chmod(local, 0o600)
    out = subprocess.run([str(gateway_binary()), "link", "--config", str(local), "--json",
                          str(base / "data/tas.nc")], capture_output=True, text=True, timeout=30)
    assert out.returncode == 0, out.stderr
    python = json.loads(out.stdout)[0]["python"]
    python = "/s/" + python.split("/s/", 1)[1]
    assert claims(python)["v"] == 1
    status, _, _ = call(url, python + "/.zmetadata")
    assert status == 403


def test_wrong_or_missing_tokens(site):
    url, base = site
    body = {"path": str(base / "data/tas.nc"), "user": ME}
    for token in (None, "zgc_" + "ff" * 32, "not-a-caller-token"):
        status, headers, _ = call(url, "/api/links", token, body)
        assert status == 401
        assert headers.get("www-authenticate", headers.get("WWW-Authenticate")) == "Bearer"
    # Never in the URL, not even a valid one.
    status, _, msg = call(url, f"/api/links?token={A1}", A1, body)
    assert status == 400 and b"Authorization" in msg


def test_local_routes_are_off(site):
    url, base = site
    path = urllib.parse.quote(str(base / "data/tas.zarr"))
    for route in ("/", f"/z/-/python{path}/.zmetadata", f"/z/{A1}/python{path}/.zmetadata",
                  "/a/-/python/0123.zarr/.zmetadata"):
        status, _, msg = call(url, route)
        assert status == 404 and b"service mode" in msg, route
    status, _, msg = call(url, "/api/patterns", A1, {"patterns": [str(base / "data/*.nc")]})
    assert status == 404 and b"service mode" in msg
    assert call(url, "/healthz")[0] == 200
    assert call(url, "/openapi.json")[0] == 200


def test_removing_a_hash_revokes_only_that_token(tmp_path, site):
    _, base = site
    config = write_config(tmp_path / "rotated.toml", {"freva-a": [A2], "freva-b": [B]},
                          data=str(base / "data"))
    proc, url = start(config)
    try:
        body = {"path": str(base / "data/tas.nc"), "user": ME}
        assert call(url, "/api/links", A1, body)[0] == 401
        assert call(url, "/api/links", A2, body)[0] == 200
        assert call(url, "/api/links", B, body)[0] == 200
    finally:
        stop(proc)


def run_serve(*args):
    return subprocess.run([str(gateway_binary()), "serve", "--bind", "127.0.0.1:0", *args],
                          capture_output=True, text=True, timeout=30)


def test_configs_with_callers_must_be_private(tmp_path):
    (tmp_path / "data").mkdir()
    config = write_config(tmp_path / "open.toml", {"freva-a": [A1]}, mode=0o640)
    out = run_serve("--config", str(config))
    assert out.returncode != 0 and "chmod 600" in out.stderr, out.stderr


def test_service_mode_refuses_local_options(tmp_path):
    (tmp_path / "data").mkdir()
    config = write_config(tmp_path / "gw.toml", {"freva-a": [A1]})
    for option in (["--token", "x"], ["--no-token"]):
        out = run_serve("--config", str(config), *option)
        assert out.returncode != 0 and "service mode" in out.stderr, out.stderr
    both = write_config(tmp_path / "both.toml", {"freva-a": [A1]}, extra='token = "x"')
    out = run_serve("--config", str(both))
    assert out.returncode != 0 and "exclude each other" in out.stderr, out.stderr
    off = tmp_path / "off.toml"
    off.write_text(config.read_text().replace("[links]", "[links]\nallow_public = false"))
    os.chmod(off, 0o600)
    out = run_serve("--config", str(off))
    assert out.returncode != 0 and "service mode" in out.stderr, out.stderr
    out = subprocess.run([str(gateway_binary()), "link", "--config", str(config),
                          str(tmp_path / "data")], capture_output=True, text=True, timeout=30)
    assert out.returncode != 0 and "POST /api/links" in out.stderr, out.stderr


def test_every_decision_is_audited(site):
    url, base = site
    before = len(audit_lines(base))
    public = str(base / "data/tas.nc")
    private = str(base / "data/private/tas.nc")
    # (request, expected status, event, outcome, caller, user, part of the reason)
    cases = [
        (lambda: link(url, None, ME, path=public), 401, "link", None, ME, "caller token"),
        (lambda: call(url, f"/api/links?token={A1}", A1, {"path": public, "user": ME}),
         400, "link", None, ME, "never in the URL"),
        (lambda: link(url, A1, None, path=public), 400, "link", "freva-a", None, "name the user"),
        (lambda: link(url, P, ME, path=public), 400, "link", "plain", ME, "per_user = false"),
        (lambda: link(url, A1, "../etc", path=public), 400, "link", "freva-a", "../etc",
         "not a user name"),
        (lambda: link(url, A1, "no-such-user-zg", path=public), 403, "link", "freva-a",
         "no-such-user-zg", "unknown user"),
        (lambda: link(url, A1, "root", path=public), 403, "link", "freva-a", "root",
         "system accounts"),
        (lambda: link(url, A1, OTHER, path=private), 403, "link", "freva-a", OTHER,
         "cannot read this file"),
        (lambda: link(url, A1, OTHER, path=str(base / "data/private/x.nc")), 403, "link",
         "freva-a", OTHER, "cannot read this file"),
        (lambda: call(url, "/api/aggregates", A1, {"patterns": [public], "user": ME}), 400,
         "aggregate", "freva-a", ME, "patterns"),
        (lambda: call(url, "/api/aggregates", A1, {"files": [private], "user": OTHER}), 403,
         "aggregate", "freva-a", OTHER, "cannot read 1 of the files"),
        (lambda: call(url, "/api/computed", A1, {"path": private, "variables": ["tas"],
                                                  "user": OTHER}),
         403, "computed", "freva-a", OTHER, "cannot read this file"),
        (lambda: call(url, "/api/computed/offer?" + urllib.parse.urlencode(
            {"path": private, "user": OTHER}), A1), 403, "offer", "freva-a", OTHER,
         "cannot read this file"),
        (lambda: call(url, "/api/aggregates/" + "0" * 32, None), 401, "aggregate-status", None,
         None, "caller token"),
        (lambda: link(url, B, ME, path=public), 200, "link", "freva-b", ME, None),
    ]
    for request, status, *_ in cases:
        got = request()[0]
        assert got == status, (got, status)
    lines = audit_lines(base)[before:]
    assert len(lines) == len(cases), lines
    for line, (_, status, event, caller, user, reason) in zip(lines, cases):
        assert line["event"] == event and line["status"] == status, line
        assert line["outcome"] == ("ok" if status < 400 else "refused"), line
        assert line.get("caller") == caller and line.get("user") == user, line
        assert line["peer"] == "127.0.0.1" and line["time"].endswith("Z"), line
        if reason:
            assert reason in line["reason"], line
        else:
            assert "reason" not in line, line
    ok = lines[-1]
    assert ok["path"] == public and ok["expires_at"] > time.time()
    # Never a token or a link.
    text = (base / "gateway.log").read_text()
    for secret in (A1, A2, B, P, "/s/"):
        assert secret not in text
    # Status checks that succeed are not logged.
    count = len(audit_lines(base))
    agg = build(url, A1, ME, [public])
    assert call(url, f"/api/aggregates/{agg}", A1)[0] == 200
    new = audit_lines(base)[count:]
    assert [line["event"] for line in new] == ["aggregate"], new
    assert new[0]["files"] == [public] and new[0]["files_count"] == 1 and new[0]["id"] == agg


def test_link_lifetimes_per_caller_and_class(site):
    url, base = site
    public = str(base / "data/tas.nc")
    day = 86_400

    def made(token, **body):
        status, _, raw = link(url, token, ME, **body)
        return status, (json.loads(raw) if status == 200 else raw.decode())

    status, body = made(A1, path=public)
    assert status == 200 and abs(body["expires_at"] - time.time() - day) < 60
    status, msg = made(A1, path=public, expires=3)
    assert status == 400 and "caller freva-a may make links for (2 d)" in msg, msg
    status, body = made(A1, path=public, shared=True)
    assert status == 200 and abs(body["expires_at"] - time.time() - 7 * day) < 60
    assert claims(body["python"])["s"] is True
    status, msg = made(A1, path=public, shared=True, expires=31)
    assert status == 400 and "(30 d)" in msg, msg
    status, body = made(B, path=public)
    assert status == 200 and abs(body["expires_at"] - time.time() - 7 * day) < 60
    status, msg = made(B, path=public, shared=True)
    assert status == 403 and "may not make shared links" in msg, msg
    # Never: only for data under a public prefix.
    status, msg = made(A1, path=public, expires=-1)
    assert status == 400 and "public prefix" in msg, msg
    status, body = made(A1, path=str(base / "data/pub/tas.nc"), expires=-1)
    assert status == 200 and "expires_at" not in body
    assert call(url, body["python"] + "/.zmetadata")[0] == 200


def test_links_follow_their_callers_config(tmp_path, site):
    """Lowering a maximum cuts off links made before; removing a caller ends its links."""
    url, base = site
    public = str(base / "data/tas.nc")
    a = json.loads(link(url, A1, ME, path=public)[2])["python"]  # 1 day
    a_shared = json.loads(link(url, A1, ME, path=public, shared=True)[2])["python"]
    b = json.loads(link(url, B, ME, path=public)[2])["python"]
    never = json.loads(link(url, A1, ME, path=str(base / "data/pub/tas.nc"),
                            expires=-1)[2])["python"]
    stricter = """
[callers.freva-a.links]
default = 0.25
max = 0.5
"""
    config = write_config(tmp_path / "stricter.toml", {"freva-a": [A1]},
                          data=str(base / "data"), tail=stricter)
    proc, other = start(config)
    try:
        status, _, msg = call(other, a + "/.zmetadata")
        assert status == 410 and b"maximum" in msg
        status, _, msg = call(other, a_shared + "/.zmetadata")
        assert status == 410 and b"shared" in msg
        assert call(other, b + "/.zmetadata")[0] == 403
        # The public prefix is gone from this config: so is the never link.
        status, _, msg = call(other, never + "/.zmetadata")
        assert status == 410 and b"public prefix" in msg
    finally:
        stop(proc)


def test_only_allowed_peers_get_an_answer(tmp_path, site):
    _, base = site
    config = write_config(tmp_path / "far.toml", {"freva-a": [A1]}, data=str(base / "data"),
                          allow='allow_from = ["10.255.255.0/24", "fd00::/8"]')
    log = tmp_path / "far.log"
    proc, url = start(config, log=log)
    try:
        # Refused before any token is looked at: valid ones too, and health.
        for request in (
            lambda: link(url, A1, ME, path=str(base / "data/tas.nc")),
            lambda: call(url, "/healthz"),
            lambda: call(url, "/api/links", None, {}),
            # A forwarded-for header changes nothing.
            lambda: call_with(url + "/healthz", {"X-Forwarded-For": "10.255.255.1"}),
        ):
            status, _, msg = request()
            assert status == 403 and b"not allowed from this address" in msg
        lines = [json.loads(line) for line in log.read_text().splitlines()
                 if line.startswith('{"audit":')]
        assert [line["event"] for line in lines] == ["connect"] * 4, lines
        assert lines[0]["peer"] == "127.0.0.1" and "caller" not in lines[0]
    finally:
        stop(proc)


def call_with(url, headers):
    try:
        with urllib.request.urlopen(urllib.request.Request(url, headers=headers),
                                    timeout=10) as r:
            return r.status, dict(r.headers), r.read()
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers), e.read()


def test_service_mode_needs_allow_from(tmp_path):
    (tmp_path / "data").mkdir()
    config = write_config(tmp_path / "gw.toml", {"freva-a": [A1]}, allow="")
    out = run_serve("--config", str(config))
    assert out.returncode != 0 and "allow_from" in out.stderr, out.stderr
    bad = write_config(tmp_path / "bad.toml", {"freva-a": [A1]},
                       allow='allow_from = ["10.0.0.1/8"]')
    out = run_serve("--config", str(bad))
    assert out.returncode != 0 and "network address" in out.stderr, out.stderr


def make_cert(directory, name):
    """A self-signed certificate for 127.0.0.1 and its key, via openssl."""
    if shutil.which("openssl") is None:
        pytest.skip("no openssl")
    cert, key = directory / f"{name}.pem", directory / f"{name}.key"
    subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt",
                    "ec_paramgen_curve:prime256v1", "-nodes", "-days", "1",
                    "-subj", f"/CN={name}", "-addext", "subjectAltName=IP:127.0.0.1",
                    "-keyout", str(key), "-out", str(cert)],
                   check=True, capture_output=True)
    os.chmod(key, 0o600)
    return cert, key


def served_cert(url) -> str:
    """The certificate a TLS gateway presents, as PEM."""
    import socket
    import ssl
    host, port = url.removeprefix("https://").split(":")
    context = ssl.create_default_context()
    context.check_hostname = False
    context.verify_mode = ssl.CERT_NONE
    with socket.create_connection((host, int(port)), timeout=10) as raw:
        with context.wrap_socket(raw) as tls:
            return ssl.DER_cert_to_PEM_cert(tls.getpeercert(binary_form=True))


def same_cert(a: str, b: str) -> bool:
    return "".join(a.split()) == "".join(b.split())


def test_tls_and_reloading_it(tmp_path, site):
    import http.client
    import signal
    import ssl
    _, base = site
    cert, key = make_cert(tmp_path, "first")
    first = cert.read_text()
    config = write_config(tmp_path / "tls.toml", {"freva-a": [A1]}, data=str(base / "data"),
                          tail=f'[tls]\ncert = "{cert}"\nkey = "{key}"\n')
    proc, url = start(config)
    try:
        assert url.startswith("https://")
        trust = ssl.create_default_context(cafile=str(cert))
        status, _, body = call(url, "/api/links", A1,
                               {"path": str(base / "data/tas.nc"), "user": ME}, context=trust)
        assert status == 200, body
        python = json.loads(body)["python"]
        assert call(url, python + "/.zmetadata", context=trust)[0] == 200
        # Plain HTTP to the TLS port gets no answer.
        with pytest.raises((urllib.error.URLError, ConnectionError, http.client.HTTPException)):
            call(url.replace("https", "http"), "/healthz")
        assert same_cert(served_cert(url), first)

        # A renewed certificate, written in place, then SIGHUP.
        new_cert, new_key = make_cert(tmp_path, "second")
        second = new_cert.read_text()
        shutil.copy(new_cert, cert)
        shutil.copy(new_key, key)
        proc.send_signal(signal.SIGHUP)
        deadline = time.time() + 10
        while not same_cert(served_cert(url), second):
            assert time.time() < deadline, "the certificate was not reloaded"
            time.sleep(0.1)
        # A broken one: the current one stays, and so does the gateway.
        cert.write_text("broken")
        proc.send_signal(signal.SIGHUP)
        time.sleep(0.5)
        assert proc.poll() is None
        assert same_cert(served_cert(url), second)
    finally:
        stop(proc)
    # The key must be private.
    shutil.copy(new_cert, cert)
    os.chmod(key, 0o644)
    out = run_serve("--config", str(config))
    assert out.returncode != 0 and "chmod" in out.stderr, out.stderr


def test_sighup_without_tls_is_harmless(tmp_path, site):
    import signal
    _, base = site
    config = write_config(tmp_path / "plain.toml", {"freva-a": [A1]}, data=str(base / "data"))
    proc, url = start(config)
    try:
        proc.send_signal(signal.SIGHUP)
        time.sleep(0.3)
        assert proc.poll() is None
        assert call(url, "/healthz")[0] == 200
    finally:
        stop(proc)
