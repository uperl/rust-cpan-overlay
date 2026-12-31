//! The catalog: every artifact the overlay has published, including those no
//! manifest selects any more. See `docs/HISTORICAL-ARTIFACTS.md`.
//!
//! The manifest decides what the index selects. The catalog decides which
//! bytes a path means, where they are, and whether they are withdrawn.
//!
//! A catalog is stored as numbered generations, each a [`Header`] and the
//! JSON split into parts. Before a new one is published, check it with
//! [`Catalog::check_successor`] and [`Catalog::check_manifest`]: a server sees
//! only the current catalog, so it can't notice that history was changed.

use std::collections::{BTreeMap, BTreeSet};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::manifest::{self, Archive, Backends, Manifest, Origins};
use crate::{Error, sha256_hex};

/// The only catalog version this build understands.
pub const CATALOG_VERSION: u32 = 1;

/// The key of the setting that says whether the catalog is required.
pub const MODE_KEY: &str = "catalog_mode";

/// The key of the current generation's number.
pub const POINTER_KEY: &str = "catalog";

/// The longest value a Fastly Config Store accepts, in characters.
pub const MAX_PART_LEN: usize = 8000;

/// The most entries a Fastly Config Store has.
pub const MAX_ENTRIES: usize = 500;

/// The most parts a header may ask for.
pub const MAX_PARTS: usize = MAX_ENTRIES;

/// The longest public note on a withdrawal, in characters.
const MAX_NOTE_LEN: usize = 500;

/// A parsed and validated catalog.
///
/// Unknown fields are errors: a build that doesn't know a field can't tell
/// whether ignoring it is safe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub catalog_version: u32,
    /// The author ID that owns every path. Fixed after the first publication.
    pub namespace: String,
    /// Independent of the manifest's backends.
    #[serde(default, deserialize_with = "manifest::unique_names")]
    pub backends: Backends,
    /// Fastly backends that earlier generations used and this one doesn't,
    /// with their origins, so that a name never gets another one.
    #[serde(
        default,
        deserialize_with = "manifest::unique_names",
        skip_serializing_if = "Origins::is_empty"
    )]
    pub retired_backends: Origins,
    /// Whether an artifact or its metadata was ever moved after it was
    /// published. Then manifests can't be relied on for locations any more, also
    /// if none that is left has an old one. Never unset.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub moved: bool,
    pub artifacts: Vec<Artifact>,
}

/// One published archive, available or withdrawn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub name: String,
    pub version: String,
    /// Path relative to `authors/id/`, inside the overlay namespace.
    pub path: String,
    /// Where the bytes are now. Required, unless withdrawn; then not allowed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// Backend-relative object name, present whenever `backend` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<String>,
    /// Lowercase hex SHA-256 of the archive. Never changes for a path.
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md5_ungz: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256_ungz: Option<String>,
    /// Artifact date as `YYYY-MM-DD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Metadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withdrawn: Option<Withdrawn>,
}

/// An immutable document about a release, in the same backend as the archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Metadata {
    pub object: String,
    pub sha256: String,
}

/// Why an artifact is no longer served. **All of this is public.**
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Withdrawn {
    /// `YYYY-MM-DD`.
    pub date: String,
    pub category: Category,
    /// One line that is safe to publish, such as what to use instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Category {
    Security,
    Legal,
    Other,
}

/// Whether an artifact can be served, and from where.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability<'a> {
    Available { backend: &'a str, object: &'a str },
    Withdrawn(&'a Withdrawn),
}

impl Artifact {
    /// `None` only for an artifact that didn't pass [`Catalog::validate`].
    pub fn availability(&self) -> Option<Availability<'_>> {
        match (&self.withdrawn, &self.backend, &self.object) {
            (Some(w), _, _) => Some(Availability::Withdrawn(w)),
            (None, Some(backend), Some(object)) => {
                Some(Availability::Available { backend, object })
            }
            _ => None,
        }
    }
}

impl Catalog {
    /// Parse and validate a catalog from JSON.
    pub fn from_json(text: &str) -> Result<Self, Error> {
        // As for the manifest, report an unknown version as just that.
        let raw: serde_json::Value = parse("catalog", text)?;
        match raw.get("catalog_version").and_then(|v| v.as_u64()) {
            Some(v) if v == u64::from(CATALOG_VERSION) => {}
            Some(v) => {
                return Err(error(format!(
                    "unsupported catalog_version {v} (this build supports {CATALOG_VERSION})"
                )));
            }
            None => return Err(error("missing or non-integer catalog_version")),
        }
        // From the text, not `raw`, which has already lost duplicate fields.
        let catalog: Catalog = parse("catalog", text)?;
        catalog.validate()?;
        Ok(catalog)
    }

    pub fn artifact_by_path(&self, path: &str) -> Option<&Artifact> {
        self.artifacts.iter().find(|a| a.path == path)
    }

    /// Where the archive and the metadata of an artifact are, if it has them.
    /// Different names of the same place are equal.
    pub(crate) fn places(&self, a: &Artifact) -> [Option<String>; 2] {
        let place = |object: Option<&String>| {
            manifest::place(&self.backends, a.backend.as_deref()?, object?)
        };
        [
            place(a.object.as_ref()),
            place(a.metadata.as_ref().map(|m| &m.object)),
        ]
    }

    /// The paths of artifacts that are somewhere else than in `old`. Neither a
    /// withdrawal nor new metadata is a move.
    pub(crate) fn moved_since(&self, old: &Catalog) -> Vec<&str> {
        let old: BTreeMap<_, _> = old
            .artifacts
            .iter()
            .map(|a| (&a.path, old.places(a)))
            .collect();
        let moved = |a: &&Artifact| {
            old.get(&a.path).is_some_and(|was| {
                let mut both = was.iter().zip(self.places(a));
                both.any(|(was, now)| was.is_some() && now.is_some() && *was != now)
            })
        };
        let moved = self.artifacts.iter().filter(moved);
        moved.map(|a| a.path.as_str()).collect()
    }

    /// The origin of every Fastly backend this catalog uses, or an earlier
    /// generation used.
    pub(crate) fn origins(&self, p: &mut Vec<String>) -> Origins {
        let mut all = manifest::origins(&self.backends, p);
        for (name, origin) in &self.retired_backends {
            manifest::add_origin(&mut all, name, origin.clone(), p);
        }
        all
    }

    /// Check every rule that needs only this catalog. All problems are
    /// reported together.
    pub fn validate(&self) -> Result<(), Error> {
        let mut p = Vec::new();
        if self.catalog_version != CATALOG_VERSION {
            p.push(format!(
                "unsupported catalog_version {}",
                self.catalog_version
            ));
        }
        if !manifest::valid_author_id(&self.namespace) {
            p.push(format!(
                "namespace {:?} is not a valid PAUSE-style author ID",
                self.namespace
            ));
        }
        manifest::check_backends(&self.backends, &mut p);
        manifest::check_origins(&self.retired_backends, &mut p);
        self.origins(&mut p);

        let ns_dir = manifest::author_dir(&self.namespace);
        let mut paths = BTreeSet::new();
        let mut stored = BTreeMap::new();
        for a in &self.artifacts {
            let who = format!("artifact {}", a.path);
            if !paths.insert(a.path.as_str()) {
                p.push(format!("{who}: listed more than once"));
            }
            if !manifest::valid_dist_name(&a.name) {
                p.push(format!("{who}: invalid distribution name {:?}", a.name));
            }
            Archive {
                name: &a.name,
                version: &a.version,
                path: &a.path,
                sha256: &a.sha256,
                md5: a.md5.as_deref(),
                md5_ungz: a.md5_ungz.as_deref(),
                sha256_ungz: a.sha256_ungz.as_deref(),
                mtime: a.mtime.as_deref(),
            }
            .check(&who, &ns_dir, &mut p);

            if let Some(w) = &a.withdrawn {
                w.check(&who, &mut p);
                if a.backend.is_some() || a.object.is_some() || a.metadata.is_some() {
                    p.push(format!(
                        "{who}: a withdrawn artifact has no backend, object or metadata"
                    ));
                }
                continue;
            }
            match (&a.backend, &a.object) {
                (Some(backend), Some(object)) => {
                    manifest::check_locator(&who, &self.backends, backend, object, &mut p);
                    self.check_stored(&who, backend, object, &a.sha256, &mut stored, &mut p);
                    if let Some(m) = &a.metadata {
                        self.check_stored(
                            &format!("{who}: metadata"),
                            backend,
                            &m.object,
                            &m.sha256,
                            &mut stored,
                            &mut p,
                        );
                    }
                }
                _ => p.push(format!(
                    "{who}: backend and object are required unless it is withdrawn"
                )),
            }
            if let Some(m) = &a.metadata {
                if !manifest::valid_object(&m.object) {
                    p.push(format!(
                        "{who}: metadata object {:?} is not a safe object name",
                        m.object
                    ));
                }
                if !manifest::valid_hex(&m.sha256, 64) {
                    p.push(format!(
                        "{who}: metadata sha256 must be 64 lowercase hex digits"
                    ));
                }
            }
        }
        result(p)
    }

    /// One place can't hold two different files. `stored` is what is known to
    /// be where so far, by location.
    fn check_stored(
        &self,
        who: &str,
        backend: &str,
        object: &str,
        sha256: &str,
        stored: &mut BTreeMap<String, String>,
        p: &mut Vec<String>,
    ) {
        let Some(place) = manifest::place(&self.backends, backend, object) else {
            return; // Reported already.
        };
        match stored.get(&place) {
            Some(other) if other != sha256 => p.push(format!(
                "{who}: {place} is also listed with another SHA-256, {other}"
            )),
            Some(_) => {}
            None => {
                stored.insert(place, sha256.to_string());
            }
        }
    }

    /// Check that this catalog may replace `old`: nothing published is lost,
    /// changes identity, or comes back after being withdrawn.
    ///
    /// A backend can't move to another host, because its name is also the name
    /// of the Fastly backend that requests go to. New storage needs a new name.
    /// The same goes for static redirect backends. One that is no longer used
    /// goes to `retired_backends`, so comparing with `old` covers all history.
    ///
    /// Locations may change if `moved` is set from then on. So may what only describes the bytes (`size`,
    /// `md5` and so on) or a withdrawal, so that mistakes can be corrected.
    pub fn check_successor(&self, old: &Catalog) -> Result<(), Error> {
        let mut p = Vec::new();
        if self.namespace != old.namespace {
            p.push(format!(
                "namespace can't change from {} to {}",
                old.namespace, self.namespace
            ));
        }
        let origins = self.origins(&mut p);
        for (name, was) in old.origins(&mut p) {
            match origins.get(&name) {
                Some(now) if *now == was => {}
                Some(now) => p.push(format!(
                    "backend {name} can't change from {was} to {now}; give new storage a new name"
                )),
                None => p.push(format!(
                    "backend {name} is no longer used, so retired_backends must list it as {was}"
                )),
            }
        }
        if !self.moved {
            if old.moved {
                p.push("moved must stay true".into());
            }
            for path in self.moved_since(old) {
                p.push(format!(
                    "artifact {path}: it is at another location, so moved must be true"
                ));
            }
        }
        let new: BTreeMap<_, _> = self.artifacts.iter().map(|a| (&a.path, a)).collect();
        for was in &old.artifacts {
            let who = format!("artifact {}", was.path);
            let Some(now) = new.get(&was.path) else {
                p.push(format!("{who}: a published artifact can't be removed"));
                continue;
            };
            for (field, was, now) in [
                ("sha256", &was.sha256, &now.sha256),
                ("name", &was.name, &now.name),
                ("version", &was.version, &now.version),
            ] {
                if was != now {
                    p.push(format!("{who}: {field} can't change from {was} to {now}"));
                }
            }
            if now.withdrawn.is_some() {
                continue;
            }
            if was.withdrawn.is_some() {
                p.push(format!("{who}: a withdrawal can't be undone"));
            }
            if let Some(m) = &was.metadata
                && now.metadata.as_ref().map(|n| &n.sha256) != Some(&m.sha256)
            {
                p.push(format!("{who}: published metadata can't change"));
            }
        }
        result(p)
    }

    /// Check that `manifest` may be active together with this catalog. Do this
    /// before activating a manifest, also as a rollback, and before publishing
    /// a catalog, with the manifest that is active then.
    pub fn check_manifest(&self, manifest: &Manifest) -> Result<(), Error> {
        let mut p = Vec::new();
        if manifest.namespace != self.namespace {
            p.push(format!(
                "the manifest's namespace {} is not the catalog's, {}",
                manifest.namespace, self.namespace
            ));
        }
        // The only backend of the manifest that is used along with a catalog,
        // and where that may redirect to.
        let upstream = manifest.backends.get_key_value(&manifest.upstream.backend);
        let ours = self.origins(&mut p);
        for (name, theirs) in manifest::origins(upstream, &mut p) {
            if let Some(ours) = ours.get(&name)
                && *ours != theirs
            {
                p.push(format!(
                    "backend {name} is {theirs} in the manifest, but {ours} in the catalog"
                ));
            }
        }
        for d in manifest.releases() {
            let who = format!("distribution {}", d.name);
            let Some(a) = self.artifact_by_path(&d.path) else {
                p.push(format!("{who}: {} is not in the catalog", d.path));
                continue;
            };
            if a.withdrawn.is_some() {
                p.push(format!("{who}: {} is withdrawn", d.path));
            }
            for (field, selected, published) in [
                ("sha256", &d.sha256, &a.sha256),
                ("name", &d.name, &a.name),
                ("version", &d.version, &a.version),
            ] {
                if selected != published {
                    p.push(format!(
                        "{who}: {} has {field} {selected}, but {published} in the catalog",
                        d.path
                    ));
                }
            }
        }
        result(p)
    }

    /// Validate this catalog and lay it out for storage as generation `number`.
    /// `previous` is the header of the generation before it.
    pub fn pack(&self, number: u32, previous: Option<&Header>) -> Result<Packed, Error> {
        self.validate()?;
        let json = to_ascii(
            &serde_json::to_string(self).map_err(|e| error(format!("cannot encode: {e}")))?,
        );
        let parts = split(&json);
        let header = Header {
            parts: parts.len(),
            sha256: sha256_hex(json.as_bytes()),
            previous: previous.map(|h| Previous {
                number: number.saturating_sub(1),
                sha256: h.sha256.clone(),
            }),
        };
        header.validate(number)?;
        Ok(Packed { header, parts })
    }

    /// Join and validate the stored parts of the generation with this header.
    pub fn unpack<S: AsRef<str>>(header: &Header, parts: &[S]) -> Result<Self, Error> {
        let json = join(parts, header.parts, &header.sha256).map_err(error)?;
        Self::from_json(&json)
    }
}

/// What clients are told: `withdrawn on 2026-12-01 (security): <note>`.
impl std::fmt::Display for Withdrawn {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let category = match self.category {
            Category::Security => "security",
            Category::Legal => "legal",
            Category::Other => "other",
        };
        write!(f, "withdrawn on {} ({category})", self.date)?;
        match &self.note {
            Some(note) => write!(f, ": {note}"),
            None => Ok(()),
        }
    }
}

impl Withdrawn {
    fn check(&self, who: &str, p: &mut Vec<String>) {
        if !manifest::valid_date(&self.date) {
            p.push(format!(
                "{who}: withdrawal date {:?} must be YYYY-MM-DD",
                self.date
            ));
        }
        if let Some(note) = &self.note
            && (note.trim().is_empty()
                || note.chars().count() > MAX_NOTE_LEN
                || note.chars().any(char::is_control))
        {
            p.push(format!(
                "{who}: withdrawal note must be one line of at most {MAX_NOTE_LEN} characters"
            ));
        }
    }
}

/// A catalog generation as it is stored: `header` at [`header_key`], and each
/// of `parts` at [`part_key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packed {
    pub header: Header,
    pub parts: Vec<String>,
}

/// Describes the parts of one generation, so that missing or mixed ones are
/// noticed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Header {
    pub parts: usize,
    /// SHA-256 of the joined parts.
    pub sha256: String,
    /// The generation this one replaced. Absent only for the first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<Previous>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Previous {
    pub number: u32,
    pub sha256: String,
}

impl Header {
    /// Parse and validate the header of generation `number`.
    pub fn from_json(number: u32, text: &str) -> Result<Self, Error> {
        let header: Header = parse("header", text)?;
        header.validate(number)?;
        Ok(header)
    }

    fn validate(&self, number: u32) -> Result<(), Error> {
        let mut p = Vec::new();
        if !(1..=MAX_PARTS).contains(&self.parts) {
            p.push(format!(
                "header: {} parts, but there must be 1 to {MAX_PARTS}",
                self.parts
            ));
        }
        if !manifest::valid_hex(&self.sha256, 64) {
            p.push("header: sha256 must be 64 lowercase hex digits".into());
        }
        match (number, &self.previous) {
            (0, _) => p.push("generations are numbered from 1".into()),
            (1, None) => {}
            (1, Some(_)) => p.push("header: generation 1 has no previous one".into()),
            (_, None) => p.push(format!(
                "header: generation {number} must name the previous one"
            )),
            (_, Some(prev)) => {
                if prev.number != number - 1 {
                    p.push(format!(
                        "header: the generation before {number} can't be {}",
                        prev.number
                    ));
                }
                if !manifest::valid_hex(&prev.sha256, 64) {
                    p.push("header: previous sha256 must be 64 lowercase hex digits".into());
                }
            }
        }
        result(p)
    }
}

/// The key of the header of generation `number`.
pub fn header_key(number: u32) -> String {
    format!("catalog_{number}")
}

/// The key of part `index`, from 0, of generation `number`.
pub fn part_key(number: u32, index: usize) -> String {
    format!("catalog_{number}_{index}")
}

/// Read the `catalog` pointer: a number from 1, with no sign or leading zero.
/// Surrounding white space is ignored.
pub fn parse_number(text: &str) -> Result<u32, Error> {
    let s = text.trim();
    s.parse()
        .ok()
        .filter(|&n: &u32| n > 0 && n.to_string() == s)
        .ok_or_else(|| error(format!("invalid catalog number {text:?}")))
}

fn parse<T: DeserializeOwned>(what: &str, text: &str) -> Result<T, Error> {
    serde_json::from_str(text).map_err(|e| error(format!("{what}: {e}")))
}

fn error(problem: impl Into<String>) -> Error {
    Error::Catalog(vec![problem.into()])
}

fn result(problems: Vec<String>) -> Result<(), Error> {
    if problems.is_empty() {
        Ok(())
    } else {
        Err(Error::Catalog(problems))
    }
}

/// Split text that is all [ASCII](to_ascii) into values that can be stored.
pub(crate) fn split(json: &str) -> Vec<String> {
    // So any split is on a character boundary.
    json.as_bytes()
        .chunks(MAX_PART_LEN)
        .map(|c| c.iter().map(|&b| char::from(b)).collect())
        .collect()
}

/// Join stored parts, if they are what the header says.
pub(crate) fn join<S: AsRef<str>>(
    parts: &[S],
    count: usize,
    sha256: &str,
) -> Result<String, String> {
    // Before joining them. The header may not have been validated.
    if parts.len() > MAX_PARTS {
        return Err(format!("more than {MAX_PARTS} parts"));
    }
    if parts.len() != count {
        return Err(format!("{} parts instead of {count}", parts.len()));
    }
    for (i, part) in parts.iter().map(AsRef::as_ref).enumerate() {
        if !part.is_ascii() {
            return Err(format!("part {i} is not ASCII"));
        }
        if part.len() > MAX_PART_LEN {
            return Err(format!("part {i} is longer than {MAX_PART_LEN} characters"));
        }
    }
    let json: String = parts.iter().map(AsRef::as_ref).collect();
    let is = sha256_hex(json.as_bytes());
    if is != sha256 {
        return Err(format!(
            "the parts have SHA-256 {is}, but the header says {sha256}"
        ));
    }
    Ok(json)
}

/// The number in `<prefix><N>` or `<prefix><N>_<i>`.
pub(crate) fn number_in(key: &str, prefix: &str) -> Option<u32> {
    let rest = key.strip_prefix(prefix)?;
    let (number, part) = rest.split_once('_').unwrap_or((rest, "0"));
    part.parse::<u32>().ok()?;
    number.parse().ok()
}

/// Escape what isn't ASCII in JSON text, where it can only be in strings.
/// Config Stores don't accept every character, and count them, not bytes.
pub(crate) fn to_ascii(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const SAMPLE: &str = include_str!("../tests/fixtures/catalog.json");
    const TOOLS: &str = "L/LO/LOCAL/Personal-Tools-0.01.tar.gz";

    /// Artifacts 0 and 1 are what the sample manifest selects, 2 is
    /// historical and 3 is withdrawn.
    fn sample() -> Value {
        serde_json::from_str(SAMPLE).unwrap()
    }

    fn catalog(v: &Value) -> Catalog {
        Catalog::from_json(&v.to_string()).unwrap()
    }

    fn manifest() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/manifest.json")).unwrap()
    }

    fn withdraw(v: &mut Value, i: usize) {
        let a = v["artifacts"][i].as_object_mut().unwrap();
        for field in ["backend", "object", "metadata"] {
            a.remove(field);
        }
        a.insert(
            "withdrawn".into(),
            json!({"date": "2026-12-29", "category": "other"}),
        );
    }

    #[track_caller]
    fn fails<T: std::fmt::Debug>(result: Result<T, Error>, want: &str) {
        let err = result.unwrap_err().to_string();
        assert!(err.contains(want), "missing {want:?} in: {err}");
    }

    #[test]
    fn sample_catalog_is_valid() {
        let c = Catalog::from_json(SAMPLE).unwrap();
        assert_eq!(c.artifacts.len(), 4);
        assert_eq!(
            c.artifact_by_path(TOOLS).unwrap().availability(),
            Some(Availability::Available {
                backend: "local-kv",
                object: "Personal-Tools-0.01.tar.gz"
            })
        );
        let Some(Availability::Withdrawn(w)) = c.artifacts[3].availability() else {
            panic!("not withdrawn");
        };
        assert_eq!(w.category, Category::Security);
        assert_eq!(w.note.as_deref(), Some("Use 1.24.1 or later"));
        assert_eq!(c.artifact_by_path("L/LO/LOCAL/Nope-1.0.tar.gz"), None);

        let json = serde_json::to_string(&c).unwrap();
        assert_eq!(Catalog::from_json(&json).unwrap(), c);
    }

    #[test]
    fn a_new_overlay_has_an_empty_catalog() {
        catalog(&json!({"catalog_version": 1, "namespace": "LOCAL", "artifacts": []}));
    }

    #[test]
    fn unknown_versions_and_fields_are_rejected() {
        fails(
            Catalog::from_json(r#"{"catalog_version": 2, "shards": []}"#),
            "unsupported catalog_version 2",
        );
        fails(Catalog::from_json("{}"), "missing or non-integer");
        fails(Catalog::from_json("nope"), "catalog: ");

        for pointer in [
            "",
            "/backends/github",
            "/artifacts/0",
            "/artifacts/0/metadata",
            "/artifacts/3/withdrawn",
        ] {
            let mut v = sample();
            v.pointer_mut(pointer).unwrap()["surprise"] = json!(1);
            fails(
                Catalog::from_json(&v.to_string()),
                "unknown field `surprise`",
            );
        }
    }

    #[test]
    fn repeated_fields_are_rejected() {
        let text = SAMPLE.replacen(
            r#""category": "security""#,
            r#""category": "other", "category": "security""#,
            1,
        );
        assert_ne!(text, SAMPLE);
        fails(Catalog::from_json(&text), "duplicate field `category`");
    }

    #[test]
    fn repeated_backends_are_rejected() {
        // As text: a `Value` would drop the first of the two.
        let text = SAMPLE.replacen(
            r#""backends": {"#,
            r#""backends": {"github": {"type": "kv", "store": "x"},"#,
            1,
        );
        assert_ne!(text, SAMPLE);
        fails(Catalog::from_json(&text), "duplicate backend \"github\"");
    }

    #[test]
    fn one_place_holds_one_file() {
        let want = "is also listed with another SHA-256";
        let archive = sample()["artifacts"][0].clone();
        let (object, sha256) = (&archive["object"], &archive["sha256"]);
        let tools = sample()["artifacts"][1].clone();

        // Two archives, in an HTTP backend and in a KV store.
        let mut v = sample();
        v["artifacts"][1]["backend"] = "github".into();
        v["artifacts"][1]["object"] = object.clone();
        fails(Catalog::from_json(&v.to_string()), want);
        // The same bytes may have two paths.
        v["artifacts"][1]["sha256"] = sha256.clone();
        catalog(&v);

        let mut v = sample();
        v["artifacts"][2]["object"] = tools["object"].clone();
        fails(Catalog::from_json(&v.to_string()), want);
        v["artifacts"][2]["sha256"] = tools["sha256"].clone();
        catalog(&v);

        // An archive and metadata, its own or another's.
        let mut v = sample();
        v["artifacts"][0]["metadata"]["object"] = object.clone();
        fails(Catalog::from_json(&v.to_string()), want);

        let mut v = sample();
        v["artifacts"][1]["metadata"] =
            json!({"object": "Personal-Tools-0.001.tar.gz", "sha256": sha256});
        fails(Catalog::from_json(&v.to_string()), want);

        // Two metadata documents.
        let mut v = sample();
        v["artifacts"][1]["metadata"] = json!({"object": "m.json", "sha256": sha256});
        v["artifacts"][2]["metadata"] = json!({"object": "m.json", "sha256": tools["sha256"]});
        fails(Catalog::from_json(&v.to_string()), want);
        v["artifacts"][2]["metadata"]["sha256"] = sha256.clone();
        catalog(&v);

        // The same object name in different backends is no conflict.
        let mut v = sample();
        v["artifacts"][1]["object"] = object.clone();
        catalog(&v);

        // Different names for the same place.
        let mut v = sample();
        v["backends"]["example"] =
            json!({"type": "http", "base_url": "https://GitHub.com/example/"});
        v["artifacts"][1]["backend"] = "example".into();
        v["artifacts"][1]["object"] = object
            .as_str()
            .unwrap()
            .strip_prefix("example/")
            .unwrap()
            .into();
        fails(Catalog::from_json(&v.to_string()), want);
    }

    #[test]
    fn invalid_artifacts() {
        for (i, field, value, want) in [
            (0, "sha256", json!("00"), "sha256 must be 64"),
            (0, "md5", json!("00"), "md5 must be 32"),
            (0, "mtime", json!("today"), "must be YYYY-MM-DD"),
            (0, "name", json!("Foo::Bar"), "invalid distribution name"),
            (0, "name", json!("Other"), "look like a release of Other"),
            (0, "version", json!(""), "invalid version"),
            (
                0,
                "path",
                json!("A/AU/AUTHOR/Foo-Bar-1.24.1.tar.gz"),
                "directly under",
            ),
            (0, "path", json!("L/LO/LOCAL/CHECKSUMS"), "directly under"),
            (0, "path", json!(TOOLS), "listed more than once"),
            (
                0,
                "backend",
                json!("nope"),
                "backend \"nope\" is not defined",
            ),
            (0, "backend", json!(null), "backend and object are required"),
            (0, "object", json!(null), "backend and object are required"),
            (0, "object", json!("../x"), "not a safe object name"),
            (
                0,
                "metadata",
                json!({"object": "/x", "sha256": "0"}),
                "metadata object",
            ),
            (
                0,
                "metadata",
                json!({"object": "x", "sha256": "0"}),
                "metadata sha256",
            ),
            (
                3,
                "backend",
                json!("github"),
                "withdrawn artifact has no backend",
            ),
            (3, "object", json!("x"), "withdrawn artifact has no backend"),
        ] {
            let mut v = sample();
            v["artifacts"][i][field] = value;
            fails(Catalog::from_json(&v.to_string()), want);
        }
    }

    #[test]
    fn invalid_withdrawals() {
        for (field, value, want) in [
            ("date", json!("soon"), "withdrawal date"),
            ("category", json!("embarrassing"), "unknown variant"),
            ("note", json!(" "), "withdrawal note"),
            ("note", json!("a\nb"), "withdrawal note"),
            ("note", json!("x".repeat(501)), "withdrawal note"),
        ] {
            let mut v = sample();
            v["artifacts"][3]["withdrawn"][field] = value;
            fails(Catalog::from_json(&v.to_string()), want);
        }
    }

    #[test]
    fn invalid_catalogs() {
        let mut v = sample();
        v["namespace"] = "local".into();
        v["backends"]["github"]["base_url"] = "ftp://example.com".into();
        let err = Catalog::from_json(&v.to_string()).unwrap_err().to_string();
        assert!(err.contains("PAUSE-style author ID"), "{err}");
        assert!(err.contains("backend github: base_url"), "{err}");
    }

    #[test]
    fn allowed_changes() {
        let old = catalog(&sample());
        old.check_successor(&old).unwrap();

        // Add an artifact.
        let mut v = sample();
        let mut added = v["artifacts"][1].clone();
        added["version"] = "0.02".into();
        added["path"] = "L/LO/LOCAL/Personal-Tools-0.02.tar.gz".into();
        v["artifacts"].as_array_mut().unwrap().insert(0, added);
        catalog(&v).check_successor(&old).unwrap();

        // Move an artifact and its metadata, and add metadata to another.
        let mut v = sample();
        v["artifacts"][0]["backend"] = "local-kv".into();
        v["artifacts"][0]["object"] = "elsewhere".into();
        v["artifacts"][0]["metadata"]["object"] = "elsewhere.json".into();
        v["artifacts"][1]["metadata"] = json!({"object": "x", "sha256": "0".repeat(64)});
        let want = "Foo-Bar-1.24.1.tar.gz: it is at another location, so moved must be true";
        fails(catalog(&v).check_successor(&old), want);
        v["moved"] = true.into();
        let moved = catalog(&v);
        moved.check_successor(&old).unwrap();
        // That can't be forgotten, also if everything is back where it was.
        moved.check_successor(&moved).unwrap();
        fails(old.check_successor(&moved), "moved must stay true");
        // Only the metadata.
        let mut v = sample();
        v["artifacts"][0]["metadata"]["object"] = "elsewhere.json".into();
        fails(catalog(&v).check_successor(&old), want);

        // Withdraw one, with its metadata, and reword an earlier withdrawal.
        let mut v = sample();
        withdraw(&mut v, 0);
        v["artifacts"][3]["withdrawn"]["note"] = "Use 1.24.1".into();
        catalog(&v).check_successor(&old).unwrap();

        // Correct what only describes the bytes.
        let mut v = sample();
        v["artifacts"][1]["mtime"] = "2026-11-27".into();
        catalog(&v).check_successor(&old).unwrap();
    }

    #[test]
    fn history_cannot_be_changed() {
        let old = catalog(&sample());
        for (i, field, value, want) in [
            (0, "sha256", json!("0".repeat(64)), "sha256 can't change"),
            (3, "sha256", json!("0".repeat(64)), "sha256 can't change"),
            (0, "version", json!("1.24.2"), "version can't change"),
            (0, "metadata", json!(null), "metadata can't change"),
            (
                0,
                "metadata",
                json!({"object": "x", "sha256": "0".repeat(64)}),
                "metadata can't change",
            ),
        ] {
            let mut v = sample();
            v["artifacts"][i][field] = value;
            fails(catalog(&v).check_successor(&old), want);
        }

        // Available, historical or withdrawn, a record stays.
        for i in [0, 2, 3] {
            let mut v = sample();
            v["artifacts"].as_array_mut().unwrap().remove(i);
            fails(catalog(&v).check_successor(&old), "can't be removed");
        }

        let mut v = sample();
        let a = v["artifacts"][3].as_object_mut().unwrap();
        a.remove("withdrawn");
        a.insert("backend".into(), "github".into());
        a.insert("object".into(), "x".into());
        fails(catalog(&v).check_successor(&old), "can't be undone");

        let text = SAMPLE
            .replace("\"LOCAL\"", "\"OTHER\"")
            .replace("L/LO/LOCAL/", "O/OT/OTHER/");
        fails(
            Catalog::from_json(&text).unwrap().check_successor(&old),
            "namespace can't change from LOCAL to OTHER",
        );
    }

    #[test]
    fn a_backend_stays_at_its_origin() {
        let old = catalog(&sample());
        for url in [
            "http://github.com",
            "https://example.com",
            "https://github.com:8443",
        ] {
            let mut v = sample();
            v["backends"]["github"]["base_url"] = url.into();
            fails(
                catalog(&v).check_successor(&old),
                "backend github can't change from https://github.com to",
            );
            // Under a new name it can.
            let mut v = sample();
            v["backends"]["new"] = json!({"type": "http", "base_url": url});
            v["artifacts"][0]["backend"] = "new".into();
            v["moved"] = true.into();
            catalog(&v).check_successor(&old).unwrap();
        }
        // The same origin, but another path and other options.
        let mut v = sample();
        v["backends"]["github"]["base_url"] = "https://GitHub.com:443/example".into();
        v["backends"]["github"]["delivery"] = "proxy".into();
        v["moved"] = true.into();
        catalog(&v).check_successor(&old).unwrap();
    }

    /// Make the sample's `github` backend follow redirects to `host` with the
    /// static backend `assets`.
    fn redirect(v: &mut Value, host: &str) {
        v["backends"]["github"]["redirects"] =
            json!({"allow": [{"host": host, "backend": "assets"}]});
    }

    #[test]
    fn a_static_redirect_backend_stays_at_its_origin() {
        let mut v = sample();
        redirect(&mut v, "a.example");
        let old = catalog(&v);
        let want = "backend assets can't change from https://a.example to https://b.example";

        redirect(&mut v, "b.example");
        fails(catalog(&v).check_successor(&old), want);

        // As a backend of its own, whichever it was before.
        let mut top = sample();
        top["backends"]["assets"] = json!({"type": "http", "base_url": "https://b.example"});
        fails(catalog(&top).check_successor(&old), want);
        fails(
            old.check_successor(&catalog(&top)),
            "backend assets can't change from https://b.example to https://a.example",
        );
        top["backends"]["assets"]["base_url"] = "https://a.example/files".into();
        catalog(&top).check_successor(&old).unwrap();
        old.check_successor(&catalog(&top)).unwrap();

        // Both at once, in one catalog.
        top["backends"]["assets"]["base_url"] = "https://b.example".into();
        redirect(&mut top, "a.example");
        fails(
            Catalog::from_json(&top.to_string()),
            "backend assets can't be both",
        );

        // No longer allowed, or with a dynamic backend.
        for allow in [json!([]), json!([{"host": "a.example"}])] {
            v["backends"]["github"]["redirects"]["allow"] = allow;
            v.as_object_mut().unwrap().remove("retired_backends");
            fails(
                catalog(&v).check_successor(&old),
                "retired_backends must list it as https://a.example",
            );
            v["retired_backends"] = json!({"assets": "https://a.example"});
            catalog(&v).check_successor(&old).unwrap();
        }
    }

    #[test]
    fn a_retired_backend_name_keeps_its_origin() {
        let first = catalog(&sample());

        // Everything moves away from `github`.
        let mut v = sample();
        v["moved"] = true.into();
        v["artifacts"][0]["backend"] = "local-kv".into();
        v["backends"].as_object_mut().unwrap().remove("github");
        let want = "retired_backends must list it as https://github.com";
        fails(catalog(&v).check_successor(&first), want);
        // A KV backend of that name doesn't use the Fastly backend.
        let mut kv = v.clone();
        kv["backends"]["github"] = json!({"type": "kv", "store": "x"});
        fails(catalog(&kv).check_successor(&first), want);
        v["retired_backends"] = json!({"github": "https://example.org"});
        fails(
            catalog(&v).check_successor(&first),
            "backend github can't change from https://github.com",
        );
        v["retired_backends"] = json!({"github": "https://github.com"});
        let second = catalog(&v);
        second.check_successor(&first).unwrap();

        // The name comes back with another origin, also if the list is cut.
        let mut v = sample();
        v["backends"]["github"]["base_url"] = "https://example.org".into();
        fails(
            catalog(&v).check_successor(&second),
            "backend github can't change from https://github.com to https://example.org",
        );
        v["retired_backends"] = json!({"github": "https://github.com"});
        fails(
            Catalog::from_json(&v.to_string()),
            "backend github can't be both https://example.org and https://github.com",
        );

        // With the same origin it can come back, listed or not.
        let mut v = sample();
        v["moved"] = true.into();
        catalog(&v).check_successor(&second).unwrap();
        v["retired_backends"] = json!({"github": "https://github.com"});
        catalog(&v).check_successor(&second).unwrap();

        // It stays listed while it isn't used.
        let mut v = serde_json::to_value(&second).unwrap();
        v.as_object_mut().unwrap().remove("retired_backends");
        fails(catalog(&v).check_successor(&second), want);
    }

    #[test]
    fn invalid_retired_backends() {
        for origin in [
            "github.com",
            "ftp://github.com",
            "https://github.com/",
            "https://github.com/x",
            "https://GitHub.com",
            "https://github.com:443",
        ] {
            let mut v = sample();
            v["retired_backends"] = json!({"old": origin});
            fails(Catalog::from_json(&v.to_string()), "must be an origin");
        }
        let mut v = sample();
        v["retired_backends"] = json!({"no good": "https://github.com"});
        fails(Catalog::from_json(&v.to_string()), "\"no good\" is invalid");

        let text = SAMPLE.replacen(
            '{',
            r#"{"retired_backends": {"a": "https://a.example", "a": "https://b.example"},"#,
            1,
        );
        fails(Catalog::from_json(&text), "duplicate backend \"a\"");
    }

    #[test]
    fn the_upstream_backend_is_the_same_in_both() {
        let m = Manifest::from_json(&manifest().to_string()).unwrap();
        let mut v = sample();
        v["backends"]["cpan"] = json!({"type": "http", "base_url": "https://cpan.metacpan.org/x"});
        catalog(&v).check_manifest(&m).unwrap();
        v["backends"]["cpan"]["base_url"] = "https://www.cpan.org".into();
        fails(
            catalog(&v).check_manifest(&m),
            "backend cpan is https://cpan.metacpan.org in the manifest, but https://www.cpan.org",
        );
        // Nor may it be reused for the upstream after it was retired.
        let mut v = sample();
        v["retired_backends"] = json!({"cpan": "https://www.cpan.org"});
        fails(catalog(&v).check_manifest(&m), "backend cpan is");

        // The static backends that upstream redirects use.
        let mut m = manifest();
        m["backends"]["cpan"]["redirects"] =
            json!({"allow": [{"host": "a.example", "backend": "assets"}]});
        let m = Manifest::from_json(&m.to_string()).unwrap();
        let mut v = sample();
        redirect(&mut v, "a.example");
        catalog(&v).check_manifest(&m).unwrap();
        redirect(&mut v, "b.example");
        let want = "backend assets is https://a.example in the manifest, but https://b.example";
        fails(catalog(&v).check_manifest(&m), want);
        let mut v = sample();
        v["backends"]["assets"] = json!({"type": "http", "base_url": "https://b.example"});
        fails(catalog(&v).check_manifest(&m), want);

        // An old location of artifacts doesn't matter.
        let mut v = sample();
        v["backends"]["github"]["base_url"] = "https://new.example".into();
        catalog(&v).check_manifest(&m).unwrap();
    }

    #[test]
    fn a_name_cannot_be_reinterpreted() {
        // `Foo-1.2-3` can be read in two ways, but only one was published.
        let mut v = sample();
        v["artifacts"][2]["name"] = "Foo".into();
        v["artifacts"][2]["version"] = "1.2-3".into();
        v["artifacts"][2]["path"] = "L/LO/LOCAL/Foo-1.2-3.tar.gz".into();
        let old = catalog(&v);
        v["artifacts"][2]["name"] = "Foo-1.2".into();
        fails(catalog(&v).check_successor(&old), "name can't change");
    }

    #[test]
    fn manifests_select_from_the_catalog() {
        let check = |c: &Value, m: &Value| {
            catalog(c).check_manifest(&Manifest::from_json(&m.to_string()).unwrap())
        };
        check(&sample(), &manifest()).unwrap();

        // Where the manifest says the bytes are doesn't matter.
        let mut m = manifest();
        m["distributions"][0]["object"] = "retired".into();
        check(&sample(), &m).unwrap();

        // Suppressions publish nothing.
        let mut m = manifest();
        m["distributions"] = json!([{"name": "X", "kind": "suppressed", "rationale": "r"}]);
        check(&sample(), &m).unwrap();

        let mut c = sample();
        c["artifacts"].as_array_mut().unwrap().remove(1);
        fails(check(&c, &manifest()), "is not in the catalog");

        // Rolling back to a manifest that selects a withdrawn release.
        let mut c = sample();
        withdraw(&mut c, 1);
        fails(check(&c, &manifest()), "0.01.tar.gz is withdrawn");

        let mut m = manifest();
        m["distributions"][1]["sha256"] = "0".repeat(64).into();
        fails(check(&sample(), &m), "has sha256 0000");

        let mut m = manifest();
        m["distributions"][1]["version"] = "0.1".into();
        fails(check(&sample(), &m), "has version 0.1, but 0.01");

        let mut m = manifest();
        m["namespace"] = "OTHER".into();
        m["distributions"] = json!([]);
        fails(check(&sample(), &m), "namespace OTHER is not");
    }

    /// The sample with enough artifacts for several parts, and a note with
    /// characters of every UTF-8 length.
    fn big() -> Catalog {
        let mut c = catalog(&sample());
        c.artifacts[3].withdrawn.as_mut().unwrap().note = Some("é € 🐪 \"\\".into());
        for i in 0..60 {
            let mut a = c.artifacts[1].clone();
            a.version = format!("1.{i}");
            a.path = format!("L/LO/LOCAL/Personal-Tools-1.{i}.tar.gz");
            c.artifacts.push(a);
        }
        c
    }

    #[test]
    fn packs_and_unpacks() {
        let first = catalog(&sample()).pack(1, None).unwrap();
        assert_eq!((first.header.parts, first.parts.len()), (1, 1));

        let big = big();
        let second = big.pack(2, Some(&first.header)).unwrap();
        assert!(second.parts.len() > 1);
        assert!(
            second
                .parts
                .iter()
                .all(|p| p.is_ascii() && p.len() <= MAX_PART_LEN)
        );
        assert_eq!(
            second.header.previous,
            Some(Previous {
                number: 1,
                sha256: first.header.sha256.clone()
            })
        );
        let json = serde_json::to_string(&second.header).unwrap();
        let header = Header::from_json(2, &json).unwrap();
        assert_eq!(Catalog::unpack(&header, &second.parts).unwrap(), big);
    }

    #[test]
    fn missing_or_mixed_parts_are_noticed() {
        let Packed { header, mut parts } = big().pack(1, None).unwrap();
        fails(Catalog::unpack(&header, &parts[1..]), "parts instead of");
        parts.swap(0, 1);
        fails(Catalog::unpack(&header, &parts), "the header says");
    }

    #[test]
    fn part_limits_apply_whatever_the_digest() {
        let header = |parts: &[String]| Header {
            parts: parts.len(),
            sha256: sha256_hex(parts.concat().as_bytes()),
            previous: None,
        };
        let json = serde_json::to_string(&catalog(&sample())).unwrap();
        let padded = |len: usize| vec![format!("{json}{}", " ".repeat(len - json.len()))];
        let parts = padded(MAX_PART_LEN);
        Catalog::unpack(&header(&parts), &parts).unwrap();
        let parts = padded(MAX_PART_LEN + 1);
        fails(Catalog::unpack(&header(&parts), &parts), "part 0 is longer");

        let parts = vec![json.replace("Use 1.24.1", "Usé 1.24.1")];
        fails(
            Catalog::unpack(&header(&parts), &parts),
            "part 0 is not ASCII",
        );

        let mut parts = vec![String::new(); MAX_PARTS];
        parts.push(json);
        fails(
            Catalog::unpack(&header(&parts), &parts),
            "more than 500 parts",
        );
        fails(Catalog::unpack::<String>(&header(&[]), &[]), "catalog: ");
    }

    #[test]
    fn invalid_catalogs_are_not_packed() {
        let mut c = catalog(&sample());
        c.artifacts[0].backend = None;
        fails(c.pack(1, None), "backend and object are required");
        let c = catalog(&sample());
        fails(c.pack(2, None), "must name the previous one");
        fails(c.pack(0, None), "numbered from 1");
    }

    #[test]
    fn invalid_headers() {
        let sha = "0".repeat(64);
        for (number, v, want) in [
            (1, json!({"parts": 0, "sha256": sha}), "0 parts"),
            (1, json!({"parts": 501, "sha256": sha}), "501 parts"),
            (1, json!({"parts": 1, "sha256": "0"}), "sha256 must be"),
            (
                1,
                json!({"parts": 1, "sha256": sha, "x": 1}),
                "unknown field",
            ),
            (
                1,
                json!({"parts": 1, "sha256": sha, "previous": {"number": 0, "sha256": sha}}),
                "has no previous one",
            ),
            (
                3,
                json!({"parts": 1, "sha256": sha, "previous": {"number": 1, "sha256": sha}}),
                "before 3 can't be 1",
            ),
            (
                2,
                json!({"parts": 1, "sha256": sha, "previous": {"number": 1, "sha256": "0"}}),
                "previous sha256",
            ),
        ] {
            fails(Header::from_json(number, &v.to_string()), want);
        }
    }

    #[test]
    fn keys_and_numbers() {
        assert_eq!(header_key(12), "catalog_12");
        assert_eq!(part_key(12, 0), "catalog_12_0");
        assert_eq!(parse_number("12\n").unwrap(), 12);
        for bad in ["", "0", "01", "+1", "-1", "1.0", "x", "4294967296"] {
            fails(parse_number(bad), "invalid catalog number");
        }
    }
}
