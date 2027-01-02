#!/usr/bin/env python3
"""End-to-end tests of the MetaCPAN-compatible API under Viceroy.

    cargo build --release --target wasm32-wasip1 -p cpan-overlay-compute
    examples/viceroy/test-metacpan.py [test...]

This is offline: MetaCPAN is a stand-in that knows a few releases, and records all that
it is asked. It evaluates the searches that the overlay sends, so that a wrong one
gives a wrong answer. See docs/METACPAN-API.md.
"""

import functools
import http.server
import importlib.util
import json
import pathlib
import re
import sys
import threading
import time
import urllib.parse

HERE = pathlib.Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("test_catalog", HERE / "test-catalog.py")
catalog = importlib.util.module_from_spec(spec)
sys.dont_write_bytecode = True
spec.loader.exec_module(catalog)
Overlay, settings, sha256, withdrawn = (
    catalog.Overlay, catalog.settings, catalog.sha256, catalog.withdrawn)

SITE = "https://cpan.example.com"


def numify(version):
    """Like `numify_version` in metacpan-api, for the versions used here."""
    v = (version or "0").replace("_", "")
    if v.startswith("v") or v.count(".") > 1:
        first, *rest = v.lstrip("v").split(".")
        v = f"{first}.{''.join(f'{int(p):03}' for p in rest)}"
    return float(v)


def release(distribution, version, status, modules, date="2020-01-01", name=None,
            cpan="https://cpan.metacpan.org"):
    """A public release, and each module with its version, or several from one file."""
    return {"distribution": distribution, "version": version, "status": status, "cpan": cpan,
            "modules": modules, "date": f"{date}T00:00:00", "author": "AUTHOR",
            "name": name or f"{distribution}-{version}"}


def documents(r, kind):
    """What MetaCPAN's index has for a release: itself, or a file for each module."""
    name = r["name"]
    common = {
        "author": r["author"], "date": r["date"], "distribution": r["distribution"],
        "status": r["status"], "version": r["version"], "version_numified": numify(r["version"]),
        "maturity": "developer" if "_" in r["version"] else "released", "authorized": True,
        "download_url": f"{r['cpan']}/authors/id/A/AU/AUTHOR/{name}.tar.gz",
    }
    if kind == "release":
        return [{**common, "name": name, "archive": f"{name}.tar.gz", "checksum_md5": "0" * 32,
                 "checksum_sha256": r.get("sha256", sha256(name)), "metadata": {"long": "x" * 2_000_000},
                 "provides": list(r["modules"]), "dependency": []}]
    return [{**common, "name": "X.pm", "release": name, "pod": "x" * 2_000_000, "module": [{
        "name": m, "version": v, "version_numified": numify(v), "indexed": True, "authorized": True,
    } for v in (vs if isinstance(vs, list) else [vs])]} for m, vs in r["modules"].items()]


def matches(query, doc):
    """Whether a document matches, and its score. Only what is needed is known."""
    (kind, q), = query.items()
    if kind == "match_all":
        return True, 1
    if kind == "term":
        (field, want), = q.items()
        have = doc[field.removeprefix("module.")]
        return (float(want) == have if isinstance(have, float) else want == have), 1
    if kind == "range":
        (field, limits), = q.items()
        have = doc[field.removeprefix("module.")]
        ops = {"lt": have.__lt__, "lte": have.__le__, "gt": have.__gt__, "gte": have.__ge__}
        return all(ops[op](float(v)) for op, v in limits.items()), 1
    if kind == "bool":
        assert set(q) <= {"must", "must_not", "should", "minimum_should_match"}, q
        some = sum(matches(x, doc)[0] for x in q.get("should", []))
        return (some >= q.get("minimum_should_match", 0) and all(matches(x, doc)[0] for x in q.get("must", []))
                and not any(matches(x, doc)[0] for x in q.get("must_not", []))), 1
    if kind == "nested":
        assert q["path"] == "module", q
        return any(matches(q["query"], m)[0] for m in doc["module"]), 1
    if kind == "function_score":
        assert (q["score_mode"], q["boost_mode"]) == ("first", "replace"), q
        score = next((f["weight"] for f in q["functions"] if matches(f["filter"], doc)[0]), 1)
        return matches(q["query"], doc)[0], score
    raise AssertionError(f"unknown query {kind}")


def inner_hits(query, doc):
    """The modules that match, by default only the first three."""
    if "function_score" in query:
        query = query["function_score"]["query"]
    nested = next(q["nested"] for q in query["bool"]["must"] if "nested" in q)
    options = nested.get("inner_hits", {})
    found = [m for m in doc["module"] if matches(nested["query"], m)[0]]
    for sort in options.get("sort", []):
        (field, order), = sort.items()
        found.sort(key=lambda m: m[field.removeprefix("module.")], reverse=order == {"order": "desc"})
    return [{"_source": {k: m[k] for k in ("name", "version") if m[k]}}
            for m in found[:options.get("size", 3)]]


def search(docs, body):
    found = [(score, d) for d in docs for ok, score in [matches(body["query"], d)] if ok]

    def key(hit):
        score, d = hit
        keys = []
        for sort in body.get("sort", []):
            if sort == "_score":
                keys.append(score)
                continue
            (field, options), = sort.items()
            if options == "desc":
                options = {"order": "desc"}
            assert options["order"] == "desc", options
            if "nested" in options:
                name = field.removeprefix("module.")
                keys.append(max(m[name] for m in d["module"]
                                if matches(options["nested"]["filter"], m)[0]))
            else:
                keys.append(d[field])
        return keys

    found.sort(key=key, reverse=True)
    if "collapse" in body:
        field, seen = body["collapse"]["field"], set()
        found = [(s, d) for s, d in found if not (d[field] in seen or seen.add(d[field]))]
    hits = []
    for score, d in found[:body["size"]]:
        wanted = body.get("_source", {})
        if isinstance(wanted, dict):
            wanted = [k for k in d if k not in wanted.get("excludes", [])]
        hit = {"_score": score, "_source": {k: d[k] for k in wanted if k in d}}
        if "module" in d:
            hit["inner_hits"] = {"module": {"hits": {"hits": inner_hits(body["query"], d)}}}
        hits.append(hit)
    return {"timed_out": False, "_shards": {"failed": 0}, "hits": {"total": len(found), "hits": hits}}


def find_download_url(docs, kind, name, version, dev, sums):
    """Written after `find_download_url` in metacpan-api."""
    prefix = "module." if kind == "module" else ""
    field, must, must_not = prefix + "version_numified", [], []
    if version and version.startswith("="):
        must.append({"term": {field: numify(version.lstrip("="))}})
    elif version:
        if version[0] not in "<>!":
            version = ">=" + version
        ops = {"<": "lt", "<=": "lte", ">": "gt", ">=": "gte"}
        limits = {}
        for op, v in re.findall(r"([<>!]=?)\s*([^,]+)", version):
            if op == "!=":
                must_not.append({"term": {field: numify(v)}})
            else:
                limits[ops[op]] = numify(v)
        must.append({"range": {field: limits}})
    must.append({"term": {f"{prefix}name" if prefix else "distribution": name}})
    entity = {"bool": {"must": must, "must_not": must_not}}
    filters = [{"nested": {"path": "module", "query": entity}} if prefix else entity]
    if not (version and version.startswith("=")):
        filters.append({"bool": {"must_not": [{"term": {"status": "backpan"}}]}})
        if not dev:
            filters.append({"term": {"maturity": "released"}})
    query = {"bool": {"must": filters}}
    if not dev:
        weights = [{"filter": {"term": {"status": s}}, "weight": w} for s, w in (("latest", 3), ("cpan", 2))]
        query = {"function_score": {"query": query, "score_mode": "first", "boost_mode": "replace",
                                    "functions": weights}}
    order = {"order": "desc"}
    by_version = {**order, "nested": {"path": "module", "filter": entity}} if prefix else order
    fields = ["date", "distribution", "download_url", "status", "version", "release", "name",
              "checksum_md5", "checksum_sha256"]
    hits = search(docs, {"query": query, "size": 1, "_source": fields,
                         "sort": ["_score", {field: by_version}, {"date": order}]})["hits"]["hits"]
    if not hits:
        return None
    found = hits[0]["_source"]
    name = found.pop("name")
    found.setdefault("release", name)
    return {**found, "checksum_md5": "0" * 32, "checksum_sha256": sums[found["release"]]}


class MetaCpan:
    """The stand-in, at `/v1` like the real one."""

    def __init__(self, releases):
        self.releases, self.seen, self.replace = releases, [], {}
        api = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                if self.path == "/":  # Viceroy asks for that when it starts.
                    return self.reply(200, {})
                body = self.rfile.read(int(self.headers.get("Content-Length") or 0)).decode()
                api.seen.append((self.command, self.path, body, dict(self.headers)))
                self.reply(*api.answer(self.command, self.path, body))

            do_POST = do_GET

            def reply(self, status, value):
                data = value if isinstance(value, bytes) else json.dumps(value, indent=3).encode()
                self.send_response(status)
                self.send_header("Content-Length", str(len(data)))
                self.send_header("Location", "/v1/elsewhere")
                self.end_headers()
                try:
                    self.wfile.write(data)
                except (BrokenPipeError, ConnectionResetError):
                    pass  # The overlay doesn't read everything if it is too much.

            def log_message(self, *args):
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_port}/v1"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()

    def documents(self, kind):
        return [d for r in self.releases for d in documents(r, kind)]

    def answer(self, method, path, body):
        url = urllib.parse.urlsplit(path)
        parts = [urllib.parse.unquote(p) for p in url.path.split("/")[1:]]
        for what, reply in self.replace.items():
            if what in url.path:
                return reply
        match (method, parts):
            case ("POST", ["v1", ("file" | "release") as kind, "_search"]):
                return 200, search(self.documents(kind), json.loads(body))
            case ("GET", ["v1", "download_url", *kind, name]) if kind in ([], ["distribution"]):
                q = dict(urllib.parse.parse_qsl(url.query, strict_parsing=bool(url.query)))
                assert set(q) <= {"version", "dev"}, q
                kind = "release" if kind else "module"
                docs = self.documents("file" if kind == "module" else "release")
                sums = {d["name"]: d["checksum_sha256"] for d in self.documents("release")}
                found = find_download_url(docs, kind, name, q.get("version"), q.get("dev"), sums)
                return (200, found) if found else (404, {"code": 404, "message": "Not found"})
        return 404, b"<html>Not here</html>"

    def asked(self):
        """The paths since the last time."""
        seen, self.seen = [s[1] for s in self.seen], []
        return seen


class World(catalog.World):
    """An overlay with the API, and what it needs."""

    def __init__(self):
        super().__init__()
        self.api = MetaCpan([])
        self.backends["metacpan"] = {"type": "http", "base_url": self.api.url}

    def close(self):
        super().close()
        self.api.close()

    def index(self):
        """Upstream indexes what is latest on MetaCPAN."""
        def highest(v):
            return (max(v, key=numify) if isinstance(v, list) else v) or "undef"

        rows = {m: f"{m}  {highest(v)}  A/AU/AUTHOR/{r['distribution']}-{r['version']}.tar.gz\n"
                for r in self.api.releases if r["status"] == "latest" for m, v in r["modules"].items()}
        text = f"File: 02packages.details.txt\nLine-Count: {len(rows)}\n\n" + "".join(
            rows[m] for m in sorted(rows, key=str.lower))
        self.cpan.files["/modules/02packages.details.txt.gz"] = catalog.gzip.compress(text.encode())

    def release(self, name, version, modules, kind="personal", backend="old"):
        """A release of the overlay, for the manifest. Everything else takes it from there."""
        new = {**self.put(name, version, backend), "kind": kind, "provides": modules,
               "mtime": "2026-11-26", "md5": "1" * 32}
        if kind == "patched":
            new["upstream"] = {"version": "1.0", "path": f"A/AU/AUTHOR/{name}-1.0.tar.gz"}
        return new

    def describe(self, r, prerequisites):
        """Publish a metadata document for a release, next to its archive."""
        document = {k: r[k] for k in ("name", "version", "path", "sha256", "kind", "provides", "upstream")
                    if k in r}
        text = json.dumps({"metadata_version": 1, **document, "prerequisites": prerequisites})
        name = f"{r['name']}-{r['version']}.json"
        if r["backend"] == "kv":
            self.kv[name] = text
        else:
            self.old.files["/" + name] = text.encode()
        r["metadata"] = {"object": name, "sha256": sha256(text)}

    def settings(self, all, active=(), index=True, metacpan=True, **more):
        """With all of these releases in the catalog. `active` can have suppressions."""
        self.index()
        records = [{k: v for k, v in r.items() if k not in ("kind", "provides", "upstream", "gone")}
                   for r in all]
        records = [withdrawn(r) if full.get("gone") else r for r, full in zip(records, all)]
        api = {"metacpan": {"backend": "metacpan"}, "site": {"public_url": SITE}} if metacpan else {}
        m = self.manifest(backends=("cpan", "old") + (("metacpan",) if metacpan else ()), **{**api, **more})
        m["distributions"] = [{k: v for k, v in r.items() if k != "metadata"} for r in active]
        s = settings(m, self.catalog(*records))
        if index:
            modules = {"modules_version": 1, "patched": {}, "personal": {}}
            for r in all:
                known = {"sha256": r["sha256"], "provides": r["provides"]}
                if "metadata" in r and not r.get("gone"):
                    known["metadata"] = r["metadata"]["sha256"]
                modules[r["kind"]][r["object"]] = known
            text = json.dumps(modules)
            s["modules_1"] = json.dumps({"first": 0, "parts": 1, "sha256": sha256(text)})
            s["modules_1_0"] = text
        return s


def ask(o, name, query="", status=200):
    """The answer for a module, or a distribution if it has no `::`."""
    path = name if "::" in name else f"distribution/{name}"
    path = f"/metacpan/v1/download_url/{path}" + (f"?{query}" if query else "")
    got, data, headers = o.request(path)
    value = json.loads(data)
    assert got == status, (path, got, value, o.log()[-1500:])
    assert headers["content-type"] == "application/json; charset=utf-8", headers
    if status == 200:
        assert headers["cache-control"] == "private", headers
        return value
    assert value["code"] == status and value["message"], value
    assert headers["cache-control"] == "no-store", headers
    assert headers.get("retry-after") == ("60" if status == 503 else None), headers


def which(o, name, query=""):
    path = name if "::" in name else f"distribution/{name}"
    status, data, _ = o.request(f"/metacpan/v1/download_url/{path}" + (f"?{query}" if query else ""))
    if status != 200:
        return status
    v = json.loads(data)
    if "LOCAL" not in v["download_url"]:
        assert v["checksum_sha256"] == sha256(v["release"]), v
        return v["release"]
    return "LOCAL " + v["release"]


def whole(o, name, status=200):
    """The document of a module, or of a distribution if it has no `::`."""
    is_module = "::" in name
    path = f"/metacpan/v1/{'module' if is_module else 'release'}/{name}"
    got, data, headers = o.request(path)
    assert got == status, (path, got, data[:500], o.log()[-1500:])
    v = json.loads(data)
    if status != 200:
        assert v["code"] == status and headers["cache-control"] == "no-store", (v, headers)
        return None
    assert headers["cache-control"] == "private", headers
    if is_module:
        # Clients take the first.
        found = [m for m in v["module"] if m["name"] == name]
        assert found and numify(found[0].get("version")) == max(numify(m.get("version")) for m in found), v
    return v


def one(o, name, status=200):
    """The release document for `AUTHOR/Foo-Bar-1.0`."""
    got, data, headers = o.request(f"/metacpan/v1/release/{name}")
    v = json.loads(data)
    assert got == status, (name, got, v, o.log()[-1500:])
    assert headers["content-type"] == "application/json; charset=utf-8", headers
    if status == 200:
        assert headers["cache-control"] == "private" and v["total"] == 1, (v, headers)
        author, release = name.split("/")
        assert (v["release"]["author"], v["release"]["name"]) == (author, release), v
        return v["release"]
    assert v["code"] == status and headers["cache-control"] == "no-store", (v, headers)


def agrees(o, *names):
    """`module` and `release` are about what `download_url` gives. Returns which."""
    all = []
    for name in names:
        found = which(o, name)
        all.append(found)
        if found == 404:
            whole(o, name, 404)
            continue
        v, d = whole(o, name), ask(o, name)
        label = v["release" if "::" in name else "name"]
        assert ("LOCAL " if v["author"] == "LOCAL" else "") + label == found, (v, found)
        for field in ("distribution", "download_url", "status", "version", "date"):
            assert v[field] == d[field], (field, v, d)
        if "::" not in name:
            assert v["checksum_sha256"] == d["checksum_sha256"], (v, d)
    return all


def search_releases(o, query, status=200):
    c = catalog.http.client.HTTPConnection("127.0.0.1", o.port, timeout=30)
    body = query if isinstance(query, bytes) else json.dumps(query)
    c.request("POST", f"{o.prefix}/metacpan/v1/release/_search", body, {"Content-Type": "application/json"})
    r = c.getresponse()
    data = r.read()
    c.close()
    assert r.status == status, (r.status, data[:500], o.log()[-1500:])
    return json.loads(data)


def find_perl(version):
    """What the perl-build crate sends for a version."""
    name = version if version.startswith("perl-") else f"perl-{version}"
    return {"query": {"bool": {
        "must": [{"term": {"distribution": "perl"}}],
        "should": [{"term": {"name": name}}, {"term": {"version": version}}],
        "minimum_should_match": 1,
    }}, "size": 5, "sort": [{"date": "desc"}]}


LIST_PERLS = {"query": {"term": {"distribution": "perl"}}, "size": 1000, "sort": [{"date": "desc"}]}


def foo_bar(w):
    """That of section 5.2, a private release, and some that are only public."""
    w.api.releases = [
        release("Foo-Bar", "1.24", "cpan", {"Foo::Bar": "1.24", "Foo::Legacy": "1.24"}),
        release("Foo-Bar", "1.25", "latest", {"Foo::Bar": "1.25"}),
        release("Old-Foo", "0.9", "cpan", {"Foo::Bar": "0.9"}),
        release("Try-It", "0.30", "backpan", {"Try::It": "0.30"}),
        release("Try-It", "0.31", "cpan", {"Try::It": "0.31"}),
        release("Try-It", "0.32", "latest", {"Try::It": "0.32"}),
        release("Try-It", "0.33_01", "cpan", {"Try::It": "0.33_01"}),
    ]
    return [w.release("Foo-Bar", v, {"Foo::Bar": v, "Foo::Bar::Internal": None}, "patched")
            for v in ("1.2401", "1.2402")] + [w.release("Secret-Tools", "1.0", {"Secret::Tools": "1.0"})]


SUPPRESSED = {"name": "Foo-Bar", "kind": "suppressed", "rationale": "x"}
TESTS = []


def test(f):
    @functools.wraps(f)
    def with_api(_):
        w = World()
        try:
            return f(w)
        finally:
            w.close()
    TESTS.append(with_api)
    return with_api


@test
def the_examples_of_the_design(w):
    all = foo_bar(w)
    queries = ("", "version=%3C1.2402", "version===1.24", "version=%3E=1.25", "dev=1")
    for active, table in (
        ([all[1]], {
            "Foo::Bar": ("LOCAL Foo-Bar-1.2402", "LOCAL Foo-Bar-1.2401", 404, 404, "LOCAL Foo-Bar-1.2402"),
            "Foo-Bar": ("LOCAL Foo-Bar-1.2402", "LOCAL Foo-Bar-1.2401", 404, 404, "LOCAL Foo-Bar-1.2402"),
        }),
        ([], {
            "Foo::Bar": ("Foo-Bar-1.25", "LOCAL Foo-Bar-1.2401", "Foo-Bar-1.24", "Foo-Bar-1.25", "Foo-Bar-1.25"),
            "Foo-Bar": ("Foo-Bar-1.25", "LOCAL Foo-Bar-1.2401", "Foo-Bar-1.24", "Foo-Bar-1.25", "Foo-Bar-1.25"),
        }),
        ([SUPPRESSED], {
            "Foo::Bar": (404, "LOCAL Foo-Bar-1.2401", 404, 404, 404),
            "Foo-Bar": (404, "LOCAL Foo-Bar-1.2401", 404, 404, 404),
        }),
    ):
        with Overlay(w, w.settings(all, active)) as o:
            agrees(o, *table, "Try::It", "Try-It", "Secret::Tools", "Secret-Tools", "Foo::Legacy")
            for name, want in table.items():
                assert tuple(which(o, name, q) for q in queries) == want, (name, active)
            for name in ("Try::It", "Try-It"):
                got = [which(o, name, q) for q in (
                    "", "version=0.30", "version=%3C0.32", "version=%3E=0.1,%3C0.31", "version===0.30",
                    "dev=1", "version=%3E0.32", "version=%3E0.32&dev=1", "version=%3E0.3,!=0.32")]
                assert got == ["Try-It-0.32", "Try-It-0.32", "Try-It-0.31", 404, "Try-It-0.30",
                               "Try-It-0.33_01", 404, "Try-It-0.33_01", "Try-It-0.31"], got


@test
def another_distribution_has_the_module(w):
    """MetaCPAN's first answer is covered. The next one needs a search and checksums."""
    w.api.releases = [
        release("Foo-Bar", "2.0", "latest", {"Foo::Bar": "2.0"}),
        release("Foo-Bar", "1.0", "cpan", {"Foo::Bar": "1.0", "Foo::Util": "3"}),
        release("Foo-Util", "0.5", "cpan", {"Foo::Util": "0.5"}),
        release("Foo-Util", "0.4", "cpan", {"Foo::Util": "0.6"}),
    ]
    with Overlay(w, w.settings([], [SUPPRESSED])) as o:
        got = ask(o, "Foo::Util")
        assert got["release"] == "Foo-Util-0.4", got
        assert set(got) == {"checksum_md5", "checksum_sha256", "date", "distribution", "download_url",
                            "release", "status", "version"}, got
        assert w.api.asked() == ["/v1/download_url/Foo::Util", "/v1/file/_search", "/v1/release/_search"]
        assert agrees(o, "Foo::Util", "Foo-Util") == ["Foo-Util-0.4", "Foo-Util-0.5"]
        assert whole(o, "Foo::Util")["module"][0]["version"] == "0.6"
        assert which(o, "Foo::Util", "version=%3C0.6") == "Foo-Util-0.5"
        assert which(o, "Foo::Util", "version=1") == 404
        assert which(o, "Foo::Bar") == 404
        w.api.asked()
        assert which(o, "Foo-Bar") == 404
        assert w.api.asked() == []


@test
def a_file_with_a_module_several_times(w):
    """The highest version counts, even if it isn't among the first ones."""
    w.api.releases = [
        release("Many", "3.0", "cpan", {"Many::Times": ["0.1", "0.2", "0.3", None, "1.5", "0.4"]}),
        release("Many", "4.0", "latest", {"Many::Other": "4.0", "Many::Times": "9"}),
        release("Several", "1.0", "latest", {"Several::Times": ["0.1", None, "0.3", "0.2"], "Several::None": None}),
    ]
    old = w.release("Ours", "1.0", {"Many::Times": "1.0"})
    with Overlay(w, w.settings([old])) as o:
        assert which(o, "Many::Times", "version=%3C2") == "Many-3.0"
        assert agrees(o, "Several::Times", "Several::None") == ["Several-1.0"] * 2
        assert whole(o, "Several::Times")["module"][0]["version"] == "0.3"
        assert whole(o, "Several::None")["module"][0].get("version") is None
        # Only those that match.
        assert which(o, "Many::Times", "version=%3C1.5") == "LOCAL Ours-1.0"
        assert which(o, "Many::Times", "version=%3C1.0") == "Many-3.0"


@test
def archives_that_cannot_be_downloaded(w):
    """Whatever the archive's own URL says, this doesn't send anyone there."""
    all = foo_bar(w)
    old, new = all[0], all[1]
    good = w.settings(all, [new])
    path = "/authors/id/" + new["path"]
    with Overlay(w, good) as o:
        assert o.request(path)[0] == 200 and which(o, "Foo::Bar") == "LOCAL Foo-Bar-1.2402"
    legacy = {k: v for k, v in good.items() if not k.startswith(("catalog", "modules"))}
    for s, status in (
        # An older manifest after a withdrawal, a newer one than the catalog, and other bytes.
        (w.settings([old, {**new, "gone": True}, all[2]], [new]), 410),
        (w.settings([old, all[2]], [new]), 503),
        (w.settings([old, {**new, "sha256": "0" * 64}, all[2]], [new]), 503),
        (legacy, 503),
        ({**legacy, "catalog_mode": "legacy"}, 200),
    ):
        with Overlay(w, s) as o:
            assert o.request(path)[0] == status, status
            for name in ("Foo::Bar", "Foo-Bar"):
                for query in ("", "dev=1", "version===1.2402"):
                    if s.get("catalog_mode") == "legacy" and query == "dev=1":
                        ask(o, name, query, 503)  # That needs to know the older releases.
                        continue
                    v = ask(o, name, query, status)
                    assert (v is None) == (status != 200), v
                whole(o, name, status)
            one(o, "LOCAL/Foo-Bar-1.2402", status)
            if status == 410:
                data = o.request("/metacpan/v1/download_url/Foo::Bar")[1]
                assert json.loads(data)["message"] == "withdrawn on 2026-12-01 (security): Use another"
                assert which(o, "Foo::Bar", "version===1.2401") == "LOCAL Foo-Bar-1.2401"
    assert w.api.asked() == []


@test
def what_an_answer_looks_like(w):
    all = foo_bar(w)
    for w.prefix in ("", "/perl/cpan"):
        with Overlay(w, w.settings(all, all[1:2])) as o:
            url = f"{SITE}{w.prefix}/authors/id/L/LO/LOCAL/Foo-Bar-1.2402.tar.gz"
            want = {
                "checksum_md5": "1" * 32, "checksum_sha256": all[1]["sha256"],
                "date": "2026-11-26T00:00:00", "distribution": "Foo-Bar", "download_url": url,
                "release": "Foo-Bar-1.2402", "status": "latest", "version": "1.2402",
            }
            assert ask(o, "Foo::Bar") == want
            status, data, _ = o.request(url.removeprefix(SITE + w.prefix))
            assert (status, sha256(data)) == (200, want["checksum_sha256"])
            old = ask(o, "Foo-Bar", "version===1.2401")
            assert (old["status"], old["version"]) == ("cpan", "1.2401"), old
            # MetaCPAN's is passed on as it is.
            path = "/metacpan/v1/download_url/Try::It"
            _, data, headers = o.request(path)
            assert data == json.dumps(json.loads(data), indent=3).encode(), data
            assert o.request(path, "HEAD")[:2] == (200, b"")

            w.api.asked()
            for query in ("version=x", "version=1&version=2", "version=%3E=1,,"):
                ask(o, "Try::It", query, 400)
            for name in ("Foo%20Bar", "Foo-Bar", "%C3%A9"):
                status, data, _ = o.request(f"/metacpan/v1/download_url/{name}")
                assert (status, json.loads(data)["code"]) == (404, 404), name
            for path in ("", "/", "/v1", "/v1/release/versions/Foo-Bar", "/v1/author/X",
                         "/v1/file/_search", "/v1/release/recent", "/v0/download_url/Try::It"):
                for method in ("GET", "POST"):
                    status, data, headers = o.request("/metacpan" + path, method)
                    assert (status, json.loads(data)["code"]) == (501, 501), (path, method, status)
            assert w.api.asked() == []


@test
def documents_of_releases(w):
    all = foo_bar(w)
    with Overlay(w, w.settings(all, all[1:2])) as o:
        url = f"{SITE}/authors/id/L/LO/LOCAL/Foo-Bar-1.2402.tar.gz"
        common = {
            "author": "LOCAL", "authorized": True, "date": "2026-11-26T00:00:00",
            "distribution": "Foo-Bar", "download_url": url, "maturity": "released",
            "status": "latest", "version": "1.2402",
        }
        module = {"authorized": True, "indexed": True, "name": "Foo::Bar", "version": "1.2402"}
        assert whole(o, "Foo::Bar") == {
            **common, "indexed": True, "module": [module], "release": "Foo-Bar-1.2402"}
        # Without a version, and still private.
        module = {"authorized": True, "indexed": True, "name": "Foo::Bar::Internal"}
        assert whole(o, "Foo::Bar::Internal")["module"] == [module]
        assert whole(o, "Foo-Bar") == {
            **common, "archive": "Foo-Bar-1.2402.tar.gz", "checksum_md5": "1" * 32,
            "checksum_sha256": all[1]["sha256"], "name": "Foo-Bar-1.2402",
            "x_overlay": {"prerequisites": "unknown"}}
        assert w.api.asked() == []

        # MetaCPAN's, without what makes them too long, and by one search.
        v = whole(o, "Try::It")
        assert v["release"] == "Try-It-0.32" and v["module"][0]["version"] == "0.32", v
        assert "pod" not in v and w.api.asked() == ["/v1/file/_search"]
        v = whole(o, "Try-It")
        assert v["name"] == "Try-It-0.32" and v["dependency"] == [], v
        assert not {"metadata", "provides"} & set(v) and w.api.asked() == ["/v1/release/_search"]
        assert o.request("/metacpan/v1/release/Try-It", "HEAD")[:2] == (200, b"")
        w.api.asked()
        for path in ("module/Foo-Bar", "release/Foo::Bar", "module/%C3%A9"):
            assert o.request(f"/metacpan/v1/{path}")[0] == 404, path
        assert w.api.asked() == []
        for reply in ((500, {}), (404, {"code": 404}), (200, {}), (200, b" " * 5_000_000)):
            w.api.replace = {"_search": reply}
            for name in ("Try::It", "Try-It"):
                whole(o, name, 502)
            whole(o, "Foo::Bar"), whole(o, "Foo-Bar")


@test
def one_release(w):
    """By author and name, whatever the overlay would choose."""
    all = foo_bar(w)
    for active in ([all[1]], [], [SUPPRESSED]):
        with Overlay(w, w.settings(all, active)) as o:
            for version in ("1.24", "1.25"):
                v = one(o, f"AUTHOR/Foo-Bar-{version}")
                assert v["version"] == version and v["dependency"] == [], v
                assert not {"metadata", "provides"} & set(v), v
            assert one(o, "AUTHOR/Try-It-0.30")["status"] == "backpan"
            one(o, "AUTHOR/Foo-Bar-1.2402", 404)
            one(o, "OTHER/Foo-Bar-1.24", 404)
            assert w.api.asked() == ["/v1/release/_search"] * 5
            for version in ("1.2401", "1.2402"):
                v = one(o, f"LOCAL/Foo-Bar-{version}")
                is_active = active == [all[1]] and version == "1.2402"
                assert v["status"] == ("latest" if is_active else "cpan"), v
                assert v["download_url"] == f"{SITE}/authors/id/L/LO/LOCAL/Foo-Bar-{version}.tar.gz", v
            if active == [all[1]]:
                assert one(o, "LOCAL/Foo-Bar-1.2402") == whole(o, "Foo-Bar")
            for name in ("Foo-Bar-1.24", "Foo-Bar", "Foo-Bar-1.2402.tar.gz"):
                one(o, f"LOCAL/{name}", 404)
            assert o.request("/metacpan/v1/release/LOCAL/Foo-Bar-1.2402", "HEAD")[:2] == (200, b"")
            assert w.api.asked() == []
    with Overlay(w, w.settings(all)) as o:
        for reply in ((500, {}), (404, {"code": 404}), (200, {}), (200, {"release": None}),
                      (200, b" " * 5_000_000)):
            w.api.replace = {"_search": reply}
            one(o, "AUTHOR/Foo-Bar-1.24", 502)


@test
def prerequisites(w):
    """From metadata documents, whatever they are stored in."""
    def listed(v):
        return [tuple(d[k] for k in ("phase", "relationship", "module", "version")) for d in v["dependency"]]

    all = foo_bar(w)
    all.append(w.release("In-Kv", "1.0", {"In::Kv": "1.0"}, backend="kv"))
    phases = {"runtime": {"requires": {"perl": "5.010", "Carp": ">= 1, < 2"}}, "test": {"suggests": {"X": "0"}}}
    want = [("runtime", "requires", "Carp", ">= 1, < 2"), ("runtime", "requires", "perl", "5.010"),
            ("test", "suggests", "X", "0")]
    w.describe(all[1], {"status": "complete", "phases": phases})
    w.describe(all[2], {"status": "unknown"})
    w.describe(all[3], {"status": "dynamic", "phases": phases})
    s = w.settings(all, all[1:2])
    with Overlay(w, s) as o:
        for v in (one(o, "LOCAL/Foo-Bar-1.2402"), whole(o, "Foo-Bar")):
            assert listed(v) == want and v["x_overlay"] == {"prerequisites": "complete"}, v
        v = one(o, "LOCAL/In-Kv-1.0")
        assert listed(v) == want and v["x_overlay"] == {"prerequisites": "dynamic"}, v
        # It has a document that says so, or none.
        for name in ("Secret-Tools-1.0", "Foo-Bar-1.2401"):
            v = one(o, f"LOCAL/{name}")
            assert "dependency" not in v and v["x_overlay"] == {"prerequisites": "unknown"}, v
        # Nothing else needs a document.
        w.old.seen.clear()
        assert which(o, "Foo::Bar") == which(o, "Foo-Bar") == "LOCAL Foo-Bar-1.2402"
        whole(o, "Foo::Bar")
        assert w.old.seen == [], w.old.seen
    document = w.old.files["/Foo-Bar-1.2402.json"]
    for broken, why in ((None, "returned 404"), (document + b" ", "its SHA-256 is"),
                        (b"x" * 5_000_000, "more than")):
        w.old.files.pop("/Foo-Bar-1.2402.json", None)
        if broken:
            w.old.files["/Foo-Bar-1.2402.json"] = broken
        w.kv.pop("In-Kv-1.0.json", None)
        with Overlay(w, s) as o:
            one(o, "LOCAL/Foo-Bar-1.2402", 502)
            one(o, "LOCAL/In-Kv-1.0", 502)
            whole(o, "Foo-Bar", 502)
            assert which(o, "Foo::Bar") == "LOCAL Foo-Bar-1.2402"
            assert one(o, "LOCAL/Foo-Bar-1.2401")
            assert "metadata document Foo-Bar-1.2402.json: " in o.log() and why in o.log(), o.log()

    # As on GitHub, where clients are sent to the archive, but can't be sent to this.
    w.old.files["/Foo-Bar-1.2402.json"], w.old.files["/elsewhere"] = "/elsewhere", document
    w.backends["old"]["delivery"] = "redirect"
    for policy, status in ({}, 502), ({"redirects": {"allow": []}}, 200):
        w.backends["old"].update(policy)
        with Overlay(w, w.settings(all, all[1:2])) as o:
            assert o.request("/authors/id/" + all[1]["path"])[0] == 302
            v = one(o, "LOCAL/Foo-Bar-1.2402", status)
            assert status == 502 or listed(v) == want, v
    assert w.api.asked() == []


@test
def searches_for_perl(w):
    all = foo_bar(w)
    perls = [release("perl", v, s, {}, d, f"perl-{n}") for v, n, s, d in (
        ("5.040002", "5.40.2", "cpan", "2025-04-13"), ("5.042000", "5.42.0", "latest", "2025-07-03"),
        ("5.043005", "5.43.5", "cpan", "2025-11-20"), ("5.008001", "5.8.1", "backpan", "2003-09-25"))]
    w.api.releases += perls

    def names(v):
        return [h["_source"]["name"] for h in v["hits"]["hits"]]

    with Overlay(w, w.settings(all, all[1:2])) as o:
        assert agrees(o, "perl") == ["perl-5.42.0"]
        assert o.request("/metacpan/v1/module/perl")[0] == 404
        for version, want in (("5.42.0", ["perl-5.42.0"]), ("perl-5.8.1", ["perl-5.8.1"]),
                              ("5.040002", ["perl-5.40.2"]), ("5.99.0", [])):
            v = search_releases(o, find_perl(version))
            assert names(v) == want, (version, v)
        v = search_releases(o, LIST_PERLS)
        assert names(v) == ["perl-5.43.5", "perl-5.42.0", "perl-5.40.2", "perl-5.8.1"], v
        assert v["hits"]["hits"][0]["_source"]["checksum_sha256"] == sha256("perl-5.43.5"), v
        assert {p for p in w.api.asked()} >= {"/v1/release/_search"}

        # Nothing else gets through, however similar.
        other = json.loads(json.dumps(LIST_PERLS).replace("perl", "Secret-Tools"))
        mixed = find_perl("5.42.0")
        mixed["query"]["bool"]["should"][0]["term"]["name"] = "Secret-Tools-1.0"
        for query in (other, mixed, {}, [], {**LIST_PERLS, "size": 999}, {**LIST_PERLS, "from": 1},
                      {**LIST_PERLS, "_source": ["name"]}, find_perl("Secret-Tools"), find_perl("5 secret"),
                      find_perl("5" * 41), json.dumps(LIST_PERLS).encode() + b" " * 5000):
            search_releases(o, query, 501)
        for query in (b"", b"{", b"\xff"):
            search_releases(o, query, 400)
        assert w.api.asked() == []
        for reply in ((500, {}), (200, {}), (200, b" " * 5_000_000)):
            w.api.replace = {"_search": reply}
            search_releases(o, LIST_PERLS, 502)
        w.api.replace = {}
        w.api.asked()

    # An overlay with something to say about perl.
    ours = w.release("perl", "5.42.1", {"Ours::Perl": "1"}, "patched")
    for active in ([ours], [], [{**SUPPRESSED, "name": "perl"}]):
        with Overlay(w, w.settings([ours], active)) as o:
            search_releases(o, LIST_PERLS, 501)
            search_releases(o, find_perl("5.42.0"), 501)
    assert w.api.asked() == []


@test
def without_the_setting(w):
    """Nothing changes, and nothing more is read."""
    all = foo_bar(w)
    with Overlay(w, w.settings(all, all[1:2], metacpan=False)) as o:
        w.cpan.seen.clear()
        assert o.request("/metacpan/v1/download_url/Foo::Bar")[0] == 404
        assert w.cpan.seen == ["/metacpan/v1/download_url/Foo::Bar"], w.cpan.seen
        assert o.request("/metacpan/v1/download_url/Foo::Bar", "POST")[0] == 405
    assert w.api.asked() == []


@test
def private_names(w):
    """However they are asked for, and whatever became of their releases."""
    all = foo_bar(w)
    all += [w.release("Hidden", "2.0", {"Hidden::Plan": "2"}), w.release("Foo-0.6", "2", {"Foo::Six": "2"})]
    all[3]["gone"] = True
    # Whether this is Foo or Foo-0.6, nobody knows.
    w.api.releases.append(release("Foo-0.6", "1", "latest", {"Foo::Public": "1"}))
    secret = ["Secret::Tools", "Secret-Tools", "Hidden::Plan", "Hidden-Plan", "Hidden", "Foo-0.6",
              "Foo::Six", "Foo::Bar::Internal", "Foo-Bar-Internal"]
    queries = ["", "version=0.1", "version===9", "dev=1", "version=%3C1&dev=1"]
    for active in ([], [all[1]], [all[2]], [SUPPRESSED]):
        with Overlay(w, w.settings(all, active)) as o:
            for name in secret:
                for query in queries:
                    got = which(o, name, query)
                    assert got == 404 or got.startswith("LOCAL "), (name, query, got)
                agrees(o, name)
            for name in ("Secret%3A%3ATools", "Secret-Tools"):
                for path in ("module", "release", "release/LOCAL", "release/AUTHOR"):
                    assert o.request(f"/metacpan/v1/{path}/{name}")[0] in (200, 404), (path, name)
            for name in ("Secret-Tools", "Secret%3A%3ATools", "Hidden", "Foo-Bar-Internal", "Foo-0.6"):
                for version in ("1.0", "9", "v1.2-TRIAL", "latest"):
                    one(o, f"AUTHOR/{name}-{version}", 404)
            one(o, "LOCAL/Hidden-2.0", 410)
            one(o, "LOCAL/Hidden-2.1", 404)
            assert w.api.asked() == [], active
            assert which(o, "Hidden") == 404 and which(o, "Hidden::Plan", "version===2") == 404

            # Public ones are asked about, without anything else.
            c = catalog.http.client.HTTPConnection("127.0.0.1", o.port, timeout=30)
            c.request("GET", "/metacpan/v1/download_url/Foo::Bar?version=%3C1.2403&x=Secret::Tools", headers={
                "Authorization": "Basic secret", "Cookie": "secret=1", "User-Agent": "secret",
                "Referer": "https://secret.example.com/", "X-Forwarded-For": "192.0.2.1"})
            assert c.getresponse().status == 200
            c.close()
            which(o, "Try::It"), whole(o, "Try::It"), whole(o, "Try-It"), one(o, "AUTHOR/Try-It-0.30")
            search_releases(o, LIST_PERLS)
            seen, w.api.seen = w.api.seen, []
            # The other is known here if it is active or suppressed.
            assert len(seen) == 5 if active in ([all[1]], [SUPPRESSED]) else len(seen) >= 6, seen
            for method, path, body, headers in seen:
                said = f"{path} {body} {headers}"
                for word in ("ecret", "Hidden", "192.0.2.1", "LOCAL", "Authorization", "Cookie", SITE, "Foo-Bar"):
                    assert word not in said, said
                agent = {k.lower(): v for k, v in headers.items()}["user-agent"]
                assert re.fullmatch(r"cpan-overlay/[\d.]+", agent), headers


@test
def when_something_is_missing(w):
    all = foo_bar(w)
    # MetaCPAN, only if it is needed.
    with Overlay(w, w.settings(all, all[1:2])) as o:
        for reply in ((500, {"code": 500}), (404, b"<html>"), (200, b"nonsense"), (302, {}), (200, {})):
            w.api.replace = {"/": reply}
            assert which(o, "Foo::Bar") == "LOCAL Foo-Bar-1.2402"
            assert which(o, "Secret::Tools", "version=1") == "LOCAL Secret-Tools-1.0"
            ask(o, "Try::It", status=502)
        w.api.replace = {}
        assert which(o, "Try::It") == "Try-It-0.32"
        # Right, but only after more white space than anyone needs.
        right = json.dumps(w.api.answer("GET", "/v1/download_url/Try::It", "")[1]).encode()
        w.api.replace = {"/": (200, b" " * 500_000 + right)}
        assert which(o, "Try::It") == "Try-It-0.32"
        w.api.replace = {"/": (200, b" " * 5_000_000 + right)}
        ask(o, "Try::It", status=502)
        assert "more than" in o.log(), o.log()
        w.api.replace = {}
    with Overlay(w, w.settings(all)) as o:
        for reply in ((500, {}), (200, b" " * 5_000_000)):
            w.api.replace = {"file/_search": reply}
            ask(o, "Foo::Bar", "version=%3C1.25", 502)
        w.api.replace = {}
        assert which(o, "Foo::Bar", "version=%3C1.25") == "LOCAL Foo-Bar-1.2402"
    w.api.asked()

    # The module index: nobody knows what is private.
    for change in ({"modules_1": None}, {"modules_1_0": "{}"}):
        s = {k: v for k, v in {**w.settings(all, all[1:2]), **change}.items() if v is not None}
        with Overlay(w, s) as o:
            assert which(o, "Foo::Bar") == "LOCAL Foo-Bar-1.2402"
            assert which(o, "Foo-Bar", "version===1.2401") == "LOCAL Foo-Bar-1.2401"
            assert whole(o, "Foo::Bar")["release"] == "Foo-Bar-1.2402"
            for name in ("Try::It", "Try-It", "Secret::Tools"):
                ask(o, name, status=503)
                whole(o, name, 503)
            one(o, "AUTHOR/Try-It-0.32", 503)
            assert one(o, "LOCAL/Foo-Bar-1.2401")["status"] == "cpan"
            search_releases(o, LIST_PERLS, 503)
            assert "module index" in o.log(), o.log()
    # The catalog.
    s = w.settings(all, all[1:2])
    del s["catalog"]
    with Overlay(w, s) as o:
        ask(o, "Foo::Bar", status=503)
        ask(o, "Foo::Bar", "version===1.2401", 503)
        ask(o, "Try::It", status=503)
        one(o, "LOCAL/Foo-Bar-1.2402", 503)
        assert "catalog is missing" in o.log(), o.log()
        assert o.request("/modules/02packages.details.txt.gz")[0] == 200
    # The upstream index.
    s = w.settings(all, all[1:2])
    w.cpan.files.clear()
    with Overlay(w, s) as o:
        ask(o, "Foo::Bar", status=503)
    assert w.api.asked() == []


@test
def the_index_is_made_once(w):
    """For mirror clients and for the API, whoever comes first."""
    all, index = foo_bar(w), "/modules/02packages.details.txt.gz"
    for first in ("api", "mirror"):
        with Overlay(w, w.settings(all, all[1:2])) as o:
            w.cpan.seen.clear()
            for who in (first, "mirror", "api"):
                if who == "mirror":
                    assert o.request(index)[0] == 200
                else:
                    assert which(o, "Foo::Bar") == "LOCAL Foo-Bar-1.2402"
            assert w.cpan.seen == [index], (first, w.cpan.seen)

    # An outage later on.
    s = w.settings(all, all[1:2], upstream={"backend": "cpan", "refresh_seconds": 1})
    with Overlay(w, s) as o:
        assert which(o, "Try::It") == "Try-It-0.32"
        w.cpan.files.clear()
        time.sleep(1.2)
        assert which(o, "Try::It") == "Try-It-0.32"
        assert "merged index unavailable" in o.log(), o.log()


def the_largest_request(w, name_length):
    """A large overlay with an index at all limits, whoever asks for it first. Returns the
    most memory that a request needed. Suppressed packages have names of this length."""
    public = [release("Try-It", "0.32", "latest", {"Try::It": "0.32"})]
    def modules(name, version):
        return {f"{name.replace('-', '::')}::Module{i}": version for i in range(5)}

    all, active, first = [], [], ["Try::It 0.32 A/AU/AUTHOR/Try-It-0.32.tar.gz"]
    for i in range(700):
        # Every release has an older one, and every other distribution is a patched one.
        name, version = f"Some-Distribution-{'Name' * 3}X{i // 2}", f"1.{i % 2 + 1}"
        kind = "patched" if i // 2 % 2 else "personal"
        all.append(w.release(name, version, modules(name, version), kind))
        if i % 2 and i < 300:
            active.append(all[-1])
            if kind == "patched":
                first += [f"{m} 1.0 A/AU/AUTHOR/{name}-1.0.tar.gz" for m in modules(name, "")]
    # As many as the overlay accepts.
    left = catalog.MAX_AFFECTED - sum(map(catalog.cost, first[1:]))
    row = "Paws::{:0%d} 1.0 J/JL/JLMARTIN/Paws-0.46.tar.gz" % (name_length - 6)
    suppressed = left // catalog.cost(row.format(0))
    first += [row.format(i) for i in range(suppressed)]
    data, text = catalog.big_index(catalog.MAX_TEXT, catalog.MAX_ROWS, first)
    assert 0.8 * catalog.MAX_DOWNLOAD < len(data) <= catalog.MAX_DOWNLOAD, len(data)

    w.api.releases = public
    s = w.settings(all, active + [{"name": "Paws", "kind": "suppressed", "rationale": "x"}])
    for key in ("manifest_t-1", "modules_1_0"):
        value = s.pop(key)
        parts = [value[i:i + catalog.PART] for i in range(0, len(value), catalog.PART)]
        prefix = key if key.startswith("manifest") else "modules_1"
        s.update({f"{prefix}_{i}": p for i, p in enumerate(parts)})
        if key.startswith("manifest"):
            s["manifest_t-1_parts"] = str(len(parts))
        else:
            s["modules_1"] = json.dumps({"first": 0, "parts": len(parts), "sha256": sha256(value)})
    index = "/modules/02packages.details.txt"
    w.cpan.files[index + ".gz"] = data
    most = {}
    for who in ("mirror", "mirror, as text", "API, public", "API, own"):
        with Overlay(w, s) as o:
            if who.startswith("mirror"):
                status, got, headers = o.request(index + ("" if "text" in who else ".gz"))
                assert status == 200, (who, status, got[:200], o.log()[-2000:])
                plain = got if "text" in who else catalog.gzip.decompress(got)
                assert headers["content-length"] == str(len(got)), headers
                assert b"/Paws-" not in plain and plain.count(b"/LOCAL/") == 5 * len(active)
            elif "public" in who:
                assert which(o, "Try::It") == "Try-It-0.32"
            else:
                assert which(o, all[1]["name"].replace("-", "::") + "::Module0").startswith("LOCAL ")
            most[who] = max(int(n) for n in re.findall(r"used (\d+) MiB of memory", o.log()))
            # From the cache. This needs little, and knows what is gone.
            assert o.request(index)[0] == 200
            if name_length < 200:  # Longer names are never valid in a query.
                ask(o, row.format(1).split()[0], status=404)
            assert len(re.findall(r"built the index", o.log())) == 1, o.log()[-3000:]
    assert max(most.values()) <= MAX_MEMORY, most
    return f"{suppressed} suppressed packages; MiB: {most}"


# Of 128 MiB.
MAX_MEMORY = 108


@test
def the_largest_request_with_many_packages(w):
    return the_largest_request(w, 45)


@test
def the_largest_request_with_long_names(w):
    return the_largest_request(w, 1024)


if __name__ == "__main__":
    catalog.main(TESTS, [catalog.WASM])
