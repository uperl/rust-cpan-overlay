//! The MetaCPAN-compatible API: what a request means, what MetaCPAN has to be asked, and
//! the answer. See `docs/METACPAN-API.md`. [`crate::resolve`] has the rules.
//!
//! Nothing here sends anything. The caller does that, with only what is in an [`Ask`]:
//! nothing else from a client's request may get to MetaCPAN.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::Read;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde_json::{Value, json};

use crate::catalog::{self, Catalog};
use crate::manifest::{
    Backends, Manifest, valid_author_id, valid_dist_name, valid_hex, valid_package,
};
use crate::modules::{self, Modules};
use crate::origin_url;
use crate::published::{Lookup, Source};
use crate::redirect::Url;
use crate::release::{self, Prerequisites};
use crate::requirement::Requirement;
use crate::resolve::{
    Answer, Choice, Hit, Name, Names, Overlay, Plan, Query, Release, Status, Unavailable,
};
use crate::version::is_developer;
use crate::{distname, published, sha256_hex};

/// What is escaped in requests: everything but what always means the same.
const ESCAPED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// The most distributions that a search can have. There may be more if it has as many.
const MAX_HITS: usize = 100;

/// What a request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    /// `download_url/{module}` or `download_url/distribution/{distribution}`.
    DownloadUrl(Name),
    /// `module/{module}` or `release/{distribution}`.
    Document(Name),
    /// `release/{author}/{release}`.
    Release {
        author: String,
        /// With its version, like `Foo-Bar-1.0`.
        name: String,
    },
    /// `release/_search`. The body says for what: [`PerlSearch::parse`].
    SearchReleases,
    /// There can't be anything with such a name, so nobody has to be asked.
    NoSuchName,
    /// MetaCPAN may have an answer, but this overlay doesn't.
    Unsupported,
    /// Not a path that is allowed anywhere.
    BadPath,
}

impl Call {
    /// `path` is what follows `/metacpan`, and is escaped.
    pub(crate) fn new(method: &str, path: &str) -> Self {
        let Some(path) = path.strip_prefix("/v1/") else {
            return Call::Unsupported;
        };
        if (method, path) == ("POST", "release/_search") {
            return Call::SearchReleases;
        }
        if method != "GET" && method != "HEAD" {
            return Call::Unsupported;
        }
        let parts: Vec<_> = path.split('/').collect();
        let decode = |s| percent_decode_str(s).decode_utf8().ok();
        let (is_module, is_document, name) = match parts[..] {
            // Others, like `release/versions/Foo`, aren't about one release.
            ["release", author, name] if valid_author_id(author) => {
                return match decode(name).filter(|name| valid_release_name(name)) {
                    Some(name) => Call::Release {
                        author: author.into(),
                        name: name.into_owned(),
                    },
                    None => Call::NoSuchName,
                };
            }
            // These aren't names on MetaCPAN.
            ["module" | "release", "_search" | "_mapping"]
            | ["release", "recent" | "top_uploaders"] => return Call::Unsupported,
            ["download_url", name] => (true, false, name),
            ["download_url", "distribution", name] => (false, false, name),
            ["module", name] => (true, true, name),
            ["release", name] => (false, true, name),
            _ => return Call::Unsupported,
        };
        let Some(name) = decode(name) else {
            return Call::NoSuchName;
        };
        let name = name.into_owned();
        // As on MetaCPAN: there is no such module.
        let is_module = is_module && (is_document || name != "perl");
        let name = match is_module {
            true if valid_package(&name) => Name::Module(name),
            false if valid_dist_name(&name) => Name::Distribution(name),
            _ => return Call::NoSuchName,
        };
        match is_document {
            true => Call::Document(name),
            false => Call::DownloadUrl(name),
        }
    }
}

/// Whether MetaCPAN may have a release with this name. Old ones have all kinds of names.
fn valid_release_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.contains(|c: char| c == '/' || c.is_whitespace() || c.is_control())
}

/// Why there is no answer. The details are for the log, and not for clients.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Failure {
    #[error("not found")]
    NotFound,
    #[error("{0}")]
    BadRequest(String),
    /// The release that the overlay would say was withdrawn. Says why, for clients.
    #[error("{0}")]
    Withdrawn(String),
    #[error("not supported")]
    Unsupported,
    /// Something of the overlay is missing.
    #[error("{0}")]
    Unavailable(String),
    /// MetaCPAN can't be reached, or says something unexpected.
    #[error("MetaCPAN: {0}")]
    MetaCpan(String),
    /// The metadata document of one of the overlay's releases can't be used.
    #[error("metadata document {0}")]
    Metadata(String),
}

impl Failure {
    pub fn status(&self) -> u16 {
        match self {
            Failure::NotFound => 404,
            Failure::BadRequest(_) => 400,
            Failure::Withdrawn(_) => 410,
            Failure::Unsupported => 501,
            Failure::Unavailable(_) => 503,
            Failure::MetaCpan(_) | Failure::Metadata(_) => 502,
        }
    }

    /// Like MetaCPAN's errors.
    pub fn json(&self) -> String {
        let message = match self {
            Failure::NotFound => "Not found",
            Failure::BadRequest(why) | Failure::Withdrawn(why) => why,
            Failure::Unsupported => "This overlay does not support this query",
            Failure::Unavailable(_) => "This overlay cannot answer that right now",
            Failure::MetaCpan(_) => "MetaCPAN is needed for this answer, and did not give one",
            Failure::Metadata(_) => "The metadata document of this release is unavailable",
        };
        json!({"code": self.status(), "message": message}).to_string()
    }
}

impl From<Unavailable> for Failure {
    fn from(why: Unavailable) -> Self {
        Failure::Unavailable(why.to_string())
    }
}

/// A request to MetaCPAN.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    /// With its query string, relative to the backend's `base_url`.
    pub path: String,
    /// The JSON to `POST`. Otherwise this is a `GET`.
    pub body: Option<String>,
}

/// The status and body of MetaCPAN's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub status: u16,
    pub body: String,
}

/// Where a metadata document is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Object<'a> {
    /// The catalog's, and not the manifest's.
    pub backends: &'a Backends,
    pub backend: &'a str,
    pub object: &'a str,
}

impl Object<'_> {
    /// Read the `body` of a metadata document, but not more than one can have.
    pub fn read(body: impl Read) -> Result<String, String> {
        read_at_most(release::MAX_DOCUMENT_LEN as u64, body)
    }
}

/// The longest answer from MetaCPAN that is read. A full search takes less than a quarter.
const MAX_REPLY_LEN: u64 = 1024 * 1024;

impl Reply {
    /// Read the `body` of an answer, but not more than there is reason to.
    pub fn read(status: u16, body: impl Read) -> Result<Self, String> {
        let body = read_at_most(MAX_REPLY_LEN, body)?;
        Ok(Reply { status, body })
    }
}

fn read_at_most(max: u64, body: impl Read) -> Result<String, String> {
    let mut bytes = Vec::new();
    body.take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("can't read the answer: {e}"))?;
    if bytes.len() as u64 > max {
        return Err(format!("the answer has more than {max} bytes"));
    }
    String::from_utf8(bytes).map_err(|e| format!("the answer: {e}"))
}

/// What the overlay's releases are and provide, as far as that can be loaded.
#[derive(Debug, Clone)]
pub struct Stored {
    /// What [`published::load_catalog`] says: legacy mode isn't a missing catalog.
    catalog: Result<Option<Catalog>, String>,
    modules: Option<Modules>,
    /// What is missing, and why.
    pub problems: Vec<String>,
    /// Changes with the catalog and the module index.
    pub id: String,
}

impl Stored {
    /// Load them from a store of settings, given how to read a key.
    pub fn load<E: std::fmt::Display>(get: impl Fn(&str) -> Result<Option<String>, E>) -> Self {
        // Each key is read only once. So the identity is that of what was loaded, even if
        // something is published in the meantime.
        let seen = RefCell::new(BTreeMap::new());
        let get = |key: &str| -> Result<Option<String>, String> {
            let mut seen = seen.borrow_mut();
            let value = seen.entry(key.to_string());
            value
                .or_insert_with(|| get(key).map_err(|e| e.to_string()))
                .clone()
        };
        let read = |key: &str| get(key).ok().flatten();

        let mut problems = Vec::new();
        // The headers have checksums of everything else.
        let mut headers = [None, None];
        let mut modules = None;
        let catalog = published::load_catalog(get);
        match &catalog {
            Ok(None) => problems.push("catalog_mode is legacy".into()),
            Err(why) => problems.push(format!("no catalog: {why}")),
            Ok(Some(catalog)) => {
                let number = read(catalog::POINTER_KEY);
                let number = number.and_then(|n| catalog::parse_number(&n).ok());
                // It was good enough for the catalog.
                let number = number.unwrap_or_default();
                headers[0] = read(&catalog::header_key(number));
                match Modules::load(number, get) {
                    Ok(Some(index)) => {
                        problems.extend(index.check_complete(catalog).err());
                        headers[1] = read(&modules::header_key(number));
                        modules = Some(index);
                    }
                    Ok(None) => problems.push("no module index: there is none".into()),
                    Err(why) => problems.push(format!("no module index: {why}")),
                }
            }
        }
        Stored {
            catalog,
            modules,
            problems,
            id: sha256_hex(json!(headers).to_string().as_bytes())[..16].to_string(),
        }
    }

    #[cfg(test)]
    pub(crate) fn new(catalog: Option<Catalog>, modules: Option<Modules>) -> Self {
        Stored {
            catalog: Ok(catalog),
            modules,
            problems: Vec::new(),
            id: String::new(),
        }
    }

    /// The overlay with this `manifest`.
    pub fn overlay<'a>(&'a self, manifest: &'a Manifest) -> Overlay<'a> {
        let catalog = self.catalog.as_ref().ok().and_then(Option::as_ref);
        Overlay::new(manifest, catalog, self.modules.as_ref())
    }
}

/// What a client wants, with the `query` string of its request. Like MetaCPAN, this
/// ignores parameters that it doesn't know.
pub fn query(name: Name, query: &str) -> Result<Query, Failure> {
    let invalid = |_| Failure::BadRequest("Invalid version parameter".into());
    let (mut version, mut dev) = (None, None);
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        let seen = match &*key {
            "version" => version.replace(value),
            "dev" => dev.replace(value),
            _ => None,
        };
        if seen.is_some() {
            return Err(Failure::BadRequest(format!("Repeated {key} parameter")));
        }
    }
    Ok(Query {
        name,
        requirement: Requirement::from_query(&version.unwrap_or_default()).map_err(invalid)?,
        // What is true in Perl.
        dev: dev.is_some_and(|dev| !matches!(&*dev, "" | "0")),
    })
}

/// The JSON for `download_url`. `names` must be from this manifest and what is stored,
/// and `ask` sends a request to MetaCPAN.
pub fn download_url(
    manifest: &Manifest,
    stored: &Stored,
    names: &Names,
    query: &Query,
    mut ask: impl FnMut(&Ask) -> Result<Reply, String>,
) -> Result<String, Failure> {
    let local = |r: &Release| Ok(local(r, manifest, stored)?.to_string());
    let overlay = stored.overlay(manifest);
    let question = match overlay.plan(names, query)? {
        Plan::Known(None) => return Err(Failure::NotFound),
        Plan::Known(Some(release)) => return local(&release),
        Plan::Ask(question) => question,
    };
    let mut ask = |request: &Ask| ask(request).map_err(Failure::MetaCpan);

    let request = same_query(query);
    let reply = ask(&request)?;
    let first = first_answer(query, &reply)
        .map_err(|why| Failure::MetaCpan(format!("{}: {why}", request.path)))?;
    let answer = first.as_ref().map(|(answer, _)| answer);
    let (choice, hits) = match question.after(answer) {
        Some(choice) => (choice, None),
        None => {
            let reply = ask(&search(query, json!(FILE_FIELDS)))?;
            let (hits, documents) = hits(&reply, &query.name)?;
            (question.choose(&hits), Some(documents))
        }
    };
    let chosen = match (choice, hits) {
        (Choice::NotFound, _) => return Err(Failure::NotFound),
        (Choice::Local(release), _) => return local(&release),
        (Choice::Public(_), None) => None,
        (Choice::Public(i), Some(mut documents)) => Some(documents.swap_remove(i)),
    };
    match (chosen, first) {
        // It is the one of the first answer, which has everything already.
        (None, Some(_)) => Ok(reply.body),
        (Some(d), Some((_, url))) if d["download_url"] == url => Ok(reply.body),
        (Some(document), _) => {
            let request = checksums(&document);
            let reply = ask(&request)?;
            with_checksums(document, &reply)
                .map_err(|why| Failure::MetaCpan(format!("checksums: {why}")))
        }
        (None, None) => Err(Failure::NotFound),
    }
}

/// The JSON for `module/{module}` or `release/{distribution}`: a document about the
/// release that [`download_url`] gives for the same name without a version. MetaCPAN's own
/// answers have other rules. `read` gets a metadata document.
pub fn document(
    manifest: &Manifest,
    stored: &Stored,
    names: &Names,
    name: Name,
    mut ask: impl FnMut(&Ask) -> Result<Reply, String>,
    read: impl Fn(&Object) -> Result<String, String>,
) -> Result<String, Failure> {
    let query = Query {
        name,
        requirement: None,
        dev: false,
    };
    let local = |r: &Release| {
        let document = match &query.name {
            Name::Module(name) => local_file(r, name, manifest, stored)?,
            Name::Distribution(_) => local_release(r, manifest, stored, &read)?,
        };
        Ok(document.to_string())
    };
    let overlay = stored.overlay(manifest);
    let question = match overlay.plan(names, &query)? {
        Plan::Known(None) => return Err(Failure::NotFound),
        Plan::Known(Some(release)) => return local(&release),
        Plan::Ask(question) => question,
    };
    let left_out = match query.name {
        Name::Module(_) => json!(["pod"]),
        Name::Distribution(_) => json!(TOO_LONG),
    };
    let reply = ask(&search(&query, json!({"excludes": left_out})));
    let (hits, mut documents) = hits(&reply.map_err(Failure::MetaCpan)?, &query.name)?;
    match question.choose(&hits) {
        Choice::NotFound => Err(Failure::NotFound),
        Choice::Local(release) => local(&release),
        Choice::Public(i) => {
            let mut document = documents.swap_remove(i);
            if let Name::Module(name) = &query.name {
                put_module_first(&mut document, name, hits[i].version.as_deref())
                    .map_err(|why| Failure::MetaCpan(format!("document of {name}: {why}")))?;
            }
            Ok(document.to_string())
        }
    }
}

/// What a release document doesn't have here, because some would be too long.
const TOO_LONG: [&str; 2] = ["metadata", "provides"];

/// The JSON for `release/{author}/{release}`. This is about one release, and not the best
/// one, so it also finds public ones that the overlay replaces or suppresses.
pub fn release(
    manifest: &Manifest,
    stored: &Stored,
    names: &Names,
    (author, name): (&str, &str),
    mut ask: impl FnMut(&Ask) -> Result<Reply, String>,
    read: impl Fn(&Object) -> Result<String, String>,
) -> Result<String, Failure> {
    let overlay = stored.overlay(manifest);
    let document = if author == manifest.namespace {
        let release = overlay.release(names, name)?.ok_or(Failure::NotFound)?;
        local_release(&release, manifest, stored, &read)?
    } else if overlay.is_private_release(names, name)? {
        return Err(Failure::NotFound);
    } else {
        let request = one_release(author, name, json!({"excludes": TOO_LONG}));
        let reply = ask(&request).map_err(Failure::MetaCpan)?;
        the_release(&reply, author, name)
            .map_err(|why| Failure::MetaCpan(format!("release {author}/{name}: {why}")))?
            .ok_or(Failure::NotFound)?
    };
    // Unlike for `release/{distribution}`, MetaCPAN has this around it.
    Ok(json!({"release": document, "total": 1}).to_string())
}

/// Make sure that this file has the module with the version that was found, and no higher
/// one. A file can have a package more than once, and clients take the first.
fn put_module_first(document: &mut Value, name: &str, version: Option<&str>) -> Result<(), String> {
    let Some(modules) = document["module"].as_array_mut() else {
        return Err("it has no modules".into());
    };
    // As the search does.
    let numified = |m: &Value| m["version_numified"].as_f64().unwrap_or(0.0);
    let mut found: Option<(usize, f64)> = None;
    let mut highest = 0.0_f64;
    for (i, m) in modules.iter().enumerate() {
        if m["name"] != name || m["indexed"] != true || m["authorized"] != true {
            continue;
        }
        highest = highest.max(numified(m));
        if found.is_none() && module_version(m)?.as_deref() == version {
            found = Some((i, numified(m)));
        }
    }
    match found {
        Some((i, v)) if v >= highest => modules[..=i].rotate_right(1),
        Some(_) => return Err(format!("it has a higher version than {version:?}")),
        None => return Err(format!("it doesn't have version {version:?}")),
    }
    Ok(())
}

/// The searches that `upt perl build` and the `perl-build` crate send, and nothing else:
/// this has no general query language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PerlSearch {
    /// Of a version like `5.42.0` or `perl-5.42.0`.
    Find(String),
    List,
}

/// The longest request that can be one of these.
const MAX_SEARCH_LEN: u64 = 4096;
/// The most releases of perl that a client asks for.
const MAX_PERLS: usize = 1000;

impl PerlSearch {
    /// Read the `body` of a search.
    pub fn parse(body: impl Read) -> Result<Self, Failure> {
        let mut bytes = Vec::new();
        let read = body.take(MAX_SEARCH_LEN + 1).read_to_end(&mut bytes);
        if read.is_err() || bytes.len() as u64 > MAX_SEARCH_LEN {
            return Err(Failure::Unsupported);
        }
        let Ok(asked) = serde_json::from_slice::<Value>(&bytes) else {
            return Err(Failure::BadRequest("Invalid JSON".into()));
        };
        let version = &asked["query"]["bool"]["should"][1]["term"]["version"];
        let version = version.as_str().filter(|v| valid_perl(v));
        [
            Some(PerlSearch::List),
            version.map(|v| PerlSearch::Find(v.into())),
        ]
        .into_iter()
        .flatten()
        .find(|search| search.query() == asked)
        .ok_or(Failure::Unsupported)
    }

    /// Whether this release is one that was asked for, by the condition of the query.
    fn check(&self, release: &Value) -> Result<(), String> {
        text(release, "author")?;
        let answer = check(release, "name")?;
        if answer.distribution != "perl" {
            let other = answer.distribution;
            return Err(format!("a hit for the distribution {other:?}"));
        }
        // Clients take anything else for a stable release.
        match text(release, "maturity")?.as_str() {
            "released" | "developer" => {}
            other => return Err(format!("unknown maturity {other:?}")),
        }
        match self {
            PerlSearch::Find(version)
                if release["name"] != perl_name(version) && answer.version != *version =>
            {
                Err(format!("a hit for {}", release["name"]))
            }
            _ => Ok(()),
        }
    }

    /// As clients write it.
    fn query(&self) -> Value {
        let perl = json!({"term": {"distribution": "perl"}});
        let (query, size) = match self {
            PerlSearch::List => (perl, MAX_PERLS),
            PerlSearch::Find(version) => {
                let name = perl_name(version);
                let query = json!({"bool": {
                    "must": [perl],
                    "should": [{"term": {"name": name}}, {"term": {"version": version}}],
                    "minimum_should_match": 1,
                }});
                (query, 5)
            }
        };
        json!({"query": query, "size": size, "sort": [{"date": "desc"}]})
    }
}

/// Of the release with this version.
fn perl_name(version: &str) -> String {
    match version.starts_with("perl-") {
        true => version.to_string(),
        false => format!("perl-{version}"),
    }
}

/// Whether this can be a version of perl, and not something that MetaCPAN shouldn't get.
fn valid_perl(version: &str) -> bool {
    let version = version.strip_prefix("perl-").unwrap_or(version);
    version.len() <= 40
        && version.starts_with(|c: char| c.is_ascii_digit())
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// The JSON for a search of perl. There is none if the overlay has a perl of its own, or
/// suppresses it: the client expects all releases, and would get the wrong ones.
pub fn search_perl(
    manifest: &Manifest,
    stored: &Stored,
    names: &Names,
    search: &PerlSearch,
    mut ask: impl FnMut(&Ask) -> Result<Reply, String>,
) -> Result<String, Failure> {
    let perl = Name::Distribution("perl".into());
    if !stored.overlay(manifest).is_only_public(names, perl)? {
        return Err(Failure::Unsupported);
    }
    let mut body = search.query();
    // What clients use. All of it is a megabyte for a few dozen releases.
    body["_source"] = json!([
        "archive",
        "author",
        "checksum_md5",
        "checksum_sha256",
        "date",
        "distribution",
        "download_url",
        "maturity",
        "name",
        "status",
        "version",
    ]);
    let request = Ask {
        path: "release/_search".into(),
        body: Some(body.to_string()),
    };
    let reply = ask(&request).map_err(Failure::MetaCpan)?;
    let good = found(&reply).and_then(|hits| {
        if hits.len() >= MAX_PERLS {
            return Err(format!("{MAX_PERLS} releases or more"));
        }
        hits.iter()
            .try_for_each(|hit| search.check(&hit["_source"]))
    });
    match good {
        Ok(()) => Ok(reply.body),
        Err(why) => Err(Failure::MetaCpan(format!("{search:?}: {why}"))),
    }
}

/// The answer of `download_url` for a release of the overlay, if its archive can be downloaded. The
/// manifest alone doesn't know that: it can be older or newer than the catalog.
fn local(r: &Release, manifest: &Manifest, stored: &Stored) -> Result<Value, Failure> {
    let unavailable = |why: String| Err(Failure::Unavailable(why));
    match published::lookup(manifest, &Source::new(&stored.catalog), r.path) {
        Lookup::Found(d) if d.sha256 == r.sha256 => {}
        Lookup::Found(_) => return unavailable(format!("{} has another digest", r.path)),
        Lookup::Withdrawn(w) => return Err(Failure::Withdrawn(w.to_string())),
        Lookup::NotFound => return unavailable(format!("{} is not published", r.path)),
        Lookup::Unavailable(why) => return unavailable(why),
    }
    let Some(public_url) = &manifest.site.public_url else {
        return unavailable("the manifest has no site.public_url".into());
    };
    let file = published::file_name(r.path);
    let mut v = json!({
        "checksum_sha256": r.sha256,
        "distribution": r.name,
        "download_url": origin_url(public_url, &format!("authors/id/{}", r.path), None),
        "release": distname::stem(file).unwrap_or(file),
        "status": if r.active { "latest" } else { "cpan" },
        "version": r.version,
    });
    if let Some(md5) = r.md5 {
        v["checksum_md5"] = md5.into();
    }
    if let Some(date) = r.mtime {
        v["date"] = format!("{date}T00:00:00").into();
    }
    Ok(v)
}

/// What files and releases have in common. They only have what clients use, and what is
/// known here.
fn local_document(r: &Release, manifest: &Manifest, stored: &Stored) -> Result<Value, Failure> {
    let mut v = local(r, manifest, stored)?;
    v["author"] = manifest.namespace.as_str().into();
    v["authorized"] = true.into();
    let developer = is_developer(r.version);
    v["maturity"] = if developer { "developer" } else { "released" }.into();
    Ok(v)
}

/// The same release as a file with the module `name`.
fn local_file(
    r: &Release,
    name: &str,
    manifest: &Manifest,
    stored: &Stored,
) -> Result<Value, Failure> {
    let mut v = local_document(r, manifest, stored)?;
    let mut module = json!({"authorized": true, "indexed": true, "name": name});
    if let Some(Some(version)) = r.provides.and_then(|p| p.get(name)) {
        module["version"] = version.as_str().into();
    }
    v["indexed"] = true.into();
    v["module"] = json!([module]);
    // Files don't have them.
    for field in ["checksum_md5", "checksum_sha256"] {
        v.as_object_mut().map(|v| v.remove(field));
    }
    Ok(v)
}

/// The same release as a release document.
fn local_release(
    r: &Release,
    manifest: &Manifest,
    stored: &Stored,
    read: impl Fn(&Object) -> Result<String, String>,
) -> Result<Value, Failure> {
    let mut v = local_document(r, manifest, stored)?;
    v["name"] = v["release"].take();
    v.as_object_mut().map(|v| v.remove("release"));
    v["archive"] = published::file_name(r.path).into();
    let (status, dependency) = match prerequisites(r, stored, read)? {
        Prerequisites::Complete(known) => ("complete", Some(dependency(&known.phases))),
        Prerequisites::Dynamic(known) => ("dynamic", Some(dependency(&known.phases))),
        Prerequisites::Unknown {} => ("unknown", None),
    };
    // Without this, a missing `dependency` would look like there are none.
    v["x_overlay"] = json!({"prerequisites": status});
    if let Some(dependency) = dependency {
        v["dependency"] = dependency;
    }
    Ok(v)
}

/// From the metadata document. They are only unknown if there is none, or if it says so.
fn prerequisites(
    r: &Release,
    stored: &Stored,
    read: impl Fn(&Object) -> Result<String, String>,
) -> Result<Prerequisites, Failure> {
    let catalog = stored.catalog.as_ref().ok().and_then(Option::as_ref);
    let described = catalog.and_then(|catalog| {
        let artifact = catalog.artifact_by_path(r.path)?;
        Some((catalog, artifact, artifact.metadata.as_ref()?))
    });
    let Some((catalog, artifact, metadata)) = described else {
        return Ok(Prerequisites::Unknown {});
    };
    let object = Object {
        backends: &catalog.backends,
        // A valid catalog has it.
        backend: artifact.backend.as_deref().unwrap_or_default(),
        object: &metadata.object,
    };
    let document = read(&object).and_then(|text| {
        let sha256 = sha256_hex(text.as_bytes());
        if sha256 != metadata.sha256 {
            return Err(format!("its SHA-256 is {sha256}"));
        }
        release::Document::from_json(&text, artifact).map_err(|e| e.join("; "))
    });
    match document {
        Ok(document) => Ok(document.prerequisites),
        Err(why) => Err(Failure::Metadata(format!("{}: {why}", metadata.object))),
    }
}

/// As MetaCPAN lists them. It has no optional features either.
fn dependency(phases: &release::Phases) -> Value {
    let mut all = Vec::new();
    for (phase, relationships) in phases {
        for (relationship, modules) in relationships {
            all.extend(modules.iter().map(|(module, version)| {
                json!({
                    "module": module,
                    "phase": phase,
                    "relationship": relationship,
                    "version": version,
                })
            }));
        }
    }
    all.into()
}

// ---------------------------------------------------------------------------
// What MetaCPAN is asked
// ---------------------------------------------------------------------------

/// The query itself, made from what was understood of it.
fn same_query(query: &Query) -> Ask {
    let escape = |s: &str| utf8_percent_encode(s, ESCAPED).to_string();
    let mut path = match &query.name {
        Name::Module(name) => format!("download_url/{name}"),
        Name::Distribution(name) => format!("download_url/distribution/{}", escape(name)),
    };
    let version = query.requirement.as_ref();
    let version = version.map(|r| format!("version={}", escape(&r.to_string())));
    let dev = query.dev.then(|| "dev=1".to_string());
    let parameters: Vec<_> = version.into_iter().chain(dev).collect();
    if !parameters.is_empty() {
        path = format!("{path}?{}", parameters.join("&"));
    }
    Ask { path, body: None }
}

/// What `download_url` needs of a file.
const FILE_FIELDS: [&str; 7] = [
    "author",
    "date",
    "distribution",
    "download_url",
    "release",
    "status",
    "version",
];

/// The best release of each distribution that has a module, or that of a distribution, by
/// the rules and in the order of `find_download_url` in metacpan-api. `fields` are the ones
/// that the documents should have.
fn search(query: &Query, fields: Value) -> Ask {
    let (prefix, name) = match &query.name {
        Name::Module(name) => ("module.", name),
        Name::Distribution(name) => ("", name),
    };
    let is_module = matches!(query.name, Name::Module(_));
    let version = format!("{prefix}version_numified");
    let (mut must, must_not) = match &query.requirement {
        Some(r) => r.filters(&version),
        None => Default::default(),
    };
    must.push(json!({"term": {format!("{prefix}authorized"): true}}));
    if is_module {
        must.push(json!({"term": {"module.indexed": true}}));
        must.push(json!({"term": {"module.name": name}}));
    } else {
        must.push(json!({"term": {"distribution": name}}));
    }
    let entity = json!({"bool": {"must": must, "must_not": must_not}});
    let mut filters = vec![match is_module {
        true => json!({"nested": {
            "path": "module",
            "query": entity,
            // A file can have the package more than once. The sort below goes by the highest.
            "inner_hits": {
                "size": 1,
                "sort": [{&version: {"order": "desc"}}],
                "_source": ["module.name", "module.version"],
            },
        }}),
        false => entity.clone(),
    }];
    let exact = query.requirement.as_ref();
    if !exact.is_some_and(Requirement::is_exact) {
        filters.push(json!({"bool": {"must_not": [{"term": {"status": "backpan"}}]}}));
        if !query.dev {
            filters.push(json!({"term": {"maturity": "released"}}));
        }
    }
    let mut found = json!({"bool": {"must": filters}});
    if !query.dev {
        let status = |s, weight| json!({"filter": {"term": {"status": s}}, "weight": weight});
        found = json!({"function_score": {
            "query": found,
            "score_mode": "first",
            "boost_mode": "replace",
            "functions": [
                status("latest", 3),
                status("cpan", 2),
                {"filter": {"match_all": {}}, "weight": 1},
            ],
        }});
    }
    let mut by_version = json!({"order": "desc"});
    if is_module {
        by_version["mode"] = "max".into();
        by_version["nested"] = json!({"path": "module", "filter": entity});
    }
    let mut body = json!({
        "query": found,
        "size": 1,
        "sort": ["_score", {version: by_version}, {"date": {"order": "desc"}}],
        "_source": fields,
    });
    if is_module {
        body["size"] = MAX_HITS.into();
        body["collapse"] = json!({"field": "distribution"});
    }
    Ask {
        path: if is_module {
            "file/_search"
        } else {
            "release/_search"
        }
        .into(),
        body: Some(body.to_string()),
    }
}

/// The checksums of the release that this hit is from. Files don't have them.
fn checksums(document: &Value) -> Ask {
    let text = |field: &str| document[field].as_str().unwrap_or_default();
    let fields = json!(["author", "checksum_md5", "checksum_sha256", "name"]);
    one_release(text("author"), text("release"), fields)
}

/// A release by its identity, also if it is only on BackPAN.
fn one_release(author: &str, name: &str, fields: Value) -> Ask {
    let body = json!({
        "query": {"bool": {"must": [{"term": {"author": author}}, {"term": {"name": name}}]}},
        "size": 1,
        "_source": fields,
    });
    Ask {
        path: "release/_search".into(),
        body: Some(body.to_string()),
    }
}

// ---------------------------------------------------------------------------
// What MetaCPAN says
// ---------------------------------------------------------------------------

fn parse(reply: &Reply) -> Result<Value, String> {
    serde_json::from_str(&reply.body)
        .map_err(|e| format!("status {}, and not JSON: {e}", reply.status))
}

fn text(v: &Value, field: &str) -> Result<String, String> {
    let text = v[field].as_str().filter(|s| !s.is_empty());
    text.map(str::to_string)
        .ok_or_else(|| format!("no {field} in the answer"))
}

/// Of a module, so there may be none.
fn module_version(v: &Value) -> Result<Option<String>, String> {
    match &v["version"] {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        Value::Number(n) => Ok(Some(n.to_string())),
        other => Err(format!("invalid version {other}")),
    }
}

/// A checksum in lowercase hex, or `None` if there is none.
fn checksum(v: &Value, field: &str, len: usize) -> Result<Option<String>, String> {
    match &v[field] {
        Value::Null => Ok(None),
        Value::String(s) if valid_hex(s, len) => Ok(Some(s.clone())),
        other => Err(format!("invalid {field} {other}")),
    }
}

/// What every answer for a client must have, whether MetaCPAN made it or it is made of
/// a search result. MetaCPAN has a few old releases that lack some of it, and nobody
/// could use those. `release` is the field with the name of the release.
fn check(v: &Value, release: &str) -> Result<Answer, String> {
    text(v, release)?;
    let url = text(v, "download_url")?;
    // Others don't need a host.
    if !Url::parse(&url).is_ok_and(|u| matches!(u.scheme(), "http" | "https")) {
        return Err(format!("invalid download_url {url:?}"));
    }
    checksum(v, "checksum_md5", 32)?;
    checksum(v, "checksum_sha256", 64)?;
    if !v["date"].is_null() {
        text(v, "date")?;
    }
    Ok(Answer {
        distribution: text(v, "distribution")?,
        version: text(v, "version")?,
        status: status(v)?,
    })
}

fn status(v: &Value) -> Result<Status, String> {
    match text(v, "status")?.as_str() {
        "latest" => Ok(Status::Latest),
        "cpan" => Ok(Status::Cpan),
        "backpan" => Ok(Status::Backpan),
        other => Err(format!("unknown status {other:?}")),
    }
}

/// The answer to the same query, with its `download_url`. `None` if there is none.
fn first_answer(query: &Query, reply: &Reply) -> Result<Option<(Answer, String)>, String> {
    let v = parse(reply)?;
    match reply.status {
        200 => {}
        // Not any 404: the backend may have another path.
        404 if v["code"] == 404 => return Ok(None),
        other => return Err(format!("status {other}")),
    }
    let answer = check(&v, "release")?;
    if let Name::Distribution(name) = &query.name
        && *name != answer.distribution
    {
        return Err(format!("the answer is about {}", answer.distribution));
    }
    Ok(Some((answer, text(&v, "download_url")?)))
}

/// The documents that a search found. An incomplete result is an error.
fn found(reply: &Reply) -> Result<Vec<Value>, String> {
    if reply.status != 200 {
        return Err(format!("status {}", reply.status));
    }
    let mut v = parse(reply)?;
    if v["timed_out"] != false || v["_shards"]["failed"] != 0 {
        return Err("the search is incomplete".into());
    }
    match v["hits"]["hits"].take() {
        Value::Array(hits) => Ok(hits),
        _ => Err("no hits in the answer".into()),
    }
}

/// What a [`search`] for this name found, and the documents.
fn hits(reply: &Reply, asked: &Name) -> Result<(Vec<Hit>, Vec<Value>), Failure> {
    let hit = |mut v: Value| {
        let document = v["_source"].take();
        text(&document, "author")?;
        let (answer, version) = match asked {
            Name::Module(asked) => {
                // The search asked for the highest version only.
                let modules = v["inner_hits"]["module"]["hits"]["hits"].as_array();
                let [module] = modules.map_or(&[][..], Vec::as_slice) else {
                    return Err("a hit without its module".into());
                };
                // Without this check, anything else would be a module without a version.
                let module = &module["_source"];
                let name = text(module, "name")?;
                if name != *asked {
                    return Err(format!("a hit for the module {name:?}"));
                }
                (check(&document, "release")?, module_version(module)?)
            }
            Name::Distribution(asked) => {
                let answer = check(&document, "name")?;
                if answer.distribution != *asked {
                    let other = answer.distribution;
                    return Err(format!("a hit for the distribution {other:?}"));
                }
                let version = Some(answer.version.clone());
                (answer, version)
            }
        };
        let hit = Hit {
            distribution: answer.distribution,
            version,
            status: answer.status,
        };
        Ok((hit, document))
    };
    let all = found(reply).and_then(|found| match asked {
        Name::Module(_) if found.len() >= MAX_HITS => {
            Err(format!("{MAX_HITS} distributions or more have it"))
        }
        Name::Distribution(_) if found.len() > 1 => Err("more than one release".into()),
        _ => found.into_iter().map(hit).collect::<Result<_, _>>(),
    });
    all.map_err(|why| Failure::MetaCpan(format!("search for {asked:?}: {why}")))
}

/// The release that [`one_release`] found.
fn the_release(reply: &Reply, author: &str, name: &str) -> Result<Option<Value>, String> {
    let Some(mut hit) = found(reply)?.into_iter().next() else {
        return Ok(None);
    };
    let release = hit["_source"].take();
    check(&release, "name")?;
    if release["author"] != author || release["name"] != name {
        return Err("the answer is about another release".into());
    }
    Ok(Some(release))
}

/// `document` as an answer for `download_url`.
fn with_checksums(mut document: Value, reply: &Reply) -> Result<String, String> {
    let release = found(reply)?.into_iter().next();
    let release = release.ok_or("there is no such release")?;
    let release = &release["_source"];
    if release["name"] != document["release"] || release["author"] != document["author"] {
        return Err("these are of another release".into());
    }
    for (field, len) in [("checksum_md5", 32), ("checksum_sha256", 64)] {
        // MetaCPAN leaves them out too if it doesn't have them.
        if let Some(checksum) = checksum(release, field, len)? {
            document[field] = checksum.into();
        }
    }
    if let Some(fields) = document.as_object_mut() {
        fields.remove("author");
    }
    Ok(document.to_string())
}

#[cfg(test)]
mod tests;
