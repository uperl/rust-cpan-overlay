//! The metadata document of one release: what a MetaCPAN-like API needs to know
//! about it, but routing doesn't. See section 7 of `docs/HISTORICAL-ARTIFACTS.md`.
//!
//! A document is stored next to the archive, and the catalog has its SHA-256, so
//! **it can never be changed after it was published**.

use std::collections::BTreeMap;

use serde::de::{Error as _, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::catalog::Artifact;
use crate::manifest::{self, Distribution, Kind, Patch, Source, UpstreamBase};

/// The only version of the documents this build understands.
pub const METADATA_VERSION: u32 = 1;

/// The longest document, in bytes. The overlay doesn't read more, so a longer one must never
/// be published.
pub const MAX_DOCUMENT_LEN: usize = 1024 * 1024;

/// Version ranges by module, by relationship (`requires`), by phase (`runtime`).
/// `perl` is the required Perl version.
pub type Phases = BTreeMap<String, BTreeMap<String, BTreeMap<String, String>>>;

/// What is known about a release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Document {
    pub metadata_version: u32,
    pub name: String,
    pub version: String,
    /// Path relative to `authors/id/`, as in the catalog.
    pub path: String,
    /// Lowercase hex SHA-256 of the archive, not of this document.
    pub sha256: String,
    /// Publication date as `YYYY-MM-DD`, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    pub kind: Kind,
    /// The release that a patched one is based on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<UpstreamBase>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patches: Vec<Patch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    /// Package name to version (`null` for `undef`), as in the manifest.
    pub provides: BTreeMap<String, Option<String>>,
    pub prerequisites: Prerequisites,
    /// What else the archive's META file says, if it has a readable one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<About>,
}

/// Prerequisites, and how much of them is known. There is no way to leave the
/// status out, or to have a list together with `unknown`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Prerequisites {
    /// These are all. A phase that isn't there has none.
    Complete(Known),
    /// These are declared, but configuring the release can change them.
    Dynamic(Known),
    /// Nothing is known, which doesn't mean that there are none.
    // Not a unit variant: serde would ignore other fields then.
    Unknown {},
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Known {
    pub phases: Phases,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub optional_features: BTreeMap<String, Feature>,
}

/// More prerequisites, for something that a user may choose.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Feature {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub phases: Phases,
}

/// Descriptive fields of a META file, with their names and values from version 2
/// of its specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct About {
    #[serde(rename = "abstract", default, skip_serializing_if = "Option::is_none")]
    pub abstract_: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub author: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub license: Vec<String>,
    /// `stable`, `testing` or `unstable`.
    pub release_status: String,
}

impl Document {
    /// Describe `artifact`, of which `described` is the manifest entry. What they
    /// both have must be the same: see [`Document::check`].
    pub fn new(
        artifact: &Artifact,
        described: &Distribution,
        prerequisites: Prerequisites,
        about: Option<About>,
    ) -> Result<Self, Vec<String>> {
        let document = Document {
            metadata_version: METADATA_VERSION,
            name: described.name.clone(),
            version: described.version.clone(),
            path: described.path.clone(),
            sha256: described.sha256.clone(),
            // The catalog's can be a correction.
            date: artifact.mtime.clone().or_else(|| described.mtime.clone()),
            kind: described.kind,
            upstream: described.upstream.clone(),
            patches: described.patches.clone(),
            source: described.source.clone(),
            provides: described.provides.clone(),
            prerequisites,
            about,
        };
        document.check(artifact)?;
        Ok(document)
    }

    /// Parse a document, and check that it is about `artifact`.
    pub fn from_json(text: &str, artifact: &Artifact) -> Result<Self, Vec<String>> {
        let one = |e: String| vec![e];
        check_len(text).map_err(one)?;
        // Maps would keep the last of several values without a word.
        let Unique(raw) = serde_json::from_str(text).map_err(|e| one(e.to_string()))?;
        match raw.get("metadata_version").and_then(|v| v.as_u64()) {
            Some(v) if v == u64::from(METADATA_VERSION) => {}
            Some(v) => {
                return Err(one(format!(
                    "unsupported metadata_version {v} (this build supports {METADATA_VERSION})"
                )));
            }
            None => return Err(one("missing or non-integer metadata_version".into())),
        }
        let document: Document = serde_json::from_value(raw).map_err(|e| one(e.to_string()))?;
        document.check(artifact)?;
        Ok(document)
    }

    /// The text to publish. It is the same whenever the document is.
    pub fn to_json(&self) -> String {
        let mut json = serde_json::to_string_pretty(self).expect("only strings as keys");
        json.push('\n');
        json
    }

    /// Check that this is about `artifact`, and consistent. The date isn't
    /// compared, since the catalog's can be corrected.
    pub fn check(&self, artifact: &Artifact) -> Result<(), Vec<String>> {
        let mut p = Vec::new();
        for (field, is, want) in [
            ("name", &self.name, &artifact.name),
            ("version", &self.version, &artifact.version),
            ("path", &self.path, &artifact.path),
            ("sha256", &self.sha256, &artifact.sha256),
        ] {
            if is != want {
                p.push(format!("{field} is {is}, but {want} in the catalog"));
            }
        }
        if let Some(date) = &self.date
            && !manifest::valid_date(date)
        {
            p.push(format!("date {date:?} is not YYYY-MM-DD"));
        }
        let who = format!("release {}", self.name);
        manifest::check_provides(&who, &self.provides, &mut p);
        // The same as in the catalog, which is valid, so this is its namespace.
        let ns_dir = artifact.path.rsplit_once('/').map_or("", |(dir, _)| dir);
        let ns_dir: Vec<_> = ns_dir.split('/').take(3).collect();
        let upstream = self.upstream.as_ref();
        manifest::check_base(&who, self.kind, upstream, &ns_dir.join("/"), &mut p);
        if let Prerequisites::Complete(known) | Prerequisites::Dynamic(known) = &self.prerequisites
        {
            let features = known.optional_features.values().map(|f| &f.phases);
            for phases in std::iter::once(&known.phases).chain(features) {
                let modules = phases.values().flat_map(|p| p.values()).flatten();
                for (module, range) in modules.filter(|(_, range)| !valid_range(range)) {
                    p.push(format!("{module} has invalid version range {range:?}"));
                }
            }
        }
        if p.is_empty() { Ok(()) } else { Err(p) }
    }
}

/// Whether the text of a document isn't too long.
pub fn check_len(text: &str) -> Result<(), String> {
    match text.len() {
        0..=MAX_DOCUMENT_LEN => Ok(()),
        len => Err(format!(
            "the document has {len} bytes, and {MAX_DOCUMENT_LEN} is the most"
        )),
    }
}

/// Whether this is a version range as in `CPAN::Meta::Spec`: a version, or clauses
/// with an operator and a version each, separated by commas. Whatever this accepts,
/// `CPAN::Meta::Requirements` does too.
pub fn valid_range(range: &str) -> bool {
    clauses(range).is_some()
}

/// The clauses of a [valid](valid_range) range, each with its operator, or `""`.
pub(crate) fn clauses(range: &str) -> Option<Vec<(&'static str, &str)>> {
    // Perl allows white space everywhere but there.
    if range.ends_with(char::is_whitespace) {
        return None;
    }
    let clause = |clause: &'_ str| -> (&'static str, usize) {
        let ops = ["<=", ">=", "==", "!=", "<", ">"];
        let op = ops.into_iter().find(|op| clause.starts_with(op));
        (op.unwrap_or(""), op.map_or(0, str::len))
    };
    range
        .split(',')
        .map(|text| {
            let text = text.trim();
            let (op, len) = clause(text);
            let version = text[len..].trim_start();
            valid_version(version).then_some((op, version))
        })
        .collect()
}

/// Whether Perl accepts this version, as the "lax" rules of `version.pm` say.
/// [`crate::version::parse`] is for comparing, and accepts more.
fn valid_version(version: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    // One underscore, after a digit of the last part of several.
    if let Some((number, alpha)) = version.split_once('_')
        && (!digits(alpha) || !number.contains('.') || number.ends_with('.'))
    {
        return false;
    }
    // It doesn't separate anything: `1.2.3_4` has the parts 1, 2 and 34.
    let number = version.replacen('_', "", 1);
    // Perl can't hold more, and counts leading zeros.
    let part = |s: &str| digits(s) && s.len() <= 10 && s.parse::<i32>().is_ok();
    if let Some(dotted) = number.strip_prefix('v') {
        return dotted.split('.').all(part);
    }
    match number.split('.').collect::<Vec<_>>()[..] {
        [whole] => part(whole),
        // `1.` and `.5`, but not only a dot. A fraction can be of any length.
        [whole, ""] => part(whole),
        [whole, fraction] => (whole.is_empty() || part(whole)) && digits(fraction),
        [first, ref rest @ ..] => (first.is_empty() || part(first)) && rest.iter().all(|r| part(r)),
        [] => false,
    }
}

/// Any value, but it is an error if a map in it has a key twice.
#[derive(Debug, Clone, PartialEq)]
pub struct Unique(pub Value);

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct Any;
        impl<'de> Visitor<'de> for Any {
            type Value = Value;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any value")
            }
            fn visit_unit<E>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }
            fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
                Ok(v.into())
            }
            fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
                Ok(v.into())
            }
            fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
                Ok(v.into())
            }
            fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
                Ok(v.into())
            }
            fn visit_str<E>(self, v: &str) -> Result<Value, E> {
                Ok(v.into())
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
                let mut all = Vec::new();
                while let Some(Unique(v)) = seq.next_element()? {
                    all.push(v);
                }
                Ok(all.into())
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
                let mut all = Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    let Unique(v) = map.next_value()?;
                    if all.contains_key(&key) {
                        return Err(A::Error::custom(format!("duplicate key {key:?}")));
                    }
                    all.insert(key, v);
                }
                Ok(all.into())
            }
        }
        de.deserialize_any(Any).map(Unique)
    }
}

/// Where the document of an archive is stored: next to it, with `.json` instead
/// of the archive's extension.
pub fn object_name(archive: &str) -> String {
    format!("{}.json", crate::distname::stem(archive).unwrap_or(archive))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Catalog, Manifest};
    use serde_json::json;

    fn artifact(i: usize) -> Artifact {
        let c = Catalog::from_json(include_str!("../tests/fixtures/catalog.json")).unwrap();
        c.artifacts[i].clone()
    }

    fn described(i: usize) -> Distribution {
        let m = Manifest::from_json(include_str!("../tests/fixtures/manifest.json")).unwrap();
        m.releases().nth(i).unwrap().clone()
    }

    fn known() -> Known {
        serde_json::from_value(json!({
            "phases": {"runtime": {"requires": {"perl": "5.010", "Carp": "0"}}}
        }))
        .unwrap()
    }

    fn document(prerequisites: Prerequisites) -> Document {
        Document::new(&artifact(0), &described(0), prerequisites, None).unwrap()
    }

    fn value(d: &Document) -> Value {
        serde_json::from_str(&d.to_json()).unwrap()
    }

    #[test]
    fn describes_a_release() {
        let d = document(Prerequisites::Dynamic(known()));
        let v = value(&d);
        assert_eq!(v["kind"], "patched");
        assert_eq!(v["upstream"]["version"], "1.24");
        assert_eq!(v["patches"][0]["summary"], "Fix Perl 5.42 compatibility");
        assert_eq!(v["patches"][0].get("pull_request_url"), None);
        assert_eq!(v["source"]["revision"], "abc123");
        assert_eq!(v["provides"]["Foo::Bar"], "1.24.1");
        assert_eq!(v.get("date"), None);
        assert_eq!(
            v["prerequisites"],
            json!({
                "status": "dynamic",
                "phases": {"runtime": {"requires": {"perl": "5.010", "Carp": "0"}}}
            })
        );
        assert_eq!(Document::from_json(&d.to_json(), &artifact(0)), Ok(d));

        let personal = Document::new(&artifact(1), &described(1), Prerequisites::Unknown {}, None);
        assert_eq!(personal.unwrap().date.as_deref(), Some("2026-11-26"));
    }

    #[test]
    fn unknown_is_not_an_empty_list() {
        let none = value(&document(Prerequisites::Complete(Known::default())));
        assert_eq!(
            none["prerequisites"],
            json!({"status": "complete", "phases": {}})
        );
        let unknown = value(&document(Prerequisites::Unknown {}));
        assert_eq!(unknown["prerequisites"], json!({"status": "unknown"}));

        for wrong in [
            json!({"status": "unknown", "phases": {}}),
            json!({"status": "complete"}),
            json!({"status": "dynamic"}),
            json!({"phases": {}}),
            json!({"status": "complete", "phases": {}, "note": "x"}),
        ] {
            let mut v = none.clone();
            v["prerequisites"] = wrong.clone();
            let read = Document::from_json(&v.to_string(), &artifact(0));
            assert!(read.is_err(), "{wrong}");
        }
    }

    #[test]
    fn rejects_what_is_wrong() {
        let good = value(&document(Prerequisites::Unknown {}));
        for (field, wrong, want) in [
            (
                "metadata_version",
                json!(2),
                "unsupported metadata_version 2",
            ),
            ("metadata_version", json!("1"), "non-integer"),
            ("name", json!("Foo"), "name is Foo, but Foo-Bar"),
            ("version", json!("1"), "version is 1, but 1.24.1"),
            ("path", json!("L/LO/LOCAL/x.zip"), "path is"),
            ("sha256", json!("0"), "sha256 is 0"),
            ("date", json!("today"), "date"),
            ("kind", json!("personal"), "no upstream base"),
            ("upstream", Value::Null, "need an upstream base"),
            (
                "upstream",
                json!({"path": "../Foo-1.tar.gz", "version": "1"}),
                "not a valid author path",
            ),
            (
                "upstream",
                json!({"path": "L/LO/LOCAL/Foo-1.tar.gz", "version": "1"}),
                "inside the overlay namespace",
            ),
            ("provides", json!({}), "provides must list"),
            ("provides", json!({"Foo": "undef"}), "use null for undef"),
            ("provides", json!({"Foo": ""}), "use null for undef"),
            ("provides", json!({"Foo": "1 2"}), "use null for undef"),
            (
                "prerequisites",
                json!({"status": "complete", "phases": {"runtime": {"requires": {"Foo": ">="}}}}),
                "invalid version range",
            ),
            (
                "prerequisites",
                json!({"status": "dynamic", "phases": {}, "optional_features":
                    {"x": {"phases": {"runtime": {"requires": {"Foo": ""}}}}}}),
                "invalid version range",
            ),
            ("provides", json!({"a b": null}), "invalid package name"),
            ("extra", json!(1), "unknown field"),
        ] {
            let mut v = good.clone();
            v[field] = wrong;
            let err = Document::from_json(&v.to_string(), &artifact(0)).unwrap_err();
            assert!(err.join("\n").contains(want), "{field}: {err:?}");
        }
        // Of another release.
        let other = Document::new(&artifact(1), &described(0), Prerequisites::Unknown {}, None);
        assert_eq!(other.unwrap_err().len(), 4);
    }

    #[test]
    fn a_document_can_be_too_long() {
        let json = document(Prerequisites::Unknown {}).to_json();
        let padded = |len: usize| json.clone() + &" ".repeat(len - json.len());
        Document::from_json(&padded(MAX_DOCUMENT_LEN), &artifact(0)).unwrap();
        let err = Document::from_json(&padded(MAX_DOCUMENT_LEN + 1), &artifact(0)).unwrap_err();
        assert!(err[0].contains("1048577 bytes, and 1048576"), "{err:?}");
    }

    #[test]
    fn rejects_duplicate_keys() {
        let json = document(Prerequisites::Unknown {}).to_json();
        for (key, twice) in [
            ("\"Foo::Bar\":", "\"Foo::Bar\": \"9\", \"Foo::Bar\":"),
            ("\"kind\":", "\"kind\": \"patched\", \"kind\":"),
        ] {
            let json = json.replace(key, twice);
            let err = Document::from_json(&json, &artifact(0)).unwrap_err();
            assert!(err[0].contains("duplicate key"), "{err:?}");
        }
    }

    #[test]
    fn version_ranges() {
        // Compared with CPAN::Meta::Requirements 2.145.
        for good in [
            "0",
            "1",
            "1.",
            "1.5",
            ".5",
            "5.008001",
            "5.008_001",
            "1.2_3",
            "v1",
            "v5.10.0",
            "5.10.1",
            ".1.2",
            "v1.2.3_4",
            "1.2.3_4",
            " 1",
            ">= 1.2, != 1.5, < 2.0",
            "1 , < 2",
            "2147483647",
            "1.2147483648",
            "==1.2",
            ">1,<=v2.3",
            "!= 0",
            ">= 1.2_3, < v1.2.3_4",
        ] {
            assert!(valid_range(good), "{good:?}");
        }
        for bad in [
            "",
            " ",
            "1 ",
            ">=",
            ">= ",
            "1.2,",
            ",1",
            "1,,2",
            ">= 1.2, <",
            "=> 1",
            "= 1",
            "~> 1",
            "1 2",
            ">= >= 1",
            "undef",
            "any",
            "1.x",
            "1.2-TRIAL",
            "v",
            ".",
            "v.1",
            "1..2",
            "1.2.",
            "-1",
            "1e5",
            // Too large for Perl.
            "2147483648",
            "1.2.2147483648",
            "1.2.2_147483648",
            "00000000001",
            // Underscores without a decimal point, repeated, and before one.
            "1_2",
            "v1_2",
            "1.2_3_4",
            "1.2__3",
            "1.2_3.4",
            "1_2.3",
            "_1",
            "1_",
            "1._2",
            "1.2_",
            ">= 1_2",
            ">= 1, < 1.2_3_4",
        ] {
            assert!(!valid_range(bad), "{bad:?}");
        }
    }

    #[test]
    fn is_stored_next_to_the_archive() {
        assert_eq!(
            object_name("a/b.c/Foo-1.24.1.tar.gz"),
            "a/b.c/Foo-1.24.1.json"
        );
        assert_eq!(object_name("Foo-1.0.zip"), "Foo-1.0.json");
        assert_eq!(object_name("a.b/blob"), "a.b/blob.json");
        // As in the example in the design.
        let a = artifact(0);
        assert_eq!(object_name(&a.object.unwrap()), a.metadata.unwrap().object);
    }
}
