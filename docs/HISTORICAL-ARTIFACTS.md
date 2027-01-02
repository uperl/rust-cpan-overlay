# Historical artifacts — Design Proposal

**Issue:** [#3](https://github.com/uperl/rust-cpan-overlay/issues/3)  
**Status:** Accepted; the server side, the tool to migrate, publish, withdraw and move, the release metadata documents and the module index are implemented  
**Date:** 2026-12-29

## 1. Problem

The active manifest decides both what the index selects and which `LOCAL`
paths exist. Routing looks a path up in the manifest's distributions, so
replacing `Foo-Bar-1.2401` with `1.2402`, or removing `Foo-Bar`, turns the old
path into a 404. This breaks lockfiles, although `DESIGN.md` section 5.2 says
that artifact paths are immutable and are kept for them.

Rollback has the same problem in reverse: selecting an older generation hides
everything published since.

## 2. Proposal in brief

Add an append-only **catalog** of every artifact the overlay has published,
separate from the manifest:

| | Manifest | Catalog |
|---|---|---|
| Authority for | Which releases the index selects | Which bytes a path means, where they are now, and whether they are withdrawn |
| Changes | Freely | Records are added, relocated or withdrawn; never deleted, and a path's digest never changes |
| Config Store pointer | `active` | `catalog` |
| Rollback | Select an older generation | **Not rolled back with the manifest** |
| Read | Every request | Every request for a `LOCAL` path, active or historical |

The separate pointer is the central decision. A history list inside the manifest
would be simpler, but a rollback would also roll back the history, every
generation would carry a copy of it, and every request would parse it.

A separate setting, `catalog_mode`, says that the catalog is required (section
5.1). From then on, the manifest's own `backend` and `object` are no longer
used to serve artifacts. An old manifest can therefore neither bring back a
withdrawn artifact nor point to storage that has since been retired.

The manifest schema doesn't change. Builds without this feature ignore the new
keys, so they can be written before the new build is deployed. For the same
reason, **going back to such a build ignores withdrawals and new
locations**. Don't do that after the first withdrawal or storage move.

## 3. Observed behavior

Checked on 2026-12-29 unless noted.

**Public history.** Four releases with MetaCPAN status `backpan` (two each of
`File-Which` and `Moose`):

| Mirror | Result |
|---|---|
| `cpan.metacpan.org` | 200 for all four |
| `backpan.perl.org` | 200 for all four |
| `www.cpan.org` | 404 for all four |

None of the four is listed in its author's current `CHECKSUMS`, so being able to
download a historical public release doesn't mean that clients can verify it
(section 5.3).

**Clients** (from their source, and confirmed by `examples/viceroy/test-clients.py` with
cpanm 1.7049 and Carton 1.0.35):

- `cpanm --verify` fails if the archive isn't listed in `CHECKSUMS`. A
  historical `LOCAL` archive must therefore be listed, unlike on PAUSE.
- Carton 1.0.35 with a custom mirror passes that mirror, then the default CPAN
  mirror, then `backpan.perl.org`. After an overlay failure it asks public
  mirrors for the same path. The reserved `LOCAL` namespace is what stops that
  finding other bytes. An overlay with a *real* PAUSE ID as its namespace
  doesn't have this protection: Carton installs what a public mirror has there. A
  snapshot has no digests to notice that. The same goes for an ID that isn't
  registered yet. With any namespace, `LOCAL` included, the mirrors learn the path, and so the
  name and version of a private distribution, over plain HTTP. This happens after
  every failed download, such as in an outage, and not only after a withdrawal.

**Platform.**

- [Fastly](https://docs.fastly.com/products/compute-resource-limits) documents
  500 entries per Config Store and 8,000 characters per value. Trial accounts
  may have lower limits.
- Fastly calls its edge data stores
  [eventually consistent](https://www.fastly.com/documentation/guides/compute/edge-data-storage/about-edge-data-stores).
  Its documentation gives no propagation time or ordering between keys, and
  describes no conditional writes. In a test on 2026-12-30, creating a key that
  exists was refused with a 409 and left the value unchanged, also when two creates ran
  at once. Other concurrent writes to a store can fail with a 409 too, so write one
  entry at a time. The API showed every write at once. In one earlier test, switching `active` took
  about 53 seconds to be seen.
- [GitHub immutable releases](https://docs.github.com/en/code-security/supply-chain-security/understanding-your-software-supply-chain/immutable-releases)
  lock a release's assets and tag. Ordinary release assets can be replaced.

## 4. Catalog format

```json
{
  "catalog_version": 1,
  "namespace": "LOCAL",
  "backends": {
    "github": {"type": "http", "base_url": "https://github.com", "delivery": "redirect"}
  },
  "artifacts": [
    {
      "name": "Foo-Bar",
      "version": "1.2401",
      "path": "L/LO/LOCAL/Foo-Bar-1.2401.tar.gz",
      "backend": "github",
      "object": "example/foo/releases/download/v1.2401/Foo-Bar-1.2401.tar.gz",
      "sha256": "…",
      "size": 1234,
      "mtime": "2026-11-26",
      "metadata": {"object": "catalog/Foo-Bar-1.2401.json", "sha256": "…"}
    },
    {
      "name": "Foo-Bar",
      "version": "1.2400",
      "path": "L/LO/LOCAL/Foo-Bar-1.2400.tar.gz",
      "sha256": "…",
      "withdrawn": {"date": "2026-12-01", "category": "security", "note": "Use 1.2401 or later"}
    }
  ]
}
```

- `md5`, `md5_ungz` and `sha256_ungz` are optional, as in the manifest.
- The catalog has its own `backends`, so removing a backend from the manifest
  doesn't break old artifacts. The Fastly backend must stay linked.
- `retired_backends` is optional, and lists the Fastly backends that are no
  longer used, with their origins: `{"old-host": "https://old.example"}`. See
  rule 6.
- `moved` is optional, and `true` once any artifact or metadata document is at another
  location than in an earlier catalog. See rule 7.
- `backend` and `object` say where the bytes are now, and may change when
  storage moves. `path`, `sha256`, `name` and `version` never change.
- `withdrawn` has a date, a `category` (`security`, `legal` or `other`) and an
  optional one-line `note`. All of it is public (section 8), and can be reworded
  later. A withdrawn artifact has no `backend`, `object` or `metadata`.
- `metadata` is optional and refers to a release document (section 7), so
  provenance doesn't take up catalog space. The document is in the same backend as
  the archive. It can be added later or moved, but its digest doesn't change.
- `size`, `mtime` and the other digests only describe the bytes, so mistakes in
  them can be corrected.
- Two records may refer to the same stored object only if they have the same digest.
  This includes metadata documents.
- Repeated backend names are errors, here and in the manifest. So are unknown fields. An older build then answers 503
  rather than ignore something that matters, so deploy a build that knows a new
  field before publishing a catalog that uses it.

### 4.1 Rules

1. **Superset.** Every release in an activated manifest is already in the
   catalog, with the same name, version and digest. Removing or replacing a release then needs no
   catalog change.
2. **One digest per path, forever.** This includes withdrawn paths.
3. **Records are never deleted.** Withdrawal leaves a tombstone, and a tombstone
   is never lifted.
4. **No withdrawn release is selected.** This applies to every manifest that is
   activated, including one selected again as a rollback.
5. **The namespace never changes** (section 4.2).
6. **An HTTP backend never changes its scheme, host or port.** On Fastly, the name
   also selects the Fastly backend that requests go to, which has one host. New
   storage gets a new name. This also holds for:
   - static backends named in `redirects`, whose origin is `https://` and the
     allowed host
   - names that are no longer used: they move to `retired_backends` and stay there,
     unless they are used again with the same origin
   - the manifest's upstream backend, and the static backends it redirects to: they
     can't have another origin in the catalog

   Within one manifest or catalog, a name can't have two origins either.
7. **A storage move is never forgotten.** A catalog with a location that differs from
   the previous one has `moved: true`, and so has every later one. What counts is the
   actual place, so changing a `base_url` is a move, and another name for the same
   place isn't. This is known even when no manifest or catalog with the old location
   is left. In `legacy` mode, a catalog can't have `moved` or withdrawals.

A validator compares the old catalog, the new catalog and the manifest, and
rejects a violation before publication. The server can't enforce history, since
it sees only the current catalog.

The validator also compares a manifest or a catalog with the generations in the
Config Store. The first catalog has every release in any of them, with the same
identity. A
Fastly backend that the active generation uses keeps its origin, and so does one that
only older generations use. In `legacy` mode or without a catalog this covers all
backends of the manifests, and otherwise the upstream backend and those it redirects to. Generations
that have been deleted can't be compared, so choose a new name when in doubt.

### 4.2 Namespace

The namespace is fixed once the first artifact is published. Routing reserves
only the manifest's current namespace, so changing `LOCAL` to `OTHER` would send
pinned `LOCAL` paths upstream: usually a 404, but possibly someone else's bytes.

The validator rejects a manifest whose `namespace` differs from the catalog's,
and a catalog that changes its own. As a second check, the server answers 503 for
paths in the manifest's namespace if the two differ. It can't protect the old
namespace at that point, because those requests already go upstream; validation
is what prevents this.

An owner who wants another namespace sets up a new overlay, and can keep the old
one running for existing lockfiles. Several namespaces in one overlay would need
collision checks for each, and routing that reserves all of them. That can be
added with a new `catalog_version` if someone needs it.

## 5. Serving

When the catalog is required, every request for a `LOCAL` archive or its `.sha256`
is answered from the catalog, whether or not the release is active:

| Catalog | Manifest | Response |
|---|---|---|
| Available | Selected or not | The artifact, from the catalog's backend |
| Withdrawn | Selected or not | 410, with the category and note |
| Not listed | Not selected | 404 |
| Not listed | Selected | 503: the catalog is probably older than the manifest |
| Different digest | Selected | 503 |
| Missing, unreadable or invalid | Either | 503 |

- If the backend can't supply the artifact, the response is a 502, as today.
- No case falls back to upstream, or to the manifest's own locator.
- The 404, 410 and 503 responses are sent with `Cache-Control: no-store`, and the
  503 with `Retry-After`.
- `CHECKSUMS` lists everything in the catalog that isn't withdrawn. It is a 503
  if the catalog is missing, unreadable or invalid, or if a selected release is
  missing from it or has a different digest. A partial file would make
  `cpanm --verify` fail for a misleading reason.

**The index doesn't depend on the catalog.** If the catalog is broken, the index
and public distributions still work, but no `LOCAL` archive can be installed, not
even an active one. That is deliberate: without the catalog, the server can't
know that an archive hasn't been withdrawn. If a manifest that selects a withdrawn
release is activated anyway, the index lists it, and downloading it is a 410.

The cost is parsing the catalog for each `LOCAL` archive request. That is small
next to a download, and index and upstream requests don't pay it. Under Viceroy, a
`.sha256` request took about 1 ms with one artifact, and 16 to 20 ms with 701 in 41
parts. This hasn't been measured on Fastly. If it matters, sharding (section 6) reduces it; a separate
withdrawal list would be one more thing to keep consistent.

### 5.1 Catalog mode

The Config Store key `catalog_mode` is separate from both the `catalog` pointer
and the manifest generations:

| `catalog_mode` | Behavior |
|---|---|
| `legacy` | Manifest-only routing, as today; the catalog isn't read |
| `required` | As described above; a missing `catalog` key is a 503 |
| Missing, unreadable or any other value | The same as `required` |

Only an explicit `legacy` allows manifest-only routing. If `catalog` is deleted,
with or without `catalog_mode`, `LOCAL` archives, `.sha256` and `CHECKSUMS` are
503s. If only `catalog_mode` is deleted, the catalog is still used and nothing
changes. Neither brings back a withdrawn artifact or a retired location. Nor does
switching `active`, as the manifest has no say in the mode.

The price is that an existing overlay must set `legacy` *before* it is upgraded.
Otherwise its `LOCAL` archives are 503s until it does. The log message names the
missing key, and the release notes must say this prominently.

The change from `legacy` to `required` is one-way once an artifact has been
withdrawn or moved. The tool refuses to go back if the catalog has a tombstone,
`moved`, or a locator that differs from one in a retained manifest, and it never deletes
either key. It also refuses to withdraw or move anything in `legacy` mode, where that
would have no effect. Someone who sets `legacy` by hand can still bypass this, which is a
deliberate act rather than an accident.

If the `catalog` key is lost, restore it to the latest number, taken from the
publisher's records and checked against the backup. Don't guess from the
`catalog_<N>` keys that are there: the highest may be an interrupted publication,
and an older one lacks tombstones.

### 5.2 Verifying bytes

Digests pin identity, but the server doesn't verify the bytes: a redirect
bypasses it, and a proxied stream has been sent before its digest is known.
Verification belongs in publishing and periodic audits
([#4](https://github.com/uperl/rust-cpan-overlay/issues/4)).

### 5.3 Public paths

Paths outside the overlay namespace are still delegated. Use an upstream that
keeps deleted releases, such as `cpan.metacpan.org`. The overlay doesn't need
its own BackPAN mirror or a fallback for this. With `www.cpan.org` as upstream,
deleted releases are 404s; document this rather than work around it.

**A historical public release may be downloadable but not verifiable.** PAUSE's
`CHECKSUMS` for an author leaves out deleted releases, and `cpanm --verify`
rejects an archive that isn't listed. The overlay passes upstream `CHECKSUMS` and
their signatures through unchanged. It must not add entries, which would also
invalidate the signature. User documentation must say this. A client that has a
digest from elsewhere, such as a lockfile, can check the archive against that.

| Historical archive | Download | `cpanm --verify` |
|---|---|---|
| `LOCAL`, not withdrawn | Yes | Listed in the overlay's unsigned `CHECKSUMS` |
| Public, still on CPAN | Yes | Listed upstream |
| Public, deleted from CPAN | If upstream keeps it | Fails |

Suppressed and replaced upstream releases also stay available, as now.

In a chain, each overlay needs a different namespace. An outer overlay using
`LOCAL` answers for all of `LOCAL`, and hides the inner overlay's artifacts.

## 6. Storage and scale

The catalog is numbered 1, 2, 3 and so on:

- `catalog_mode`: `legacy` or `required` (section 5.1)
- `catalog`: the current number
- `catalog_<N>`: a small header with the number of parts, the SHA-256 of the
  joined parts, and the previous number and its SHA-256
- `catalog_<N>_0` …: the catalog JSON, split into values

```json
{"parts": 2, "sha256": "…", "previous": {"number": 11, "sha256": "…"}}
```

Only catalog 1 has no `previous`. The catalog JSON is written as ASCII, with other
characters escaped, so that it can be split anywhere.

The server checks the joined parts against the header. Missing or mixed parts, for
example during propagation, are therefore detected, and give a 503.

A sample record is about 450 bytes with all digests, or 580 with a metadata
reference: 13 to 17 records per value. **40 values hold roughly 550 to 700
artifacts.** Two catalog generations are needed during a switch, so that costs
80 of the 500 entries, which manifest generations share.

That should last a personal overlay for years. Beyond it, store the catalog as
shards on an HTTP backend, with the Config Store holding only a small root:

```text
catalog root (Config Store): backend, shard count, SHA-256 of each shard
shard (HTTP): records whose hash of the path falls in it
```

A lookup reads one shard and checks its digest before use. `CHECKSUMS` would need
every shard, so it would be generated at publication instead. Don't build this
until a catalog approaches the limit; `catalog_version` leaves room for it.

Alternatives considered:

| Alternative | Why not |
|---|---|
| History in the manifest | Rolls back with it; copied and parsed everywhere |
| Search older generations | Cost grows with each one; old generations could never be deleted |
| One Config Store entry per artifact | At most 500, less the manifests |
| KV Store | Needs a paid Fastly account; support is best effort |
| Derive the object from the path, with no catalog | No digests, no withdrawal, one fixed backend |

### 6.1 Backends

| Backend | Retention requirement |
|---|---|
| GitHub release assets | Don't delete releases or replace assets; prefer immutable releases |
| Other HTTP | The owner keeps the objects; moving them means updating `object` |
| KV | Keys are never overwritten; include the version in the key |
| Filesystem (native server) | Files are created exclusively and never overwritten |

## 7. Release metadata

[#18](https://github.com/uperl/rust-cpan-overlay/issues/18) needs more than
routing does. Each artifact can have an immutable JSON document next to it, with
the digest pinned in the catalog:

```json
{
  "metadata_version": 1,
  "name": "Foo-Bar",
  "version": "1.2401",
  "path": "L/LO/LOCAL/Foo-Bar-1.2401.tar.gz",
  "sha256": "…",
  "date": "2026-11-26",
  "kind": "patched",
  "upstream": {"path": "A/AU/AUTHOR/Foo-Bar-1.24.tar.gz", "version": "1.24"},
  "patches": [{"summary": "Fix Perl 5.42 compatibility"}],
  "source": {"repository": "https://github.com/example/foo", "revision": "abc123"},
  "provides": {"Foo::Bar": "1.2401", "Foo::Bar::Util": null},
  "prerequisites": {
    "status": "complete",
    "phases": {"runtime": {"requires": {"perl": "5.010", "Carp": "0"}}}
  },
  "about": {
    "abstract": "A foo for bars",
    "author": ["A. U. Thor <author@example.com>"],
    "license": ["perl_5"],
    "release_status": "stable"
  }
}
```

- `name`, `version`, `path` and `sha256` are those of the archive in the catalog.
- `kind`, `upstream`, `patches`, `source` and `provides` are as in the manifest, which
  is the only source of `provides`. Many META files don't have it, and finding package
  versions in Perl code is guesswork.
- `date` is the `mtime` of the release, and left out if that isn't known.
- `prerequisites` has version ranges by module, relationship and phase, as in
  `CPAN::Meta::Spec`. The required Perl version is the module `perl`. The `status` is
  - `complete`: these are all of them, so a missing phase has none
  - `dynamic`: these are declared, but `Makefile.PL` or `Build.PL` may change them.
    META files that don't say so are dynamic too, as specified.
  - `unknown`: there is no usable META file. There are no `phases` then, not even empty
    ones. A META file is not usable if a prerequisite or its version range can't be
    understood, if it has a key twice, or if its old and new prerequisite fields differ.
    `META.yml` is used if there is no `META.json`, or if that isn't JSON at all.
- `optional_features`, next to `phases`, has more prerequisites by feature.
- `about` is from the META file, and left out without one.
- Unknown fields are errors, as in the catalog.
- A document has at most 1 MiB (1,048,576 bytes). `release-metadata` doesn't make a longer one, the
  publishing tool refuses it, and the overlay doesn't read it.

A document can't be corrected after its digest is in a published catalog. It is stored next
to the archive, with `.json` instead of the archive's extension.

The `release-metadata` example program makes the documents from manifests and archives,
without running Perl code.

A release may be in the catalog without ever having been in a manifest. That
gives #18 its historical-only `LOCAL` releases, and doesn't affect the index. Such a
release is described in the format of a manifest that is never published.

Enumerating candidates needs `name` and `version`, which are in the catalog.
Finding historical providers of a *module* would need every document, so #18
should define a generated module-to-release index for that.
[METACPAN-API.md](METACPAN-API.md) defines one, which is published with each catalog as
`modules_<N>`.

## 8. Retention and withdrawal

- **Default: keep everything.** There is no age- or count-based expiry, because
  the overlay can't know which lockfiles refer to an artifact.
- **Withdrawal** is for leaked secrets, legal problems and malicious code. Stop
  selecting the release first; a selected one can't be withdrawn.
- A withdrawn path is never reused. A fixed release gets a new version.
- A vulnerable release is normally *not* withdrawn. Stop selecting it instead.

**What is said publicly must be safe to publish.** A category is required and a
note is optional. The note must not say what was leaked, describe how to exploit
something, or name people, customers or internal systems. "Use 1.2401 or later"
is fine; "contained the deploy key for host X" is not. The tool shows the exact
public text, and only goes on if that is repeated as an argument. A withdrawal can be
reworded later, but not undone. Details belong in the owner's private
records, never in the catalog, since old catalogs can be copied too.

Withdrawal stops the overlay serving the bytes, but it isn't a recall:

- Fastly locations that haven't seen the new catalog still serve them.
- Copies can remain in caches and with clients.
- With redirect delivery, the origin URL still works.

- Another path can have the same bytes. The tool lists those, and only goes on if
  the operator names each of them.

So after withdrawing, delete the bytes from the backend and purge caches. An object can
also belong to another artifact, maybe by another backend name, so only delete what the
tool says is no longer used. Treat a
leaked secret as compromised and replace it, whatever happens to the archive.

The catalog has the same access policy as the rest of the overlay. If
authentication is added, it must cover historical paths, `.sha256`, `CHECKSUMS`
and metadata. Before promoting to a public overlay, check the *whole* record,
since `object` and provenance can name internal systems.

## 9. Publishing

1. Read the current catalog and manifest, and note both generations.
2. Upload the artifact, then download it and verify its SHA-256. Do the same for
   its metadata document.
3. Validate the new catalog against the current one, and the new manifest against
   the new catalog.
4. Write the header `catalog_<N+1>` and its parts, and read them back.
   Then write the [module index](METACPAN-API.md#7-module-index) `modules_<N+1>`, if enough is known.
5. Check that `catalog` is still N, then switch it to N+1.
6. Wait for it to propagate (section 9.2).
7. Write the manifest generation. Check that `active` is still the one from step
   1, then switch it.

For step 3, the tool can make the new catalog itself: the current one, and each release in
the new manifest that it doesn't have. What it has already is only compared. A backend
name that means another place in the manifest than in the catalog is refused, and if only its
options differ, those in the catalog apply. This also repairs a manifest that was activated without
its catalog.

Step 2 checks the bytes where the overlay will get them: at the catalog's locations, and
in `legacy` mode also at the manifest's own. Step 6 also applies to a catalog that is
published alone, and is repeated after an interruption. A manifest published alone
waits too if it selects something that the previous catalog doesn't have.

A generation name must not end in `.parts` or look like a part of another generation,
since their keys would be the same.

**Rollback** switches `active` only, and is validated like any other activation. A
generation that selects a withdrawn release is rejected; publish a new generation
based on it instead, without that release. The catalog never goes back. If one is
bad, publish a corrected N+1 that keeps every record and tombstone.

**Moving storage:** copy the bytes, verify them at the new location, link a new
Fastly backend, publish a catalog with the new backend and locators, wait for propagation, and only then retire the old
storage, except objects that other artifacts still use, which the tool lists. If the old backend is no longer used, list it in `retired_backends`. Old manifests need no change.

### 9.1 One publisher at a time

Two publishers starting from catalog N would each add a record, and the later
switch would lose the other's. Creating the header `catalog_<N+1>` first claims the
number, which stops the second publisher. But Fastly doesn't document that, and nothing
like it protects `active`: the checks in steps 5 and 7 can't rule out a change just
after them.

**Each overlay therefore has one serialized publisher.** All changes, including
withdrawals and rollbacks, go through it: for example a GitHub Actions workflow
with a `concurrency` group and `cancel-in-progress: false`, or one person's
machine. UPT documents this and doesn't claim to lock out other machines.

These checks catch mistakes, but don't replace serialization:

- A publisher whose starting catalog or manifest is no longer current stops, and
  starts again from step 1. It never merges or overwrites.
- `catalog_<N+1>` is *created*, not upserted. If the key exists, another publisher
  is running or was interrupted, so stop. Continuing must be asked for (`--resume`),
  and only works with exactly the same content.
- After the switch, read the catalog back and validate it against N again.

**Interrupted publication:**

| Stopped after | State | Recovery |
|---|---|---|
| 2 | Unreferenced files in the backend | Run again; identical bytes are accepted, others rejected |
| 4 | `catalog_<N+1>` exists, maybe incomplete, not in use | Once no publisher is running: resume with the same content, or discard it and start again |
| 5 or 6 | Artifact available, not indexed | Resume, which repeats step 6 |
| 7, before the switch | Unused manifest generation, maybe incomplete | Resume with the same content, or delete it by hand |

During a publication, both catalogs, all manifest generations and any new one must fit in
the Config Store together, so the validator counts the entries that this takes, out of 500. If they
don't fit before the first catalog, make the backfill first: old generations can then be
deleted once there is a copy of them.

Delete catalog N only after N+1 has propagated, and `modules_<N>` only if there is a
`modules_<N+1>`. Keep a private backup of every
catalog, as Fastly keeps no history of a Config Store.

### 9.2 Propagation

The two pointers can reach each Fastly location at different times and in either
order. Seeing a new path at one location doesn't show that every location has it.
Waiting makes the states below rare, but correctness doesn't depend on it:

| A location has | Clients see |
|---|---|
| Old catalog, old manifest | The previous state |
| New catalog, old manifest | Old index; new paths already work |
| Old catalog, new manifest | New index; a **503** with `Retry-After` for a new artifact, never a 404 or other bytes |
| New `catalog` pointer, parts not there yet | 503 for `LOCAL` archives |
| Old catalog after a withdrawal | The withdrawn artifact, until the new catalog arrives |
| Old catalog after a storage move | The old location, which is why it is retired last |

A client can also reach two locations during one install, and get the index from
one and the archive from the other. That gives the same cases. A location with
both old generations answers 404 for a path that another location's index lists;
`no-store` keeps that from lasting.

Wait a fixed, configurable time in step 6, proposed as 5 minutes, and then check
the new path. The check finds mistakes; it isn't a global readiness guarantee.

### 9.3 Migration and backfill

For an existing overlay:

1. Set `catalog_mode` to `legacy`, and wait for propagation. The old build ignores
   it.
2. Deploy the new build. Check that active archives and `CHECKSUMS` still work.
3. Backfill and publish catalog 1 as described below, and wait for propagation. It
   isn't used yet, so the tool checks it: every release in the active manifest is
   listed, and every artifact can be fetched and has the right digest.
4. Update `catalog_mode` to `required`, and wait for propagation. Locations that
   haven't seen it yet still serve the same bytes from the manifest.
5. Check active and historical archives, `.sha256` and `CHECKSUMS`, which must have the
   same digest.
6. Only now allow withdrawals and storage moves.

The tool does steps 1, 3 and 4 with 5, one each time it is run. Before step 4 it
fetches every artifact again, waits, and checks that step 2 was done: only a build that knows the
catalog answers an unknown `LOCAL` path with `no-store`.

Until step 6, setting `legacy` again undoes the migration safely. After the first
withdrawal or storage move, problems are fixed by publishing a corrected catalog.

A new overlay starts with `required` and a catalog 1 with the releases of its first
manifest, if any, and never uses `legacy`. The tool writes `active` last, so nothing is
served before the rest is there. The Viceroy example uses `required` too.

The first catalog is the union of the releases in all manifest generations
still in the Config Store. Check each against its backend. If two generations have
different digests for a path, or different namespaces, stop and resolve it by
hand. If they only have different locations for the same bytes, the active generation
decides, or else the newest that has the release; verification shows whether that is
right. Also stop if a release needs a backend that has since got another
`base_url`: its old location needs a new name.

A generation that can't be read stops the backfill too, as it may be the only record
of a release. Leaving it out must be asked for.

### 9.4 Website

The homepage keeps showing active releases only. History belongs on the planned
`/distributions/{name}` page and API, marked as historical or withdrawn.

## 10. Tests

- Core: every row of the table in section 5, `+` and `%2B`, `CHECKSUMS`, and each
  rule in section 4.1.
- Viceroy, end to end: publish 0.01, then 0.02, then remove the distribution, then
  roll back. After each step, both paths return their original bytes.
- **Rollback after withdrawal:** replace 1.0 with 1.1, withdraw 1.0, and activate
  the manifest that selects 1.0. Validation rejects it. If it is forced, the
  archive and its `.sha256` are 410s, and `CHECKSUMS` leaves it out.
- **Rollback after a storage move:** move an artifact, retire the old backend, and
  roll back to a manifest with the old locator. The original bytes are served
  from the new location.
- **Unavailable catalog:** with a missing part, wrong digest or invalid JSON, all
  `LOCAL` archives and `CHECKSUMS` are 503s, while the index and public archives
  work.
- **Deleted pointer after a withdrawal:** withdraw 1.0, select a manifest that
  lists 1.0 with its old locator, and delete `catalog`. The archive, its
  `.sha256`, all other `LOCAL` archives and `CHECKSUMS` are 503s, and no request
  reaches the manifest's locator. The same with `catalog_mode` also deleted or
  set to an unknown value. Switching `active` changes none of this. With only
  `catalog_mode` deleted, 1.0 is still a 410 and other archives still work.
- **Migration:** each step in section 9.3, including `legacy` with a catalog present,
  and undoing step 4. The tool refuses `legacy` after a withdrawal or a move.
- **Propagation:** each row of the table in section 9.2 that Viceroy can reproduce
  with mismatched pointers and parts.
- **Publishing:** two publishers starting from N, where the second stops; a stale
  manifest generation; and an interruption after each step, then recovery.
- **Namespace:** the validator rejects a change in the manifest or the catalog, and
  a rollback to a manifest with another namespace; the server answers 503.
- On Fastly: creating a key that exists, and observed propagation times.
- `cpanm --verify` with explicit historical URLs: a `LOCAL` one passes, and a public
  one deleted from CPAN fails as documented. Upstream `CHECKSUMS` is unchanged.
- Carton: install from a snapshot that pins a superseded and a removed `LOCAL`
  release; confirm that a withdrawn one fails instead of being substituted.
- Carton: a snapshot that pins a public release deleted from CPAN.

## 11. Follow-up issues

1. **Catalog in core**: types, validation, transition checks, routing,
   `CHECKSUMS`.
2. **Compute adapter**: `catalog_mode`; load the catalog for `LOCAL` paths; 410 and
   503 responses; Viceroy tests. Depends on 1.
3. **Migration, backfill, validation and serialized publishing tool**, first as an example
   program like `archive-metadata`. Depends on 1.
4. **Client tests** with cpanm and Carton. Depends on 2.
5. **Release metadata documents**: schema and generation. Depends on 1; needed by
   the historical part of #18.
6. **UPT**: publish, withdraw and promote with the catalog (in `rust-upt`).
7. **Sharded HTTP catalog**, only when needed.

Items 1 to 3 fix the lockfile problem.

## 12. Decisions

Agreed in review of [#19](https://github.com/uperl/rust-cpan-overlay/pull/19):

- A separate, append-only catalog.
- Everything is kept by default; only explicit withdrawal removes an artifact.
- `CHECKSUMS` lists historical artifacts.
- The catalog starts in the Config Store.
- Withdrawal reasons are public, and must be safe to publish.

Added in response to that review:

- The catalog is authoritative for location and withdrawal, also for active
  releases, and `LOCAL` archives are 503s without it.
- The namespace is fixed after the first publication.
- One serialized publisher for each overlay.
- `catalog_mode` is explicit, and anything but `legacy` requires the catalog.
