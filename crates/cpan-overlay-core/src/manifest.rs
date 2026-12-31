//! The overlay manifest: a versioned, validated description of one overlay
//! instance (site identity, backends, upstream and custom distributions).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::redirect::RedirectPolicy;
use crate::{Error, archive, distname};

/// The only manifest schema version this build understands.
pub const SCHEMA_VERSION: u32 = 1;

/// The default overlay author namespace (`L/LO/LOCAL`), reserved for local use.
pub const DEFAULT_NAMESPACE: &str = "LOCAL";

/// The key of the generation to serve, e.g. `2026-11-26.1`.
pub const ACTIVE_KEY: &str = "active";

/// Backends by logical name. A manifest and a catalog each have their own, and
/// the same name can mean different places in them.
pub type Backends = BTreeMap<String, Backend>;

/// Origins (scheme, host and port) by Fastly backend name.
pub type Origins = BTreeMap<String, String>;

/// A parsed and validated overlay manifest.
///
/// Construct one with [`Manifest::from_json`], which rejects anything that
/// does not pass [`Manifest::validate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema_version: u32,
    #[serde(default)]
    pub site: Site,
    #[serde(default)]
    pub authentication: Authentication,
    /// PAUSE-style author ID that owns every custom artifact path.
    #[serde(default = "default_namespace")]
    pub namespace: String,
    pub upstream: Upstream,
    /// Turns on the MetaCPAN-compatible API at `/metacpan/v1/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metacpan: Option<MetaCpan>,
    #[serde(deserialize_with = "unique_names")]
    pub backends: Backends,
    #[serde(default)]
    pub distributions: Vec<Entry>,
}

fn default_namespace() -> String {
    DEFAULT_NAMESPACE.to_string()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Site {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// Canonical public URL, used for generated instructions instead of the
    /// request `Host` header.
    #[serde(default)]
    pub public_url: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Authentication {
    #[serde(default)]
    pub mode: AuthMode,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthMode {
    #[default]
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upstream {
    /// Name of an `http` backend serving a CPAN mirror (or another overlay).
    pub backend: String,
    /// How long a merged index stays fresh before the upstream is re-checked.
    #[serde(default = "default_refresh_seconds")]
    pub refresh_seconds: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetaCpan {
    /// Name of an `http` backend with MetaCPAN's API, such as
    /// `https://fastapi.metacpan.org/v1`.
    pub backend: String,
}

fn default_refresh_seconds() -> u32 {
    300
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Backend {
    Http {
        base_url: String,
        /// How clients get artifact bytes: proxied, or a 302 to the origin.
        #[serde(default)]
        delivery: Delivery,
        /// Server-side redirect following when this backend is fetched
        /// (proxy delivery, upstream index). Absent: redirects are errors.
        /// Independent of `delivery`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        redirects: Option<RedirectPolicy>,
    },
    Kv {
        store: String,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Delivery {
    #[default]
    Proxy,
    Redirect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    /// A distribution that does not exist upstream.
    Personal,
    /// A patched replacement for an upstream distribution.
    Patched,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Policy {
    Private,
    Force,
    UntilNewer,
    ExactUpstream,
}

/// One element of `distributions`, told apart by its `kind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Entry {
    /// `personal` or `patched`: a release this overlay publishes.
    Release(Box<Distribution>),
    /// `suppressed`: an upstream distribution left out of the index.
    Suppressed(Suppression),
}

impl Entry {
    pub fn name(&self) -> &str {
        match self {
            Entry::Release(d) => &d.name,
            Entry::Suppressed(s) => &s.name,
        }
    }
}

impl<'de> Deserialize<'de> for Entry {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        let v = serde_json::Value::deserialize(de)?;
        let name = v["name"].as_str().unwrap_or("(unnamed)").to_string();
        let entry = match v["kind"].as_str() {
            Some("suppressed") => serde_json::from_value(v).map(Entry::Suppressed),
            Some("personal" | "patched") => serde_json::from_value(v).map(Entry::Release),
            _ => {
                return Err(D::Error::custom(format!(
                    "distribution {name}: kind must be \"personal\", \"patched\" or \"suppressed\""
                )));
            }
        };
        entry.map_err(|e| D::Error::custom(format!("distribution {name}: {e}")))
    }
}

/// An upstream distribution whose packages are all left out of the merged
/// index, whatever release upstream currently indexes. Index policy only:
/// its archives stay downloadable at their upstream paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Suppression {
    /// Upstream distribution name, matched exactly (`Foo-Bar`).
    pub name: String,
    pub kind: SuppressedKind,
    /// Why it is suppressed, for humans.
    pub rationale: String,
    /// The upstream release current when the suppression was written.
    /// Informational: it does not limit what is suppressed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<UpstreamBase>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SuppressedKind {
    Suppressed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Distribution {
    pub name: String,
    pub kind: Kind,
    pub version: String,
    /// Artifact path relative to `authors/id/`, inside the overlay namespace.
    pub path: String,
    pub backend: String,
    /// Backend-relative object name (URL path suffix or KV key).
    pub object: String,
    /// Package name to version (`null` for `undef`).
    pub provides: BTreeMap<String, Option<String>>,
    /// Upstream packages of the replaced distribution that the patched
    /// release deliberately drops from the index.
    #[serde(default)]
    pub removes: Vec<String>,
    #[serde(default)]
    pub policy: Option<Policy>,
    #[serde(default)]
    pub upstream: Option<UpstreamBase>,
    /// Lowercase hex SHA-256 of the artifact bytes.
    pub sha256: String,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub md5: Option<String>,
    /// Digests of the decompressed archive (gzip archives only), as used in
    /// `CHECKSUMS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md5_ungz: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256_ungz: Option<String>,
    /// Artifact date as `YYYY-MM-DD`, as used in `CHECKSUMS`.
    #[serde(default)]
    pub mtime: Option<String>,
    #[serde(default)]
    pub patches: Vec<Patch>,
    #[serde(default)]
    pub source: Option<Source>,
}

impl Distribution {
    /// The policy in force, applying the per-kind default.
    pub fn effective_policy(&self) -> Policy {
        self.policy.unwrap_or(match self.kind {
            Kind::Personal => Policy::Private,
            Kind::Patched => Policy::Force,
        })
    }

    /// The artifact file name (last path component).
    pub fn file_name(&self) -> &str {
        crate::published::file_name(&self.path)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpstreamBase {
    pub path: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Patch {
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

impl Manifest {
    /// Parse and validate a manifest from JSON.
    pub fn from_json(text: &str) -> Result<Self, Error> {
        // Check the schema version first so an unknown version reports that,
        // rather than whatever field it no longer recognises.
        let raw: serde_json::Value =
            serde_json::from_str(text).map_err(|e| Error::Manifest(vec![e.to_string()]))?;
        match raw.get("schema_version").and_then(|v| v.as_u64()) {
            Some(v) if v == u64::from(SCHEMA_VERSION) => {}
            Some(v) => {
                return Err(Error::Manifest(vec![format!(
                    "unsupported schema_version {v} (this build supports {SCHEMA_VERSION})"
                )]));
            }
            None => {
                return Err(Error::Manifest(vec![
                    "missing or non-integer schema_version".into(),
                ]));
            }
        }
        // From the text, not `raw`, which has already lost duplicate fields.
        let manifest: Manifest =
            serde_json::from_str(text).map_err(|e| Error::Manifest(vec![e.to_string()]))?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Load a generation from a store of settings, given how to read a key.
    /// Also returns the exact JSON. With dots in the name replaced by `_`, it is
    /// stored as
    ///
    /// * `manifest_<generation>`: the manifest JSON, or
    /// * `manifest_<generation>_parts` = N plus `manifest_<generation>_0` ..
    ///   `manifest_<generation>_<N-1>`, concatenated, for manifests larger than
    ///   one Config Store value.
    pub fn load<E: std::fmt::Display>(
        generation: &str,
        get: impl Fn(&str) -> Result<Option<String>, E>,
    ) -> Result<(Self, String), String> {
        let get = |key: &str| get(key).map_err(|e| e.to_string());
        if !valid_generation(generation) {
            return Err(format!("invalid generation name {generation:?}"));
        }
        let key = generation_key(generation);
        let json = match get(&format!("{key}_parts"))? {
            Some(n) => {
                let n: usize = n
                    .trim()
                    .parse()
                    .map_err(|_| format!("{key}_parts is not a number"))?;
                let mut json = String::new();
                for i in 0..n {
                    json.push_str(
                        &get(&format!("{key}_{i}"))?.ok_or(format!("missing {key}_{i}"))?,
                    );
                }
                json
            }
            None => get(&key)?.ok_or(format!("missing {key}"))?,
        };
        let manifest = Manifest::from_json(&json).map_err(|e| e.to_string())?;
        Ok((manifest, json))
    }

    /// The author directory for custom artifacts, e.g. `L/LO/LOCAL`.
    pub fn namespace_dir(&self) -> String {
        author_dir(&self.namespace)
    }

    pub fn distribution_by_path(&self, path: &str) -> Option<&Distribution> {
        self.releases().find(|d| d.path == path)
    }

    /// The personal and patched distributions, in manifest order.
    pub fn releases(&self) -> impl Iterator<Item = &Distribution> {
        self.distributions.iter().filter_map(|e| match e {
            Entry::Release(d) => Some(&**d),
            Entry::Suppressed(_) => None,
        })
    }

    /// The suppressed upstream distributions, in manifest order.
    pub fn suppressions(&self) -> impl Iterator<Item = &Suppression> {
        self.distributions.iter().filter_map(|e| match e {
            Entry::Release(_) => None,
            Entry::Suppressed(s) => Some(s),
        })
    }

    /// Check every structural rule that does not need the upstream index.
    /// All problems are reported together.
    pub fn validate(&self) -> Result<(), Error> {
        let mut p = Vec::new();

        if self.schema_version != SCHEMA_VERSION {
            p.push(format!(
                "unsupported schema_version {}",
                self.schema_version
            ));
        }
        if !valid_author_id(&self.namespace) {
            p.push(format!(
                "namespace {:?} is not a valid PAUSE-style author ID",
                self.namespace
            ));
        }
        if let Some(url) = &self.site.public_url
            && !valid_http_url(url)
        {
            p.push(format!("site.public_url {url:?} is not an http(s) URL"));
        }

        check_backends(&self.backends, &mut p);
        origins(&self.backends, &mut p);

        let metacpan = self.metacpan.iter().map(|m| ("metacpan", &m.backend));
        for (what, name) in metacpan.chain([("upstream", &self.upstream.backend)]) {
            match self.backends.get(name) {
                Some(Backend::Http { .. }) => {}
                Some(_) => p.push(format!("{what} backend {name:?} must be an http backend")),
                None => p.push(format!("{what} backend {name:?} is not defined")),
            }
        }
        // Its answers have complete URLs.
        if self.metacpan.is_some() && self.site.public_url.is_none() {
            p.push("metacpan needs site.public_url".into());
        }

        let ns_dir = self.namespace_dir();
        let mut names = BTreeSet::new();
        for e in &self.distributions {
            let who = format!("distribution {}", e.name());
            if !names.insert(e.name()) {
                p.push(format!(
                    "{who}: duplicate distribution name (a distribution is personal, patched or suppressed, and listed once)"
                ));
            }
            if !valid_dist_name(e.name()) {
                p.push(format!("{who}: invalid distribution name"));
            }
        }

        for s in self.suppressions() {
            let who = format!("distribution {}", s.name);
            if s.rationale.trim().is_empty() {
                p.push(format!("{who}: suppressed distributions need a rationale"));
            }
            if let Some(base) = &s.upstream {
                check_upstream_path(&who, base, &ns_dir, &mut p);
                if distname::parse_as(&base.path, &s.name).is_none() {
                    p.push(format!(
                        "{who}: upstream path {:?} does not look like a release of {}",
                        base.path, s.name
                    ));
                }
            }
        }

        let mut paths = BTreeSet::new();
        for d in self.releases() {
            let who = format!("distribution {}", d.name);
            Archive {
                name: &d.name,
                version: &d.version,
                path: &d.path,
                sha256: &d.sha256,
                md5: d.md5.as_deref(),
                md5_ungz: d.md5_ungz.as_deref(),
                sha256_ungz: d.sha256_ungz.as_deref(),
                mtime: d.mtime.as_deref(),
            }
            .check(&who, &ns_dir, &mut p);
            if !paths.insert(d.path.as_str()) {
                p.push(format!("{who}: path {:?} is used more than once", d.path));
            }

            check_locator(&who, &self.backends, &d.backend, &d.object, &mut p);

            check_provides(&who, &d.provides, &mut p);
            for pkg in &d.removes {
                if !valid_package(pkg) {
                    p.push(format!("{who}: invalid package name {pkg:?} in removes"));
                }
                if d.provides.contains_key(pkg) {
                    p.push(format!("{who}: package {pkg} is both provided and removed"));
                }
            }

            check_base(&who, d.kind, d.upstream.as_ref(), &ns_dir, &mut p);
            let policy = d.effective_policy();
            match d.kind {
                Kind::Personal => {
                    if policy != Policy::Private {
                        p.push(format!(
                            "{who}: personal distributions must use policy private"
                        ));
                    }
                    if !d.removes.is_empty() {
                        p.push(format!(
                            "{who}: personal distributions cannot remove packages"
                        ));
                    }
                }
                Kind::Patched => {
                    if policy == Policy::Private {
                        p.push(format!(
                            "{who}: patched distributions cannot use policy private"
                        ));
                    }
                }
            }
        }

        if p.is_empty() {
            Ok(())
        } else {
            Err(Error::Manifest(p))
        }
    }
}

/// Deserialize a map by backend name, rejecting a repeated name. A plain map
/// would keep the last one, and so could move every artifact that uses it.
pub(crate) fn unique_names<'de, D, V>(de: D) -> Result<BTreeMap<String, V>, D::Error>
where
    D: serde::Deserializer<'de>,
    V: Deserialize<'de>,
{
    unique(de, "backend")
}

/// Deserialize a map by name, of `what`, rejecting a repeated name.
pub(crate) fn unique<'de, D, V>(de: D, what: &'static str) -> Result<BTreeMap<String, V>, D::Error>
where
    D: serde::Deserializer<'de>,
    V: Deserialize<'de>,
{
    struct Unique<V>(&'static str, std::marker::PhantomData<V>);
    impl<'de, V: Deserialize<'de>> serde::de::Visitor<'de> for Unique<V> {
        type Value = BTreeMap<String, V>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            write!(f, "a map by {} name", self.0)
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            use serde::de::Error as _;
            let mut all = BTreeMap::new();
            while let Some(name) = map.next_key::<String>()? {
                if all.contains_key(&name) {
                    return Err(A::Error::custom(format!("duplicate {} {name:?}", self.0)));
                }
                let value = map.next_value()?;
                all.insert(name, value);
            }
            Ok(all)
        }
    }
    de.deserialize_map(Unique(what, std::marker::PhantomData))
}

/// The origin of every Fastly backend that `backends` can send a request to:
/// HTTP backends, and the static backends named in their redirect policies. A
/// Fastly backend has one origin, so it is a problem if a name has two.
///
/// Not included are KV backends, which name their store explicitly, and
/// dynamic backends, whose names contain their host. That has a dot, so they
/// can't be mistaken for a static one.
pub(crate) fn origins<'a>(
    backends: impl IntoIterator<Item = (&'a String, &'a Backend)>,
    p: &mut Vec<String>,
) -> Origins {
    let mut all = Origins::new();
    for (name, backend) in backends {
        let Backend::Http {
            base_url,
            redirects,
            ..
        } = backend
        else {
            continue;
        };
        if let Some(origin) = origin(base_url) {
            add_origin(&mut all, name, origin, p);
        }
        for a in redirects.iter().flat_map(|policy| &policy.allow) {
            // Redirects to other hosts are only followed to this origin.
            if let Some(name) = &a.backend
                && let Some(origin) = origin(&format!("https://{}", a.host))
            {
                add_origin(&mut all, name, origin, p);
            }
        }
    }
    all
}

/// Add a backend to `all`, unless it is there with another origin.
pub(crate) fn add_origin(all: &mut Origins, name: &str, origin: String, p: &mut Vec<String>) {
    match all.get(name) {
        Some(other) if *other != origin => p.push(format!(
            "backend {name} can't be both {other} and {origin}; use another name for one of them"
        )),
        Some(_) => {}
        None => {
            all.insert(name.to_string(), origin);
        }
    }
}

/// The scheme, host and port of an HTTP URL. `None` if it is invalid.
fn origin(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    Some(url.origin().ascii_serialization())
}

pub(crate) fn valid_generation(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
}

/// The key of a generation, or what its keys start with; see [`Manifest::load`].
pub(crate) fn generation_key(name: &str) -> String {
    format!("manifest_{}", name.replace('.', "_"))
}

/// What an object name in a backend refers to, to compare locations: two names
/// can mean the same place. `None` if there is no such backend.
pub(crate) fn place(backends: &Backends, backend: &str, object: &str) -> Option<String> {
    Some(match backends.get(backend)? {
        Backend::Http { base_url, .. } => {
            let url = crate::origin_url(base_url, object, None);
            url::Url::parse(&url).map_or(url, String::from)
        }
        Backend::Kv { store } => format!("KV store {store}, key {object}"),
    })
}

/// Rules for a list of origins that is not derived from backends.
pub(crate) fn check_origins(origins: &Origins, p: &mut Vec<String>) {
    for (name, url) in origins {
        if !valid_identifier(name) {
            p.push(format!("backend name {name:?} is invalid"));
        }
        if !valid_http_url(url) || origin(url).as_ref() != Some(url) {
            p.push(format!(
                "backend {name}: {url:?} must be an origin, such as \"https://example.com\""
            ));
        }
    }
}

/// Rules for the `backends` of a manifest or a catalog.
pub(crate) fn check_backends(backends: &Backends, p: &mut Vec<String>) {
    for (name, backend) in backends {
        if !valid_identifier(name) {
            p.push(format!("backend name {name:?} is invalid"));
        }
        match backend {
            Backend::Http {
                base_url,
                redirects,
                ..
            } => {
                if !valid_http_url(base_url) || url::Url::parse(base_url).is_err() {
                    p.push(format!(
                        "backend {name}: base_url {base_url:?} must be an http(s) URL without query or fragment"
                    ));
                }
                if let Some(policy) = redirects {
                    for problem in policy.problems() {
                        p.push(format!("backend {name}: redirects: {problem}"));
                    }
                    for a in &policy.allow {
                        if let Some(b) = &a.backend
                            && !valid_identifier(b)
                        {
                            p.push(format!(
                                "backend {name}: redirects: backend name {b:?} for {} is invalid",
                                a.host
                            ));
                        }
                    }
                }
            }
            Backend::Kv { store } => {
                if !valid_identifier(store) {
                    p.push(format!("backend {name}: store name {store:?} is invalid"));
                }
            }
        }
    }
}

/// Rules for where an artifact is stored.
pub(crate) fn check_locator(
    who: &str,
    backends: &Backends,
    backend: &str,
    object: &str,
    p: &mut Vec<String>,
) {
    if !backends.contains_key(backend) {
        p.push(format!("{who}: backend {backend:?} is not defined"));
    }
    if !valid_object(object) {
        p.push(format!(
            "{who}: object {object:?} is not a safe object name"
        ));
    }
}

/// What a manifest and a catalog both record about an archive.
pub(crate) struct Archive<'a> {
    pub name: &'a str,
    pub version: &'a str,
    pub path: &'a str,
    pub sha256: &'a str,
    pub md5: Option<&'a str>,
    pub md5_ungz: Option<&'a str>,
    pub sha256_ungz: Option<&'a str>,
    pub mtime: Option<&'a str>,
}

impl Archive<'_> {
    pub fn check(&self, who: &str, ns_dir: &str, p: &mut Vec<String>) {
        if self.version.is_empty() || self.version.chars().any(char::is_whitespace) {
            p.push(format!("{who}: invalid version {:?}", self.version));
        }

        match self
            .path
            .strip_prefix(ns_dir)
            .and_then(|r| r.strip_prefix('/'))
        {
            Some(file) if valid_file_name(file) && file != "CHECKSUMS" => {
                if distname::parse_as(file, self.name).is_none() {
                    p.push(format!(
                        "{who}: file name {file:?} does not look like a release of {}",
                        self.name
                    ));
                }
            }
            _ => p.push(format!(
                "{who}: path {:?} must be a plain archive file name directly under {ns_dir}/",
                self.path
            )),
        }

        for (field, value, len) in [
            ("sha256", Some(self.sha256), 64),
            ("md5", self.md5, 32),
            ("sha256_ungz", self.sha256_ungz, 64),
            ("md5_ungz", self.md5_ungz, 32),
        ] {
            if value.is_some_and(|v| !valid_hex(v, len)) {
                p.push(format!("{who}: {field} must be {len} lowercase hex digits"));
            }
        }
        if (self.md5_ungz.is_some() || self.sha256_ungz.is_some())
            && !archive::is_gzip_name(self.path)
        {
            p.push(format!(
                "{who}: md5_ungz and sha256_ungz are only for gzip archives"
            ));
        }
        if let Some(mtime) = self.mtime
            && !valid_date(mtime)
        {
            p.push(format!("{who}: mtime {mtime:?} must be YYYY-MM-DD"));
        }
    }
}

/// What a release provides, in a manifest or a metadata document.
pub(crate) fn check_provides(
    who: &str,
    provides: &BTreeMap<String, Option<String>>,
    p: &mut Vec<String>,
) {
    if provides.is_empty() {
        p.push(format!("{who}: provides must list at least one package"));
    }
    for (pkg, ver) in provides {
        if !valid_package(pkg) {
            p.push(format!("{who}: invalid package name {pkg:?}"));
        }
        if let Some(v) = ver
            && (v.is_empty() || v == "undef" || v.chars().any(char::is_whitespace))
        {
            p.push(format!(
                "{who}: package {pkg} has invalid version {v:?} (use null for undef)"
            ));
        }
    }
}

/// The upstream base of a release, in a manifest or a metadata document.
pub(crate) fn check_base(
    who: &str,
    kind: Kind,
    upstream: Option<&UpstreamBase>,
    ns_dir: &str,
    p: &mut Vec<String>,
) {
    match (kind, upstream) {
        (Kind::Personal, None) => {}
        (Kind::Personal, Some(_)) => p.push(format!(
            "{who}: personal distributions have no upstream base"
        )),
        (Kind::Patched, None) => {
            p.push(format!(
                "{who}: patched distributions need an upstream base"
            ));
        }
        (Kind::Patched, Some(base)) => check_upstream_path(who, base, ns_dir, p),
    }
}

fn check_upstream_path(who: &str, base: &UpstreamBase, ns_dir: &str, p: &mut Vec<String>) {
    if !valid_author_path(&base.path) {
        p.push(format!(
            "{who}: upstream path {:?} is not a valid author path",
            base.path
        ));
    } else if base.path.starts_with(&format!("{ns_dir}/")) {
        p.push(format!(
            "{who}: upstream path must not be inside the overlay namespace"
        ));
    }
}

/// `LOCAL` -> `L/LO/LOCAL`.
pub fn author_dir(id: &str) -> String {
    let first: String = id.chars().take(1).collect();
    let two: String = id.chars().take(2).collect();
    format!("{first}/{two}/{id}")
}

pub(crate) fn valid_author_id(id: &str) -> bool {
    id.len() >= 2
        && id.as_bytes()[0].is_ascii_uppercase()
        && id
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
}

fn valid_identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) fn valid_dist_name(s: &str) -> bool {
    !s.is_empty()
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+'))
}

/// A single path component made of characters safe in CPAN archive names.
pub(crate) fn valid_file_name(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && s.as_bytes()[0] != b'.'
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+'))
}

/// `A/AU/AUTHOR/[subdirs/]File.tar.gz`.
fn valid_author_path(s: &str) -> bool {
    let parts: Vec<&str> = s.split('/').collect();
    if parts.len() < 4 {
        return false;
    }
    let id = parts[2];
    valid_author_id(id)
        && author_dir(id) == parts[..3].join("/")
        && parts[3..].iter().all(|c| valid_file_name(c))
}

pub(crate) fn valid_object(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('/')
        && s.split('/').all(|c| !c.is_empty() && c != "." && c != "..")
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+' | b'/' | b'~')
        })
}

pub(crate) fn valid_package(s: &str) -> bool {
    !s.is_empty()
        && s.split("::").all(|seg| {
            !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
        && !s.as_bytes()[0].is_ascii_digit()
}

fn valid_http_url(s: &str) -> bool {
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"));
    match rest {
        Some(rest) => {
            let host = rest.split('/').next().unwrap_or("");
            !host.is_empty()
                && !host.contains('@')
                && !s.contains(['?', '#', ' ', '\\'])
                && s.bytes().all(|b| b.is_ascii_graphic())
        }
        None => false,
    }
}

pub(crate) fn valid_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn valid_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn sample() -> &'static str {
        include_str!("../tests/fixtures/manifest.json")
    }

    #[test]
    fn sample_manifest_is_valid() {
        let m = Manifest::from_json(sample()).unwrap();
        assert_eq!(m.namespace_dir(), "L/LO/LOCAL");
        assert_eq!(m.distributions.len(), 2);
        let policies: Vec<_> = m.releases().map(Distribution::effective_policy).collect();
        assert_eq!(policies, [Policy::Force, Policy::Private]);
    }

    /// The sample manifest plus one more `distributions` element.
    fn with_entry(entry: serde_json::Value) -> Result<Manifest, Error> {
        let mut v: serde_json::Value = serde_json::from_str(sample()).unwrap();
        v["distributions"].as_array_mut().unwrap().push(entry);
        Manifest::from_json(&v.to_string())
    }

    #[test]
    fn suppressed_needs_only_name_and_rationale() {
        let m = with_entry(serde_json::json!({
            "name": "Foo-Barista", "kind": "suppressed", "rationale": "Broken"
        }))
        .unwrap();
        assert_eq!(m.releases().count(), 2);
        let s: Vec<_> = m.suppressions().collect();
        assert_eq!(s.len(), 1);
        assert_eq!(
            (s[0].name.as_str(), s[0].rationale.as_str()),
            ("Foo-Barista", "Broken")
        );
        let json = serde_json::to_string(&m).unwrap();
        assert_eq!(Manifest::from_json(&json).unwrap(), m);
    }

    #[test]
    fn metacpan_backends() {
        let with = |f: &dyn Fn(&mut serde_json::Value)| {
            let mut v: serde_json::Value = serde_json::from_str(sample()).unwrap();
            v["metacpan"] = serde_json::json!({"backend": "github"});
            f(&mut v);
            Manifest::from_json(&v.to_string()).map_err(|e| e.to_string())
        };
        let m = with(&|_| {}).unwrap();
        let json = serde_json::to_string(&m).unwrap();
        assert_eq!(Manifest::from_json(&json).unwrap(), m);
        // Older builds don't know the field, so it is only there if it is used.
        let m = Manifest::from_json(sample()).unwrap();
        assert!(!serde_json::to_string(&m).unwrap().contains("metacpan\":"));

        for (f, want) in [
            (
                &(|v: &mut serde_json::Value| v["metacpan"]["backend"] = "x".into())
                    as &dyn Fn(&mut serde_json::Value),
                "metacpan backend \"x\" is not defined",
            ),
            (
                &|v| v["metacpan"]["backend"] = "local-kv".into(),
                "metacpan backend \"local-kv\" must be an http backend",
            ),
            (
                &|v| v["site"]["public_url"] = serde_json::Value::Null,
                "metacpan needs site.public_url",
            ),
            (&|v| v["metacpan"]["url"] = "x".into(), "unknown field"),
        ] {
            let err = with(f).unwrap_err();
            assert!(err.contains(want), "{err}");
        }
    }

    #[test]
    fn dotted_numbers_in_distribution_names() {
        let mut v: serde_json::Value = serde_json::from_str(sample()).unwrap();
        for (name, file) in [
            ("Foo-1.2", "Foo-1.2-3.0.tar.gz"),
            ("Foo-1.2", "Foo-1.2-3.tar.gz"),
            ("Foo", "Foo-1.2-3.tar.gz"),
        ] {
            v["distributions"][1]["name"] = name.into();
            v["distributions"][1]["path"] = format!("L/LO/LOCAL/{file}").into();
            Manifest::from_json(&v.to_string()).unwrap();
        }
    }

    #[test]
    fn invalid_suppressions() {
        use serde_json::json;
        for (entry, want) in [
            (
                json!({"name": "X", "kind": "suppressed"}),
                "distribution X: missing field `rationale`",
            ),
            (
                json!({"name": "X", "kind": "suppressed", "rationale": " "}),
                "need a rationale",
            ),
            (
                json!({"name": "X", "kind": "suppressed", "rationale": "r", "sha256": "00"}),
                "unknown field `sha256`",
            ),
            (
                json!({"name": "X::Y", "kind": "suppressed", "rationale": "r"}),
                "invalid distribution name",
            ),
            (
                json!({"name": "X", "kind": "hidden", "rationale": "r"}),
                "kind must be",
            ),
            // One distribution cannot be both replaced and suppressed.
            (
                json!({"name": "Foo-Bar", "kind": "suppressed", "rationale": "r"}),
                "Foo-Bar: duplicate distribution name",
            ),
            (
                json!({"name": "X", "kind": "suppressed", "rationale": "r",
                       "upstream": {"path": "A/AU/AUTHOR/Y-1.0.tar.gz", "version": "1.0"}}),
                "does not look like a release of X",
            ),
            (
                json!({"name": "X", "kind": "suppressed", "rationale": "r",
                       "upstream": {"path": "X-1.0.tar.gz", "version": "1.0"}}),
                "not a valid author path",
            ),
        ] {
            let err = with_entry(entry.clone()).unwrap_err().to_string();
            assert!(err.contains(want), "{entry}: {err}");
        }
    }

    #[test]
    fn unknown_schema_version_is_reported_clearly() {
        let err = Manifest::from_json(r#"{"schema_version": 2, "whatever": 1}"#).unwrap_err();
        assert!(
            err.to_string().contains("unsupported schema_version 2"),
            "{err}"
        );
    }

    #[test]
    fn collects_all_problems() {
        let mut v: serde_json::Value = serde_json::from_str(sample()).unwrap();
        v["namespace"] = "local".into();
        v["upstream"]["backend"] = "nope".into();
        v["distributions"][0]["object"] = "../etc/passwd".into();
        v["distributions"][1]["sha256"] = "XYZ".into();
        let Error::Manifest(problems) = Manifest::from_json(&v.to_string()).unwrap_err() else {
            panic!("expected manifest error");
        };
        let all = problems.join("\n");
        for needle in ["namespace", "upstream backend", "safe object", "sha256"] {
            assert!(all.contains(needle), "missing {needle:?} in:\n{all}");
        }
    }

    #[test]
    fn ungz_digests() {
        let mut v: serde_json::Value = serde_json::from_str(sample()).unwrap();
        v["distributions"][1]["md5_ungz"] = "0".repeat(32).into();
        v["distributions"][1]["sha256_ungz"] = "0".repeat(64).into();
        Manifest::from_json(&v.to_string()).unwrap();

        v["distributions"][1]["md5_ungz"] = "0'".into();
        let err = Manifest::from_json(&v.to_string()).unwrap_err().to_string();
        assert!(err.contains("md5_ungz must be 32"), "{err}");

        v["distributions"][1]["md5_ungz"] = "0".repeat(32).into();
        v["distributions"][1]["path"] = "L/LO/LOCAL/Personal-Tools-0.01.zip".into();
        let err = Manifest::from_json(&v.to_string()).unwrap_err().to_string();
        assert!(err.contains("only for gzip archives"), "{err}");
    }

    #[test]
    fn repeated_backends_and_fields_are_rejected() {
        // As text: a `Value` would drop the first of the two.
        let kv = r#""local-kv": {"type": "kv", "store": "distributions"}"#;
        assert!(sample().contains(kv));
        let text = sample().replace(kv, &format!("{kv}, {}", kv.replace("distributions", "x")));
        let err = Manifest::from_json(&text).unwrap_err().to_string();
        assert!(err.contains("duplicate backend \"local-kv\""), "{err}");

        let text = sample().replacen('{', r#"{"namespace": "OTHER", "namespace": "LOCAL","#, 1);
        let err = Manifest::from_json(&text).unwrap_err().to_string();
        assert!(err.contains("duplicate field `namespace`"), "{err}");
    }

    #[test]
    fn redirect_policy() {
        let mut v: serde_json::Value = serde_json::from_str(sample()).unwrap();
        v["backends"]["cpan"]["redirects"] = serde_json::json!({
            "allow": [{"host": "release-assets.githubusercontent.com"},
                      {"host": "objects.example.net", "backend": "objects"}]
        });
        let m = Manifest::from_json(&v.to_string()).unwrap();
        let Some(Backend::Http {
            redirects: Some(policy),
            ..
        }) = m.backends.get("cpan")
        else {
            panic!("no policy");
        };
        assert_eq!(policy.max_hops, 5);
        assert_eq!(policy.allow[1].backend.as_deref(), Some("objects"));

        v["backends"]["cpan"]["redirects"] = serde_json::json!({
            "max_hops": 50,
            "allow": [{"host": "https://evil.example"}, {"host": "a.example", "backend": "no good"}]
        });
        let err = Manifest::from_json(&v.to_string()).unwrap_err().to_string();
        assert!(err.contains("backend cpan: redirects: max_hops"), "{err}");
        assert!(
            err.contains("\"https://evil.example\" must be a lowercase DNS name"),
            "{err}"
        );
        assert!(
            err.contains("backend name \"no good\" for a.example is invalid"),
            "{err}"
        );

        v["backends"]["cpan"]["redirects"] = serde_json::json!({"follow": true});
        assert!(Manifest::from_json(&v.to_string()).is_err());
    }

    #[test]
    fn a_backend_name_has_one_origin() {
        let with = |cpan: &str, other: serde_json::Value| {
            let mut v: serde_json::Value = serde_json::from_str(sample()).unwrap();
            v["backends"]["cpan"]["redirects"] =
                serde_json::json!({"allow": [{"host": cpan, "backend": "assets"}]});
            v["backends"]["other"] = serde_json::json!({
                "type": "http", "base_url": "https://other.example",
                "redirects": {"allow": [other]}
            });
            v
        };
        let load = |v: &serde_json::Value| Manifest::from_json(&v.to_string());

        // Two policies may share a static backend, for the same host only.
        let same = serde_json::json!({"host": "a.example", "backend": "assets"});
        load(&with("a.example", same.clone())).unwrap();
        let err = load(&with("b.example", same)).unwrap_err().to_string();
        assert!(
            err.contains("backend assets can't be both https://b.example and https://a.example"),
            "{err}"
        );

        // A redirect target and a top-level backend.
        let dynamic = serde_json::json!({"host": "a.example"});
        let mut v = with("a.example", dynamic);
        for (url, ok) in [
            ("https://a.example:443/files", true),
            ("https://b.example", false),
            ("http://a.example", false),
            ("https://a.example:8443", false),
        ] {
            v["backends"]["assets"] = serde_json::json!({"type": "http", "base_url": url});
            assert_eq!(load(&v).is_ok(), ok, "{url}");
        }
        // The name of a KV backend selects nothing on Fastly.
        v["backends"]["assets"] = serde_json::json!({"type": "kv", "store": "x"});
        load(&v).unwrap();
    }

    #[test]
    fn path_must_be_in_namespace() {
        let mut v: serde_json::Value = serde_json::from_str(sample()).unwrap();
        v["distributions"][1]["path"] = "P/PL/PLICEASE/Personal-Tools-0.01.tar.gz".into();
        let err = Manifest::from_json(&v.to_string()).unwrap_err().to_string();
        assert!(err.contains("directly under L/LO/LOCAL/"), "{err}");
    }

    #[test]
    fn package_names() {
        assert!(valid_package("Foo::Bar_Baz"));
        assert!(valid_package("A_Third_Package"));
        assert!(!valid_package("Foo::"));
        assert!(!valid_package("Foo:Bar"));
        assert!(!valid_package("1Foo"));
    }

    #[test]
    fn author_paths() {
        assert!(valid_author_path("P/PL/PLICEASE/File-Which-1.27.tar.gz"));
        assert!(valid_author_path(
            "P/PL/PLICEASE/sub/File-Which-1.27.tar.gz"
        ));
        assert!(!valid_author_path("P/PX/PLICEASE/File-Which-1.27.tar.gz"));
        assert!(!valid_author_path("P/PL/PLICEASE/../x.tar.gz"));
    }
}
