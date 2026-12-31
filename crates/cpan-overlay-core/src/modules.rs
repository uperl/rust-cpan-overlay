//! The module index of a catalog: what each release provides, and whether it is
//! personal or patched. See section 7 of `docs/METACPAN-API.md`.
//!
//! The catalog doesn't have that, and the manifests that did may be gone. It is
//! derived, so unlike the catalog it can be corrected, and without it archives are
//! served as before. It has every release of its catalog, or it can't be used:
//! [`Modules::check_complete`].

use std::collections::BTreeMap;
use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::catalog::{self, Artifact, Catalog, MAX_PARTS};
use crate::manifest::{self, Kind, Manifest};
use crate::release::{Document, Unique};
use crate::sha256_hex;

/// The only version of the index this build understands.
pub const MODULES_VERSION: u32 = 1;

/// Package name to version (`null` for `undef`), as in the manifest.
pub type Provides = BTreeMap<String, Option<String>>;

/// What one release provides. Its path isn't enough to know it by: the number of a
/// catalog that was never finished can be used again, for other archives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Release {
    /// That of the archive, as in the catalog.
    sha256: String,
    /// The SHA-256 of the metadata document that this agrees with, if the release has
    /// one. Without it, a manifest may have said something else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metadata: Option<String>,
    provides: Provides,
}

fn document_of(a: &Artifact) -> Option<&String> {
    a.metadata.as_ref().map(|m| &m.sha256)
}

/// What the releases of a catalog provide, by path below the author directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Modules {
    modules_version: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    patched: BTreeMap<String, Release>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    personal: BTreeMap<String, Release>,
}

/// Describes the parts, so that missing or mixed ones are noticed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    /// The number of the first part. An index is replaced by one with other parts,
    /// so that the old one can be read until the header changes.
    first: usize,
    parts: usize,
    /// SHA-256 of the joined parts.
    sha256: String,
}

/// Something that may say what a release provides.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Source<'a> {
    Manifest(&'a Manifest),
    Document(&'a Document),
    Index(&'a Modules),
}

impl<'a> Source<'a> {
    pub(crate) fn get(&self, a: &Artifact) -> Option<(Kind, &'a Provides)> {
        match self {
            Source::Manifest(m) => m
                .distribution_by_path(&a.path)
                .filter(|d| d.sha256 == a.sha256)
                .map(|d| (d.kind, &d.provides)),
            Source::Document(d) => {
                (d.path == a.path && d.sha256 == a.sha256).then_some((d.kind, &d.provides))
            }
            Source::Index(m) => m.get(a),
        }
    }
}

impl Modules {
    /// The index of `catalog`, for each release from the first source that has it.
    /// Otherwise the paths that none of them has. The caller makes sure that these
    /// agree with the metadata documents in the catalog.
    pub(crate) fn collect(catalog: &Catalog, sources: &[Source]) -> Result<Self, Vec<String>> {
        let mut new = Modules {
            modules_version: MODULES_VERSION,
            patched: BTreeMap::new(),
            personal: BTreeMap::new(),
        };
        let mut missing = Vec::new();
        for a in &catalog.artifacts {
            let Some((kind, provides)) = sources.iter().find_map(|s| s.get(a)) else {
                missing.push(a.path.clone());
                continue;
            };
            let releases = match kind {
                Kind::Patched => &mut new.patched,
                Kind::Personal => &mut new.personal,
            };
            let release = Release {
                sha256: a.sha256.clone(),
                metadata: document_of(a).cloned(),
                provides: provides.clone(),
            };
            releases.insert(file(&a.path).to_string(), release);
        }
        if missing.is_empty() {
            Ok(new)
        } else {
            Err(missing)
        }
    }

    /// What this release is and provides, if the index is about the same bytes.
    pub fn get(&self, a: &Artifact) -> Option<(Kind, &Provides)> {
        self.release(a).map(|(kind, r)| (kind, &r.provides))
    }

    /// Whether what this says agrees with the current metadata document, if there is
    /// one.
    pub(crate) fn is_checked(&self, a: &Artifact) -> bool {
        self.release(a)
            .is_some_and(|(_, r)| r.metadata.as_ref() == document_of(a))
    }

    fn release(&self, a: &Artifact) -> Option<(Kind, &Release)> {
        let file = file(&a.path);
        let patched = self.patched.get(file).map(|r| (Kind::Patched, r));
        patched
            .or_else(|| self.personal.get(file).map(|r| (Kind::Personal, r)))
            .filter(|(_, r)| r.sha256 == a.sha256)
    }

    /// Check that this has the releases of `catalog`, withdrawn ones too, with the
    /// same bytes and metadata documents, and no others. Otherwise it belongs to another one, and must not be used.
    pub fn check_complete(&self, catalog: &Catalog) -> Result<(), String> {
        for a in &catalog.artifacts {
            if !self.is_checked(a) {
                return Err(format!(
                    "the module index lacks {}, or has another archive or metadata document",
                    a.path
                ));
            }
        }
        // Each has a place of its own, so if there are as many, these are the same.
        if self.patched.len() + self.personal.len() != catalog.artifacts.len() {
            return Err("the module index has releases that the catalog lacks".into());
        }
        Ok(())
    }

    /// Parse and validate the JSON.
    pub fn from_json(text: &str) -> Result<Self, String> {
        // Maps would keep the last of several values without a word.
        let Unique(raw) = serde_json::from_str(text).map_err(|e| e.to_string())?;
        match raw.get("modules_version").and_then(|v| v.as_u64()) {
            Some(v) if v == u64::from(MODULES_VERSION) => {}
            Some(v) => {
                return Err(format!(
                    "unsupported modules_version {v} (this build supports {MODULES_VERSION})"
                ));
            }
            None => return Err("missing or non-integer modules_version".into()),
        }
        let new: Modules = serde_json::from_value(raw).map_err(|e| e.to_string())?;
        let mut p = Vec::new();
        for (file, release) in new.patched.iter().chain(&new.personal) {
            if !manifest::valid_hex(&release.sha256, 64) {
                p.push(format!("{file}: sha256 must be 64 lowercase hex digits"));
            }
            if let Some(m) = &release.metadata
                && !manifest::valid_hex(m, 64)
            {
                p.push(format!("{file}: metadata must be 64 lowercase hex digits"));
            }
            manifest::check_provides(file, &release.provides, &mut p);
        }
        if let Some(both) = new.patched.keys().find(|f| new.personal.contains_key(*f)) {
            p.push(format!("{both} is both patched and personal"));
        }
        if p.is_empty() {
            Ok(new)
        } else {
            Err(p.join("; "))
        }
    }

    /// The settings that store this as the index of catalog `number`, with parts that
    /// are not in `used`. The header is the last one, so that it only refers to an
    /// index that is complete.
    pub(crate) fn entries(&self, number: u32, used: Range<usize>) -> Vec<(String, String)> {
        let json = serde_json::to_string(self).expect("only strings as keys");
        let json = catalog::to_ascii(&json);
        let parts = catalog::split(&json);
        let first = if parts.len() <= used.start {
            0
        } else {
            used.end
        };
        let header = Header {
            first,
            parts: parts.len(),
            sha256: sha256_hex(json.as_bytes()),
        };
        let header = serde_json::to_string(&header).expect("no maps");
        let parts = parts.into_iter().enumerate();
        parts
            .map(|(i, part)| (part_key(number, first + i), part))
            .chain([(header_key(number), header)])
            .collect()
    }

    /// Load the index of catalog `number`, given how to read a key. `None` if there
    /// is none. Whether it is the right one, [`Modules::check_complete`] says.
    pub fn load<E: std::fmt::Display>(
        number: u32,
        get: impl Fn(&str) -> Result<Option<String>, E>,
    ) -> Result<Option<Self>, String> {
        Ok(Self::load_stored(number, get)?.map(|(index, _)| index))
    }

    /// The same, and which parts it has.
    pub(crate) fn load_stored<E: std::fmt::Display>(
        number: u32,
        get: impl Fn(&str) -> Result<Option<String>, E>,
    ) -> Result<Option<(Self, Range<usize>)>, String> {
        let read = |key: &str| get(key).map_err(|e| format!("can't read {key}: {e}"));
        let key = header_key(number);
        let Some(header) = read(&key)? else {
            return Ok(None);
        };
        let header: Header = serde_json::from_str(&header).map_err(|e| format!("{key}: {e}"))?;
        // Before reading that many.
        if !(1..=MAX_PARTS).contains(&header.parts) {
            return Err(format!("{key}: there can't be {} parts", header.parts));
        }
        let end = header.first.checked_add(header.parts);
        let range = header.first..end.ok_or_else(|| format!("{key}: invalid first part"))?;
        let parts = range
            .clone()
            .map(|i| {
                let key = part_key(number, i);
                read(&key)?.ok_or_else(|| format!("{key} is missing"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        catalog::join(&parts, header.parts, &header.sha256)
            .and_then(|json| Self::from_json(&json))
            .map(|index| Some((index, range)))
            .map_err(|e| format!("{key}: {e}"))
    }

    pub fn len(&self) -> usize {
        self.patched.len() + self.personal.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The path below the author directory, which is the same for all releases.
fn file(path: &str) -> &str {
    path.splitn(4, '/').nth(3).unwrap_or(path)
}

/// The key of the header of the index of catalog `number`.
pub fn header_key(number: u32) -> String {
    format!("modules_{number}")
}

/// The key of part `index`. The header says which ones there are.
pub fn part_key(number: u32, index: usize) -> String {
    format!("modules_{number}_{index}")
}

/// The number in `modules_<N>` or `modules_<N>_<i>`.
pub(crate) fn numbered(key: &str) -> Option<u32> {
    catalog::number_in(key, "modules_")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn manifest() -> Manifest {
        Manifest::from_json(include_str!("../tests/fixtures/manifest.json")).unwrap()
    }

    /// A catalog with what the manifest has.
    fn catalog() -> Catalog {
        let mut c = Catalog::from_json(include_str!("../tests/fixtures/catalog.json")).unwrap();
        c.artifacts.truncate(2);
        c
    }

    fn sample() -> Modules {
        Modules::collect(&catalog(), &[Source::Manifest(&manifest())]).unwrap()
    }

    fn load(entries: &[(String, String)]) -> Result<Option<Modules>, String> {
        Modules::load(7, |key| {
            Ok::<_, String>(entries.iter().find(|e| e.0 == key).map(|e| e.1.clone()))
        })
    }

    #[test]
    fn has_what_the_manifest_says() {
        let (index, manifest) = (sample(), manifest());
        index.check_complete(&catalog()).unwrap();
        assert_eq!(index.len(), 2);
        for d in manifest.releases() {
            let a = catalog().artifact_by_path(&d.path).unwrap().clone();
            assert_eq!(index.get(&a), Some((d.kind, &d.provides)));
        }
        let mut a = catalog().artifacts[0].clone();
        a.path = "L/LO/LOCAL/Nope-1.0.tar.gz".into();
        assert_eq!(index.get(&a), None);
    }

    #[test]
    fn the_first_source_counts() {
        let (c, m) = (catalog(), manifest());
        let mut other = sample();
        for release in other.personal.values_mut() {
            release.provides.insert("Other".into(), None);
        }
        let of = |sources: &[Source]| Modules::collect(&c, sources).unwrap();
        assert_eq!(of(&[Source::Index(&other), Source::Manifest(&m)]), other);
        assert_eq!(of(&[Source::Manifest(&m), Source::Index(&other)]), sample());
    }

    #[test]
    fn is_complete_or_nothing() {
        let mut c = catalog();
        let mut a = c.artifacts[0].clone();
        a.path = "L/LO/LOCAL/sub/Old-1.0.tar.gz".into();
        c.artifacts.push(a);
        let m = manifest();
        assert_eq!(
            Modules::collect(&c, &[Source::Manifest(&m)]).unwrap_err(),
            ["L/LO/LOCAL/sub/Old-1.0.tar.gz"]
        );
        // Another archive with the same name says nothing about this one.
        c.artifacts.pop();
        c.artifacts[1].sha256 = "0".repeat(64);
        Modules::collect(&c, &[Source::Manifest(&m)]).unwrap_err();
        let missing = Modules::collect(&c, &[Source::Index(&sample())]).unwrap_err();
        assert_eq!(missing, [c.artifacts[1].path.clone()]);
    }

    #[test]
    fn one_of_another_catalog_is_noticed() {
        let index = sample();
        let mut c = catalog();
        c.artifacts.pop();
        assert!(
            index
                .check_complete(&c)
                .unwrap_err()
                .contains("catalog lacks")
        );
        let mut c = catalog();
        c.artifacts[0].path = "L/LO/LOCAL/Old-1.0.tar.gz".into();
        assert!(index.check_complete(&c).unwrap_err().contains("lacks L/LO"));
        // The same names, but other archives.
        let mut c = catalog();
        c.artifacts[1].sha256 = "0".repeat(64);
        assert!(
            index
                .check_complete(&c)
                .unwrap_err()
                .contains("another archive")
        );
        // Or another document, which it may contradict.
        let mut c = catalog();
        c.artifacts[1].metadata = Some(catalog::Metadata {
            object: "x.json".into(),
            sha256: "0".repeat(64),
        });
        assert!(!index.is_checked(&c.artifacts[1]));
        index.check_complete(&c).unwrap_err();
        let index = Modules::collect(&c, &[Source::Index(&index)]).unwrap();
        index.check_complete(&c).unwrap();
        assert_eq!(load(&index.entries(7, 0..0)).unwrap(), Some(index));
    }

    #[test]
    fn is_stored_and_loaded() {
        let mut index = sample();
        assert_eq!(
            load(&index.entries(7, 0..0)).unwrap().as_ref(),
            Some(&index)
        );
        // Another catalog's.
        assert_eq!(load(&index.entries(8, 0..0)).unwrap(), None);

        for i in 0..400 {
            let provides = [(format!("Foo::Bar{i}"), Some("1.0".to_string()))].into();
            let release = Release {
                sha256: "a".repeat(64),
                metadata: None,
                provides,
            };
            index
                .patched
                .insert(format!("Foo-Bar{i}-1.0.tar.gz"), release);
        }
        let entries = index.entries(7, 0..0);
        assert!(entries.len() > 3);
        assert_eq!(entries.last().unwrap().0, "modules_7");
        assert!(entries.iter().all(|e| numbered(&e.0) == Some(7)));
        assert!(entries.iter().all(|e| e.1.len() <= catalog::MAX_PART_LEN));
        assert_eq!(load(&entries).unwrap().as_ref(), Some(&index));

        // Next to another one, before or after that.
        let parts = entries.len() - 1;
        for (used, first) in [(0..2, 2), (1..3, 3), (parts..parts + 1, 0)] {
            let beside = index.entries(7, used);
            assert_eq!(beside[0].0, part_key(7, first));
            assert_eq!(load(&beside).unwrap().as_ref(), Some(&index));
        }

        // Without the header, it was interrupted.
        assert_eq!(load(&entries[..entries.len() - 1]).unwrap(), None);
        assert!(
            load(&entries[1..])
                .unwrap_err()
                .contains("modules_7_0 is missing")
        );
        let mut mixed = entries.clone();
        mixed[0].1 = mixed[1].1.clone();
        assert!(load(&mixed).unwrap_err().contains("the header says"));
        let mut many = entries;
        many.last_mut().unwrap().1 =
            json!({"first": 0, "parts": 1_000_000, "sha256": "x"}).to_string();
        assert!(load(&many).unwrap_err().contains("can't be 1000000 parts"));
        many.last_mut().unwrap().1 =
            json!({"first": usize::MAX, "parts": 1, "sha256": "x"}).to_string();
        assert!(load(&many).unwrap_err().contains("invalid first part"));
    }

    #[test]
    fn invalid_ones_are_rejected() {
        let valid = serde_json::to_value(sample()).unwrap();
        Modules::from_json(&valid.to_string()).unwrap();
        let release = |provides| json!({"sha256": "0".repeat(64), "provides": provides});
        let change = |f: &dyn Fn(&mut Value)| {
            let mut v = valid.clone();
            f(&mut v);
            Modules::from_json(&v.to_string()).unwrap_err()
        };
        for (err, want) in [
            (change(&|v| v["modules_version"] = 2.into()), "unsupported"),
            (change(&|v| v["surprise"] = 2.into()), "unknown field"),
            (
                change(&|v| v["patched"]["X"] = release(json!({}))),
                "at least one",
            ),
            (
                change(&|v| v["patched"]["X"] = release(json!({"no good": null}))),
                "invalid package name",
            ),
            (
                change(&|v| {
                    v["patched"]["X"] = json!({"sha256": "A", "provides": {"A": null}});
                }),
                "64 lowercase hex",
            ),
            (
                change(&|v| v["patched"]["X"] = json!({"provides": {"A": null}})),
                "missing field `sha256`",
            ),
            (
                change(&|v| v["patched"] = v["personal"].clone()),
                "both patched and personal",
            ),
        ] {
            assert!(err.contains(want), "missing {want:?} in {err}");
        }
        let twice = r#"{"modules_version": 1, "patched": {"X": {"A": null, "A": "1"}}}"#;
        assert!(Modules::from_json(twice).unwrap_err().contains("duplicate"));
    }
}
