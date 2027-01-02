#!/usr/bin/env python3
"""End-to-end tests of the historical catalog under Viceroy.

    cargo build --release --target wasm32-wasip1 -p cpan-overlay-compute
    cargo build -p cpan-overlay-core --example catalog
    examples/viceroy/test-catalog.py

Every test serves its own overlay, from settings and origins made up here, so
nothing else is needed: no network, and no prepared example. See section 10 of
docs/HISTORICAL-ARTIFACTS.md. Set VICEROY if it isn't where the Fastly CLI puts it.
"""

import concurrent.futures
import gzip
import hashlib
import http.client
import http.server
import json
import os
import pathlib
import random
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import urllib.parse

ROOT = pathlib.Path(__file__).resolve().parents[2]
# Others can be set, such as those of an older version.
WASM = pathlib.Path(os.environ.get(
    "OVERLAY_WASM", ROOT / "target/wasm32-wasip1/release/cpan-overlay-compute.wasm"))
TOOL = pathlib.Path(os.environ.get("CATALOG_TOOL", ROOT / "target/debug/examples/catalog"))
LOCAL = "/authors/id/L/LO/LOCAL"
PUBLIC = "/authors/id/A/AU/AUTHOR/Other-1.0.tar.gz"
PART = 8000


def sha256(data):
    return hashlib.sha256(data.encode() if isinstance(data, str) else data).hexdigest()


def find_viceroy():
    config = pathlib.Path(os.environ.get("XDG_CONFIG_HOME", pathlib.Path.home() / ".config"))
    for v in (os.environ.get("VICEROY"), config / "fastly/viceroy", shutil.which("viceroy")):
        if v and os.access(v, os.X_OK):
            return str(v)
    sys.exit("viceroy not found: run 'fastly compute serve' once, or set VICEROY")


class Origin:
    """An HTTP server for a dict of path to body, which counts requests. A string instead
    of bytes is where to redirect to."""

    def __init__(self, files):
        self.files, self.seen = files, []
        origin = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                if self.path != "/":  # Viceroy asks for that when it starts.
                    origin.seen.append(self.path)
                body = origin.files.get(self.path)
                if isinstance(body, str):
                    self.send_response(302)
                    self.send_header("Location", body)
                    body = b""
                else:
                    self.send_response(404 if body is None else 200)
                self.send_header("Content-Length", str(len(body or b"")))
                self.end_headers()
                if self.command == "GET":
                    try:
                        self.wfile.write(body or b"")
                    except (BrokenPipeError, ConnectionResetError):
                        pass  # The overlay doesn't read everything if it is too much.

            do_HEAD = do_GET

            def log_message(self, *args):
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_port}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()


def index():
    rows = "Other                          1.0  A/AU/AUTHOR/Other-1.0.tar.gz\n"
    text = (
        "File:         02packages.details.txt\n"
        "URL:          http://www.perl.com/CPAN/modules/02packages.details.txt\n"
        "Description:  Package names found in directory $CPAN/authors/id/\n"
        "Columns:      package name, version, path\n"
        "Intended-For: Automated fetch routines, namespace documentation.\n"
        "Written-By:   test\n"
        "Line-Count:   1\n"
        "Last-Updated: Tue, 29 Dec 2026 00:00:00 GMT\n\n"
    )
    return gzip.compress((text + rows).encode())


def body(name, version):
    return f"the bytes of {name}-{version}"


class World:
    """Origins, and the manifests and catalogs that refer to them."""

    def __init__(self):
        self.cpan = Origin({"/modules/02packages.details.txt.gz": index(), PUBLIC: b"public"})
        self.old, self.new = Origin({}), Origin({})
        self.kv = {}
        self.prefix = ""  # Where its overlays are mounted.
        self.backends = {
            "cpan": {"type": "http", "base_url": self.cpan.url},
            "old": {"type": "http", "base_url": self.old.url},
            "new": {"type": "http", "base_url": self.new.url + "/files"},
            "kv": {"type": "kv", "store": "distributions"},
        }

    def close(self):
        for o in (self.cpan, self.old, self.new):
            o.close()

    def put(self, name, version, backend="old", data=None):
        """Store an archive, and return its catalog record."""
        file, data = f"{name}-{version}.tar.gz", data or body(name, version)
        if backend == "kv":
            self.kv[file] = data
        elif backend == "new":
            self.new.files["/files/" + file] = data if isinstance(data, bytes) else data.encode()
        else:
            self.old.files["/" + file] = data if isinstance(data, bytes) else data.encode()
        return {
            "name": name, "version": version, "path": f"L/LO/LOCAL/{file}",
            "backend": backend, "object": file, "sha256": sha256(data),
        }

    def manifest(self, *records, backends=("cpan", "old", "new", "kv"), **more):
        """A manifest that selects these catalog records."""
        return {
            "schema_version": 1,
            "upstream": {"backend": "cpan"},
            "backends": {b: self.backends[b] for b in backends},
            "distributions": [
                {**r, "kind": "personal", "provides": {r["name"]: r["version"]}} for r in records
            ],
            **more,
        }

    def catalog(self, *records, backends=("old", "new", "kv")):
        return {
            "catalog_version": 1, "namespace": "LOCAL",
            "backends": {b: self.backends[b] for b in backends}, "artifacts": list(records),
        }


def withdrawn(record):
    keep = {k: record[k] for k in ("name", "version", "path", "sha256")}
    note = {"date": "2026-12-01", "category": "security", "note": "Use another"}
    return {**keep, "withdrawn": note}


def settings(manifest, *catalogs, mode="required"):
    """Config Store entries with these catalogs as generations 1, 2 and so on."""
    s = {"active": "t-1", "manifest_t-1": json.dumps(manifest)}
    if mode is not None:
        s["catalog_mode"] = mode
    previous = None
    for n, c in enumerate(catalogs, 1):
        text = json.dumps(c, separators=(",", ":"))
        parts = [text[i:i + PART] for i in range(0, len(text), PART)]
        header = {"parts": len(parts), "sha256": sha256(text)}
        if previous:
            header["previous"] = previous
        previous = {"number": n, "sha256": header["sha256"]}
        s["catalog"], s[f"catalog_{n}"] = str(n), json.dumps(header)
        s.update({f"catalog_{n}_{i}": p for i, p in enumerate(parts)})
    return s


class Overlay:
    """The overlay, served by Viceroy with these settings."""

    def __init__(self, world, settings):
        self.dir = tempfile.TemporaryDirectory()
        self.prefix = world.prefix
        if self.prefix:
            settings = {**settings, "path_prefix": self.prefix}
        d = pathlib.Path(self.dir.name)
        (d / "config.json").write_text(json.dumps(settings))
        toml = ["manifest_version = 3", 'name = "test"', 'language = "other"', "[local_server.backends]"]
        for name, b in world.backends.items():
            if b["type"] == "http":
                origin = "/".join(b["base_url"].split("/")[:3])
                toml += [f"[local_server.backends.{name}]", f'url = "{origin}"']
        toml += [
            "[local_server.config_stores.cpan_overlay]",
            f"file = {json.dumps(str(d / 'config.json'))}", 'format = "json"',
            "[local_server.kv_stores]",
        ]
        for key, data in (world.kv or {"unused": ""}).items():
            toml += ["[[local_server.kv_stores.distributions]]",
                     f"key = {json.dumps(key)}", f"data = {json.dumps(data)}"]
        (d / "fastly.toml").write_text("\n".join(toml) + "\n")
        self.logfile = d / "log"
        # Viceroy chooses a free port and logs it. If one were chosen here, something
        # else could take it before Viceroy does, and answer instead.
        with open(self.logfile, "wb") as log:
            self.process = subprocess.Popen(
                [VICEROY, "-v", "-C", str(d / "fastly.toml"), "--addr", "127.0.0.1:0", str(WASM)],
                stdout=log, stderr=subprocess.STDOUT, env={**os.environ, "RUST_LOG": "info"})
        deadline = time.monotonic() + 40
        while not (ready := re.search(r"Listening on http://127\.0\.0\.1:(\d+)\n", self.log())):
            if self.process.poll() is not None or time.monotonic() > deadline:
                log = self.log()
                self.close()
                raise RuntimeError("viceroy did not start:\n" + log)
            time.sleep(0.05)
        self.port = int(ready[1])

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()

    def close(self):
        self.process.terminate()
        self.process.wait()
        self.dir.cleanup()

    def log(self):
        return self.logfile.read_text(errors="replace")

    def request(self, path, method="GET", headers={}):
        """Ask for this path of the mirror, below the prefix if there is one."""
        return self.request_raw(self.prefix + path, method, headers)

    def request_raw(self, path, method="GET", headers={}):
        c = http.client.HTTPConnection("127.0.0.1", self.port, timeout=30)
        c.request(method, path, headers=headers)
        r = c.getresponse()
        data = r.read()
        c.close()
        return r.status, data, {k.lower(): v for k, v in r.getheaders()}

    # Checks

    def serves(self, *records):
        for r in records:
            path = "/authors/id/" + r["path"]
            status, data, _ = self.request(path)
            assert (status, sha256(data)) == (200, r["sha256"]), (path, status, data[:200])
            assert self.request(path, "HEAD")[:2] == (200, b""), path
            status, data, _ = self.request(path + ".sha256")
            line = f"{r['sha256']}  {path.rsplit('/', 1)[1]}\n"
            assert (status, data.decode()) == (200, line), (path, status, data)

    def refuses(self, status, *records):
        for r in records:
            for path in ("/authors/id/" + r["path"], "/authors/id/" + r["path"] + ".sha256"):
                for method in ("GET", "HEAD"):
                    got, data, headers = self.request(path, method)
                    assert got == status, (method, path, got, data[:200])
                    assert headers.get("cache-control") == "no-store", (path, headers)
                    assert headers.get("retry-after") == ("60" if status == 503 else None), headers
                    if status == 410 and method == "GET":
                        assert data == b"withdrawn on 2026-12-01 (security): Use another\n", data

    def lists(self, *records):
        status, data, _ = self.request(LOCAL + "/CHECKSUMS")
        assert status == 200, (status, data)
        text = data.decode()
        files = [l.split("'")[1] for l in text.splitlines() if l.endswith("=> {") and l[0] == " "]
        assert files == sorted(r["path"].rsplit("/", 1)[1] for r in records), files
        assert all(r["sha256"] in text for r in records)

    def lists_nothing(self):
        status, _, headers = self.request(LOCAL + "/CHECKSUMS")
        assert (status, headers.get("retry-after")) == (503, "60"), (status, headers)
        assert headers.get("cache-control") == "no-store", headers

    def public_works(self, *selected):
        status, data, _ = self.request("/modules/02packages.details.txt.gz")
        assert status == 200, (status, data[:200])
        text = gzip.decompress(data).decode()
        for path in ["A/AU/AUTHOR/Other-1.0.tar.gz"] + [r["path"] for r in selected]:
            assert path in text, (path, text)
        assert self.request(PUBLIC)[:2] == (200, b"public")
        assert self.request("/")[0] == 200


# Stands in for the Fastly CLI, with a file for a store ID.
FASTLY = """#!/usr/bin/env python3
import json, sys
_, command, *rest = sys.argv[1:]
args = dict(zip(rest[0::2], rest[1::2]))
file, key = args["--store-id"], args.get("--key")
with open(file) as f:
    s = json.load(f)
if command == "list":
    print(json.dumps([{"item_key": k, "item_value": v} for k, v in s.items()]))
    sys.exit()
if (key in s) == (command == "create"):
    sys.exit("ERROR: 409 Conflict: Duplicate config store item key" if key in s else "ERROR: 404")
if command == "delete":
    del s[key]
else:
    s[key] = sys.stdin.read()
with open(file, "w") as f:
    json.dump(s, f)
"""


class Live:
    """An overlay whose settings the catalog tool can change. Viceroy only reads
    them when it starts, so this restarts it, behind an address that stays."""

    def __init__(self, world, settings):
        self.world, self.overlay, self.seen = world, None, None
        self.dir = tempfile.TemporaryDirectory()
        self.path = pathlib.Path(self.dir.name)
        (self.path / "bin").mkdir()
        (self.path / "backup").mkdir()
        (self.path / "bin/fastly").write_text(FASTLY)
        (self.path / "bin/fastly").chmod(0o755)
        self.store = self.path / "store.json"
        if world.prefix:
            settings = {**settings, "path_prefix": world.prefix}
        self.store.write_text(json.dumps(settings))
        live = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                status, data, headers = live.now().request_raw(self.path, self.command)
                self.send_response(status)
                for k, v in headers.items():
                    if k in ("cache-control", "content-length", "location"):
                        self.send_header(k, v)
                self.end_headers()
                self.wfile.write(data)

            do_HEAD = do_GET

            def log_message(self, *args):
                pass

        # One at a time, so that nothing is asked during a restart.
        self.server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_port}{world.prefix}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.server.shutdown()
        self.server.server_close()
        if self.overlay:
            self.overlay.close()
        self.dir.cleanup()

    def now(self):
        """The overlay with the current settings."""
        text = self.store.read_text()
        if text != self.seen:
            if self.overlay:
                self.overlay.close()
            self.overlay, self.seen = Overlay(self.world, json.loads(text)), text
        return self.overlay

    def file(self, name, value):
        (self.path / name).write_text(json.dumps(value))
        return str(self.path / name)

    def tool(self, command, *args, fails=None):
        """Run the tool. `fails` is what it should say if it should fail."""
        common = ["--backup", str(self.path / "backup"), "--yes"]
        if command not in ("discard", "init", "index"):
            common += ["--url", self.url, "--wait", "0"]
        env = {**os.environ, "PATH": f"{self.path / 'bin'}:{os.environ['PATH']}"}
        before = self.store.read_text()
        r = subprocess.run([str(TOOL), command, *args, *common, str(self.store)],
                           env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True)
        assert (r.returncode == 0) == (fails is None), (command, args, r.stderr)
        if fails:
            assert fails in r.stderr, (fails, r.stderr)
            assert self.store.read_text() == before, "changed, although it failed"
        return r.stderr


TESTS = []


def test(f):
    TESTS.append(f)
    return f


@test
def update_removal_and_rollback(w):
    """Every published path keeps its bytes, whatever the manifest selects."""
    one, two = w.put("Foo", "0.01"), w.put("Foo", "0.02", "kv")
    nope = {"path": "L/LO/LOCAL/Foo-0.03.tar.gz"}
    with Overlay(w, settings(w.manifest(one), w.catalog(one))) as o:
        o.serves(one)
        o.lists(one)
        o.refuses(404, two)
    for selected in ([two], [], [one]):
        with Overlay(w, settings(w.manifest(*selected), w.catalog(one), w.catalog(one, two))) as o:
            o.serves(one, two)
            o.lists(one, two)
            o.refuses(404, nope)
            o.public_works(*selected)


@test
def rollback_after_withdrawal(w):
    """A manifest that selects a withdrawn release doesn't bring it back."""
    one, two = w.put("Foo", "1.0"), w.put("Foo", "1.1")
    for selected in (two, one):
        w.old.seen.clear()
        s = settings(w.manifest(selected), w.catalog(one, two), w.catalog(withdrawn(one), two))
        with Overlay(w, s) as o:
            o.refuses(410, one)
            assert w.old.seen == [], w.old.seen
            o.serves(two)
            o.lists(two)
            o.public_works(selected)


@test
def rollback_after_storage_move(w):
    """A manifest with a retired location gets the bytes from the new one."""
    before = w.put("Foo", "1.0")
    after = w.put("Foo", "1.0", "new")
    w.old.files.clear()
    # Only the catalog knows the new backend.
    m = w.manifest(before, backends=("cpan", "old"))
    with Overlay(w, settings(m, w.catalog(before), w.catalog(after, backends=("new",)))) as o:
        o.serves(after)
        o.lists(after)
    assert w.old.seen == [], w.old.seen


@test
def the_catalogs_backend_options_apply(w):
    """Delivery is the catalog's, though the manifest has the same backend."""
    one = w.put("Foo", "1.0")
    c = w.catalog(one)
    c["backends"]["old"] = {**w.backends["old"], "delivery": "redirect"}
    with Overlay(w, settings(w.manifest(one), c)) as o:
        status, _, headers = o.request("/authors/id/" + one["path"])
        assert (status, headers.get("location")) == (302, w.old.url + "/" + one["object"]), headers


@test
def missing_bytes_are_a_502(w):
    one, two = w.put("Foo", "1.0"), w.put("Foo", "1.1", "kv")
    w.old.files.clear()
    w.kv.clear()
    with Overlay(w, settings(w.manifest(one), w.catalog(one, two))) as o:
        for r in (one, two):
            assert o.request("/authors/id/" + r["path"])[0] == 502


@test
def deleted_settings_after_withdrawal(w):
    """Without the pointer nothing is served; without the mode nothing changes."""
    one, two = w.put("Foo", "1.0"), w.put("Foo", "1.1")
    for selected in (one, two):
        good = settings(w.manifest(selected), w.catalog(withdrawn(one), two))
        for mode in ("required", None, "Legacy"):
            s = {k: v for k, v in good.items() if k not in ("catalog", "catalog_mode")}
            if mode:
                s["catalog_mode"] = mode
            w.old.seen.clear()
            with Overlay(w, s) as o:
                o.refuses(503, one, two)
                o.lists_nothing()
                o.public_works(selected)
                assert w.old.seen == [], w.old.seen
                assert "catalog is missing" in o.log(), o.log()
                assert ("catalog_mode is not set" in o.log()) == (mode is None), o.log()
        with Overlay(w, {k: v for k, v in good.items() if k != "catalog_mode"}) as o:
            o.refuses(410, one)
            o.serves(two)


@test
def broken_catalogs(w):
    """Missing, mixed or invalid parts: no overlay archive, but all the rest."""
    records = [w.put("Foo", f"1.{i}") for i in range(60)]
    good = settings(w.manifest(records[0]), w.catalog(*records))
    assert "catalog_1_1" in good, "the catalog should have several parts"
    text = json.dumps({**w.catalog(records[0]), "catalog_version": 2})
    for change in (
        {"catalog": "0"},
        {"catalog": "2"},
        {"catalog_1": None},
        {"catalog_1": "nonsense"},
        {"catalog_1_1": None},
        {"catalog_1_0": good["catalog_1_1"], "catalog_1_1": good["catalog_1_0"]},
        {"catalog_1": json.dumps({"parts": 1, "sha256": sha256(text)}), "catalog_1_0": text},
    ):
        s = {k: v for k, v in {**good, **change}.items() if v is not None}
        with Overlay(w, s) as o:
            o.refuses(503, records[0], records[1])
            o.lists_nothing()
            o.public_works(records[0])
    assert w.old.seen == [], w.old.seen


@test
def mismatched_generations(w):
    """Locations can see the manifest and the catalog arrive in either order."""
    one, two = w.put("Foo", "1.0"), w.put("Foo", "1.1")
    # New catalog, old manifest.
    with Overlay(w, settings(w.manifest(one), w.catalog(one, two))) as o:
        o.serves(one, two)
    # Old catalog, new manifest.
    with Overlay(w, settings(w.manifest(two), w.catalog(one))) as o:
        o.serves(one)
        o.refuses(503, two)
        o.lists_nothing()
        o.public_works(two)
    # Other bytes at the same path.
    with Overlay(w, settings(w.manifest({**two, "sha256": "0" * 64}), w.catalog(one, two))) as o:
        o.serves(one)
        o.refuses(503, two)
        o.lists_nothing()
    # Another namespace.
    other = {**one, "path": one["path"].replace("L/LO/LOCAL", "O/OT/OTHER")}
    with Overlay(w, settings(w.manifest(other, namespace="OTHER"), w.catalog(one))) as o:
        o.refuses(503, other)


@test
def migration(w):
    """The steps of section 9.3, and going back before anything is withdrawn."""
    one, two = w.put("Foo", "1.0"), w.put("Foo", "1.1")
    m, c = w.manifest(two), w.catalog(one, two)
    for s in (settings(m, mode="legacy"), settings(m, c, mode="legacy")):
        with Overlay(w, s) as o:
            o.serves(two)
            o.lists(two)
            o.refuses(404, one)
    with Overlay(w, settings(m, c)) as o:
        o.serves(one, two)
        o.lists(one, two)
    # A new overlay.
    with Overlay(w, settings(w.manifest(), w.catalog())) as o:
        o.lists()
        o.refuses(404, one)
        o.public_works()


@test
def the_life_of_an_overlay_with_the_tool(w):
    """Migrate, go back and forth, withdraw, move storage and roll back."""
    zipped = [gzip.compress(v.encode(), mtime=0) for v in ("one", "two")]
    one, two = w.put("Foo", "1.0", data=zipped[0]), w.put("Foo", "1.1", data=zipped[1])
    old = w.manifest(two, backends=("cpan", "old"))
    s = {**settings(old, mode=None),
         "manifest_t-0": json.dumps(w.manifest(one, backends=("cpan", "old")))}
    with Live(w, s) as live:
        live.now().refuses(503, two)
        live.tool("migrate")
        live.now().serves(two)
        live.now().refuses(404, one)
        live.tool("migrate")
        live.now().refuses(404, one)
        assert "2 archives as expected" in live.tool("migrate")
        live.now().serves(one, two)
        assert "no longer uses the catalog" in live.tool("migrate", "--undo")
        live.now().refuses(404, one)
        live.tool("migrate")
        live.now().serves(one, two)

        # As `withdrawn` has it.
        why = ["--path", one["path"], "--category", "security", "--date", "2026-12-01",
               "--note", "Use another"]
        text = "withdrawn on 2026-12-01 (security): Use another"
        assert text in live.tool("withdraw", *why, fails="repeat exactly that")
        selected = ["--path", two["path"], *why[2:], "--public-text", text]
        live.tool("withdraw", *selected, fails="active generation t-1")
        said = live.tool("withdraw", *why, "--public-text", text)
        assert f"next: delete this, unless something else than this overlay uses it: {w.old.url}/Foo-1.0.tar.gz" in said, said
        live.now().refuses(410, one)
        live.now().serves(two)
        live.now().lists(two)
        live.tool("migrate", "--undo", fails="is withdrawn, and would be served again")
        live.tool("publish", "--activate", "t-0", fails="is withdrawn")

        define = live.file("new.json", w.backends["new"])
        move = ["--from", "old", "--to", "new", "--define", define]
        live.tool("move", *move, fails="status 404")
        w.put("Foo", "1.1", "new", data=zipped[1])
        live.tool("move", *move)
        w.old.files.clear()
        live.now().serves(two)
        live.now().refuses(410, one)
        catalog = json.loads(json.loads(live.store.read_text())["catalog_3_0"])
        assert catalog["retired_backends"] == {"old": w.old.url}, catalog
        live.tool("move", *move, fails="is like this already")
        live.tool("move", *move, "--resume")

        # An ordinary update needs only the manifest.
        three = w.put("Foo", "1.2", "new", data=gzip.compress(b"three", mtime=0))
        new = live.file("m.json", w.manifest(three, backends=("cpan", "new")))
        update = ["--manifest", new, "--generation", "t-2"]
        assert "new in the catalog: " + three["path"] in live.tool("publish", *update)
        live.now().serves(two, three)
        live.now().lists(two, three)
        live.now().refuses(410, one)
        live.now().public_works(three)
        # Finished, but it can be checked again.
        assert "published already" in live.tool("publish", "--activate", "t-2")
        assert "1 archives as expected" in live.tool("publish", "--activate", "t-2", "--resume")
        live.tool("publish", "--activate", "t-1")
        live.now().serves(two, three)
        live.now().public_works(two)

    # The same object at two paths, the second by another backend name.
    w.backends["alias"] = dict(w.backends["old"])
    one = w.put("Foo", "1.0", data=zipped[0])
    two = {**w.put("Foo", "1.1", data=zipped[0]), "backend": "alias", "object": one["object"]}
    c = w.catalog(one, two, backends=("old", "alias"))
    with Live(w, settings(w.manifest(), c)) as live:
        confirmed = [*why, "--public-text", text]
        live.tool("withdraw", *confirmed, fails="name exactly those with --still-available")
        live.tool("withdraw", *confirmed, "--still-available", "x", fails="name exactly")
        said = live.tool("withdraw", *confirmed, "--still-available", two["path"])
        assert "KEEP this, which is still used by " + two["path"] in said, said
        live.now().refuses(410, one)
        live.now().serves(two)

    manifest = w.manifest(w.put("Foo", "1.0", data=zipped[0]), backends=("cpan", "old"))
    with Live(w, {}) as live:
        new = ["--manifest", live.file("m.json", manifest), "--generation", "1"]
        live.tool("init", *new)
        live.now().serves(one)
        live.now().public_works(one)
        live.tool("init", *new, fails="exists already")


def module_index(store):
    """That of the current catalog, or None."""
    s = json.loads(store.read_text())
    key = f"modules_{s['catalog']}"
    if key not in s:
        return None
    header = json.loads(s[key])
    text = "".join(s[f"{key}_{i}"] for i in range(header["first"], header["first"] + header["parts"]))
    assert sha256(text) == header["sha256"]
    index = json.loads(text)
    all = {**index.get("patched", {}), **index.get("personal", {})}
    return {file: release["provides"] for file, release in all.items()}


@test
def the_module_index_with_the_tool(w):
    """It follows the catalog, survives its manifests, and can be made again."""
    def change(live, f):
        s = json.loads(live.store.read_text())
        f(s)
        live.store.write_text(json.dumps(s))

    releases = [w.put("Foo", f"1.{i}", data=gzip.compress(b"%d" % i, mtime=0)) for i in range(4)]
    manifests = [w.manifest(r, backends=("cpan", "old")) for r in releases]
    files = [f"Foo-1.{i}.tar.gz" for i in range(4)]
    with Live(w, {}) as live:
        new = [live.file(f"{i}.json", m) for i, m in enumerate(manifests)]
        live.tool("init", "--manifest", new[0], "--generation", "0")
        assert list(module_index(live.store)) == files[:1]
        live.tool("publish", "--manifest", new[1], "--generation", "1")
        change(live, lambda s: s.pop("manifest_0"))
        live.tool("publish", "--manifest", new[2], "--generation", "2")
        whole = module_index(live.store)
        assert whole == {f: {r["name"]: r["version"]} for f, r in zip(files, releases[:3])}, whole
        live.now().serves(*releases[:3])

        # Without it, the overlay works as before, and so does publishing.
        change(live, lambda s: [s.pop(k) for k in list(s) if k.startswith("modules_")])
        live.now().serves(*releases[:3])
        said = live.tool("publish", "--manifest", new[3], "--generation", "3")
        assert f"no module index: it isn't known what these provide: {releases[0]['path']}" in said
        assert module_index(live.store) is None
        live.now().serves(*releases)
        live.tool("index", fails=f"it isn't known what {releases[0]['path']} provides")
        assert "4 releases, in 2 settings" in live.tool("index", "--manifest", new[0])
        assert list(module_index(live.store)) == files
        assert "right already" in live.tool("index")

        # As `withdrawn` has it.
        text = "withdrawn on 2026-12-01 (security): Use another"
        live.tool("withdraw", "--path", releases[0]["path"], "--category", "security",
                  "--date", "2026-12-01", "--note", "Use another", "--public-text", text)
        assert list(module_index(live.store)) == files
        live.now().refuses(410, releases[0])
        live.now().serves(*releases[1:])


def below_a_prefix(*tests):
    """Run these tests again with overlays that are mounted below a path."""
    for f in tests:
        w = World()
        w.prefix = "/perl/cpan"
        try:
            f(w)
        finally:
            w.close()


@test
def catalogs_below_a_prefix(_):
    below_a_prefix(update_removal_and_rollback, rollback_after_withdrawal, broken_catalogs)


@test
def the_tool_below_a_prefix(_):
    below_a_prefix(the_life_of_an_overlay_with_the_tool)


@test
def the_tool_and_a_wrong_url(w):
    """It says so if --url lacks the prefix, and refuses an invalid one."""
    one, two = (w.put("Foo", v, data=gzip.compress(v.encode(), mtime=0)) for v in ("1.0", "1.1"))
    w.prefix = "/perl/cpan"
    with Live(w, settings(w.manifest(one), w.catalog(one))) as live:
        update = ["--manifest", live.file("m.json", w.manifest(two)), "--generation", "t-2"]
        right, live.url = live.url, live.url.removesuffix("/cpan")
        dry = [str(TOOL), "publish", *update, str(live.store)]
        env = {**os.environ, "PATH": f"{live.path / 'bin'}:{os.environ['PATH']}"}
        for url, warns in ((live.url, True), (right, False), (right + "/", False)):
            r = subprocess.run([*dry, "--url", url], env=env, capture_output=True, text=True)
            assert r.returncode == 0, r.stderr
            assert ("is mounted at /perl/cpan" in r.stderr) == warns, (url, r.stderr)
        # A host by that name isn't the path.
        live.store.write_text(live.store.read_text().replace('"/perl/cpan"', '"/cpan"'))
        for url, warns in (("http://cpan/", True), ("http://cpan", True), ("http://cpan/cpan/", False)):
            r = subprocess.run([*dry, "--url", url], env=env, capture_output=True, text=True)
            assert r.returncode == 0, r.stderr
            assert ("is mounted at /cpan" in r.stderr) == warns, (url, r.stderr)
        live.store.write_text(live.store.read_text().replace('"/cpan"', '"/perl/cpan"'))
        live.url = right
        live.tool("publish", *update)
        live.now().serves(one, two)
        live.store.write_text(json.dumps({**json.loads(live.store.read_text()), "path_prefix": "/a/../b"}))
        live.tool("publish", "--activate", "t-1", fails="path_prefix")


def links(page, url):
    """Where the links to archives in the page at this URL go."""
    found = [urllib.parse.urljoin(url, h) for h in re.findall('href="([^"]*)"', page)]
    return [f for f in found if "/authors/id/" in f]


@test
def the_icon(w):
    """Both pages have it, and it is served like other files."""
    icon = (ROOT / "assets/favicon.ico").read_bytes()
    s = settings(w.manifest(), w.catalog())
    for prefix in ("", "/perl/cpan"):
        w.prefix = prefix
        with Overlay(w, s) as o:
            for page in ("/", "/configure"):
                found = re.findall('<link rel="icon" href="([^"]*)">', o.request(page)[1].decode())
                assert [urllib.parse.urljoin(prefix + page, f) for f in found] == [f"{prefix}/favicon.ico"], found
            status, data, headers = o.request("/favicon.ico")
            assert (status, data) == (200, icon), status
            for method, want in (("GET", icon), ("HEAD", b"")):
                status, data, h = o.request("/favicon.ico", method)
                assert (status, data, h["content-type"]) == (200, want, "image/x-icon"), h
                # Viceroy drops the length for HEAD.
                assert method == "HEAD" or h["content-length"] == str(len(icon)), h
                assert "max-age" in h["cache-control"], h
                status, data, h = o.request("/favicon.ico", method, {"If-None-Match": headers["etag"]})
                assert (status, data, h["etag"]) == (304, b"", headers["etag"]), (status, h)
            assert o.request("/favicon.ico", headers={"If-None-Match": '"x"'})[:2] == (200, icon)
            assert o.request("/favicon.ico", "POST")[0] == 405
            if prefix:
                assert o.request_raw("/favicon.ico")[0] == 404
    assert "/favicon.ico" not in w.cpan.seen, w.cpan.seen


@test
def mounting(w):
    """Where the overlay is, what is outside of it, and what upstream is asked."""
    foo = w.put("Foo", "1.0")
    m = w.manifest(foo, site={"public_url": "https://cpan.example.com/"})
    s = settings(m, w.catalog(foo))
    index = "/modules/02packages.details.txt"
    for prefix in ("/myprefix", "/perl/cpan"):
        w.prefix = prefix
        with Overlay(w, s) as o:
            o.serves(foo)
            o.lists(foo)
            o.public_works(foo)
            url = f"https://cpan.example.com{prefix}"
            page = o.request("/")[1].decode()
            assert f"cpanm --from {url} Some::Module" in page, page
            assert links(page, url + "/") == [f"{url}/authors/id/{foo['path']}{e}" for e in ("", ".sha256")]
            assert f"URL:          {url}{index}\n" in o.request(index)[1].decode()
            assert o.request("/api/v1")[0] == 404

            for method in ("GET", "HEAD"):
                for query in ("", "?a=b&c=%2F", "?"):
                    status, data, headers = o.request(query, method)
                    assert status == 302, (query, status, data)
                    # An empty query may be dropped.
                    assert headers["location"] in (f"{prefix}/{query}", f"{prefix}/{query.rstrip('?')}"), headers
            assert o.request("", "POST")[0] == 405
            assert o.request("/", "POST")[0] == 405

            # Upstream gets the paths of CPAN.
            w.cpan.seen.clear()
            w.cpan.files[PUBLIC + "?x=/myprefix/"] = b"query"
            assert o.request(PUBLIC + "?x=/myprefix/")[:2] == (200, b"query")
            assert o.request(PUBLIC, "HEAD")[0] == 200
            assert o.request("/nothing")[0] == 404
            assert w.cpan.seen == [PUBLIC + "?x=/myprefix/", PUBLIC, "/nothing"], w.cpan.seen

            # Nothing else gets there.
            w.cpan.seen.clear()
            for path in ("/", "/myprefix-other/", f"{prefix}-other{PUBLIC}", f"{prefix}x", PUBLIC,
                         index, index + ".gz", LOCAL + "/CHECKSUMS", "/authors/id/" + foo["path"],
                         f"/{prefix}{PUBLIC}", f"{prefix.upper()}{PUBLIC}", "/perl/", "/perl",
                         f"{prefix}%2F{PUBLIC[1:]}",
                         # Resolved like in any URL, before the overlay sees it.
                         f"{prefix}/%2e%2e{PUBLIC}", f"{prefix}/../..{PUBLIC}"):
                for method in ("GET", "HEAD", "POST"):
                    status, data, _ = o.request_raw(path, method)
                    assert status == 404, (method, path, status, data[:200])
            for path in ("//" + PUBLIC, "/a//b", "/a%2fb", "/a%5cb"):
                assert o.request(path)[0] == 400, path
            assert w.cpan.seen == [], w.cpan.seen

    # Clients are sent to upstream without it too.
    w.backends["cpan"]["delivery"] = "redirect"
    m = w.manifest(foo, site={"public_url": "https://cpan.example.com/front"})
    with Overlay(w, settings(m, w.catalog(foo))) as o:
        status, _, headers = o.request(PUBLIC + "?a=b")
        assert (status, headers["location"]) == (302, f"{w.cpan.url}{PUBLIC}?a=b"), headers
        # An address with a path is complete: a proxy has the overlay there.
        page, url = o.request("/")[1].decode(), "https://cpan.example.com/front"
        assert f"--from {url} Some::Module" in page, page
        found = links(page, url + "/")
        assert found == [f"{url}/authors/id/{foo['path']}{e}" for e in ("", ".sha256")], found
        for link in found:
            assert o.request(link.removeprefix(url))[0] == 200, link

    # A slash at the end makes no difference, and only one alone is the root.
    for setting, prefix in (("/myprefix/", "/myprefix"), ("/", ""), ("", "")):
        w.prefix = ""
        with Overlay(w, {**s, "path_prefix": setting}) as o:
            o.prefix = prefix
            o.serves(foo)
            assert o.request("/")[0] == 200
            assert o.request_raw("/myprefix")[0] == (302 if prefix else 404)
    w.cpan.seen.clear()
    for bad in ("myprefix", "/a/../b", "/a%2Fb", "//a"):
        with Overlay(w, {**s, "path_prefix": bad}) as o:
            for path in ("/", "/a/", PUBLIC):
                assert o.request_raw(path)[0] == 503, (bad, path)
    assert w.cpan.seen == [], w.cpan.seen


# As in crates/cpan-overlay-compute/src/app.rs.
MAX_TEXT, MAX_ROWS, MAX_DOWNLOAD, MAX_AFFECTED = 48 << 20, 600_000, 10 << 20, 16 << 20


def cost(row):
    """What a row of a patched or suppressed distribution counts as, as in index.rs."""
    package, version, path = map(len, row.split())
    return 160 + 4 * package + 2 * version + path


def big_index(size, rows, first=()):
    """An index with this many bytes and rows, as gzip and as text, that compresses like a
    real one. `first` are some of the rows."""
    head = f"File: 02packages.details.txt\nWritten-By: test\nLine-Count: {rows}\n\n"
    head += "".join(f"{row}\n" for row in first)
    rows -= len(first)
    width, wider = divmod(size - len(head), rows)
    random_part = random.Random(1).randbytes(7 * rows).hex()
    lines = []
    for i in range(rows):
        line = f"P{i:07}::{random_part[14 * i:14 * i + 14]} 1 A/AU/AUTHOR/Dist-{i // 3}.tar.gz"
        length = width - 1 + (i < wider)
        lines.append(line.ljust(length, "x")[:length])
    text = (head + "\n".join(lines) + "\n").encode()
    assert len(text) == size, len(text)
    return gzip.compress(text, 1, mtime=0), text


@test
def indexes_that_are_too_large(w):
    """They are an error that the overlay survives, with its last index if there is one."""
    index = "/modules/02packages.details.txt"
    good = w.cpan.files[index + ".gz"]
    noise = random.Random(1).randbytes(MAX_DOWNLOAD + 1 - 2)
    bad = {
        "decompressed index exceeds": big_index(MAX_TEXT + 1, 1000)[0],
        "is the most": big_index(20 << 20, MAX_ROWS + 1)[0],
        # Keeping all these rows would take 192 MiB.
        "declares 1 package lines but 8000000": gzip.compress(
            b"Line-Count: 1\n\n" + b"a 1 b\n" * 8_000_000, 1),
        "the header has more than": gzip.compress(b"a:\n" * (MAX_TEXT // 3), 1),
        "the download exceeds": b"\x1f\x8b" + noise,
        "something follows the gzip data": good + good,
        # Of a suppressed distribution: one huge name, and too many that are just allowed.
        "has a field with more than": big_index(
            40 << 20, 1000, ["P" * (20 << 20) + " 1 A/AU/AUTHOR/Paws-1.0.tar.gz"])[0],
        "too many packages in the distributions": big_index(
            MAX_TEXT, MAX_ROWS, [f"Paws::{i:01018} 1 A/AU/AUTHOR/Paws-1.0.tar.gz" for i in range(4000)])[0],
    }
    m = w.manifest(upstream={"backend": "cpan", "refresh_seconds": 1})
    m["distributions"] = [{"name": "Paws", "kind": "suppressed", "rationale": "x"}]
    s = settings(m, w.catalog())
    for why, data in bad.items():
        w.cpan.files[index + ".gz"] = data
        with Overlay(w, s) as o:
            status, got, headers = o.request(index + ".gz")
            assert (status, headers.get("retry-after")) == (503, "60"), (why, status, got[:200])
            assert why in o.log(), (why, o.log()[-2000:])
            # It recovers, and then keeps what it has.
            w.cpan.files[index + ".gz"] = good
            o.public_works()
            w.cpan.files[index + ".gz"] = data
            time.sleep(1.2)
            o.public_works()
            assert "serving last-known-good index" in o.log(), why


@test
def full_size_catalog(w):
    """As many artifacts as section 6 expects to fit. Prints what it costs."""
    one = w.put("Foo", "1.0")
    digests = {"size": 123456, "mtime": "2026-12-29", "md5": "0" * 32, "md5_ungz": "0" * 32,
               "sha256_ungz": "0" * 64}
    many = [{**one, **digests, "name": f"Some-Distribution-{i}", "version": "1.0",
             "path": f"L/LO/LOCAL/Some-Distribution-{i}-1.0.tar.gz",
             "object": f"example/some-distribution/releases/download/v1.0/{i}.tar.gz"}
            for i in range(700)]
    took = {}
    for what, records in (("1 artifact", [one]), ("701 artifacts", many + [one])):
        s = settings(w.manifest(one), w.catalog(*records))
        parts = sum(k.startswith("catalog_1_") for k in s)
        with Overlay(w, s) as o:
            o.serves(one)
            times = []
            for _ in range(20):
                start = time.perf_counter()
                assert o.request("/authors/id/" + one["path"] + ".sha256")[0] == 200
                times.append(1000 * (time.perf_counter() - start))
            took[what] = f"{what} in {parts} part(s): {statistics.median(times):.1f} ms"
    return "; ".join(took.values())


def run(f):
    world, start = World(), time.monotonic()
    try:
        return f.__name__, None, f(world), time.monotonic() - start
    except Exception:
        return f.__name__, traceback.format_exc(), None, time.monotonic() - start
    finally:
        world.close()


def main(tests, needs):
    """Run these tests, or those named on the command line. `needs` are files."""
    global VICEROY
    for file in needs:
        if not file.exists():
            sys.exit(f"{file} not found: build it first, as described in this script")
    VICEROY = find_viceroy()
    chosen = [t for t in tests if not sys.argv[1:] or t.__name__ in sys.argv[1:]]
    failed = 0
    with concurrent.futures.ThreadPoolExecutor(min(4, os.cpu_count() or 1)) as pool:
        for name, error, note, seconds in pool.map(run, chosen):
            print(f"{'FAIL' if error else 'ok'}: {name} ({seconds:.1f} s){f': {note}' if note else ''}")
            if error:
                failed += 1
                print(error)
    print(f"{len(chosen) - failed} passed, {failed} failed")
    sys.exit(1 if failed or not chosen else 0)


if __name__ == "__main__":
    main(TESTS, [WASM, TOOL])
