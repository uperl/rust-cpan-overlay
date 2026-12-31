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
use crate::manifest::{Manifest, valid_dist_name, valid_hex, valid_package};
use crate::modules::{self, Modules};
use crate::origin_url;
use crate::published::{Lookup, Source};
use crate::redirect::Url;
use crate::requirement::Requirement;
use crate::resolve::{
    Answer, Choice, Hit, Name, Names, Overlay, Plan, Query, Release, Status, Unavailable,
};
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
        let get = method == "GET" || method == "HEAD";
        let Some(path) = path.strip_prefix("/v1/").filter(|_| get) else {
            return Call::Unsupported;
        };
        let (name, new): (&str, fn(String) -> Name) = match path.split('/').collect::<Vec<_>>()[..]
        {
            ["download_url", name] => (name, Name::Module),
            ["download_url", "distribution", name] => (name, Name::Distribution),
            _ => return Call::Unsupported,
        };
        let Ok(name) = percent_decode_str(name).decode_utf8() else {
            return Call::NoSuchName;
        };
        match new(name.into_owned()) {
            // As on MetaCPAN: there is no such module.
            Name::Module(name) if name == "perl" => Call::DownloadUrl(Name::Distribution(name)),
            Name::Module(name) if !valid_package(&name) => Call::NoSuchName,
            Name::Distribution(name) if !valid_dist_name(&name) => Call::NoSuchName,
            name => Call::DownloadUrl(name),
        }
    }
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
}

impl Failure {
    pub fn status(&self) -> u16 {
        match self {
            Failure::NotFound => 404,
            Failure::BadRequest(_) => 400,
            Failure::Withdrawn(_) => 410,
            Failure::Unsupported => 501,
            Failure::Unavailable(_) => 503,
            Failure::MetaCpan(_) => 502,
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

/// The longest answer from MetaCPAN that is read. A full search takes less than a quarter.
const MAX_REPLY_LEN: u64 = 1024 * 1024;

impl Reply {
    /// Read the `body` of an answer, but not more than there is reason to.
    pub fn read(status: u16, body: impl Read) -> Result<Self, String> {
        let mut bytes = Vec::new();
        body.take(MAX_REPLY_LEN + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("can't read the answer: {e}"))?;
        if bytes.len() as u64 > MAX_REPLY_LEN {
            return Err(format!("the answer has more than {MAX_REPLY_LEN} bytes"));
        }
        let body = String::from_utf8(bytes).map_err(|e| format!("the answer: {e}"))?;
        Ok(Reply { status, body })
    }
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
    let local = |r: &Release| local(r, manifest, stored);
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
            let reply = ask(&search(query))?;
            let hits = hits(&reply, &query.name)
                .map_err(|why| Failure::MetaCpan(format!("search for {query:?}: {why}")))?;
            let (hits, documents): (Vec<_>, Vec<_>) = hits.into_iter().unzip();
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

/// The answer for a release of the overlay, if its archive can be downloaded. The
/// manifest alone doesn't know that: it can be older or newer than the catalog.
fn local(r: &Release, manifest: &Manifest, stored: &Stored) -> Result<String, Failure> {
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
    Ok(v.to_string())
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

/// The best release of each distribution that has a module, by the rules and in the
/// order of `find_download_url` in metacpan-api.
fn search(query: &Query) -> Ask {
    let Name::Module(name) = &query.name else {
        unreachable!("a distribution has only one best release, which is the first answer");
    };
    let version = "module.version_numified";
    let (mut must, must_not) = match &query.requirement {
        Some(r) => r.filters(version),
        None => Default::default(),
    };
    must.extend([
        json!({"term": {"module.authorized": true}}),
        json!({"term": {"module.indexed": true}}),
        json!({"term": {"module.name": name}}),
    ]);
    let module = json!({"bool": {"must": must, "must_not": must_not}});
    let mut filters = vec![json!({"nested": {
        "path": "module",
        "query": module,
        // A file can have the package more than once. The sort below goes by the highest.
        "inner_hits": {
            "size": 1,
            "sort": [{version: {"order": "desc"}}],
            "_source": ["module.name", "module.version"],
        },
    }})];
    if !query
        .requirement
        .as_ref()
        .is_some_and(Requirement::is_exact)
    {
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
    let body = json!({
        "query": found,
        "size": MAX_HITS,
        "collapse": {"field": "distribution"},
        "sort": [
            "_score",
            {version: {
                "mode": "max",
                "order": "desc",
                "nested": {"path": "module", "filter": module},
            }},
            {"date": {"order": "desc"}},
        ],
        "_source": ["author", "date", "distribution", "download_url", "release", "status", "version"],
    });
    Ask {
        path: "file/_search".into(),
        body: Some(body.to_string()),
    }
}

/// The checksums of the release that this hit is from. Files don't have them.
fn checksums(document: &Value) -> Ask {
    let body = json!({
        "query": {"bool": {"must": [
            {"term": {"author": document["author"]}},
            {"term": {"name": document["release"]}},
        ]}},
        "size": 1,
        "_source": ["author", "checksum_md5", "checksum_sha256", "name"],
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
/// could use those.
fn check(v: &Value) -> Result<Answer, String> {
    text(v, "release")?;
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
    let answer = check(&v)?;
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

fn hits(reply: &Reply, asked: &Name) -> Result<Vec<(Hit, Value)>, String> {
    let found = found(reply)?;
    if found.len() >= MAX_HITS {
        return Err(format!("{MAX_HITS} distributions or more have it"));
    }
    let Name::Module(asked) = asked else {
        return Err("only modules are searched for".into());
    };
    let hit = |mut v: Value| {
        // The search asked for the highest version only.
        let version = match v["inner_hits"]["module"]["hits"]["hits"].as_array() {
            Some(modules) if modules.len() == 1 => {
                // Without this check, anything else would be a module without a version.
                let module = &modules[0]["_source"];
                let name = text(module, "name")?;
                if name != *asked {
                    return Err(format!("a hit for the module {name:?}"));
                }
                module_version(module)?
            }
            _ => return Err("a hit without its module".into()),
        };
        let document = v["_source"].take();
        text(&document, "author")?;
        let answer = check(&document)?;
        let hit = Hit {
            distribution: answer.distribution,
            version,
            status: answer.status,
        };
        Ok((hit, document))
    };
    found.into_iter().map(hit).collect()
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
