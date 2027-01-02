#!/usr/bin/env python3
"""What CPAN clients do with an overlay, its historical archives and its API, and with the
commands on its page about configuring them, end to end.

    cargo build --release --target wasm32-wasip1 -p cpan-overlay-compute
    examples/viceroy/test-clients.py [test...]

Needs Python 3, Viceroy, make, cpan, cpanm, upt, Carton and Module::Signature. One test only
runs if upt has `perl build`, as 0.1.9 does, and two only with CPANPLUS. The last two
and CPANPLUS can be in a directory of their own:

    cpanm -L /some/dir Carton Module::Signature CPANPLUS
    PATH=/some/dir/bin:$PATH PERL5LIB=/some/dir/lib/perl5 examples/viceroy/test-clients.py

This is offline: CPAN is a small fake one, and the public mirrors that Carton falls
back to are answered by a proxy, which also shows what was asked of them.
"""

import gzip
import html
import http.client
import http.server
import importlib.util
import io
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import urllib.parse

HERE = pathlib.Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("test_metacpan", HERE / "test-metacpan.py")
metacpan = importlib.util.module_from_spec(spec)
sys.dont_write_bytecode = True
spec.loader.exec_module(metacpan)
catalog = metacpan.catalog
Origin, Overlay = catalog.Origin, catalog.Overlay
settings, sha256, withdrawn = catalog.settings, catalog.sha256, catalog.withdrawn

AUTHOR = "/authors/id/A/AU/AUTHOR"
# What Carton asks after the mirror it was given.
FALLBACK = ["http://cpan.metacpan.org", "http://backpan.perl.org"]


def archive(name, version, note=""):
    """A distribution that can be installed, with one module."""
    module, file = name.replace("-", "::"), f"lib/{name.replace('-', '/')}.pm"
    files = {
        "Makefile.PL": "use ExtUtils::MakeMaker;\n"
                       f"WriteMakefile(NAME => '{module}', VERSION_FROM => '{file}');\n",
        file: f"package {module};\nour $VERSION = '{version}';\n# {note}\n1;\n",
        "MANIFEST": f"MANIFEST\nMakefile.PL\n{file}\n",
    }
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w") as tar:
        for path, text in files.items():
            info = tarfile.TarInfo(f"{name}-{version}/{path}")
            info.size, info.mtime = len(text), 1767000000
            tar.addfile(info, io.BytesIO(text.encode()))
    return gzip.compress(out.getvalue(), mtime=0)


def put(w, name, version, *where):
    return w.put(name, version, *where, data=archive(name, version))


def publish_upstream(w, indexed, listed, stored):
    """Make the fake CPAN have these versions of Other, which are in the index, in
    CHECKSUMS, and can be downloaded. Returns CHECKSUMS."""
    w.cpan.files.clear()
    row = f"Other  {indexed}  A/AU/AUTHOR/Other-{indexed}.tar.gz\n"
    head = gzip.decompress(catalog.index()).decode().split("\n\n")[0]
    index = gzip.compress(f"{head}\n\n{row}".encode())
    w.cpan.files["/modules/02packages.details.txt.gz"] = index
    # As PAUSE signs it, but nothing here checks the signature.
    sums = "0&&<<''; # this PGP-signed message is also valid perl\n" \
           "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\n$cksum = {\n"
    for v in listed:
        sums += f"  'Other-{v}.tar.gz' => {{\n    'cpan_path' => 'A/AU/AUTHOR',\n" \
                f"    'sha256' => '{sha256(archive('Other', v))}'\n  }},\n"
    sums += "};\n__END__\n-----BEGIN PGP SIGNATURE-----\nfake\n-----END PGP SIGNATURE-----\n"
    w.cpan.files[AUTHOR + "/CHECKSUMS"] = sums.encode()
    for v in stored:
        w.cpan.files[f"{AUTHOR}/Other-{v}.tar.gz"] = archive("Other", v)
    return sums.encode()


def upt_config(base):
    """That installs into this directory."""
    return f'[perl]\ndefault = "test"\n[perl.test]\ninstall-base = {json.dumps(str(base))}\n'


class Public(Origin):
    """The proxy that all public addresses are behind. It has what is in `files`, by URL,
    and nothing over HTTPS, but `seen` has the attempts."""

    def __init__(self):
        super().__init__({})
        seen = self.seen

        def connect(handler):
            seen.append("https://" + handler.path.removesuffix(":443"))
            handler.send_error(502)

        self.server.RequestHandlerClass.do_CONNECT = connect


class Client:
    """A user's home and project directories."""

    def __init__(self):
        self.dir = tempfile.TemporaryDirectory()
        self.path = pathlib.Path(self.dir.name)
        self.project = self.path / "project"
        for d in ("home", "gnupg", "project", "tmp"):
            (self.path / d).mkdir(mode=0o700)
        # Given explicitly, as the default location depends on the system.
        self.upt_config = self.path / "upt.toml"
        self.upt_config.write_text(upt_config(self.project / "local"))
        self.environ = dict(os.environ)
        self.public = Public()

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.public.close()
        self.dir.cleanup()

    def run(self, *command, **more):
        self.public.seen.clear()
        # Not the user's options, such as --from, or directories.
        env = {k: v for k, v in self.environ.items()
               if k == "PERL5LIB" or not k.startswith(("PERL", "XDG_", "UPT_"))
               and not k.lower().endswith("_proxy")}
        env.update({f"XDG_{d}_HOME": str(self.path / "home" / d.lower())
                    for d in ("CONFIG", "CACHE", "STATE", "DATA")})
        proxy = {k: self.public.url for k in ("http_proxy", "https_proxy", "all_proxy")}
        env.update(proxy, no_proxy="127.0.0.1", HOME=str(self.path / "home"),
                   GNUPGHOME=str(self.path / "gnupg"), TMPDIR=str(self.path / "tmp"),
                   PERL_CPANM_HOME=str(self.path / "cpanm"), **more)
        r = subprocess.run(command, cwd=self.project, env=env, stdin=subprocess.DEVNULL,
                           stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=100)
        return r.returncode == 0, r.stdout

    def installed(self, name):
        """The text of a module in the project's library."""
        file = self.project / "local/lib/perl5" / f"{name.replace('::', '/')}.pm"
        return file.read_text() if file.exists() else None

    def has(self, name, version):
        text = self.installed(name)
        return text is not None and f"'{version}'" in text

    def clean(self):
        for d in (self.project / "local", self.path / "cpanm"):
            shutil.rmtree(d, ignore_errors=True)

    def upt(self, url, name):
        """Install this module from the index of the mirror."""
        return self.run("upt", "--config", str(self.upt_config), "cpan", "install",
                        "--source", "mirror", "--mirror-base-url", url, name)

    def upt_api(self, url, *names):
        """Install these through the API below this URL, without what is cached of it."""
        shutil.rmtree(self.path / "home/cache", ignore_errors=True)
        return self.run("upt", "--config", str(self.upt_config), "cpan", "install",
                        "--source", "metacpan", "--metacpan-base-url", url, *names)

    # cpanm

    def cpanm(self, url, *options):
        """Install from this URL alone, into an empty library."""
        self.clean()
        ok, out = self.run("cpanm", "--verbose", "--notest", "-L", "local", *options, url)
        assert self.public.seen == [], self.public.seen
        return ok, out

    def verifies(self, o, path, name, version):
        ok, out = self.cpanm(f"{o_url(o)}/authors/id/{path}", "--verify")
        assert ok and self.has(name, version), out
        assert f"Checksum for {path.rsplit('/', 1)[1]}: Verified!" in out, out

    # Carton

    def asked_publicly_for(self, path):
        """Whether both public mirrors were told this path, without encryption."""
        asked = [u.replace("//authors", "/authors") for u in self.public.seen]
        return all(f"{mirror}/authors/id/{path}" in asked for mirror in FALLBACK)

    def lock(self, o, name, version):
        """Install what the index has now, and keep only the snapshot of that."""
        (self.project / "cpanfile").write_text(f"requires '{name}';\n")
        (self.project / "cpanfile.snapshot").unlink(missing_ok=True)
        self.clean()
        ok, out = self.run("carton", "install", PERL_CARTON_MIRROR=o_url(o))
        assert ok and self.has(name, version), out
        self.snapshot = (self.project / "cpanfile.snapshot").read_text()
        assert f"/{name}-{version}.tar.gz" in self.snapshot, self.snapshot
        self.clean()

    def carton(self, o, *options):
        """Install from the snapshot, on another machine."""
        self.clean()
        ok, out = self.run("carton", "install", *options, PERL_CARTON_MIRROR=o_url(o))
        if ok:
            assert (self.project / "cpanfile.snapshot").read_text() == self.snapshot, out
        return ok, out

    def reproduces(self, o, name, version):
        for options in (["--deployment"], []):
            ok, out = self.carton(o, *options)
            assert ok and self.has(name, version), (options, out)
            # The overlay had it, so nobody else was asked.
            assert self.public.seen == [], self.public.seen


def o_url(o):
    return f"http://127.0.0.1:{o.port}{o.prefix}"


class Front:
    """Passes requests on to an overlay, at an address that is known before it starts:
    answers of the API have complete URLs of its archives."""

    def __init__(self, path=""):
        """With a path, that isn't passed on."""
        self.seen = []
        front = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                front.seen.append(self.path)
                body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                c = http.client.HTTPConnection("127.0.0.1", front.port, timeout=30)
                # Clients may escape more of it than was configured.
                asked = urllib.parse.unquote(self.path)
                if not asked.startswith(path):
                    return self.send_error(404)
                c.request(self.command, asked[len(path):] if path else self.path, body)
                r = c.getresponse()
                data = r.read()
                c.close()
                self.send_response(r.status)
                self.send_header("Content-Type", r.getheader("Content-Type") or "")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            do_POST = do_GET

            def log_message(self, *args):
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_port}{path}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.server.shutdown()
        self.server.server_close()

    def overlay(self, w, all, active):
        """With the API, these releases, and some of them active."""
        s = w.settings(all, active, site={"public_url": self.url})
        o = Overlay(w, s)
        self.port, self.api = o.port, f"{self.url}{o.prefix}/metacpan/v1/"
        return o

    def asked(self):
        seen, self.seen = self.seen, []
        return seen


def overlay(w, manifest, *catalogs):
    return Overlay(w, settings(manifest, *catalogs))


TESTS = []


def test(f):
    TESTS.append(f)
    return f


@test
def cpanm_verifies_historical_archives(w):
    """Superseded and removed releases, and also after a rollback."""
    one, two, gone = put(w, "Foo", "1.0"), put(w, "Foo", "1.1"), put(w, "Bar", "1.0")
    c = w.catalog(one, two, gone)
    with Client() as client:
        for selected in ([two], [one]):
            with overlay(w, w.manifest(*selected), c) as o:
                for r in (one, two, gone):
                    client.verifies(o, r["path"], r["name"], r["version"])


@test
def cpanm_refuses_withdrawn_and_changed_archives(w):
    one, two = put(w, "Foo", "1.0"), put(w, "Foo", "1.1")
    with Client() as client:
        # Also if a manifest still selects it.
        for selected in (two, one):
            with overlay(w, w.manifest(selected), w.catalog(withdrawn(one), two)) as o:
                for options in (["--verify"], []):
                    ok, out = client.cpanm(f"{o_url(o)}/authors/id/{one['path']}", *options)
                    assert not ok and client.installed("Foo") is None, out
        # Other bytes in storage than in the catalog.
        w.old.files["/Foo-1.1.tar.gz"] = archive("Foo", "1.1", "changed")
        with overlay(w, w.manifest(two), w.catalog(one, two)) as o:
            ok, out = client.cpanm(f"{o_url(o)}/authors/id/{two['path']}", "--verify")
            assert not ok and client.installed("Foo") is None, out
            assert "Checksum mismatch for Foo-1.1.tar.gz" in out, out


@test
def cpanm_and_public_releases(w):
    """One that was deleted from CPAN can be installed, but not verified."""
    foo = put(w, "Foo", "1.0")
    sums = publish_upstream(w, "2.0", listed=["2.0"], stored=["1.0", "2.0"])
    with Client() as client, overlay(w, w.manifest(foo), w.catalog(foo)) as o:
        status, data, _ = o.request(AUTHOR + "/CHECKSUMS")
        assert (status, data) == (200, sums), "CHECKSUMS isn't passed through unchanged"
        client.verifies(o, "A/AU/AUTHOR/Other-2.0.tar.gz", "Other", "2.0")
        url = f"{o_url(o)}{AUTHOR}/Other-1.0.tar.gz"
        ok, out = client.cpanm(url, "--verify")
        assert not ok and client.installed("Other") is None, out
        assert "Checksum for Other-1.0.tar.gz not found in CHECKSUMS" in out, out
        ok, out = client.cpanm(url)
        assert ok and client.has("Other", "1.0"), out


@test
def carton_reproduces_superseded_and_removed_releases(w):
    """What a snapshot pins stays, whatever the manifest selects by now."""
    one, two = put(w, "Foo", "1.0"), put(w, "Foo", "1.1")
    with Client() as client:
        with overlay(w, w.manifest(one), w.catalog(one)) as o:
            client.lock(o, "Foo", "1.0")
        c = w.catalog(one, two)
        for selected in ([two], []):
            with overlay(w, w.manifest(*selected), c) as o:
                client.reproduces(o, "Foo", "1.0")
        # A snapshot of the new one, after a rollback to the old one.
        with overlay(w, w.manifest(two), c) as o:
            client.lock(o, "Foo", "1.1")
        with overlay(w, w.manifest(one), c) as o:
            client.reproduces(o, "Foo", "1.1")


@test
def carton_fails_on_a_withdrawn_release(w):
    """It isn't replaced by another version, also after a rollback."""
    one, two = put(w, "Foo", "1.0"), put(w, "Foo", "1.1")
    with Client() as client:
        with overlay(w, w.manifest(one), w.catalog(one)) as o:
            client.lock(o, "Foo", "1.0")
        c = w.catalog(withdrawn(one), two)
        path = "/authors/id/" + one["path"]
        for selected in (two, one):
            with overlay(w, w.manifest(selected), c) as o:
                for options in (["--deployment"], []):
                    ok, out = client.carton(o, *options)
                    assert not ok and client.installed("Foo") is None, (options, out)
                    # Then it asks public mirrors for the same path.
                    assert client.asked_publicly_for(one["path"]), client.public.seen
        # Which is why the namespace must not be a real author's: whatever they
        # have there is installed.
        for mirror in FALLBACK:
            for slash in ("", "/"):
                other = archive("Foo", "1.0", "from someone else")
                client.public.files[mirror + slash + path] = other
        with overlay(w, w.manifest(two), c) as o:
            ok, out = client.carton(o, "--deployment")
            assert ok and "from someone else" in client.installed("Foo"), out


@test
def carton_names_private_releases_to_public_mirrors(w):
    """Whenever it can't get one from the overlay, and not only if withdrawn."""
    one = put(w, "Foo", "1.0")
    m, c = w.manifest(one), w.catalog(one)
    broken = settings(m, c)
    del broken["catalog_1_0"]
    with Client() as client:
        with overlay(w, m, c) as o:
            client.lock(o, "Foo", "1.0")
            client.reproduces(o, "Foo", "1.0")
        # The overlay is gone.
        ok, out = client.carton(o, "--deployment")
        assert not ok and client.asked_publicly_for(one["path"]), (client.public.seen, out)
        # Its settings are broken, or its storage is.
        with Overlay(w, broken) as o:
            o.refuses(503, one)
            ok, out = client.carton(o, "--deployment")
            assert not ok and client.asked_publicly_for(one["path"]), (client.public.seen, out)
        w.old.files.clear()
        with overlay(w, m, c) as o:
            ok, out = client.carton(o, "--deployment")
            assert not ok and client.asked_publicly_for(one["path"]), (client.public.seen, out)


@test
def carton_and_public_releases_deleted_from_cpan(w):
    """They are reproduced if upstream still has them, or else a public mirror."""
    foo = put(w, "Foo", "1.0")
    m, c = w.manifest(foo), w.catalog(foo)
    publish_upstream(w, "1.0", listed=["1.0"], stored=["1.0"])
    with Client() as client:
        with overlay(w, m, c) as o:
            client.lock(o, "Other", "1.0")
        publish_upstream(w, "2.0", listed=["2.0"], stored=["1.0", "2.0"])
        with overlay(w, m, c) as o:
            client.reproduces(o, "Other", "1.0")
        # An upstream like www.cpan.org, that really deletes them.
        publish_upstream(w, "2.0", listed=["2.0"], stored=["2.0"])
        with overlay(w, m, c) as o:
            ok, out = client.carton(o, "--deployment")
            assert not ok and client.installed("Other") is None, out
            for slash in ("", "/"):
                url = f"{FALLBACK[1]}{slash}{AUTHOR}/Other-1.0.tar.gz"
                client.public.files[url] = archive("Other", "1.0")
            ok, out = client.carton(o, "--deployment")
            assert ok and client.has("Other", "1.0"), out


@test
def cpanm_below_a_prefix(_):
    """The same as above, with the mirror below a path."""
    catalog.below_a_prefix(cpanm_verifies_historical_archives)


@test
def carton_below_a_prefix(_):
    catalog.below_a_prefix(carton_reproduces_superseded_and_removed_releases,
                           carton_fails_on_a_withdrawn_release)


def installs_by_name(w, prefix):
    """From the index, with each client, and with and without a slash at the end."""
    w.prefix = prefix
    foo = put(w, "Foo", "1.0")
    publish_upstream(w, "1.0", listed=["1.0"], stored=["1.0"])
    with Client() as client, overlay(w, w.manifest(foo), w.catalog(foo)) as o:
        for url in (o_url(o), o_url(o) + "/"):
            for name in ("Foo", "Other"):
                for install in (
                    lambda: client.run("cpanm", "--verify", "-L", "local", "--from", url, name),
                    lambda: client.upt(url, name),
                ):
                    client.clean()
                    ok, out = install()
                    assert ok and client.has(name, "1.0"), (url, name, out)
                    assert client.public.seen == [], client.public.seen
        client.lock(o, "Other", "1.0")
        client.reproduces(o, "Other", "1.0")


@test
def installs_by_name_at_the_root(w):
    installs_by_name(w, "")


@test
def installs_by_name_below_a_prefix(w):
    installs_by_name(w, "/myprefix")


@test
def installs_by_name_below_a_nested_prefix(w):
    installs_by_name(w, "/perl/cpan")


@test
def the_users_own_upt_is_left_alone(w):
    """Whatever the environment says about where its config and data are."""
    foo = put(w, "Foo", "1.0")
    with Client() as client, overlay(w, w.manifest(foo), w.catalog(foo)) as o:
        theirs = client.path / "theirs"
        config = theirs / "config/upt/config.toml"
        config.parent.mkdir(parents=True)
        config.write_text(upt_config(theirs / "perl"))
        for d in ("config", "cache", "state", "data"):
            client.environ[f"XDG_{d.upper()}_HOME"] = str(theirs / d)
        ok, out = client.upt(o_url(o), "Foo")
        assert ok and client.has("Foo", "1.0"), out
        files = [f for f in theirs.rglob("*") if not f.is_dir()]
        assert files == [config], files
        assert config.read_text() == upt_config(theirs / "perl")


def public(w, name, version, status, module_version=None):
    """A release on the fake CPAN, and on the stand-in for MetaCPAN."""
    data = archive(name, version)
    w.cpan.files[f"{AUTHOR}/{name}-{version}.tar.gz"] = data
    module = {name.replace("-", "::"): module_version or version}
    return {**metacpan.release(name, version, status, module, cpan=w.cpan.url), "sha256": sha256(data)}


def ours(w, name, version, kind="personal"):
    new = w.release(name, version, {name.replace("-", "::"): version}, kind)
    data = archive(name, version)
    w.old.files["/" + new["object"]] = data
    return {**new, "sha256": sha256(data)}


def upt_and_the_api(w):
    w.api.releases = [
        public(w, "Foo-Bar", "1.24", "cpan"), public(w, "Foo-Bar", "1.25", "latest"),
        public(w, "Try-It", "0.32", "latest"), public(w, "Gone-Away", "3.0", "latest"),
        # Never latest, which MetaCPAN's own `module` and `release` don't find.
        public(w, "Quite-Old", "0.5", "cpan"),
    ]
    old, new = (ours(w, "Foo-Bar", v, "patched") for v in ("1.2401", "1.2402"))
    secret, was_secret = ours(w, "Secret-Tools", "1.0"), ours(w, "Was-Secret", "1.0")
    all = [old, new, secret, was_secret]
    gone = {"name": "Gone-Away", "kind": "suppressed", "rationale": "x"}
    want = {"Foo-Bar": "1.2402", "Secret-Tools": "1.0", "Try-It": "0.32", "Quite-Old": "0.5"}
    with Client() as client, Front() as front, front.overlay(w, all, [new, secret, gone]):
        for as_module in (True, False):
            client.clean()
            for name, version in want.items():
                module = name.replace("-", "::")
                spec = module if as_module else name
                ok, out = client.upt_api(front.api, spec)
                assert ok and client.has(module, version), (spec, out)
                asked = front.asked()
                assert any("/download_url/" in p for p in asked) or not as_module, asked
                # The second time, it knows that this is what it has.
                ok, out = client.upt_api(front.api, spec)
                assert ok and "skipped" in out and f"{name}-{version}" in out, (spec, out)
                asked = front.asked()
                assert any(f"/{'module' if as_module else 'release'}/{spec}" in p for p in asked), asked
                assert not any("/authors/" in p for p in asked), asked
        for spec in ("Gone::Away", "Gone-Away", "Was::Secret", "Was-Secret"):
            ok, out = client.upt_api(front.api, spec)
            assert not ok and "not a known module or distribution" in out, (spec, out)
            assert client.installed(spec.replace("-", "::")) is None
        assert client.public.seen == [], client.public.seen
    for method, path, body, headers in w.api.seen:
        said = f"{path} {body} {headers}"
        assert not any(n in said for n in ("Secret", "Gone", "Foo")), said

    # An update of the overlay, and then the end of the patch.
    with Client() as client, Front() as front:
        for active, version in (([old], "1.2401"), ([new], "1.2402"), ([], "1.25")):
            with front.overlay(w, all, active):
                ok, out = client.upt_api(front.api, "Foo::Bar")
                assert ok and client.has("Foo::Bar", version), (version, out)
                ok, out = client.upt_api(front.api, "Foo::Bar")
                assert ok and "skipped" in out, (version, out)


def with_api(prefix):
    w = metacpan.World()
    w.prefix = prefix
    try:
        return upt_and_the_api(w)
    finally:
        w.close()


@test
def upt_installs_through_the_api(_):
    with_api("")


@test
def upt_installs_through_the_api_below_a_prefix(_):
    with_api("/perl/cpan")


@test
def upt_builds_perl_through_the_api(_):
    """Up to the download. What it gets isn't really a perl."""
    if subprocess.run(["upt", "perl", "build", "--help"], capture_output=True).returncode:
        return "not run: this upt has no `perl build`"
    w = metacpan.World()
    try:
        data = archive("perl", "5.42.0")
        w.cpan.files[f"{AUTHOR}/perl-5.42.0.tar.gz"] = data
        w.api.releases = [
            {**metacpan.release("perl", v, status, {}, name=f"perl-{n}", cpan=w.cpan.url), "sha256": sha256(data)}
            for v, n, status in (("5.042000", "5.42.0", "cpan"), ("5.042001", "5.42.1", "latest"))]
        with Client() as client, Front() as front, front.overlay(w, [], []):
            with client.upt_config.open("a") as f:
                f.write(f"[cpan]\nmetacpan-base-url = {json.dumps(front.api)}\n")
            tarballs = client.path / "tarballs"
            tarballs.mkdir()

            def build(version):
                return client.run("upt", "--config", str(client.upt_config), "perl", "build", version,
                                  "--prefix", str(client.path / "perl"), "--tarball-dir", str(tarballs))

            ok, out = build("5.42.0")
            assert not ok and (tarballs / "perl-5.42.0.tar.gz").read_bytes() == data, out
            assert front.asked() == ["/metacpan/v1/release/_search"]
            ok, out = build("5.42.7")
            assert not ok and "5.42.7" in out and len(list(tarballs.iterdir())) == 1, out
            assert client.public.seen == [], client.public.seen
    finally:
        w.close()


class Configured(Client):
    """Runs the commands that are on the page about configuring clients."""

    def __init__(self, o, name="Foo"):
        super().__init__()
        status, page, headers = o.request("/configure")
        assert status == 200, page
        self.blocks = {i: html.unescape(text).replace("Some::Module", name) for i, text in
                       re.findall(r'<pre id="([^"]+)">(.*?)</pre>', page.decode(), re.S)}
        self.ran = set()
        # CPANPLUS runs this to install unless it's told otherwise. Nothing here may.
        self.bin = self.path / "bin"
        self.bin.mkdir()
        (self.bin / "sudo").write_text('#!/bin/sh\necho "no sudo in tests" >&2\nexit 1\n')
        (self.bin / "sudo").chmod(0o700)
        self.env = {"PATH": f"{self.bin}:{os.environ['PATH']}", "PERL_MM_USE_DEFAULT": "1",
                    "PERL_MM_OPT": f"INSTALL_BASE={self.project / 'local'}",
                    "PERL_CPANM_OPT": ""}

    def block(self, i):
        self.ran.add(i)
        return self.blocks[i]

    def sh(self, *commands, **more):
        """In one shell, which has only the project's library to install into."""
        return self.run("sh", "-ec", "\n".join(commands), **{**self.env, **more})

    def cpan(self, commands):
        """In a session of the shell of CPAN.pm."""
        (self.path / "commands").write_text(commands + "\n")
        return self.sh(f"cpan < '{self.path / 'commands'}'")

    def installs(self, result, version="1.0", name="Foo"):
        """From the overlay, and without asking anybody else."""
        ok, out = result
        assert ok and self.has(name, version), out
        assert self.public.seen == [], (self.public.seen, out)
        self.clean()

    def asks_elsewhere(self, result):
        """As it does without the overlay."""
        _, out = result
        assert self.public.seen and self.installed("Foo") is None, (self.public.seen, out)
        self.clean()


def for_configuring(w):
    """An overlay with Foo, which CPAN doesn't have."""
    foo = put(w, "Foo", "1.0")
    publish_upstream(w, "1.0", listed=["1.0"], stored=["1.0"])
    # CPAN.pm only forgets what isn't in the index anymore if this is in there.
    index = gzip.decompress(w.cpan.files["/modules/02packages.details.txt.gz"]).decode()
    index += "CPAN  2.38  A/AN/ANDK/CPAN-2.38.tar.gz\n"
    index = re.sub(r"(?m)^Line-Count:.*$", "Line-Count: 2", index)
    w.cpan.files["/modules/02packages.details.txt.gz"] = gzip.compress(index.encode())
    w.cpan.files["/modules/03modlist.data.gz"] = gzip.compress(
        b"File: 03modlist.data\n\npackage CPAN::Modulelist;\nsub data { return {} }\n1;\n")
    # As on the real CPAN, which reserves LOCAL. CPANPLUS needs that.
    w.cpan.files["/authors/01mailrc.txt.gz"] = gzip.compress(
        b'alias AUTHOR "An Author <author@example.com>"\n'
        b'alias LOCAL "Reserved Local Account <local@cpan.org>"\n')
    return foo


def configured(prefix, run, api=False, path=""):
    """Run this with an overlay that has its own address on the page. `path` is one that
    only a proxy knows."""
    w = metacpan.World()
    w.prefix = prefix
    try:
        foo = for_configuring(w)
        with Front(path) as front:
            if api:
                release = ours(w, "Foo", "1.0")
                o = front.overlay(w, [release], [release])
            else:
                site = {"public_url": front.url}
                o = overlay(w, w.manifest(foo, site=site), w.catalog(foo))
            with o:
                front.port, front.address = o.port, front.url + prefix
                with Configured(o) as client:
                    return run(w, client, front)
    finally:
        w.close()


def shells(_, client, front):
    block, sh = client.block, client.sh
    library = {"PERL_CPANM_OPT": "-L local"}
    client.installs(sh(block("cpanm-once"), **library))
    # Also if another one is configured.
    client.installs(sh(block("cpanm-once"),
                       PERL_CPANM_OPT="-L local --from http://elsewhere.example"))
    client.installs(sh(block("cpanm-always"), "cpanm -L local Foo"))
    client.asks_elsewhere(sh(block("cpanm-always"), block("cpanm-undo"), "cpanm -L local Foo || :"))
    ok, out = sh("set -u; unset PERL_CPANM_OPT", block("cpanm-always"), "cpanm -L local Foo")
    client.installs((ok, out))
    # It keeps the other options, and the undo does too.
    show = 'printenv PERL_CPANM_OPT | sed "s/.*/<&>/"'
    for before in ("", "-L local", "-L local --from http://elsewhere.example",
                   f"-L local --from {front.address}/other",
                   # cpanm uses the last one.
                   f"-L local --from {front.address} --from http://elsewhere.example"):
        # A shell in a shell inherits it, and runs the startup file again.
        inner = client.path / "startup"
        inner.write_text(f"set -u\n{block('cpanm-always')}\n{show}\n")
        ok, out = sh("set -u", block("cpanm-always"), block("cpanm-always"), show,
                     f"sh -e '{inner}'", block("cpanm-undo"), show, PERL_CPANM_OPT=before)
        added = f"<{before} --from {front.address}>\n"
        assert ok and out == f"{added}{added}<{before}>\n", out
        if before:
            client.installs(sh(block("cpanm-always"), "cpanm Foo", PERL_CPANM_OPT=before))
    # The same version again.
    ok, out = sh(block("cpanm-once"), **library)
    assert ok, out
    ok, out = sh(block("cpanm-once"), **library)
    assert ok and "up to date" in out, out
    ok, out = sh(block("cpanm-again"), **library)
    assert ok and "Successfully reinstalled Foo-1.0" in out, out
    client.installs((ok, out))

    (client.project / "cpanfile").write_text("requires 'Foo';\n")
    snapshot = client.project / "cpanfile.snapshot"
    for commands in ([block("carton-once")], [block("carton-always"), "carton install"]):
        client.installs(sh(*commands))
        snapshot.unlink()
    client.asks_elsewhere(sh(block("carton-always"), block("carton-undo"), "carton install || :"))

    client.installs(sh(upt_command(client, block("upt-once"))))
    with client.upt_config.open("a") as f:
        f.write(block("upt-always") + "\n")
    client.installs(sh(upt_command(client, "upt cpan install Foo")))


def upt_command(client, command):
    """With the test's configuration file."""
    return command.replace("upt ", f"upt --config '{client.upt_config}' ", 1)


@test
def the_commands_on_the_page(_):
    for prefix in ("", "/perl/cpan"):
        configured(prefix, shells)


@test
def the_commands_on_the_page_with_the_api(_):
    def run(_, client, front):
        assert "/metacpan/v1/" in client.blocks["upt-once"]
        client.installs(client.sh(upt_command(client, client.block("upt-once"))))
        assert any("/metacpan/v1/" in p for p in front.asked())
        with client.upt_config.open("a") as f:
            f.write(client.block("upt-always") + "\n")
        client.installs(client.sh(upt_command(client, "upt cpan install Foo")))
    configured("/perl", run, api=True)


@test
def carton_keeps_a_snapshot_until_it_is_updated(w):
    """As the page says."""
    one, two = put(w, "Foo", "1.0"), put(w, "Foo", "1.1")
    with Client() as client:
        with overlay(w, w.manifest(one), w.catalog(one)) as o:
            client.lock(o, "Foo", "1.0")
        with overlay(w, w.manifest(two), w.catalog(one, two)) as o:
            client.reproduces(o, "Foo", "1.0")
            ok, out = client.run("carton", "update", "Foo", PERL_CARTON_MIRROR=o_url(o))
            assert ok and client.has("Foo", "1.1"), out


def refreshed(out):
    """Whether `reload index` has worked, by what the page says."""
    return re.search(r"^Reading '.*/02packages\.details\.txt\.gz'$", out, re.M) is not None


def cpan_sessions(w, client, front):
    block, cpan = client.block, client.cpan
    install = block("cpan-install")
    mirror = f"o conf pushy_https 0\no conf urllist {w.cpan.url}\no conf commit\nreload index\n"
    # The first configuration, with which everything is from cpan.org.
    ok, out = cpan("o conf init")
    assert ok, out
    ok, before = cpan(block("cpan-show"))
    assert ok and re.search(r"pushy_https\s+\[1\]", before), before
    client.asks_elsewhere(cpan(install))
    # There is an index already, which doesn't have it.
    ok, out = cpan(mirror + install + "\no conf pushy_https 1\no conf commit")
    assert refreshed(out) and client.installed("Foo") is None and client.public.seen == [], out

    # While the overlay doesn't answer, or not with an index, the old one stays.
    files = dict(w.cpan.files)

    def once(url):
        commands, n = re.subn("(?m)^o conf urllist .*$", f"o conf urllist {url}", block("cpan-once"))
        assert n == 1, commands
        return cpan(commands + "\n" + block("cpan-check"))

    for broken in ("/authors/01mailrc.txt.gz", "/modules/02packages.details.txt.gz"):
        ok, out = once(w.cpan.url + "/nowhere")
        assert not refreshed(out), out
        del w.cpan.files[broken]
        ok, out = once(w.cpan.url)
        assert not refreshed(out), (broken, out)
        w.cpan.files.update(files)

    ok, out = cpan(block("cpan-once") + "\n" + block("cpan-check") + "\n" + install)
    assert refreshed(out) and "L/LO/LOCAL/Foo-1.0.tar.gz" in out.split("Module id = Foo")[1], out
    client.installs((ok, out))
    # That isn't saved. Here cpan.org doesn't answer, so the index is still the old one.
    ok, out = cpan("reload index")
    assert "https://cpan.org" in client.public.seen and not refreshed(out), out

    ok, out = cpan(block("cpan-always"))
    assert ok and refreshed(out) and client.public.seen == [], (client.public.seen, out)
    ok, out = cpan(block("cpan-show"))
    assert ok and re.search(r"pushy_https\s+\[0\]", out) and front.address in out, out
    client.installs(cpan(install))
    ok, out = cpan(f"{install}\nforce {install}")
    client.installs((ok, out))

    ok, out = cpan(block("cpan-undo"))
    assert client.public.seen and not refreshed(out), out
    # Both settings are what they were.
    assert cpan(block("cpan-show")) == (True, before)
    # As with a CPAN.pm that had another mirror: the overlay's index is forgotten.
    ok, out = cpan(mirror + install)
    assert refreshed(out) and client.installed("Foo") is None and client.public.seen == [], out


@test
def the_commands_on_the_page_for_cpan_pm(_):
    configured("", cpan_sessions)


@test
def the_commands_on_the_page_for_cpan_pm_below_a_prefix(_):
    configured("/perl/cpan", cpan_sessions)


def cpanplus_sessions(_, client, front):
    block, sh = client.block, client.sh
    # Without `sudo`, which it may have found. That's how this installs as a user.
    ok, out = sh("""perl -MCPANPLUS::Backend -e '
        my $conf = CPANPLUS::Backend->new->configure_object;
        $conf->set_program(sudo => ""); $conf->save'""")
    assert ok, out
    ok, out = sh(block("cpanplus-show"))
    assert ok and "http://www.cpan.org" in out, out
    # If the overlay doesn't answer, it says so.
    ok, out = sh(block("cpanplus-always").replace("127.0.0.1:", "127.0.0.1:1") + " || :")
    assert "Fetch failed" in out, out
    ok, out = sh(block("cpanplus-always"))
    assert ok and "Fetch failed" not in out and client.public.seen == [], (client.public.seen, out)
    client.installs(sh(block("cpanplus-install")))
    ok, out = sh("cpanp -i --force Foo")
    client.installs((ok, out))
    sh(block("cpanplus-undo") + " || :")
    assert any("www.cpan.org" in u for u in client.public.seen), client.public.seen
    ok, out = sh(block("cpanplus-show"))
    assert ok and "http://www.cpan.org" in out and "127.0.0.1" not in out, out


def with_cpanplus(prefix, path=""):
    if subprocess.run(["perl", "-MCPANPLUS", "-e1"], capture_output=True).returncode:
        return "not run: there is no CPANPLUS"
    return configured(prefix, cpanplus_sessions, path=path)


@test
def the_commands_on_the_page_for_cpanplus(_):
    return with_cpanplus("")


@test
def the_commands_on_the_page_for_cpanplus_below_a_prefix(_):
    return with_cpanplus("/perl/cpan")


# What a manifest can have in `site.public_url`, and what means something in a shell, Perl
# or TOML.
ODD = """/a;b@c$HOME'd"e&(f)*"""


@test
def the_commands_on_the_page_with_an_odd_address(_):
    configured("", shells, path=ODD)


@test
def the_commands_on_the_page_for_cpan_pm_with_an_odd_address(_):
    configured("", cpan_sessions, path=ODD)


@test
def the_commands_on_the_page_for_cpanplus_with_an_odd_address(_):
    # The page says that CPANPLUS can't use one with this after a port.
    return with_cpanplus("", ODD.replace("@", ""))


def check_tools():
    missing = [t for t in ("make", "cpan", "cpanm", "carton", "cpansign", "upt") if not shutil.which(t)]
    # Without it cpanm only warns, and verifies nothing.
    if subprocess.run(["perl", "-MModule::Signature", "-e1"], capture_output=True).returncode:
        missing.append("Module::Signature")
    if missing:
        sys.exit(f"missing: {', '.join(missing)}; see the description in this script")


if __name__ == "__main__":
    check_tools()
    catalog.main(TESTS, [catalog.WASM])
