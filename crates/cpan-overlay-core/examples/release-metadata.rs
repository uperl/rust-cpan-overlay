//! Write the metadata documents of releases, and pin them in a catalog. See section
//! 7 of docs/HISTORICAL-ARTIFACTS.md.
//!
//!     cargo run -p cpan-overlay-core --example release-metadata -- \
//!         --manifest manifest.json.. --archives DIR --out NEW-DIR \
//!         catalog.json > new-catalog.json
//!
//! Every release gets a document that has none yet, isn't withdrawn, is described
//! by a manifest, and has its archive in `--archives`, with the file name in its
//! `path`. What is left out is listed on stderr. Nothing is uploaded or published.
//!
//! The manifest says what a release provides, and where it comes from. The
//! archive's META.json, or else META.yml, says what it needs. No Perl code is run, so
//! prerequisites can be `dynamic`, and they are `unknown` without a readable file.
//!
//! `--manifest` can be repeated, for releases that are only in older generations. The
//! first one that has a release describes it. It needn't be a manifest that was
//! ever published: a release that the catalog doesn't have is added to it, so this is
//! also how to publish one that the index never selects.
//!
//! The documents are written to `--out` under their object names, for uploading to
//! the same backends as the archives. **They can't be changed once the catalog is
//! published**, so read them first.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use cpan_distribution_meta::Meta;
use cpan_overlay_core::catalog::{Catalog, Metadata};
use cpan_overlay_core::manifest::Manifest;
use cpan_overlay_core::publish;
use cpan_overlay_core::release::{
    About, Document, Feature, Known, Phases, Prerequisites, Unique, check_len, object_name,
    valid_range,
};
use cpan_overlay_core::sha256_hex;
use serde_json::{Map, Value};

const USAGE: &str = "usage: release-metadata --manifest <manifest.json>.. \
    --archives <dir> --out <new-dir> <catalog.json>";

type Problems = Vec<String>;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(done) => {
            for note in done.notes {
                eprintln!("{note}");
            }
            println!("{}", done.catalog);
            ExitCode::SUCCESS
        }
        Err(problems) => {
            for p in problems {
                eprintln!("error: {p}");
            }
            ExitCode::FAILURE
        }
    }
}

struct Done {
    catalog: String,
    notes: Vec<String>,
}

fn run(args: &[String]) -> Result<Done, Problems> {
    let usage = || vec![USAGE.to_string()];
    let (mut manifests, mut archives, mut out) = (Vec::new(), Vec::new(), Vec::new());
    let mut files = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let values = match arg.as_str() {
            "--manifest" => &mut manifests,
            "--archives" => &mut archives,
            "--out" => &mut out,
            a if a.starts_with('-') => return Err(usage()),
            _ => {
                files.push(arg);
                continue;
            }
        };
        values.push(args.next().ok_or_else(usage)?);
    }
    let ([file], [archives], [out]) = (&files[..], &archives[..], &out[..]) else {
        return Err(usage());
    };
    if manifests.is_empty() {
        return Err(usage());
    }
    let wrong = |file: &str, e: &dyn std::fmt::Display| vec![format!("{file}: {e}")];
    let read = |file: &str| std::fs::read_to_string(file).map_err(|e| wrong(file, &e));
    let catalog = Catalog::from_json(&read(file)?).map_err(|e| wrong(file, &e))?;
    let manifests = manifests
        .iter()
        .map(|f| Manifest::from_json(&read(f)?).map_err(|e| wrong(f, &e)))
        .collect::<Result<Vec<_>, _>>()?;

    let made = generate(catalog, &manifests, Path::new(archives))?;
    write(&made.documents, Path::new(out.as_str()))?;
    let mut notes = made.notes;
    let written = made.documents.len();
    notes.push(format!("{written} documents written to {out}"));
    let catalog = serde_json::to_string_pretty(&made.catalog).map_err(|e| wrong(file, &e))?;
    Ok(Done { catalog, notes })
}

struct Generated {
    /// With the documents pinned.
    catalog: Catalog,
    /// The text of each document, by object name.
    documents: BTreeMap<String, String>,
    notes: Vec<String>,
}

fn generate(
    mut catalog: Catalog,
    manifests: &[Manifest],
    archives: &Path,
) -> Result<Generated, Problems> {
    let (mut p, mut notes) = (Vec::new(), Vec::new());
    for m in manifests {
        if m.namespace != catalog.namespace {
            return Err(vec![format!(
                "the namespace is {} in a manifest, but {} in the catalog",
                m.namespace, catalog.namespace
            )]);
        }
        if let Some(extended) = publish::extend(&catalog, m)? {
            let added = extended.added.iter();
            notes.extend(added.map(|path| format!("{path}: added to the catalog")));
            notes.extend(extended.notes);
            catalog = extended.catalog;
        }
    }
    let mut documents = BTreeMap::new();
    for a in &mut catalog.artifacts {
        if a.metadata.is_some() {
            continue;
        }
        let Some(object) = a.object.as_deref().map(object_name) else {
            continue; // Withdrawn.
        };
        let Some(described) = manifests
            .iter()
            .find_map(|m| m.distribution_by_path(&a.path))
        else {
            notes.push(format!("{}: left out, in no --manifest", a.path));
            continue;
        };
        let file = archives.join(described.file_name());
        let bytes = match std::fs::read(&file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                notes.push(format!("{}: left out, no {}", a.path, file.display()));
                continue;
            }
            Err(e) => {
                p.push(format!("{}: {e}", file.display()));
                continue;
            }
        };
        let document = publish::check_archive(a, &bytes).and_then(|()| {
            let found = inspect(&bytes).map_err(|e| vec![e])?;
            let mut about = found.notes;
            if let Some(meta) = &found.meta {
                about.extend(differences(meta, described));
            }
            let document = Document::new(
                a,
                described,
                found.prerequisites,
                found.meta.as_ref().map(describe),
            )?;
            if document.date.is_none() {
                about.push("no date, since there is no mtime".into());
            }
            let json = document.to_json();
            check_len(&json).map_err(|e| vec![e])?;
            notes.extend(about.into_iter().map(|n| format!("{}: {n}", a.path)));
            Ok(json)
        });
        match document {
            Ok(json) => {
                a.metadata = Some(Metadata {
                    object: object.clone(),
                    sha256: sha256_hex(json.as_bytes()),
                });
                // The same name in two backends is two files, but one here.
                if documents.insert(object.clone(), json).is_some() {
                    p.push(format!("{}: {object} is also another document", a.path));
                }
            }
            Err(e) => p.extend(e.into_iter().map(|e| format!("{}: {e}", a.path))),
        }
    }
    if p.is_empty()
        && let Err(e) = catalog.validate()
    {
        p.push(e.to_string());
    }
    if !p.is_empty() {
        return Err(p);
    }
    Ok(Generated {
        catalog,
        documents,
        notes,
    })
}

/// Write the documents to a directory that has nothing else, so that all of it can
/// be uploaded.
fn write(documents: &BTreeMap<String, String>, out: &Path) -> Result<(), Problems> {
    let failed = |path: &Path, e: std::io::Error| vec![format!("{}: {e}", path.display())];
    std::fs::create_dir_all(out).map_err(|e| failed(out, e))?;
    let mut there = std::fs::read_dir(out).map_err(|e| failed(out, e))?;
    if there.next().is_some() {
        return Err(vec![format!("{} is not empty", out.display())]);
    }
    for (object, json) in documents {
        let file: PathBuf = out.join(object);
        let dir = file.parent().unwrap_or(out);
        std::fs::create_dir_all(dir).map_err(|e| failed(dir, e))?;
        std::fs::write(&file, json).map_err(|e| failed(&file, e))?;
    }
    Ok(())
}

/// What an archive says about itself.
struct Inspected {
    /// From the file that the prerequisites are from.
    meta: Option<Meta>,
    prerequisites: Prerequisites,
    notes: Vec<String>,
}

fn inspect(archive: &[u8]) -> Result<Inspected, String> {
    let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let dir = cpan_distribution_extractor::extract_bytes(archive, temp.path())
        .map_err(|e| format!("can't unpack the archive: {e}"))?;
    // The extractor doesn't say what that is, and a link could lead anywhere.
    if !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return Err("the top level of the archive is not a directory".into());
    }
    let mut notes = Vec::new();
    for name in ["META.json", "META.yml"] {
        let file = dir.join(name);
        // Not a link, which could lead out of the archive.
        if !std::fs::symlink_metadata(&file).is_ok_and(|m| m.is_file()) {
            continue;
        }
        let read = std::fs::read_to_string(&file).map_err(|e| Unusable::Syntax(e.to_string()));
        match read.and_then(|text| read_meta(&text, name == "META.json")) {
            Ok((meta, known)) => {
                let prerequisites = if meta.dynamic_config {
                    notes.push("prerequisites are dynamic".into());
                    Prerequisites::Dynamic(known)
                } else {
                    Prerequisites::Complete(known)
                };
                return Ok(Inspected {
                    meta: Some(meta),
                    prerequisites,
                    notes,
                });
            }
            Err(Unusable::Syntax(e)) => notes.push(format!("{name} is not usable: {e}")),
            Err(Unusable::Meaning(e)) => {
                // META.yml is usually made from the same data, and can say less, so it
                // could look complete without what is wrong here.
                notes.push(format!("{name} is not usable: {e}"));
                break;
            }
        }
    }
    notes.push("prerequisites are unknown, without a usable META file".into());
    Ok(Inspected {
        meta: None,
        prerequisites: Prerequisites::Unknown {},
        notes,
    })
}

/// Why a META file can't be used.
enum Unusable {
    /// It is neither JSON nor YAML.
    Syntax(String),
    /// It says something, but it isn't clear what.
    Meaning(String),
}

fn read_meta(text: &str, json: bool) -> Result<(Meta, Known), Unusable> {
    fn parse<T: serde::de::DeserializeOwned>(text: &str, json: bool) -> Result<T, String> {
        if json {
            serde_json::from_str(text).map_err(|e| e.to_string())
        } else {
            serde_norway::from_str(text).map_err(|e| e.to_string())
        }
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    parse::<Value>(text, json).map_err(Unusable::Syntax)?;
    understand(text, json, parse(text, json)).map_err(Unusable::Meaning)
}

fn understand(
    text: &str,
    json: bool,
    raw: Result<Unique, String>,
) -> Result<(Meta, Known), String> {
    check_shape(&raw?.0)?;
    let meta = if json {
        cpan_distribution_meta::parse_json(text)
    } else {
        cpan_distribution_meta::parse_yaml(text)
    }
    .map_err(|e| e.to_string())?;
    let features = meta.optional_features.iter().map(|(name, f)| {
        let feature = Feature {
            description: f.description.clone(),
            phases: phases(&f.prereqs)?,
        };
        Ok((name.clone(), feature))
    });
    let known = Known {
        phases: phases(&meta.prereqs)?,
        optional_features: features.collect::<Result<_, String>>()?,
    };
    Ok((meta, known))
}

fn phases(prereqs: &cpan_distribution_meta::Prereqs) -> Result<Phases, String> {
    serde_json::to_value(prereqs)
        .and_then(serde_json::from_value)
        .map_err(|e| e.to_string())
}

/// The parser drops prerequisites that it doesn't understand. What is left would
/// look complete, so refuse those.
fn check_shape(raw: &Value) -> Result<(), String> {
    let object = raw.as_object().ok_or("not an object")?;
    check_prerequisites(object, "")?;
    let features = object.get("optional_features").filter(|v| !v.is_null());
    for (name, feature) in features.map(as_object).transpose()?.into_iter().flatten() {
        let place = format!("optional_features.{name}.");
        check_prerequisites(
            feature.as_object().ok_or(format!("{place} is no map"))?,
            &place,
        )?;
    }
    Ok(())
}

fn check_prerequisites(object: &Map<String, Value>, place: &str) -> Result<(), String> {
    /// `depth` is how many maps there are above the versions.
    fn check(v: &Value, depth: u32, place: &str) -> Result<(), String> {
        match v {
            Value::Object(m) if depth > 0 => m
                .iter()
                .try_for_each(|(k, v)| check(v, depth - 1, &format!("{place}.{k}"))),
            Value::String(_) | Value::Number(_) if depth == 0 => {
                let range = version(v);
                if valid_range(&range) {
                    Ok(())
                } else {
                    Err(format!("{place} has invalid version range {range:?}"))
                }
            }
            _ => Err(format!("{place} is not as specified")),
        }
    }
    let part = |key: &str| object.get(key).filter(|v| !v.is_null()); // Often so in YAML.
    let new = part("prereqs");
    if let Some(new) = new {
        check(new, 3, &format!("{place}prereqs"))?;
    }
    // Before version 2.
    for (key, phase, relationship) in [
        ("requires", "runtime", "requires"),
        ("build_requires", "build", "requires"),
        ("test_requires", "test", "requires"),
        ("configure_requires", "configure", "requires"),
        ("recommends", "runtime", "recommends"),
        ("conflicts", "runtime", "conflicts"),
    ] {
        let Some(old) = part(key) else { continue };
        check(old, 1, &format!("{place}{key}"))?;
        // Clients don't agree on which counts, so both have to say the same.
        let Some(new) = new else { continue };
        for (module, range) in old.as_object().into_iter().flatten() {
            let same = &new[phase][relationship][module];
            if same.is_null() || version(same) != version(range) {
                return Err(format!(
                    "{place}{key}.{module} is not the same in {place}prereqs"
                ));
            }
        }
    }
    Ok(())
}

/// The text of a version, as the parser has it.
fn version(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_string)
}

fn as_object(v: &Value) -> Result<&Map<String, Value>, String> {
    v.as_object().ok_or("optional_features is no map".into())
}

fn describe(meta: &Meta) -> About {
    About {
        abstract_: meta.abstract_.clone(),
        author: meta.author.clone(),
        license: meta.license.clone(),
        release_status: match meta.release_status {
            cpan_distribution_meta::ReleaseStatus::Stable => "stable",
            cpan_distribution_meta::ReleaseStatus::Testing => "testing",
            cpan_distribution_meta::ReleaseStatus::Unstable => "unstable",
        }
        .into(),
    }
}

/// Where the META file and the manifest disagree. That can be right, for example in
/// a patched release, but it can't be corrected later.
fn differences(meta: &Meta, described: &cpan_overlay_core::manifest::Distribution) -> Vec<String> {
    let mut notes = Vec::new();
    for (field, theirs, ours) in [
        ("name", &meta.name, &described.name),
        ("version", &meta.version, &described.version),
    ] {
        if theirs != ours {
            notes.push(format!(
                "{field} is {theirs} in the META file; using {ours} from the manifest"
            ));
        }
    }
    let theirs: BTreeMap<_, _> = meta
        .provides
        .iter()
        .map(|(package, p)| (package.clone(), p.version.clone()))
        .collect();
    if !theirs.is_empty() && theirs != described.provides {
        notes.push("provides differs in the META file; using the manifest's".into());
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// An archive with these files in its directory.
    fn archive(files: &[(&str, &str)]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (name, text) in [("Makefile.PL", "die 'not to be run'")].iter().chain(files) {
            let mut header = tar::Header::new_gnu();
            header.set_size(text.len() as u64);
            header.set_mode(0o644);
            let path = format!("Foo-1.0/{name}");
            tar.append_data(&mut header, path, text.as_bytes()).unwrap();
        }
        tar.into_inner().unwrap()
    }

    fn prerequisites(files: &[(&str, &str)]) -> Value {
        serde_json::to_value(inspect(&archive(files)).unwrap().prerequisites).unwrap()
    }

    fn meta(fields: Value) -> String {
        let mut v = json!({"name": "Foo", "version": "1.0", "meta-spec": {"version": 2}});
        v.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        v.to_string()
    }

    const LEGACY: &str = "---\nname: Foo\nversion: 1.0\ndynamic_config: 0\n\
        requires:\n  perl: 5.006\n  Carp: 0\nbuild_requires:\n  Test::More: 0\nrecommends: ~\n";

    fn legacy() -> Value {
        json!({"status": "complete", "phases": {
            "runtime": {"requires": {"perl": "5.006", "Carp": "0"}},
            "build": {"requires": {"Test::More": "0"}},
        }})
    }

    #[test]
    fn says_how_much_is_known() {
        let prereqs = json!({
            "runtime": {"requires": {"perl": "5.010"}, "conflicts": {"Bar": "< 2"}},
            "x_mine": {"x_any": {"Baz": 1.5}},
        });
        let phases = json!({
            "runtime": {"requires": {"perl": "5.010"}, "conflicts": {"Bar": "< 2"}},
            "x_mine": {"x_any": {"Baz": "1.5"}},
        });
        let of = |fields| prerequisites(&[("META.json", &meta(fields))]);
        assert_eq!(
            of(json!({"dynamic_config": 0, "prereqs": prereqs})),
            json!({"status": "complete", "phases": phases})
        );
        assert_eq!(
            of(json!({"dynamic_config": 1, "prereqs": prereqs})),
            json!({"status": "dynamic", "phases": phases})
        );
        // That is what it means if it isn't there.
        assert_eq!(of(json!({})), json!({"status": "dynamic", "phases": {}}));
        assert_eq!(
            of(json!({"dynamic_config": 0})),
            json!({"status": "complete", "phases": {}})
        );
        assert_eq!(prerequisites(&[]), json!({"status": "unknown"}));
    }

    #[test]
    fn has_optional_features() {
        let known = prerequisites(&[(
            "META.json",
            &meta(json!({"dynamic_config": 0, "optional_features": {"fast": {
                "description": "Speed",
                "prereqs": {"runtime": {"requires": {"Foo::XS": "2"}}},
            }}})),
        )]);
        assert_eq!(
            known["optional_features"],
            json!({"fast": {
                "description": "Speed",
                "phases": {"runtime": {"requires": {"Foo::XS": "2"}}},
            }})
        );
    }

    #[test]
    fn reads_old_metadata() {
        assert_eq!(prerequisites(&[("META.yml", LEGACY)]), legacy());
        // A better file comes first, unless it is broken.
        let json = meta(json!({"dynamic_config": 0}));
        assert_eq!(
            prerequisites(&[("META.yml", LEGACY), ("META.json", &json)]),
            json!({"status": "complete", "phases": {}})
        );
        assert_eq!(
            prerequisites(&[("META.yml", LEGACY), ("META.json", "{")]),
            legacy()
        );
        // Only the distribution's own.
        assert_eq!(
            prerequisites(&[("t/META.yml", LEGACY)]),
            json!({"status": "unknown"})
        );
    }

    /// The parser would ignore these, and the rest would look complete.
    #[test]
    fn what_would_be_lost_is_unknown() {
        for fields in [
            json!({"prereqs": []}),
            json!({"prereqs": {"runtime": ["Carp"]}}),
            json!({"prereqs": {"runtime": {"requires": ["Carp"]}}}),
            json!({"prereqs": {"runtime": {"requires": {"Carp": null}}}}),
            json!({"prereqs": {"runtime": {"requires": {"Carp": ["1"]}}}}),
            json!({"requires": "Carp"}),
            json!({"requires": {"Carp": {"version": 1}}}),
            json!({"prereqs": {"runtime": {"requires": {"Carp": ">= "}}}}),
            json!({"prereqs": {"runtime": {"requires": {"Carp": "1, "}}}}),
            json!({"prereqs": {"runtime": {"requires": {"Carp": -1}}}}),
            json!({"prereqs": {"runtime": {"requires": {"Carp": "1.2_3_4"}}}}),
            json!({"requires": {"Carp": "about 1"}}),
            // The old and the new way, and not the same.
            json!({"requires": {"Carp": 1}, "prereqs": {}}),
            json!({"requires": {"Carp": 1}, "prereqs": {"runtime": {"requires": {"Carp": 2}}}}),
            json!({"optional_features": ["x"]}),
            json!({"optional_features": {"x": 1}}),
            json!({"optional_features": {"x": {"prereqs": {"runtime": 1}}}}),
        ] {
            let mut all = fields.clone();
            all["dynamic_config"] = 0.into();
            assert_eq!(
                // Another file doesn't help: it has probably lost the same.
                prerequisites(&[("META.json", &meta(all)), ("META.yml", LEGACY)]),
                json!({"status": "unknown"}),
                "{fields}"
            );
        }
        let both = json!({
            "dynamic_config": 0,
            "requires": {"Carp": 1},
            "prereqs": {"runtime": {"requires": {"Carp": "1", "Foo": "2"}}},
        });
        assert_eq!(
            prerequisites(&[("META.json", &meta(both))]),
            json!({"status": "complete", "phases":
                {"runtime": {"requires": {"Carp": "1", "Foo": "2"}}}})
        );
    }

    #[test]
    fn duplicate_keys_are_ambiguous() {
        let json = |prereqs: &str| {
            format!(r#"{{"name": "Foo", "version": "1.0", "dynamic_config": 0, {prereqs}}}"#)
        };
        let once = r#""prereqs": {"runtime": {"requires": {"Foo::Bar": "1"}}}"#;
        assert_eq!(
            prerequisites(&[("META.json", &json(once))])["status"],
            "complete"
        );
        for twice in [
            r#""prereqs": {"runtime": {"requires": {"Foo::Bar": "1"}, "requires": {"Baz::Qux": "1"}}}"#,
            r#""prereqs": {"runtime": {"requires": {"Foo::Bar": "1", "Foo::Bar": "2"}}}"#,
            r#""prereqs": {"runtime": {}, "runtime": {}}"#,
            r#""prereqs": {}, "prereqs": {}"#,
            r#""dynamic_config": 1"#,
        ] {
            assert_eq!(
                prerequisites(&[("META.json", &json(twice)), ("META.yml", LEGACY)]),
                json!({"status": "unknown"}),
                "{twice}"
            );
        }
        let yaml = format!("{LEGACY}requires:\n  Foo::Bar: 1\n");
        assert_eq!(
            prerequisites(&[("META.yml", &yaml)]),
            json!({"status": "unknown"})
        );
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_links() {
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(LEGACY.len() as u64);
        header.set_mode(0o644);
        tar.append_data(&mut header, "Foo-1.0/other", LEGACY.as_bytes())
            .unwrap();
        let mut link = tar::Header::new_gnu();
        link.set_entry_type(tar::EntryType::Symlink);
        link.set_size(0);
        tar.append_link(&mut link, "Foo-1.0/META.yml", "other")
            .unwrap();
        let found = inspect(&tar.into_inner().unwrap()).unwrap();
        assert_eq!(found.prerequisites, Prerequisites::Unknown {});
    }

    #[cfg(unix)]
    #[test]
    fn the_top_level_is_no_link() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("META.yml"), LEGACY).unwrap();
        let mut tar = tar::Builder::new(Vec::new());
        let mut link = tar::Header::new_gnu();
        link.set_entry_type(tar::EntryType::Symlink);
        link.set_size(0);
        tar.append_link(&mut link, "Foo-1.0", outside.path())
            .unwrap();
        let err = inspect(&tar.into_inner().unwrap()).err().unwrap();
        assert!(err.contains("not a directory"), "{err}");
    }

    const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/checksums");
    const TOOLS: &str = "L/LO/LOCAL/Personal-Tools-0.01.tar.gz";

    /// A fixture with the real digests of the archive in `DIR`.
    fn fixture(text: &str, list: &str) -> String {
        let mut v: Value = serde_json::from_str(text).unwrap();
        let bytes = std::fs::read(format!("{DIR}/Personal-Tools-0.01.tar.gz")).unwrap();
        let tools = &mut v[list][1];
        assert_eq!(tools["path"], TOOLS);
        tools["sha256"] = sha256_hex(&bytes).into();
        tools.as_object_mut().unwrap().remove("md5");
        v.to_string()
    }

    fn manifest() -> Manifest {
        let text = include_str!("../tests/fixtures/manifest.json");
        Manifest::from_json(&fixture(text, "distributions")).unwrap()
    }

    fn catalog() -> Catalog {
        let text = include_str!("../tests/fixtures/catalog.json");
        Catalog::from_json(&fixture(text, "artifacts")).unwrap()
    }

    #[test]
    fn pins_documents_in_the_catalog() {
        let old = catalog();
        let made = generate(old.clone(), &[manifest()], Path::new(DIR)).unwrap();
        let documents: Vec<_> = made.documents.keys().collect();
        assert_eq!(documents, ["Personal-Tools-0.01.json"]);
        let json = &made.documents["Personal-Tools-0.01.json"];
        let a = made.catalog.artifact_by_path(TOOLS).unwrap();
        assert_eq!(
            a.metadata,
            Some(Metadata {
                object: "Personal-Tools-0.01.json".into(),
                sha256: sha256_hex(json.as_bytes()),
            })
        );
        let v = serde_json::to_value(Document::from_json(json, a).unwrap()).unwrap();
        assert_eq!(v["prerequisites"]["status"], "complete");
        assert_eq!(v["about"]["license"], json!(["mit"]));

        made.catalog.check_successor(&old).unwrap();
        let mut same = made.catalog.clone();
        for (a, was) in same.artifacts.iter_mut().zip(&old.artifacts) {
            a.metadata.clone_from(&was.metadata);
        }
        assert_eq!(same, old);
        let left_out = "L/LO/LOCAL/Personal-Tools-0.001.tar.gz: left out, in no --manifest";
        assert_eq!(made.notes, [left_out]);

        // There is nothing left to do then.
        let again = generate(made.catalog.clone(), &[manifest()], Path::new(DIR)).unwrap();
        assert!(again.documents.is_empty());
        assert_eq!(again.catalog, made.catalog);
    }

    #[test]
    fn adds_a_release_that_was_never_selected() {
        let mut old = catalog();
        old.artifacts.retain(|a| a.path != TOOLS);
        let made = generate(old.clone(), &[manifest()], Path::new(DIR)).unwrap();
        let a = made.catalog.artifact_by_path(TOOLS).unwrap();
        assert!(a.metadata.is_some());
        assert!(made.notes[0].contains("added to the catalog"));
        made.catalog.check_successor(&old).unwrap();
    }

    #[test]
    fn the_first_manifest_describes_a_release() {
        let mut other = serde_json::to_value(manifest()).unwrap();
        other["distributions"][1]["provides"] = json!({"Personal::Tools": "0.02"});
        let other = Manifest::from_json(&other.to_string()).unwrap();
        let version = |manifests: &[Manifest]| {
            let made = generate(catalog(), manifests, Path::new(DIR)).unwrap();
            let json = &made.documents["Personal-Tools-0.01.json"];
            let v: Value = serde_json::from_str(json).unwrap();
            let differs = made.notes.iter().any(|n| n.contains("provides differs"));
            (v["provides"]["Personal::Tools"].clone(), differs)
        };
        assert_eq!(
            version(&[manifest(), other.clone()]),
            (json!("0.01"), false)
        );
        assert_eq!(version(&[other, manifest()]), (json!("0.02"), true));
    }

    #[test]
    fn needs_the_right_archive() {
        let dir = tempfile::tempdir().unwrap();
        let made = generate(catalog(), &[manifest()], dir.path()).unwrap();
        assert!(made.documents.is_empty());
        assert!(made.notes[0].contains("Personal-Tools-0.01.tar.gz: left out, no "));

        std::fs::write(dir.path().join("Personal-Tools-0.01.tar.gz"), "x").unwrap();
        let err = generate(catalog(), &[manifest()], dir.path())
            .err()
            .unwrap();
        assert!(err[0].contains("SHA-256"), "{err:?}");
    }

    #[test]
    fn a_document_can_be_too_long() {
        let max = cpan_overlay_core::release::MAX_DOCUMENT_LEN;
        // The longest that fits, and one byte more.
        let made = |len: usize| {
            let mut m = serde_json::to_value(manifest()).unwrap();
            let summary = json!([{"summary": "x".repeat(len)}]);
            m["distributions"][1]["patches"] = summary;
            let m = Manifest::from_json(&m.to_string()).unwrap();
            generate(catalog(), &[m], Path::new(DIR))
        };
        let len = |g: Generated| g.documents["Personal-Tools-0.01.json"].len();
        let other = len(made(1).unwrap()) - 1;
        assert_eq!(len(made(max - other).unwrap()), max);
        let err = made(max - other + 1).err().unwrap();
        assert!(
            err[0].contains(TOOLS) && err[0].contains("bytes, and"),
            "{err:?}"
        );
    }

    #[test]
    fn writes_only_to_an_empty_directory() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("new");
        let documents = BTreeMap::from([("a/b/Foo-1.json".to_string(), "{}".to_string())]);
        write(&documents, &out).unwrap();
        assert_eq!(std::fs::read(out.join("a/b/Foo-1.json")).unwrap(), b"{}");
        let err = write(&documents, &out).unwrap_err();
        assert!(err[0].contains("is not empty"), "{err:?}");
    }
}
