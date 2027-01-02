# CPAN Overlay

<img src="assets/cpan-overlay.png" alt="" width="96" height="96">

A CPAN mirror overlay: it serves the public CPAN index with explicit
amendments (personal distributions, patched replacements for upstream ones,
and suppressed upstream distributions) and delegates everything else upstream. Ordinary CPAN clients work
unmodified:

```sh
cpanm --from https://your-overlay.example Some::Module
```

Every overlay has a page with the commands for cpanm, upt, CPAN.pm, Carton and CPANPLUS, at
[`/configure`](#configuring-clients).

The flagship target is Fastly Compute; the same build runs locally under
Viceroy. A native standalone server is planned. See
[docs/DESIGN.md](docs/DESIGN.md) for the full design.

## Layout

| Crate | Purpose |
|---|---|
| `crates/cpan-overlay-core` | Runtime-neutral, synchronous core: manifest schema and validation, index merge, routing, `CHECKSUMS` |
| `crates/cpan-overlay-compute` | Fastly Compute adapter (`wasm32-wasip1`) |

## Run locally (Viceroy)

Requires the [Fastly CLI](https://www.fastly.com/documentation/reference/tools/cli/),
`rustup target add wasm32-wasip1`, `jq` and `curl`.

```sh
examples/viceroy/prepare.sh   # builds example distributions + store fixtures
fastly compute serve          # http://127.0.0.1:7676
cpanm --from http://127.0.0.1:7676 Personal::Tools File::Which
```

The example overlay adds `Personal::Tools` 0.01 and replaces upstream
`File-Which` 1.27 with 1.2701. Its catalog also has an older `Personal-Tools`
0.001, which the index doesn't list, and a withdrawn 0.002. Note that if `PERL_CPANM_OPT` sets `--from`,
it overrides `--mirror`; use `--from` on the command line.

## Configuration

The overlay reads a JSON manifest (see `examples/viceroy/manifest.json`) from
the Config Store `cpan_overlay`:

* `active`: the generation to serve, e.g. `2026-11-26.1`
* `manifest_<generation>` (dots become `_`): the manifest JSON, or
  `manifest_<generation>_parts` = N plus `manifest_<generation>_0` …
  `_<N-1>`, which are concatenated, for manifests larger than one value.

Switching `active` changes the overlay without a new build; an older
generation can be reselected to roll back.

The overlay also needs to know whether there is a catalog of published
artifacts:

* `catalog_mode`: `legacy` if there is none. With `required`, or anything else, the
  overlay's own archives are served only from the catalog.
* `catalog`, `catalog_<N>`, `catalog_<N>_0` …: the catalog. See
  [Historical artifacts](#historical-artifacts).
* `modules_<N>`, `modules_<N>_0` …: the [module index](#the-module-index) of catalog N.

> **Upgrading from 0.2.1 or older:** set `catalog_mode` to `legacy`, and wait 5
> minutes for that to propagate, *before* deploying a newer build. Without it, the overlay's own archives, their
> `.sha256` and `CHECKSUMS` are 503s. Older builds ignore the setting. This is the
> first step of [starting to use the catalog](#starting-to-use-the-catalog).

One more setting is optional: `path_prefix`. See
[Mounting the overlay below a path](#mounting-the-overlay-below-a-path).

Logical backend names in the manifest are Fastly backend names (HTTP) or
KV store names (`kv` backends name their store explicitly).

### Configuring clients

The homepage links to `/configure`, which says how to use the overlay with cpanm, upt,
CPAN.pm, Carton and CPANPLUS, for one installation or for all of them, and how to undo that.

* The commands have the address in `site.public_url`, so set that, also on a local network.
  Without it they have an example, and the page says so. The `Host` of a request is never
  used.
* upt is told to use the [API](#metacpan-compatible-api) if the overlay has it, or else
  the index.
* CPANPLUS skips releases of authors that aren't in upstream's `01mailrc.txt.gz`. `LOCAL` is,
  but with another `namespace` it may not find the overlay's own releases. The page warns
  about that.
* The overlay has no authentication, so there is nothing about that.

`examples/viceroy/test-clients.py` runs the commands on the page with the real clients.

### Mounting the overlay below a path

By default the overlay is the whole host. To have all of it below a path instead, website
included, set `path_prefix` in the Config Store:

```sh
fastly config-store-entry create --store-id=<id> --key=path_prefix --value=/myprefix
cpanm --from https://your-overlay.example/myprefix Some::Module
```

* It can have several segments, such as `/perl/cpan`, of letters, digits, `-`, `.`, `_`
  and `~`. A slash at the end makes no difference. Nothing, or only `/`, is the root.
  With anything else, the whole overlay is a 503.
* Everything outside of the path is a 404 and never goes upstream. Upstream and other
  backends get the same paths as without a prefix, and manifests and the catalog don't
  change.
* If `site.public_url` in the manifest is only a host, the prefix is added to it. If it
  has a path, it is taken as the complete address of the overlay, for a proxy that has
  it at another path. Links on the homepage work with either. The one redirect, from
  `/myprefix` to `/myprefix/`, has the overlay's own path, so such a proxy has to
  translate its `Location`.
* `--url` of the `catalog` commands below is the whole address, with the prefix.

**Choose it once, and keep it.** It applies to every generation, also after a rollback.
When it changes, the old address stops working and nothing redirects from it, so every
client that is configured with it fails, and
[Carton then asks public mirrors](#older-releases). While the setting propagates, each
address works only in some places. Builds up to 0.3.0 ignore the setting, so deploy a
newer one first, and don't go back to those afterwards.

### Historical artifacts

In `legacy` mode, an archive is gone as soon as the active manifest no longer
lists it, which breaks lockfiles. The catalog keeps every published archive
available after updates, removals and rollbacks, unless it is deliberately
withdrawn. [docs/HISTORICAL-ARTIFACTS.md](docs/HISTORICAL-ARTIFACTS.md) describes
the format, and what to do in which order.

The `catalog` example program makes the first catalog of an existing overlay,
verifies archives, checks a change before it is published, and publishes it. The
first commands work on a copy of the Config Store:

```sh
fastly config-store-entry list --store-id=<id> --json > settings.json
alias catalog='cargo run -q -p cpan-overlay-core --example catalog --'

catalog backfill settings.json > catalog.json   # every release in any generation
catalog verify catalog.json                     # fetch them, compare digests (uses curl)
catalog check --catalog catalog.json settings.json

catalog check --manifest new.json settings.json      # may this be activated?
catalog check --activate 2026-11-26.1 settings.json  # and this, again?
```

`publish` uses the Fastly CLI, and changes nothing without `--yes`:

```sh
catalog publish --manifest new.json --generation 2026-12-01.0 <store-id>  # only says what it would do
catalog publish --manifest new.json --generation 2026-12-01.0 \
    --url https://cpan.example.com --backup backups --yes <store-id>
catalog publish --activate 2026-11-26.1 --backup backups --yes <store-id>  # roll back
```

It checks everything again, saves a backup, publishes the catalog, waits 5 minutes for
that to propagate, and then activates the manifest. A catalog published alone gets the
same wait.

Releases in the manifest that the catalog doesn't have yet are added to it, so an ordinary
update only needs the manifest. For anything else, such as metadata documents, give the
whole new catalog with `--catalog`; then nothing is added.

**Once `catalog_mode` is `required`, don't switch `active` by hand to a manifest with new
releases.** Their archives and the overlay's `CHECKSUMS` would be 503s. If that happened,
`catalog publish --activate` with that generation adds what is missing. If that is
interrupted, use `--resume`, which also waits and checks again.

**Run only one publisher at a time
for each overlay.** In GitHub Actions, for example:

```yaml
concurrency:
  group: publish-overlay
  cancel-in-progress: false
```

If it is interrupted, or the check of `--url` fails, nothing is broken: repeat the same
command with `--resume`, or give up an unfinished catalog with `catalog discard`. This
also goes for the commands below, which take the same options.

#### Starting to use the catalog

For an existing overlay, `migrate` does one step each time it is run, and says what
is next:

```sh
catalog migrate --backup backups --yes <store-id>   # 1. catalog_mode = legacy
# Wait 5 minutes, deploy a build that knows the catalog, and check that it works.
catalog migrate --backup backups --yes <store-id>   # 2. publish the first catalog
catalog migrate --url https://cpan.example.com \
    --backup backups --yes <store-id>               # 3. catalog_mode = required
```

Step 1 also checks that this version accepts every manifest generation. Step 3 fetches
every archive from its backend, checks that the overlay runs a new
enough build, and afterwards checks what it serves. If something is wrong then,
`catalog migrate --undo` goes back; it takes the same options, and also waits and
checks. That is refused after the first withdrawal or
storage move. From then on, never set `legacy` by hand or deploy a build that doesn't
know the catalog: both ignore withdrawals.

A new overlay uses the catalog from the start:

```sh
catalog init --manifest manifest.json --generation 2026-12-01.0 \
    --backup backups --yes <store-id>
```

#### Release metadata

The catalog can have a metadata document for each release, with what it provides and
needs. They are optional. The [MetaCPAN-compatible API](#metacpan-compatible-api) takes the
prerequisites of the overlay's releases from them; without one, they are unknown.

The overlay reads the documents itself, even if the `delivery` of their backend is `redirect`. So
link that backend to the Fastly service before you publish any, and allow the
[redirects](#http-backends-delivery-and-redirects) that it needs. If a document can't be read,
`release` queries for that release are a 502. Archives aren't affected. `verify` and `publish` check the
documents by the same rules, but not that the backend is linked. A document can have at most 1 MiB.

Download the archives to a directory, take the current catalog, and then:

```sh
cargo run -p cpan-overlay-core --example release-metadata -- \
    --manifest manifest.json --archives archive-dir --out documents \
    catalog.json > new-catalog.json
```

This runs no Perl code. It writes a document for every release that has none yet, and
lists what it leaves out. `--manifest` can be repeated, for releases that are only in older
generations; the first one that has a release describes it. A release that isn't in the
catalog yet is added, also from a manifest that is never published. So a release can
be available without the index ever selecting it.

**Read the documents before publishing: they can't be changed afterwards.** Look for
`unknown` prerequisites, a missing `date`, and wrong `provides`. Then upload them to the
backends of the archives, under the names they have in `documents`, and publish:

```sh
catalog verify new-catalog.json
catalog publish --catalog new-catalog.json \
    --url https://cpan.example.com --backup backups --yes <store-id>
```

#### The module index

With each catalog, the tool also writes an index of what every release in it provides, for the
[MetaCPAN-compatible API](#metacpan-compatible-api). There is nothing to do for that, and archives
don't depend on it.

If the manifest of an old release is gone, the tool may not know what that provides. Then it says
which release it is, and publishes the catalog without an index. To add it, or to make one for a
catalog that was published by version 0.4.0 or older, use `index`, if necessary with old
manifests, for example from a backup, or metadata documents:

```sh
catalog index --manifest old-manifest.json --backup backups --yes <store-id>
```

This also corrects the index, if it is wrong about a release that isn't active any more. The old
index stays until the new one is complete, so this can be interrupted and repeated.

If a release has a metadata document, a later manifest can't give it another kind or other packages.

#### Withdrawing an archive

This is for leaked secrets, legal problems and malicious code, not for ordinary bugs.
Activate a manifest without the release first. **It can't be undone, and the category,
date and note are public**, so don't say what was leaked. Without `--yes`, the
command shows the exact text, which then has to be repeated:

```sh
catalog withdraw --path L/LO/LOCAL/Foo-1.24.tar.gz --category security \
    --date 2026-12-01 --note 'Use 1.2401 or later' \
    --public-text 'withdrawn on 2026-12-01 (security): Use 1.2401 or later' \
    --url https://cpan.example.com --backup backups --yes <store-id>
```

If other paths have the same bytes, withdraw those too. Until then, `--still-available`
must name each of them.

Then delete what the command says is no longer used, but nothing that it says to keep:
other archives can share it. Purge caches, and replace any secret that was in the
archive: there may be copies.

#### Moving archives to other storage

Copy the files, link the new backend to the Fastly service under a new name, and then:

```sh
echo '{"type": "http", "base_url": "https://files.example.com/dists"}' > new.json
catalog move --from github --to files --define new.json \
    --url https://cpan.example.com --backup backups --yes <store-id>
```

`--path` moves single archives instead, and `--objects names.json` maps old to new
object names if they differ. Keep the old files until the command is done and says which
ones can be deleted. If you write a catalog with new locations yourself, it needs
`"moved": true`.

### MetaCPAN-compatible API

A mirror only has the current version of each module. Clients that need another one ask the
[MetaCPAN API](https://fastapi.metacpan.org/v1), which doesn't know this overlay. The overlay can answer
such questions itself, in the same format. To turn that on, add a backend and `metacpan` to the
manifest, which also needs `site.public_url`:

```json
"site": {"public_url": "https://cpan.example.com"},
"backends": {
  "metacpan": {"type": "http", "base_url": "https://fastapi.metacpan.org/v1"}
},
"metacpan": {"backend": "metacpan"}
```

Link the backend to the Fastly service first, and deploy a build that knows the setting: older ones reject the
manifest, and then answer everything with 503.

The overlay also needs a catalog, with `catalog_mode` set to `required`
(see [Starting to use the catalog](#starting-to-use-the-catalog)), and a usable [module index](#the-module-index).
Without the index it can't tell which names are private, so it answers 503 instead of asking MetaCPAN. To check
that before you publish the manifest, run `catalog index <store-id>`. Without `--yes` it changes nothing, and says
whether the index is right already.

To go back to a build that knows the catalog, but not `metacpan` (0.3.0 or 0.4.0), first activate a manifest without
`metacpan`, and wait 5 minutes. That isn't enough for older builds, which don't know the catalog: never go back to
those after a [withdrawal](#withdrawing-an-archive) or [storage move](#moving-archives-to-other-storage), because
they ignore both.

These are supported. `version` can be like `1.2`, `==1.2` or `>=1.2,<2`, and `dev=1` allows developer releases:

```
https://cpan.example.com/metacpan/v1/download_url/Foo::Bar?version=>=1.2
https://cpan.example.com/metacpan/v1/download_url/distribution/Foo-Bar
https://cpan.example.com/metacpan/v1/module/Foo::Bar
https://cpan.example.com/metacpan/v1/release/Foo-Bar
https://cpan.example.com/metacpan/v1/release/LOCAL/Foo-Bar-1.2401
```

The last one is for one release by author and name, also a public one that the overlay replaces or
suppresses. `dependency` in a release has its prerequisites. For the overlay's own, `x_overlay` says whether those
are `complete`, `dynamic` (`Makefile.PL` may change them) or `unknown`. They come from
[metadata documents](#release-metadata).

`POST release/_search` only knows the searches for releases of perl that `upt perl build` sends, unless the
overlay has a perl itself. Everything else is a 501.

That is what [`upt`](https://github.com/uperl/rust-upt) needs. Set this in its configuration file, with the
`path_prefix` before `/metacpan` if there is one:

```toml
[cpan]
metacpan-base-url = "https://cpan.example.com/metacpan/v1/"
```

It keeps answers for an hour, so it can take that long to see a new release.

The active release comes first, then the highest version, of the overlay's older releases and MetaCPAN's
together. Public releases that the overlay replaces or suppresses are left out. MetaCPAN is never asked
about names that only the overlay has. [docs/METACPAN-API.md](docs/METACPAN-API.md) has the details.

### Suppressing an upstream distribution

An entry of kind `suppressed` leaves an upstream distribution out of the index
without replacing it:

```json
{
  "name": "Foo-Bar",
  "kind": "suppressed",
  "rationale": "Deletes files it does not own; use Foo-Baz",
  "upstream": {"path": "A/AU/AUTHOR/Foo-Bar-1.24.tar.gz", "version": "1.24"}
}
```

* `name` is the upstream distribution name, matched exactly. Every package
  indexed from any release of it is dropped, including releases published
  later, until the entry is removed from the manifest.
* `rationale` is required and shown in the entry's details on the homepage, along
  with the packages that are suppressed. Those are known once the index has been
  built; until then the homepage says that they are not available.
* `upstream` is optional and informational: it records the release that was
  current, and the homepage links to it. It doesn't limit what is suppressed.

An archive such as `Foo-1.2-3.tar.gz` is normally read as `Foo` 1.2-3, but a
manifest entry named `Foo-1.2` claims it as release 3 of that distribution.

This is an index policy, not access control: the tarballs can still be
downloaded from their usual paths, so pinned URLs keep working.

A distribution can be patched or suppressed, not both. Packages of a suppressed
distribution can be provided by a different personal or patched distribution.
With an upstream that is itself an overlay, a suppression also covers that
overlay's own release of the distribution. If the name matches nothing
upstream, the merge logs a warning. Archives not named `Name-Version.ext`
(`YARN.tar.gz`) have no recognizable distribution name and can't be suppressed.

To drop only some packages of a distribution you patch, use `removes` in the
`patched` entry instead.

Builds without this feature reject a manifest containing a `suppressed` entry
and answer 503, so deploy the new build before activating one.

### `CHECKSUMS` and `cpanm --verify`

The overlay generates `authors/id/L/LO/LOCAL/CHECKSUMS` for its own archives,
in the format CPAN::Checksums writes. With a catalog, it lists every published
archive that isn't withdrawn, so older ones can be verified too. In `legacy` mode it
only has those in the active manifest. Other authors' `CHECKSUMS` come from upstream
unchanged, signatures included.

Record the archive metadata from the archives themselves rather than by hand:

```sh
cargo run -p cpan-overlay-core --example archive-metadata -- \
    manifest.json archive-dir > new-manifest.json
```

This sets `size`, `md5` and `sha256`, plus `md5_ungz` and `sha256_ungz` (digests
of the decompressed data) for gzip archives. Set `mtime` (`YYYY-MM-DD`)
yourself. Only `sha256` is required; `CHECKSUMS` leaves out whatever the
manifest doesn't have. Older builds reject a manifest containing the `_ungz`
fields and answer 503, so deploy the new build before activating one.

It fails if the archive of any personal or patched distribution is not in
`archive-dir`. To update only some of them, give `--allow-missing`: the others
keep the metadata they have, and are listed on stderr.

```sh
cpanm --mirror https://your-overlay.example --mirror-only --verify Some::Module
```

* The file is **not signed**. It lets clients check that an archive is intact,
  but it is not PAUSE authentication: whoever controls the overlay controls
  both the archive and its checksum. Clients that require a trusted PGP
  signature on `CHECKSUMS` may reject it.
* `cpanm --verify` needs Module::Signature. Without it, cpanm prints a warning
  and installs **without verifying anything**.

#### Older releases

Lockfiles, and commands with the URL of an archive, can ask for releases that the
index no longer has:

| Older release | Download | `cpanm --verify` |
|---|---|---|
| The overlay's own, with a catalog | Yes | Yes |
| The overlay's own, withdrawn | No, a 410 | No |
| Public, still on CPAN | Yes | Yes |
| Public, deleted from CPAN | If upstream keeps it, as `cpan.metacpan.org` does | **No**: the author's `CHECKSUMS` no longer lists it |

`carton install` reproduces a `cpanfile.snapshot` with any of those that can be
downloaded. A snapshot has no digests, and Carton doesn't verify archives.

**Carton falls back to public mirrors.** If it can't get an archive from the overlay, it
asks `cpan.metacpan.org` and `backpan.perl.org` for the same path. This happens when the
archive is withdrawn, but also during an outage or after any other failed download. Two
things follow:

* **It tells them what you use.** The path has the name and version of the distribution,
  which can be private even though the mirrors can't provide it, and it is sent over
  plain HTTP. Carton 1.0.35 has no option to turn this off. If that matters, block those
  two hosts where Carton runs, or don't put anything sensitive in distribution names.
* **It installs what they have.** With the namespace `LOCAL` that is nothing, because the
  name is reserved for local use, and so the installation fails. Keep `LOCAL`. With a real
  PAUSE ID, that author's archive could be installed instead, and an ID that nobody has
  today can be registered later.

### HTTP backends: delivery and redirects

Two independent settings control an HTTP backend:

* `delivery` decides what clients get: `"proxy"` (the default) streams the
  bytes through the overlay; `"redirect"` answers with a 302 to the origin URL
  and the client follows it.
* `redirects` decides whether the overlay itself follows redirects when it
  fetches from the backend (proxied artifacts, metadata documents and the upstream index).
  Without it, an origin redirect is a 502.

```json
"github": {
  "type": "http",
  "base_url": "https://github.com",
  "delivery": "proxy",
  "redirects": {
    "max_hops": 5,
    "allow": [{"host": "release-assets.githubusercontent.com"}]
  }
}
```

Redirects to the backend's own origin (same scheme, host and port) are
always allowed under a policy. Any other destination must be HTTPS on the
default port, with a host listed exactly in `allow`. HTTPS never downgrades to
HTTP, URLs with credentials are rejected, `max_hops` is at most 10, and
revisiting a URL counts as a loop. Every hop gets the same method (GET or HEAD)
and the client's range and conditional headers, but never `Authorization` or
`Cookie`. Only hops to the origin are eligible for origin credentials.

An allowed host uses a Fastly dynamic backend (TLS to `host:443`, with SNI,
`Host` and certificate checks for that host) unless the entry names a static
backend: `{"host": "…", "backend": "assets"}`. Name a static backend when the
service doesn't have dynamic backends enabled. A Fastly backend has one
origin, so using one name for different hosts is an error.

### KV Store backends

KV Store backends are **best effort, patches welcome**. They are implemented
and tested under Viceroy, but can't be tested on Fastly itself (KV Stores need a
paid account). For hosted deployments, prefer an HTTP backend, such as GitHub
release assets with `"delivery": "redirect"`.

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo clippy --target wasm32-wasip1 -p cpan-overlay-compute -- -D warnings

# End to end: cpanm --verify against the example overlay
# (needs cpanm and Module::Signature; run "fastly compute serve" once first,
# which downloads Viceroy)
examples/viceroy/prepare.sh && examples/viceroy/verify.sh

# End to end: the historical catalog (offline; needs Python 3 and Viceroy)
cargo build --release --target wasm32-wasip1 -p cpan-overlay-compute
cargo build -p cpan-overlay-core --example catalog
examples/viceroy/test-catalog.py

# End to end: the MetaCPAN-compatible API (offline; needs Python 3 and Viceroy)
examples/viceroy/test-metacpan.py

# End to end: cpanm, Carton and upt, also with older releases (offline; needs those and
# Module::Signature, see the script for how to have them in their own directory)
examples/viceroy/test-clients.py

# Merge benchmark against a real index
curl -O https://cpan.metacpan.org/modules/02packages.details.txt.gz
cargo run --release -p cpan-overlay-core --example merge -- \
    02packages.details.txt.gz examples/viceroy/manifest.json out.gz
```

Releases: bump `[workspace.package].version` in `Cargo.toml`; on merge to
`main` the release workflow builds the Compute package and publishes it as a
GitHub release `v<version>`.

## License

MIT
