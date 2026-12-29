# Historical artifacts — Design Proposal

**Issue:** [#3](https://github.com/uperl/rust-cpan-overlay/issues/3)  
**Status:** Proposal, nothing here is implemented  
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
| Answers | Which releases does the index select? | Which bytes belong to this path? |
| Changes | Freely | Records are added, or withdrawn; never changed otherwise |
| Config Store pointer | `active` | `catalog` |
| Rollback | Select an older generation | **Not rolled back with the manifest** |
| Read | Every request | Only for `LOCAL` paths not in the manifest, and `CHECKSUMS` |

The separate pointer is the central decision. A history list inside the manifest
would be simpler, but a rollback would also roll back the history, every
generation would carry a copy of it, and every request would parse it.

The manifest schema doesn't change. Builds without this feature ignore the new
keys, so the catalog can be published before or after deploying the new build.

## 3. Observed behavior

Checked on 2026-12-29 unless noted.

**Public history.** Four releases with MetaCPAN status `backpan` (two each of
`File-Which` and `Moose`):

| Mirror | Result |
|---|---|
| `cpan.metacpan.org` | 200 for all four |
| `backpan.perl.org` | 200 for all four |
| `www.cpan.org` | 404 for all four |

None of the four is listed in its author's current `CHECKSUMS`.

**Clients** (from their source, not from test runs):

- `cpanm --verify` fails if the archive isn't listed in `CHECKSUMS`. A
  historical `LOCAL` archive must therefore be listed, unlike on PAUSE.
- Carton 1.0.35 with a custom mirror passes that mirror, then the default CPAN
  mirror, then `backpan.perl.org`. After an overlay failure it asks public
  mirrors for the same path. The reserved `LOCAL` namespace is what stops that
  finding other bytes. An overlay with a *real* PAUSE ID as its namespace
  doesn't have this protection.

**Platform.**

- [Fastly](https://docs.fastly.com/products/compute-resource-limits) documents
  500 entries per Config Store and 8,000 characters per value. Trial accounts
  may have lower limits.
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
      "withdrawn": {"date": "2026-12-01", "reason": "Contained a private key"}
    }
  ]
}
```

- `md5`, `md5_ungz` and `sha256_ungz` are optional, as in the manifest.
- The catalog has its own `backends`, so removing a backend from the manifest
  doesn't break old artifacts. The Fastly backend must stay linked.
- `backend` and `object` say where the bytes are now, and may change when
  storage moves. `path`, `sha256`, `name` and `version` never change.
- `metadata` is optional and refers to a release document (section 7), so
  provenance doesn't take up catalog space.

### 4.1 Rules

1. **Superset.** Every release in an activated manifest is already in the
   catalog. Removing or replacing a release then needs no catalog change.
2. **One digest per path, forever.** This includes withdrawn paths.
3. **Records are never deleted.** Withdrawal leaves a tombstone.

A validator compares the old catalog, the new catalog and the manifest, and
rejects a violation before publication. The server can't enforce history, since
it sees only the current catalog.

## 5. Serving

For a `LOCAL` path:

| Case | Response |
|---|---|
| In the active manifest | As today; the catalog isn't read |
| In the catalog | The artifact, from the catalog's backend |
| Withdrawn | 410, with the reason; the same for `.sha256` |
| In neither | 404 |
| Backend can't supply it | 502, as today |
| Catalog configured but unreadable or invalid | 503, not 404 |
| No `catalog` key | As today |

- No case falls back to upstream.
- `<path>.sha256` works for historical artifacts.
- `CHECKSUMS` lists the union of manifest and catalog, without withdrawn
  artifacts. If the catalog is unreadable it is a 503, since a partial file
  would make `cpanm --verify` fail for a misleading reason.
- **The index never depends on the catalog.** A broken catalog doesn't stop
  installs of active releases, except by clients that fetch `CHECKSUMS`.
- If manifest and catalog disagree on a path's digest, `CHECKSUMS` is a 503 and
  the error is logged. Validation should have prevented it.

Digests pin identity, but the server doesn't verify the bytes: a redirect
bypasses it, and a proxied stream has been sent before its digest is known.
Verification belongs in publishing and periodic audits
([#4](https://github.com/uperl/rust-cpan-overlay/issues/4)).

### 5.1 Public paths

Paths outside the overlay namespace are still delegated. Use an upstream that
keeps deleted releases, such as `cpan.metacpan.org`. The overlay doesn't need
its own BackPAN mirror or a fallback for this. With `www.cpan.org` as upstream,
deleted releases are 404s; document this rather than work around it.

Suppressed and replaced upstream releases also stay available, as now.

In a chain, each overlay needs a different namespace. An outer overlay using
`LOCAL` answers for all of `LOCAL`, and hides the inner overlay's artifacts.

## 6. Storage and scale

The catalog uses the same layout as the manifest:

- `catalog`: the catalog generation, e.g. `2026-12-29.1`
- `catalog_<generation>`, or `catalog_<generation>_parts` and
  `catalog_<generation>_0` …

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

- `provides`, with module versions
- prerequisites by phase and relationship, and the required Perl version
- whether prerequisites are `complete`, `dynamic` or `unknown`; unknown is never
  presented as an empty list
- kind, upstream base, patches, source and publication date

A release may be in the catalog without ever having been in a manifest. That
gives #18 its historical-only `LOCAL` releases, and doesn't affect the index.

Enumerating candidates needs `name` and `version`, which are in the catalog.
Finding historical providers of a *module* would need every document, so #18
should define a generated module-to-release index for that.

## 8. Retention and withdrawal

- **Default: keep everything.** There is no age- or count-based expiry, because
  the overlay can't know which lockfiles refer to an artifact.
- **Withdrawal** is for leaked secrets, legal problems and malicious code. It
  needs a reason, which is public. An artifact in the active manifest can't be
  withdrawn.
- Withdrawal stops the overlay serving the bytes. It doesn't delete them from the
  backend or from caches: those are separate steps, in that order.
- A withdrawn path is never reused. A fixed release gets a new version.
- A vulnerable release is normally *not* withdrawn. Stop selecting it instead.

The catalog has the same access policy as the rest of the overlay. If
authentication is added, it must cover historical paths, `.sha256`, `CHECKSUMS`
and metadata. Before promoting to a public overlay, check the *whole* record,
since `object` and provenance can name internal systems.

## 9. Publishing

1. Upload the artifact, then download it and verify its SHA-256.
2. Upload the metadata document, if any.
3. Validate the new catalog against the old one, and the manifest against both.
4. Write the catalog generation, and switch `catalog`.
5. Wait until the new path is served.
6. Write the manifest generation, and switch `active`.

Failure at any step leaves the old index working, with at most some unindexed
artifacts available. Rolling back means switching `active` only. If a catalog
itself is bad, publish a corrected one; going back to an older catalog can hide
artifacts.

**Backfill.** The first catalog is the union of the releases in all manifest
generations still in the Config Store. Check each against its backend. If two
generations have different digests for a path, stop and resolve it by hand.

The homepage keeps showing active releases only. History belongs on the planned
`/distributions/{name}` page and API, marked as historical or withdrawn.

## 10. Tests

- Core: every row of the table in section 5, `+` and `%2B`, `CHECKSUMS` as a
  union, each rule in section 4.1, and conflicting digests.
- Viceroy, end to end: publish 0.01, then 0.02, then remove the distribution, then
  roll back. After each step, both paths return their original bytes.
- `cpanm --verify` with an explicit historical URL.
- Carton: install from a snapshot that pins a superseded and a removed `LOCAL`
  release; confirm that a withdrawn one fails instead of being substituted.
- Carton: a snapshot that pins a public release deleted from CPAN.
- A broken catalog: the index and active artifacts still work.

## 11. Follow-up issues

1. **Catalog in core**: types, validation, transition checks, routing,
   `CHECKSUMS`.
2. **Compute adapter**: load the catalog only when needed; 410 and 503 responses;
   Viceroy tests. Depends on 1.
3. **Backfill and validation tool**, first as an example program like
   `archive-metadata`. Depends on 1.
4. **Client tests** with cpanm and Carton. Depends on 2.
5. **Release metadata documents**: schema and generation. Depends on 1; needed by
   the historical part of #18.
6. **UPT**: publish, withdraw and promote with the catalog (in `rust-upt`).
7. **Sharded HTTP catalog**, only when needed.

Items 1 to 3 fix the lockfile problem.

## 12. Decisions needed

| Question | Proposed answer |
|---|---|
| Is a withdrawn artifact's reason public? | Yes; it is served in the 410 |
| Should `CHECKSUMS` list historical artifacts? | Yes; `cpanm --verify` needs it |
| Is keeping everything by default acceptable? | Yes; only explicit withdrawal |
| Start in the Config Store, or with HTTP shards? | Config Store |
