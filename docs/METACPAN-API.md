# MetaCPAN-compatible API — Design Proposal

**Issues:** [#18](https://github.com/uperl/rust-cpan-overlay/issues/18), and the module index of [#24](https://github.com/uperl/rust-cpan-overlay/issues/24)  
**Status:** Proposed; nothing is implemented  
**Date:** 2026-12-30

## 1. Problem

A CPAN mirror answers one question: which release has the current version of a module.
Clients that need an exact version or a range ask the MetaCPAN API instead, which doesn't
know this overlay. They miss its private and patched releases, and get releases that it
replaces or suppresses.

The overlay should answer those questions itself, in MetaCPAN's format, so that a client
only needs another base URL. `upt` already has that setting (`cpan.metacpan-base-url`).

## 2. Proposal in brief

1. **Opt in.** A manifest that names a backend for MetaCPAN turns the API on, at
   `/metacpan/v1/`.
2. **Discovery follows the overlay's policy; identity doesn't.** A question such as
   "which release has `Foo::Bar` 1.2?" never finds a public release that the overlay
   replaces or suppresses. A question for one release by author and name does, just as
   its archive can still be downloaded.
3. **The active release comes first**, if it is what was asked for. Then the highest
   version, from the overlay's older releases and MetaCPAN together.
4. **A module index in the Config Store**, next to the catalog, says what each older
   release provides. The publishing tool makes it, so there is nothing to upload.
5. **Never guess.** What can't be answered completely is an error, and never a 404. A 404
   means that there is no such release.

Resolving names doesn't need the [metadata documents](HISTORICAL-ARTIFACTS.md#7-release-metadata).
Only prerequisites do.

## 3. Observed behavior

Observed on 2026-12-30 with public modules, and in the source of `metacpan-api` and `upt`.

**`upt cpan`** (0.1.9) sends three queries, without a version:

| Query | Uses |
|---|---|
| `GET download_url/{module}` | `download_url`, `distribution`, `version`, `release`, `checksum_sha256` |
| `GET release/{distribution}`, after a 404 for the module | the same, with `name` for `release` |
| `GET module/{module}`, to see if a module is current | `release`, and `name` and `version` in `module[]` |

- Only a 404 means "not found". Any other error stops it, which is what we want.
- It verifies `checksum_sha256`, and downloads from whatever `download_url` says.
- Its client keeps successful answers for an hour.

**`upt perl build`** uses the same base URL. It sends `GET release/perl`, and
`POST release/_search` for the distribution `perl`. If the overlay didn't answer
those, setting the base URL in the configuration would break it.

**cpanm** has `fastapi.metacpan.org` built in, so it can't use this API. It keeps using the
mirror.

**MetaCPAN's `download_url`:**

- Without a version, it prefers the release with status `latest`. If a range excludes that,
  the highest version with status `cpan` follows. Releases that are only on BackPAN are found
  only with `==`: `Try::Tiny` `>=0.25,<0.32` is a 404, though 0.31 exists.
- `version` in the answer is the version of the *release*. `HTTP::Request::Common` `==6.00`
  gives HTTP-Message 6.02, whose module still has version 6.00. So the answer doesn't say
  which module version was found.
- A URL with `version===1.0` arrives as `=1.0`, which the server takes for `==1.0`.
- An invalid version is a 400.
- One answer took 0.3 to 1.6 seconds, and is marked `cache-control: private`.

**A nested `file/_search`** can exclude distributions and return the version of the module
itself, in one query with one result.

**Sizes:** `release/{distribution}` was 74 to 81 kB for Try-Tiny, mostly test and
metadata details that `upt` doesn't use.

## 4. Turning it on

```json
"backends": {
  "metacpan": {"type": "http", "base_url": "https://fastapi.metacpan.org/v1"}
},
"metacpan": {"backend": "metacpan"}
```

- Without `metacpan`, the paths below `/metacpan/` are what they are today.
- The backend must be linked to the Fastly service, like any other.
- `site.public_url` becomes required, because answers contain complete URLs of `LOCAL`
  archives. The `Host` header is not used for that, as elsewhere.
- Older builds reject the new field and answer 503, so deploy first.
- With `path_prefix`, the API is below it: `https://cpan.example.com/myprefix/metacpan/v1/`.

`/metacpan/v1/` rather than `/v1/` keeps it apart from the mirror's paths, and from the
overlay's own API at `/api/v1/` ([DESIGN.md](DESIGN.md), section 10).

If the upstream is another overlay, its own API is the right backend. Otherwise public
MetaCPAN doesn't know what that overlay changes.

## 5. Which release is the answer

### 5.1 Terms

- **Active:** what the merged index has. For the overlay's own releases, that depends on
  the policy: an `until-newer` patch is inactive once upstream is newer.
- **Covered:** a public distribution that is suppressed, or replaced by an active patched
  release.
- **History:** `LOCAL` releases in the catalog that aren't active or withdrawn.

### 5.2 `download_url/{module}`

1. If an active `LOCAL` release provides the module, and its version fits, that is the
   answer.
2. Otherwise, the candidates are
   - releases in the history with a version of the module that fits
   - MetaCPAN's answer to the same question, unless its distribution is covered. If an active
     `LOCAL` release provides the module, MetaCPAN isn't asked at all: the index has given the
     module to the overlay, whichever public distributions have it too.

   History only counts if a version was asked for. Without one, the answer has to agree with
   the index.
3. A public release with status `latest` is active, so it comes first. Otherwise the
   highest version *of the module* wins. If they are equal, the overlay's own does.
4. Without a candidate, it is a 404.

| Example: public Foo-Bar 1.24 and 1.25, `LOCAL` 1.24.1 and 1.24.2 | Plain | `<1.24.2` | `==1.24` | `>=1.25` |
|---|---|---|---|---|
| Patched, 1.24.2 active | 1.24.2 | 1.24.1 | 404 | 404 |
| Not patched any more, public 1.25 active | 1.25 | 1.24.1 | 1.24 | 1.25 |
| Suppressed, `LOCAL` releases in the history | 404 | 1.24.1 | 404 | 404 |

The 404s in the first row are deliberate. A patch says that the public release
isn't good enough here, so finding it by version would undo the patch without anyone noticing.
Whoever wants the original can name it: `release/AUTHOR/Foo-Bar-1.24`.

`dev=1` works as on MetaCPAN: developer releases count too, and the highest version wins, also
over the active one. For a `LOCAL` release, that is one with `_` or `-TRIAL` in its version.
Without `dev`, those are only found with `==`, or if they are active.

A module without a version (`undef`) counts as 0. Versions are compared as Perl does,
and ranges are parsed by the rules that metadata documents already use, after
undoing the `===` problem. An invalid one is a 400.

### 5.3 The others

| Query | Answer |
|---|---|
| `download_url/distribution/{distribution}` | The same, with distribution names and versions. Needs only the catalog. |
| `release/{distribution}` | The active `LOCAL` release. 404 if suppressed. Otherwise MetaCPAN's. |
| `module/{module}` | The same for the release that provides the module. |
| `release/{author}/{release}` | By identity: `LOCAL` ones from the catalog, and 410 if withdrawn; all others from MetaCPAN, covered or not. |
| `POST release/_search` | Forwarded if it is only about the distribution `perl`, and that isn't covered. |
| Anything else | 501, with a message that says so |

### 5.4 Asking MetaCPAN

Usually MetaCPAN gets the same `download_url` query, and its answer is returned
unchanged. Two cases need more:

- Its answer is covered. Another distribution may also have the module, so the overlay
  asks again with a search that leaves out covered distributions.
- Its answer isn't `latest`, and the history has a candidate. Comparing them needs the
  module's version, which that search returns too.

So one request needs at most two queries to MetaCPAN. Only the parts of the request that the
overlay understands are passed on, and no client headers, such as `Authorization`.

### 5.5 One difference from the index

Public answers come from MetaCPAN, not from `02packages`. They normally agree, but for a
short time after an upload they may not. Looking every module up in the index would mean
decompressing 23 MB for each request. What the *overlay* changes always applies.

## 6. What an answer looks like

```json
{
  "checksum_md5": "…",
  "checksum_sha256": "…",
  "date": "2026-11-26T00:00:00",
  "distribution": "Foo-Bar",
  "download_url": "https://cpan.example.com/authors/id/L/LO/LOCAL/Foo-Bar-1.24.2.tar.gz",
  "release": "Foo-Bar-1.24.2",
  "status": "latest",
  "version": "1.24.2"
}
```

- `status` is `latest` for an active release, and `cpan` for one in the history.
- `date` is the `mtime`, and `checksum_md5` the `md5`. They are left out if unknown.
- `author` is the namespace, `LOCAL`, where MetaCPAN has an author.
- Public answers keep MetaCPAN's URL. The overlay's upstream may be a mirror that doesn't have
  BackPAN releases, and the checksum is the same wherever the archive comes from.

`release` and `module` answers for `LOCAL` releases have the fields that clients use, and not
those that only MetaCPAN can know, such as test results.

**Prerequisites** are MetaCPAN's `dependency` list, from the metadata document. MetaCPAN has no
way to say that they are unknown, so `LOCAL` releases have one more field:

```json
"x_overlay": {"prerequisites": "unknown"}
```

Its values are `complete`, `dynamic` and `unknown`. With `unknown`, there is no `dependency`
field, so that nobody takes it for an empty list. A release without a document is
`unknown` as well.

## 7. Module index

The history needs to know which modules each release provides, with their versions. The
catalog doesn't say, and the manifests that did may be gone.

```json
{
  "modules_version": 1,
  "releases": {
    "Foo-Bar-1.24.1.tar.gz": {"Foo::Bar": "1.24.1", "Foo::Bar::Util": null}
  }
}
```

It is stored like the catalog: `modules_<N>` is a header with the number of parts and
the SHA-256, and `modules_<N>_0` … are the parts, for catalog N.

- **Written before the switch to catalog N**, so one pointer selects both. A catalog that
  has none can get one later without a new generation.
- **Separate keys, not part of the catalog.** Archive requests don't read it. Older builds
  ignore it, and it is safe for them to do so. A new field in the catalog's header would make
  them answer 503.
- **Made by `catalog publish`** and the other publishing commands, from the previous index, the
  manifests in the Config Store, and the new one. Nothing has to be uploaded, so an ordinary
  update still needs only a manifest.
- **Complete or absent.** It has every release that isn't withdrawn. If the tool doesn't know
  what one provides, it says which, publishes the catalog without an index, and accepts an older
  manifest or a metadata document that knows.
- **It can be corrected**, unlike a metadata document. If a release has both, they must agree.
- A withdrawn release is left out.

**Size:** the 11 releases with 27 packages of a real overlay take 993 bytes, or about 90 for
each release. 700 releases, the most that a catalog is meant for, would take about 63 kB, or 8
values and a header.

Alternatives considered:

| Alternative | Why not |
|---|---|
| Read every metadata document | One backend request each, and there are at most 10 or 32 |
| `provides` in the catalog's records | Every archive request would read it; older builds would answer 503 |
| A generated file on an HTTP backend | One more upload for every update |
| Only the manifests in the Config Store | Every request would parse them all, and none could be deleted |

## 8. Failures

| Situation | Answer |
|---|---|
| MetaCPAN is needed, and fails, times out or answers something unexpected | 502 |
| The catalog is needed and unavailable | 503 |
| A version was asked for, the active release doesn't fit, and there is no module index | 503, and the log says why |
| The merged index can't be built, and there is no last known good one | 503 |

All errors are JSON, like MetaCPAN's: `{"code": 502, "message": "…"}`. None is cached.

For a module that an active `LOCAL` release provides, `download_url` works without MetaCPAN.

## 9. Limits

- **Backend requests:** Fastly allows [32 for each request, and 10 on trial
  accounts](https://docs.fastly.com/products/compute-resource-limits). An answer needs at most
  one for the upstream index, unless it is cached, one for a metadata document, and two for
  MetaCPAN, plus any redirects.
- **CPU:** 50 ms for each request. The merged index is far too large to read every time. What
  the API needs from it is small: the active `LOCAL` packages, the packages that are left
  out, and the covered distributions. This is stored in the cache whenever the index is built, as
  the suppressed packages are now. If it isn't cached, the index is built first, as it is for a
  mirror client.
- **Config Store:** 500 entries, and 100 on trial accounts. During a switch, two module
  indexes need at least 4 entries, or 18 with 700 releases.
- **Load on MetaCPAN:** about as much as if the clients asked it directly. Answers aren't
  cached at first. The overlay says who it is in `User-Agent`, but not whose.

## 10. For `upt project`

[rust-upt#50](https://github.com/uperl/rust-upt/issues/50) needs *all* releases that could satisfy
a requirement, not only the best one. MetaCPAN clients use `_search` for that, which is a
general query language. The overlay should accept a few exact shapes, and answer 501 to
all others.

Those shapes belong to the client's design, so they aren't decided here. What the overlay can do
limits them:

- A list of candidates can have names, versions, dates and checksums, but not prerequisites:
  each would need a document. The client asks for those with `release/{author}/{release}`, for the
  candidates that it looks at.
- Covered public releases are left out, as in section 5.
- Pages must be stable while something is published. An answer names the generation and the
  catalog that it is from, and asking for the next page of another one is an error.

## 11. Tests

- **Core, without a server:** every cell of the tables in sections 5.2, 5.3 and 8; module and
  release versions that differ; ranges; `dev`; ties; `undef`.
- **Module index:** made from manifests; missing releases; withdrawn ones; a mismatch with a
  document; interrupted publication; older builds with an index present.
- **End to end with Viceroy**, against a stand-in for MetaCPAN: `upt cpan install` of active,
  patched, suppressed and public modules, and `upt perl build` up to the download. The
  stand-in records what it was asked, to check that nothing private is sent.
- **By hand:** compare a sample of plain and ranged answers with the real MetaCPAN.

## 12. Steps

1. **Module index** in core and the publishing tool. Closes #24. No new build has to be
   deployed.
2. **Resolution:** `download_url`, `release/{distribution}`, `module/{module}`, and the `perl`
   queries. After this, `upt cpan` and `upt perl build` work with the overlay as their API.
   Needs no metadata documents.
3. **One release:** `release/{author}/{release}` with prerequisites. Useful once documents
   are published.
4. **Candidates**, after their queries are agreed in rust-upt#50.

## 13. Decisions needed

1. **Are public releases of a patched distribution found by version?** The same goes for public
   releases with a module that an active `LOCAL` release provides. Proposed: no, not even
   with `==`; only by author and name. The alternative is to allow `==`, which
   helps a dependency that insists on the original version, but bypasses the patch.
2. **Do older `LOCAL` releases of a suppressed distribution count?** Proposed: yes, if a version
   was asked for. A suppression is about the public ones.
3. **Highest version, or the overlay's own first?** Proposed: the highest. Preferring the
   overlay's would save a query, but could choose a retired patch over a newer public release.
4. **The path** `/metacpan/v1/`, instead of the `/v1/` that #18 mentions.
5. **501 for everything else**, rather than forwarding it. Forwarding would make more of
   MetaCPAN work, such as documentation, but its answers would ignore the overlay.
