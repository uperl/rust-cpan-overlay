# MetaCPAN-compatible API — Design Proposal

**Issues:** [#18](https://github.com/uperl/rust-cpan-overlay/issues/18), and the module index of [#24](https://github.com/uperl/rust-cpan-overlay/issues/24)  
**Status:** Accepted; implemented are steps 1 to 3 of section 12  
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
5. **Private names stay here.** MetaCPAN is never asked about a name that the overlay knows
   to be private, even if the release that had it is long gone.
6. **Never guess.** What can't be answered completely is an error, and never a 404. A 404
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
  the highest version with status `cpan` follows.
- Releases that are only on BackPAN are found only with `==`: `Try::Tiny` `>=0.25,<0.32` is a
  404, though 0.31 exists. `dev=1` doesn't change that.
- `==` also finds developer releases, with or without `dev=1`.
- `version` in the answer is the version of the *release*. `HTTP::Request::Common` `==6.00`
  gives HTTP-Message 6.02, whose module still has version 6.00. So the answer doesn't say
  which module version was found.
- A URL with `version===1.0` arrives as `=1.0`, which the server takes for `==1.0`.
- An invalid version is a 400.
- One answer took 0.3 to 1.6 seconds, and is marked `cache-control: private`.

**A nested `file/_search`** returns the version of the module itself. With `collapse`, one query
gives the best release of *each* distribution that has the module: for
`HTTP::Request::Common`, those are HTTP-Message, libwww-perl, Apache-Test and mod_perl. It took
2 to 3.5 seconds. Each hit is a complete file document, the same as `module/{module}` returns.

**`module/{module}` and `release/{distribution}`** only find releases with status `latest`, while
`download_url` falls back to `cpan`. `module/{module}` also finds documentation of that name. So on
MetaCPAN itself, they can disagree with `download_url`.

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
- **Gone:** a module that the merged index lacks because of the overlay. It is in `removes`
  of an active patched release, or belongs to a suppressed distribution, and no `LOCAL` release
  provides it.
- **History:** `LOCAL` releases in the catalog that aren't active or withdrawn.
- **Private:** a name that only the overlay has. Section 5.5 says how it knows.

### 5.2 `download_url/{module}`

**Is MetaCPAN a source at all?** Not for a module that

- an active `LOCAL` release provides: the index has given it to the overlay, whichever public
  distributions have it too
- is gone, also if *another* public distribution once had it
- is private

For any other, MetaCPAN's candidates count, except those of covered distributions.

**Which release?** The first of these rules that applies:

1. **`dev=1`:** the highest version of all candidates: the active `LOCAL` release, the history
   and MetaCPAN's. Being active is no advantage here. This is the one exception to "active first".
2. **The active release**, if its version fits: the `LOCAL` one, or the public one with status
   `latest`.
3. **The highest version** among MetaCPAN's candidates and, if a version was asked for, in the
   history.
4. Otherwise, 404.

A query without a version has to agree with the index about whether there is such a module. So
without a version, the history only counts with `dev=1`, and only if the active `LOCAL`
release or MetaCPAN has the module too. A module that is gone, or that only the history has, is
a 404.

"Highest" is about the version *of the module*. If those are equal, a `LOCAL` release wins over a
public one, the active one over the history, and then the higher release version. Between public
ones, MetaCPAN's order decides, so that all queries give the same.

**Examples.** Public Foo-Bar 1.24 and 1.25; `LOCAL` 1.2401 and 1.2402. All have `Foo::Bar`, with
the version of the release:

| `Foo::Bar` | Plain | `<1.2402` | `==1.24` | `>=1.25` |
|---|---|---|---|---|
| Patched, 1.2402 active | 1.2402 | 1.2401 | 404 | 404 |
| Not patched any more, public 1.25 active | 1.25 | 1.2401 | 1.24 | 1.25 |
| Suppressed, `LOCAL` releases in the history | 404 | 1.2401 | 404 | 404 |

The 404s in the first row are deliberate. A patch says that the public release
isn't good enough here, so finding it by version would undo the patch without anyone noticing.
Whoever wants the original can name it: `release/AUTHOR/Foo-Bar-1.24`.

`Foo::Legacy` is in public Foo-Bar 1.24 and `LOCAL` 1.2401, each time with the version of the
release. `LOCAL` 1.2402 has it in `removes`, and public 1.25 doesn't have it. Another public
distribution, Old-Foo, has version 0.9 of it:

| `Foo::Legacy` | Plain | `dev=1` | `>=1.0` | `==0.9` |
|---|---|---|---|---|
| 1.2402 active, and no other distribution in the index has it: gone | 404 | 404 | 1.2401 | 404 |
| Not patched any more, and the index has Old-Foo for it | Old-Foo | 1.2401 | 1.2401 | Old-Foo |
| Not patched any more, and the index doesn't have it: private (section 5.5) | 404 | 404 | 1.2401 | 404 |

So an older `LOCAL` release can still be found by a version of a module that was removed later,
as after a suppression. If that must not happen, the release has to be withdrawn.

`dev=1`, with `LOCAL` 1.0 active, and 0.9 and 1.1_01 in the history:

| `Foo::Bar` | Plain | `dev=1` | `>=1.0` | `>=1.0`, `dev=1` | `==1.1_01` |
|---|---|---|---|---|---|
| Personal, or patched | 1.0 | 1.1_01 | 1.0 | 1.1_01 | 1.1_01 |
| Not active any more, but public, with 1.2 `latest` and 1.3_01 | 1.2 | 1.3_01 | 1.2 | 1.3_01 | 1.1_01 |
| Not active any more, and private | 404 | 404 | 1.0 | 1.1_01 | 1.1_01 |

The version that counts is the module's, also when the release's says the opposite. Public
Foo-Bar 3.0 is `latest`, and has `Foo::Bar::Util` 1.1. `LOCAL` Foo-Bar 2.5 is in the history, and
has `Foo::Bar::Util` 1.2:

| `Foo::Bar::Util` | Plain | `dev=1` | `>=1.0` | `>=1.0`, `dev=1` | `>=1.2` |
|---|---|---|---|---|---|
| Public 3.0 active | 3.0 | `LOCAL` 2.5 | 3.0 | `LOCAL` 2.5 | `LOCAL` 2.5 |

With `dev=1`, an older stable release can win as well, if somebody went back to a lower version.
MetaCPAN does the same.

**Which releases are eligible?**

| Query | Public, by MetaCPAN's status | `LOCAL` |
|---|---|---|
| Plain | `latest`, `cpan`; no developer releases | The active one |
| Range | The same | The active one, and the history without developer releases |
| `dev=1`, plain or with a range | `latest`, `cpan`; with developer releases | The active one, and the history |
| Exact (`==`) | `latest`, `cpan`, `backpan`; with developer releases | The active one, and the history |

- That is MetaCPAN's own rule. So a range doesn't promise the highest version that ever existed:
  one that is only on BackPAN isn't considered. `upt project` needs another query for
  that (section 10).
- The history has no BackPAN: what isn't withdrawn can be downloaded.
- A `LOCAL` developer release is one with `_` or `-TRIAL` in its version.

A module without a version (`undef`) counts as 0. Versions are compared as Perl does,
and ranges are parsed by the rules that metadata documents already use, after
undoing the `===` problem. An invalid one is a 400. An empty one and `0` are no version, as on
MetaCPAN. Several clauses are combined before MetaCPAN gets them: it doesn't understand `==` together
with others, and only considers the last of several with the same operator. A parameter that is there
twice is a 400 too, and unknown ones are ignored.

What can't be the name of a module, such as `Foo-Bar`, is a 404, and MetaCPAN isn't asked. `upt` then asks for a
distribution. As on MetaCPAN, `download_url/perl` is about the distribution.

### 5.3 The others

| Query | Answer |
|---|---|
| `download_url/distribution/{distribution}` | The same, with distribution names and versions. MetaCPAN is no source if the distribution is active in the overlay, suppressed or private. |
| `module/{module}` | The release that `download_url/{module}` gives without a version, as a file document |
| `release/{distribution}` | The release that `download_url/distribution/{distribution}` gives without a version, as a release document |
| `release/{author}/{release}` | By identity: `LOCAL` ones from the catalog, and 410 if withdrawn; all others from MetaCPAN, covered or not, but 404 if the distribution is private. |
| `POST release/_search` | Only the two queries for the distribution `perl` that `upt` sends, if that isn't covered. |
| Anything else | 501, with a message that says so |

`module` and `release` share the resolution of `download_url`, and only look different. A client that installs what
`download_url` says, and then asks `module` whether that is current, must not get a 404 or
another release. So `module` and `release` don't use MetaCPAN's endpoints of the same name, which
have other rules. The overlay sends the search of section 5.4 instead, whose hits are the
documents that it needs. `module/{module}` therefore finds modules only, and no documentation.

The documents lack the fields that make them too long for the limit in section 8, and that `upt` doesn't use:
`pod` of files, and `metadata` and `provides` of releases. For Paws, those two are most of 8 MB.

A public file document must have the module, with the version that the search selected, or it is a 502. If
the file has the package more than once, the selected one is put first in `module[]`: `upt` takes the first.

`release/{author}/{release}` has the same document as `release/{distribution}`, but inside of `release`:
`{"release": {…}, "total": 1}`. MetaCPAN does that too.

- If there is no such release, MetaCPAN answers 200, with `"release": null`. The overlay's answer is a 404:
  clients that expect a document can't read the other one.
- Only IDs in capitals are authors. `release/versions/Foo` and the like are other queries, and a 501.
- A `LOCAL` release that isn't active is found too, with the status `cpan`. That needs the catalog, but
  not the module index, and the one in the manifest is also found in legacy mode. If there are several
  archives of the same release, such as a `.zip`, one that isn't withdrawn is preferred, also to one that
  an older manifest still selects.
- The name of a release doesn't always say what the distribution is. If *any* reading of it is private,
  the answer is a 404, and MetaCPAN isn't asked: `Foo-0.6-1` can be of `Foo` or of `Foo-0.6`. Without
  anything like a version, as in `Foo-Bar-latest`, each part may be the name.

The searches for `perl` are compared as a whole, and written anew for MetaCPAN: one lists all releases, and
the other finds one by name or version. The answer has the fields that the client uses. If there is a `LOCAL`
release of `perl`, active or in the history, or `perl` is suppressed, they are a 501: the client expects
everything there is, and the overlay would have to merge that. `release/perl` still follows the rules.
Each release found must have the name or version that was asked for, and `released` or `developer` as its
`maturity`. Otherwise it is a 502, because the client would build another perl, or take it for a stable one.

### 5.4 Asking MetaCPAN

For `download_url`, MetaCPAN usually gets the same query, and its answer is returned
unchanged. These cases need a search as well:

- Its answer is covered. Another distribution may also have the module.
- The history has a candidate, and MetaCPAN's answer
  - isn't `latest`, or
  - is `latest`, but the query has `dev=1`. Being active is no advantage then.

  Comparing them needs the version of the module, and the answer only has that of the release.

The search gives the best release of each distribution. For `module` and `release`, it is the only
query. The overlay then drops the covered ones itself. It doesn't put them in the query, because
that would tell MetaCPAN what is patched and suppressed here.

The search has to have the same meaning as `download_url`: the same rules for status, developer
releases, `indexed` and `authorized`, and the same order. If there are more distributions than fit
in one answer, that is an error, because the right one could be missing. For a distribution, the
same search goes to `release/_search`, and can only have one hit.

The documents of modules have no checksums. MetaCPAN looks them up by the name of the release, and so
does the overlay, by author and name, if a search has chosen another release than MetaCPAN's own answer.

So one request needs at most three queries to MetaCPAN. The overlay writes them itself, from
the parts of the request that it understands. It passes on no client headers, such as
`Authorization`.

### 5.5 Private names

An overlay with access control may have modules and distributions whose *names* are nobody else's
business. An active one is never asked about anyway. The others need a rule, because the history
outlives the manifest that said what they are.

**A name is private if a `LOCAL` release has it, and the public index doesn't.** In detail:

| Name | Private, if the overlay's upstream index doesn't have it |
|---|---|
| Module, in any `LOCAL` release, active or not, withdrawn or not | Yes. A patch can add private modules too. |
| Distribution with only personal releases | Yes |
| Distribution with a patched release | No. A patch has a public original, even if that is gone from the index. |

- The kind of each release is in the module index (section 7), so no old manifest is needed.
- What was private and is later published on CPAN gets into the upstream index, and is public
  from then on. Nothing has to be configured.
- For a distribution, the index only has file names. One counts if it leaves no doubt: `Foo-0.6-1`
  can be a release of `Foo` or of `Foo-0.6`, so it makes neither of them public.
- Module and distribution names are checked together, with `::` and `-` as the same. After a
  404 for a module, `upt` asks for a distribution, and that may be the same private name.
- The answer for a private name comes from the catalog alone, whatever version was asked for.
- If the module index is missing, the overlay can't tell. Then it doesn't ask MetaCPAN at all, and
  answers 503.

This errs on the side of silence. If a patched release has a module that CPAN has dropped from
its index, `==` no longer finds the old public release.

**What it can't do:** recognize a name that no `LOCAL` release ever had, such as a typing error, or a
module that isn't published yet. Those are sent. Versions asked for a public module are sent too. A
list of private prefixes in the manifest could close the first gap, and is best decided together with
access control.

### 5.6 One difference from the index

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
  "download_url": "https://cpan.example.com/authors/id/L/LO/LOCAL/Foo-Bar-1.2402.tar.gz",
  "release": "Foo-Bar-1.2402",
  "status": "latest",
  "version": "1.2402"
}
```

- `status` is `latest` for an active release, and `cpan` for one in the history.
- `date` is the `mtime`, and `checksum_md5` the `md5`. They are left out if unknown.
- `author` is the namespace, `LOCAL`, where MetaCPAN has an author.
- A `LOCAL` archive is only an answer if it can be downloaded, by the same check as for its URL. The
  manifest can be older or newer than the catalog. If the chosen release was withdrawn, that is a 410, and no other
  release takes its place. If the catalog lacks it, or has other bytes for it, that is a 503.
- Every answer has `release`, `version`, `distribution`, `status` and an HTTP(S) `download_url`. A few old
  releases on MetaCPAN don't, and are a 502. The date and checksums can be missing, but not wrong.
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

- `release/{distribution}` has them too, so that both queries give the same document. Nothing else
  reads a metadata document, in particular not `download_url` and `module`.
- `dependency` has the version ranges as they are in the document, and also the required version of
  Perl, as the module `perl`. Like MetaCPAN's, it doesn't have those of optional features.
- The overlay reads the document itself, also if clients are redirected to the archives. So its
  [backend](HISTORICAL-ARTIFACTS.md#7-release-metadata) must be linked to the Fastly service, and allow
  the redirects that this needs. The publishing tool checks documents by the same rules.
- A document that can't be read, or isn't the one in the catalog, is an error, and not `unknown`.

## 7. Module index

The history needs to know which modules each release provides, with their versions, and whether
it is personal or patched. The catalog doesn't say, and the manifests that did may be gone.

```json
{
  "modules_version": 1,
  "patched": {
    "Foo-Bar-1.2401.tar.gz": {
      "sha256": "2c26b46b68ffc68ff99b453c1d30413413422d706483bfa0f98a5e886266e7ae",
      "provides": {"Foo::Bar": "1.2401", "Foo::Bar::Util": null}
    }
  },
  "personal": {
    "Personal-Tools-0.01.tar.gz": {
      "sha256": "fcde2b2edba56bf408601fb721fe9b5c338d10ee429ea04fae5511b68fbf8fb9",
      "provides": {"Personal::Tools": "0.01"}
    }
  }
}
```

A release with a published metadata document also has the SHA-256 of that, as `metadata`. This says
that they were compared, and agree.

It is stored like the catalog: `modules_<N>` is a header with the first part, the number of parts
and the SHA-256, and `modules_<N>_<i>` are the parts, for catalog N.

- **Written before the switch to catalog N**, so one pointer selects both. A catalog that
  has none can get one later without a new generation, with `catalog index`. The header is written
  last, so that there is none while it is incomplete. A correction is written to other parts, and
  then the header changes: the old index may be the only record of some release, so it stays until
  the new one is complete.
- **Never in the way.** Archives don't need it, so if it can't be written, or doesn't fit into the
  Config Store, the catalog is published without it, with a warning. Otherwise it could delay a
  withdrawal. A new overlay can also be set up without it.
- **Separate keys, not part of the catalog.** Archive requests don't read it. Older builds
  ignore it, and it is safe for them to do so. A new field in the catalog's header would make
  them answer 503.
- **Made by `catalog publish`** and the other publishing commands. Nothing has to be uploaded, so
  an ordinary update still needs only a manifest. The first of these that has a release counts: a
  metadata document that is published with this catalog, the new manifest, the active one, earlier
  indexes from the newest on, and the other manifests in the Config Store.
- **Complete or absent.** It has every release in the catalog. If the tool doesn't know
  what one provides, or its kind, it says which, publishes the catalog without an index, and
  accepts an older manifest or a metadata document that knows.
- **It can be corrected**, unlike a metadata document, and a correction lasts, because the index
  comes before manifests that aren't active. A document that contradicts the new or active manifest
  is refused when it is published. So is a manifest, new or old, that says something else about a
  release than what is known, if its published document doesn't agree or can't be read. Documents
  of releases that stay the same can't stop a withdrawal. `catalog index` compares all of them.
- **Not made from what may be wrong.** Version 0.4.0 doesn't compare documents with manifests. So
  a new index only repeats what the active manifest or an earlier index says about a release with a
  document, if the latest index that has it says the same, and was compared with this document.
  Otherwise the document is read, and counts. If it can't be read, the catalog is published
  without an index.
- **A reader has to check that it fits** the catalog, with the same releases, and the same SHA-256 of
  each archive and document. The publishing tool of 0.4.0 doesn't know the index, and could leave one behind when it
  discards a catalog, and then use the number for other archives. For the same reason, an earlier
  index only counts for an archive with the same SHA-256.
- **Withdrawn releases stay in it**, only so that their names stay private. The catalog says that
  they are withdrawn, and they are never an answer.

**Size:** the 11 releases with 27 packages of a real overlay take about 2 kB, or 180 bytes for
each release, of which the SHA-256 is almost half. 700 releases, the most that a catalog is meant
for, would take about 126 kB, or 16 values and a header, and twice that while it is corrected.
A metadata document adds 78 bytes to its release.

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
| MetaCPAN is needed, and fails, times out, or answers something unexpected or more than 1 MiB | 502 |
| The metadata document of a `LOCAL` release can't be read, has the wrong SHA-256, or is longer than 1 MiB | 502, for release documents only |
| The chosen `LOCAL` release was withdrawn | 410 |
| The catalog is required and unavailable, for any `LOCAL` release, or it doesn't match the manifest | 503 |
| Legacy mode, and the active `LOCAL` release isn't the answer, or by name, no release in the manifest is | 503 |
| There is no module index, and neither the active `LOCAL` release nor the catalog alone gives the answer | 503, and the log says why. MetaCPAN isn't asked. |
| MetaCPAN's search has more distributions than fit in one answer | 502 |
| A search that isn't one of those for `perl`, or `perl` is covered | 501, and 400 if it isn't JSON |
| The merged index can't be built, and there is no last known good one | 503 |

All errors are JSON, like MetaCPAN's: `{"code": 502, "message": "…"}`. None is cached.

For a module that is active in the overlay, gone or private, `download_url` works without
MetaCPAN.

## 9. Limits

- **Backend requests:** Fastly allows [32 for each request, and 10 on trial
  accounts](https://docs.fastly.com/products/compute-resource-limits). An answer needs at most
  one for the upstream index, unless it is cached, one for a metadata document, and three for
  MetaCPAN, plus any redirects.
- **CPU:** 50 ms for each request. The merged index is far too large to read every time. What
  the API needs from it is small: the active `LOCAL` packages, the gone ones, the covered
  distributions and the private names. This is stored in the cache whenever the index is built, as
  the suppressed packages are now, separately for each manifest, catalog and module index: those that were
  read, even if others arrive at the same time. If it isn't
  cached, the index is built first, as it is for a mirror client.

  Measured on Fastly on 2026-12-31, with 4 releases in the catalog: 2 to 2.5 ms for `download_url`, 3.4 ms for
  `module` and `release`, and 11 ms for the list of all perls. The request that builds the index took about
  1.65 s, far more than the 50 ms. Fastly allowed that, but doesn't promise to.

  Measured again on 2027-01-02, for `release/{author}/{release}`: 5 ms for a `LOCAL` release with a metadata
  document, which GitHub serves after a redirect, and about 4 ms for a public one. The answer with the document
  took about 0.3 s. A minute in which the index seems to have been built took 2 s.
- **Config Store:** 500 entries, and 100 on trial accounts. During a switch, two module
  indexes need at least 4 entries, or 34 with 700 releases.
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
- What section 5 leaves out is left out here too: covered public releases, and MetaCPAN as a
  whole for modules that are active in the overlay, gone or private.
- **Complete** means every eligible release, not the best one. BackPAN counts here, unlike in
  `download_url`, and each candidate says its status, so that the client can prefer others:

  | Query | Eligible, public and `LOCAL` |
  |---|---|
  | Plain, or a range | `latest`, `cpan`, `backpan`, without developer releases |
  | The same with `dev=1` | With developer releases |
  | Exact (`==`) | With developer releases |

- If the overlay can't get all of MetaCPAN's candidates, that is an error, and not a shorter list.
- Pages must be stable while something is published. An answer names the generation and the
  catalog that it is from, and asking for the next page of another one is an error.

## 11. Tests

- **Core, without a server:** every cell of the tables in sections 5.2, 5.3, 5.5 and 8; module and
  release versions that differ; ranges; ties; `undef`. In particular:
  - a removed module, that another public distribution has or had
  - `dev=1` without a version, for each row of its table
  - `dev=1`, when MetaCPAN's answer is `latest`, and a release in the history has a higher version
    of the module, but a lower one of the distribution
  - a covered release as MetaCPAN's first answer, and another distribution that is eligible:
    `download_url` and `module` must both give that one
  - for every plain case, `module` and `release` give the same release as `download_url`, also
    if MetaCPAN has only a `cpan` release
  - releases that are only on BackPAN, with a plain, exact, ranged and `dev=1` query, each
    through `download_url` and through the search, which must agree
- **Module index:** made from manifests; missing releases; unknown kinds; withdrawn ones; a
  mismatch with a document; interrupted publication; older builds with an index present.
- **End to end with Viceroy**, against a stand-in for MetaCPAN: `upt cpan install` of active,
  patched, suppressed and public modules, twice, so that the second time finds each one current;
  and `upt perl build` up to the download.
- **Privacy:** the stand-in records every request. None may contain
  - the name of a personal module or distribution, active, in the history, or withdrawn, after
    the manifest that had it was deleted; by module, by distribution, by release, and with a
    version that doesn't exist
  - a private module of a patched release
  - the names of covered distributions, unless the client sent them
  - client headers

  A name that was private and is now in the upstream index *is* asked about.
- **By hand:** compare a sample of plain and ranged answers with the real MetaCPAN.

## 12. Steps

1. **Module index** in core and the publishing tool. Closes #24. No new build has to be
   deployed.
2. **Resolution:** first `download_url`, then `release/{distribution}`, `module/{module}`, and the `perl`
   queries. After this, `upt cpan` and `upt perl build` work with the overlay as their API.
   Needs no metadata documents.
3. **One release:** `release/{author}/{release}` with prerequisites. Useful once documents
   are published.
4. **Candidates**, after their queries are agreed in rust-upt#50.

## 13. Decisions

Agreed in the review of [#39](https://github.com/uperl/rust-cpan-overlay/pull/39):

1. **Public releases of a patched distribution aren't found by version**, not even with `==`; only
   by author and name. The same goes for public releases with a module that an active `LOCAL`
   release provides. Allowing `==` would help a dependency that insists on the original version,
   but bypass the patch.
2. **Older `LOCAL` releases of a suppressed distribution count**, if a version was asked for. A
   suppression is about the public ones.
3. **The highest version wins**, after the active release, and the overlay's own if they are equal.
   Always preferring the overlay's would save a query, but could choose a retired patch over
   a newer public release.
4. **The path is `/metacpan/v1/`**, instead of the `/v1/` that #18 mentions.
5. **Everything else is a 501**, and not forwarded. Forwarding would make more of
   MetaCPAN work, such as documentation, but its answers would ignore the overlay.
