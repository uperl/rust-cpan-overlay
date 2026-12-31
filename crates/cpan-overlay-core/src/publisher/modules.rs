//! Writing the module index of a catalog, and making or correcting that of the
//! current one. See section 7 of `docs/METACPAN-API.md`.

use super::{Environment, Pointers, create, delete, one, read_documents, update};
use crate::catalog::{self, Artifact, Catalog};
use crate::manifest::Manifest;
use crate::modules::{self, Modules, Source};
use crate::publish::{State, done};
use crate::release::Document;

/// What else says what releases provide, with a name for messages. All of it must
/// agree.
#[derive(Debug, Clone, Copy, Default)]
pub struct Given<'a> {
    /// Manifests that may no longer be in the Config Store.
    pub manifests: &'a [(String, Manifest)],
    /// The text of metadata documents, which may be unpublished.
    pub documents: &'a [(String, String)],
}

/// Make the module index of the current catalog, or replace it by a better one.
/// Nothing that archives or the index of the overlay depend on is changed.
pub fn index(
    env: &impl Environment,
    ignore: &[String],
    given: &Given,
    confirmed: bool,
) -> Result<(), Vec<String>> {
    let settings = env.list().map_err(one)?;
    let state = State::load(&settings, ignore)?;
    let catalog = state
        .catalog
        .as_ref()
        .ok_or_else(|| one("there is no catalog"))?;

    let mut docs = read_documents(env, Some(catalog), published_documents(catalog))?;
    let mut p = Vec::new();
    for (name, text) in given.documents {
        match parse(text, catalog) {
            Ok(document) => docs.push(document),
            Err(e) => p.extend(e.into_iter().map(|e| format!("{name}: {e}"))),
        }
    }
    for (name, manifest) in given.manifests {
        for d in manifest.releases() {
            if let Some(a) = catalog.artifact_by_path(&d.path)
                && a.sha256 != d.sha256
            {
                p.push(format!("{name}: {} is another archive", d.path));
            }
        }
    }
    let manifests = given.manifests.iter().map(|(_, m)| m);
    let binding: Vec<Source> = docs
        .iter()
        .map(Source::Document)
        .chain(manifests.map(Source::Manifest))
        .chain(state.manifests.get(&state.active).map(Source::Manifest))
        .collect();
    for a in &catalog.artifacts {
        let mut says = binding.iter().filter_map(|s| s.get(a));
        let first = says.next();
        if says.any(|other| Some(other) != first) {
            p.push(format!(
                "{}: its metadata documents, the given manifests and the active one disagree \
                 about its kind or packages",
                a.path
            ));
        }
    }
    done(p)?;

    let sources: Vec<Source> = binding.into_iter().chain(state.sources(None)).collect();
    let new = Modules::collect(catalog, &sources).map_err(|missing| {
        let mut p: Vec<String> = missing
            .iter()
            .map(|path| format!("it isn't known what {path} provides"))
            .collect();
        p.push("give an older manifest that has it, or its metadata document".into());
        p
    })?;
    if state.index() == Some(&new) {
        env.say("the module index is right already");
        return Ok(());
    }
    let entries = new.entries(state.number);
    let mut after = settings.clone();
    after.0.extend(entries.iter().cloned());
    if after.0.len() > catalog::MAX_ENTRIES {
        return Err(one(format!(
            "this needs {} Config Store entries, but the limit is {}",
            after.0.len(),
            catalog::MAX_ENTRIES
        )));
    }
    let what = format!(
        "a module index of {} releases, in {} settings, for catalog {}",
        new.len(),
        entries.len(),
        state.number
    );
    if !confirmed {
        env.say(&format!("would write {what}"));
        return Ok(());
    }
    env.back_up(&settings).map_err(one)?;
    let pointers = Pointers::of(&settings);
    pointers.check(&env.list().map_err(one)?)?;
    env.say(&format!("writing {what}"));
    write(env, state.number, Some(&new))?;
    pointers.check(&env.list().map_err(one)?)
}

fn published_documents(catalog: &Catalog) -> Vec<Artifact> {
    let all = catalog.artifacts.iter();
    all.filter(|a| a.metadata.is_some()).cloned().collect()
}

/// A document about any release in the catalog.
fn parse(text: &str, catalog: &Catalog) -> Result<Document, Vec<String>> {
    let raw: serde_json::Value = serde_json::from_str(text).map_err(|e| one(e.to_string()))?;
    let path = raw["path"].as_str().unwrap_or_default();
    let artifact = catalog
        .artifact_by_path(path)
        .ok_or_else(|| one(format!("the catalog has no {path:?}")))?;
    Document::from_json(text, artifact)
}

/// Make this the index of catalog `number`, whatever is there, or have none. While
/// that is changed there is none, so nobody can take a mixture for one.
///
/// Nothing is lost if this is interrupted, and it can just be done again.
pub(super) fn write(
    env: &impl Environment,
    number: u32,
    index: Option<&Modules>,
) -> Result<(), Vec<String>> {
    let entries = index.map(|i| i.entries(number)).unwrap_or_default();
    let before = env.list().map_err(one)?.0;
    let mut old: Vec<&String> = before
        .keys()
        .filter(|k| modules::numbered(k) == Some(number))
        .collect();
    let same = |(key, value): &(String, String)| before.get(key) == Some(value);
    if entries.len() == old.len() && entries.iter().all(same) {
        return Ok(());
    }
    let header = modules::header_key(number);
    old.sort_by_key(|k| **k != header);
    for key in old {
        if *key == header || !entries.iter().any(|(new, _)| new == key) {
            delete(env, key)?;
        }
    }
    // The header is the last one.
    for entry in &entries {
        let (key, value) = entry;
        if *key == header || !before.contains_key(key) {
            create(env, key, value, true)?;
        } else if !same(entry) {
            update(env, key, value)?;
        }
    }
    let now = env.list().map_err(one)?;
    if Modules::load(number, |key| now.get(key))
        .map_err(one)?
        .as_ref()
        != index
    {
        return Err(one("it is not what was written"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use super::super::{Publication, discard, migrate, publish as run};
    use super::*;
    use crate::catalog::{Category, Metadata, Withdrawn};
    use crate::manifest::Kind;
    use crate::publish::{self, Settings};
    use serde_json::{Value, json};

    fn index_of(env: &Fake) -> Option<Modules> {
        state(&env.settings.borrow()).index().cloned()
    }

    /// The version of `Personal::Tools` in that release, according to the index.
    fn version(env: &Fake, release: &str) -> String {
        let index = index_of(env).expect("no index");
        let (kind, provides) = index.get(&path(release)).expect("not in the index");
        assert_eq!(kind, Kind::Personal);
        provides["Personal::Tools"].clone().unwrap()
    }

    /// A manifest with that release, and this version of the package.
    fn with_version(release: &str, version: &str) -> String {
        let mut v: Value = serde_json::from_str(&tools(release)).unwrap();
        v["distributions"][1]["provides"]["Personal::Tools"] = version.into();
        publish::compact_manifest(&v.to_string()).unwrap()
    }

    fn named(json: &str) -> [(String, Manifest); 1] {
        [("old.json".into(), Manifest::from_json(json).unwrap())]
    }

    fn document(release: &str, version: &str) -> String {
        json!({
            "metadata_version": 1, "name": "Personal-Tools", "version": release,
            "path": path(release), "sha256": crate::sha256_hex(release.as_bytes()),
            "kind": "personal", "provides": {"Personal::Tools": version},
            "prerequisites": {"status": "unknown"},
        })
        .to_string()
    }

    fn make(env: &Fake, given: Given) -> Result<(), Vec<String>> {
        env.writes.set(0);
        index(env, &[], &given, true)
    }

    fn add(env: &Fake, generation: &str, json: &str) {
        env.writes.set(0);
        let manifest = super::super::Select::New { generation, json };
        let p = Publication {
            manifest: Some(manifest),
            ..publication(None, None)
        };
        run(env, &p).unwrap();
    }

    fn forget(env: &Fake, prefix: &str) {
        let mut s = env.settings.borrow_mut();
        s.0.retain(|k, _| !k.starts_with(prefix));
    }

    /// An overlay with 0.01 in its history, and 0.02 active.
    fn with_history() -> Fake {
        let env = Fake::new(required().0);
        add(&env, "2", &with_version("0.02", "0.02"));
        env
    }

    #[test]
    fn remembers_releases_whose_manifest_is_gone() {
        let env = with_history();
        assert_eq!(version(&env, "0.02"), "0.02");
        forget(&env, "manifest_1");
        let old = version(&env, "0.01");
        add(&env, "3", &with_version("0.03", "0.03"));
        assert_eq!(env.get("catalog").unwrap(), "3");
        assert_eq!(version(&env, "0.01"), old);
        assert_eq!(version(&env, "0.03"), "0.03");
        // The one before stays, like its catalog.
        assert!(env.get("modules_2").is_some());

        // Version 0.4.0 publishes a catalog without an index.
        forget(&env, "modules_3");
        assert_eq!(index_of(&env), None);
        forget(&env, "manifest_2");
        add(&env, "4", &with_version("0.04", "0.04"));
        assert_eq!(version(&env, "0.02"), "0.02");
    }

    #[test]
    fn what_is_unknown_can_be_given() {
        let env = with_history();
        forget(&env, "modules_");
        forget(&env, "manifest_1");
        // Publishing works nevertheless.
        add(&env, "3", &with_version("0.03", "0.03"));
        assert!(env.logged(&format!(
            "no module index: it isn't known what these provide: {}",
            path("0.01")
        )));
        assert_eq!(index_of(&env), None);

        let before = env.settings.borrow().clone();
        fails(
            make(&env, Given::default()),
            &format!("what {} provides", path("0.01")),
        );
        // Of the same path, but not the same bytes.
        let mut other: Value = serde_json::from_str(&with_version("0.01", "7")).unwrap();
        other["distributions"][1]["sha256"] = "0".repeat(64).into();
        let manifests = &named(&other.to_string());
        fails(
            make(
                &env,
                Given {
                    manifests,
                    ..Given::default()
                },
            ),
            "old.json: L/LO",
        );
        assert_eq!(*env.settings.borrow(), before);

        let manifests = &named(&with_version("0.01", "7"));
        let of_manifest = Given {
            manifests,
            ..Given::default()
        };
        let documents = &[("doc".to_string(), document("0.01", "7"))];
        let of_document = Given {
            documents,
            ..Given::default()
        };
        for given in [of_manifest, of_document] {
            let env = Fake::new(before.clone());
            index(&env, &[], &given, false).unwrap();
            assert!(
                env.logged(
                    "would write a module index of 4 releases, in 2 settings, for catalog 3"
                )
            );
            assert_eq!(env.writes.get(), 0);
            make(&env, given).unwrap();
            assert_eq!(version(&env, "0.01"), "7");
            assert!(env.logged("back up"));
            // It has everything now.
            make(&env, Given::default()).unwrap();
            assert!(env.logged("right already"));
            assert_eq!(env.writes.get(), 0);
        }
        let documents = &[("doc".to_string(), document("0.77", "7"))];
        fails(
            make(
                &env,
                Given {
                    documents,
                    ..Given::default()
                },
            ),
            "doc: the catalog has no",
        );
    }

    #[test]
    fn a_correction_lasts() {
        let env = with_history();
        // Generation 1 still says something else.
        let manifests = &named(&with_version("0.01", "7"));
        make(
            &env,
            Given {
                manifests,
                ..Given::default()
            },
        )
        .unwrap();
        assert_eq!(version(&env, "0.01"), "7");
        add(&env, "3", &with_version("0.03", "0.03"));
        assert_eq!(version(&env, "0.01"), "7");
        make(&env, Given::default()).unwrap();
        assert_eq!(version(&env, "0.01"), "7");

        // But the active manifest is what the overlay uses.
        let manifests = &named(&with_version("0.03", "7"));
        fails(
            make(
                &env,
                Given {
                    manifests,
                    ..Given::default()
                },
            ),
            "disagree",
        );
        // Correcting that doesn't need a new catalog, but then it is noticed.
        add(&env, "4", &with_version("0.03", "0.0301"));
        assert!(env.logged("doesn't have what the manifest says about"));
        make(&env, Given::default()).unwrap();
        assert_eq!(version(&env, "0.03"), "0.0301");
    }

    fn withdraw(env: &Fake, release: &str) -> Catalog {
        let mut c = env.server().2.unwrap();
        let a = c.artifacts.iter_mut().find(|a| a.path == path(release));
        let a = a.unwrap();
        (a.backend, a.object, a.metadata) = (None, None, None);
        a.withdrawn = Some(Withdrawn {
            date: "2026-12-30".into(),
            category: Category::Security,
            note: None,
        });
        c
    }

    #[test]
    fn a_withdrawal_keeps_the_names() {
        let env = with_history();
        forget(&env, "manifest_1");
        let old = version(&env, "0.01");
        let new = withdraw(&env, "0.01");
        env.writes.set(0);
        run(&env, &publication(Some(&new), None)).unwrap();
        assert_eq!(version(&env, "0.01"), old);
    }

    #[test]
    fn a_withdrawal_does_not_wait_for_the_index() {
        let env = with_history();
        let new = withdraw(&env, "0.01");
        env.refuses.set(Some("modules_"));
        env.writes.set(0);
        run(&env, &publication(Some(&new), None)).unwrap();
        assert!(env.logged("warning: module index: modules_3_0: refused"));
        assert!(env.logged("use the index command"));
        assert_eq!(env.server().2, Some(new));
        assert_eq!(index_of(&env), None);
        env.refuses.set(None);
        make(&env, Given::default()).unwrap();
        assert!(index_of(&env).is_some());
    }

    #[test]
    fn can_be_interrupted_anywhere() {
        let env = with_history();
        // An index in more parts than the new one, one without a header, and none.
        let mut big = index_of(&env).unwrap().entries(2);
        big.insert(1, ("modules_2_1".into(), "{}".into()));
        let part = big[..1].to_vec();
        let manifests = &named(&with_version("0.01", "7"));
        let given = Given {
            manifests,
            ..Given::default()
        };
        for old in [big, part, Vec::new()] {
            forget(&env, "modules_2");
            let mut start: Settings = env.settings.borrow().clone();
            start.0.extend(old);
            let whole = Fake::new(start.clone());
            make(&whole, given).unwrap();
            let want = whole.settings.borrow().clone();
            assert_eq!(
                want.0.keys().filter(|k| k.starts_with("modules_2")).count(),
                2
            );
            for n in 0..whole.writes.get() {
                let env = Fake::new(start.clone());
                env.dies_after.set(Some(n));
                fails(make(&env, given), "connection lost");
                // The overlay doesn't notice, and there is never a wrong index.
                env.server();
                assert!(index_of(&env).is_none_or(|i| n == 0 && i.len() == 3));
                env.dies_after.set(None);
                make(&env, given).unwrap();
                assert_eq!(*env.settings.borrow(), want, "after {n} writes");
            }
        }
    }

    #[test]
    fn documents_must_agree_with_the_manifest() {
        let env = with_history();
        let mut c = env.server().2.unwrap();
        for a in c.artifacts.iter_mut().filter(|a| a.path != path("0.01")) {
            if a.path == path("0.02") {
                a.metadata = Some(Metadata {
                    object: "Personal-Tools-0.02.json".into(),
                    sha256: "0".repeat(64),
                });
            }
        }
        let artifact = c.artifact_by_path(&path("0.02")).unwrap().clone();
        let doc = |v: &str| Document::from_json(&document("0.02", v), &artifact).unwrap();
        env.writes.set(0);
        // Once it is published it can't be corrected.
        *env.documents.borrow_mut() = vec![doc("9")];
        fails(
            run(&env, &publication(Some(&c), None)),
            "its metadata document has another kind or other packages",
        );
        assert_eq!(env.writes.get(), 0);
        *env.documents.borrow_mut() = vec![doc("0.02")];
        run(&env, &publication(Some(&c), None)).unwrap();

        // It isn't read again, unless nothing else knows.
        env.log.borrow_mut().clear();
        add(&env, "3", &with_version("0.03", "0.03"));
        assert!(!env.logged("document"));
        forget(&env, "modules_");
        forget(&env, "manifest_2");
        let before = env.settings.borrow().clone();
        // If it can't be read, that isn't in the way.
        let read = env.documents.take();
        add(&env, "4", &with_version("0.04", "0.04"));
        assert!(env.logged("warning: module index: L/LO/LOCAL/Personal-Tools-0.02.tar.gz: no doc"));
        assert_eq!(index_of(&env), None);
        let env = Fake::new(before);
        env.documents.replace(read);
        add(&env, "4", &with_version("0.04", "0.04"));
        assert!(env.logged(&format!("document {}", path("0.02"))));
        assert_eq!(version(&env, "0.02"), "0.02");
    }

    #[test]
    fn unfinished_ones_are_discarded_or_replaced() {
        let env = with_history();
        let before = env.settings.borrow().clone();
        // The header of the catalog, its part, and one of the index.
        env.dies_after.set(Some(3));
        env.writes.set(0);
        let new = withdraw(&env, "0.01");
        run(&env, &publication(Some(&new), None)).unwrap_err();
        env.dies_after.set(None);
        env.writes.set(0);
        discard(&env, true).unwrap();
        assert_eq!(*env.settings.borrow(), before);

        // Version 0.4.0 would leave this.
        let mut stale = before;
        stale.0.insert("modules_3".into(), "{}".into());
        stale.0.insert("modules_3_0".into(), "x".into());
        stale.0.insert("modules_3_4".into(), "x".into());
        let env = Fake::new(stale);
        run(&env, &publication(Some(&new), None)).unwrap();
        assert!(index_of(&env).is_some());
        assert_eq!(env.get("modules_3_4"), None);
    }

    #[test]
    fn a_new_overlay_has_one() {
        let env = Fake::new(Settings::default());
        migrate::init(&env, "1", &with_version("0.01", "0.01"), false, true).unwrap();
        assert_eq!(version(&env, "0.01"), "0.01");
        // So has one that is migrated.
        assert!(state(&required().0).index().is_some());
        let mut s = Settings::default();
        s.0.insert("modules_1".into(), "x".into());
        fails(
            migrate::init(&Fake::new(s), "1", &tools("0.01"), true, true),
            "exists already",
        );
        fails(
            make(&Fake::new(legacy()), Given::default()),
            "there is no catalog",
        );
    }
}
