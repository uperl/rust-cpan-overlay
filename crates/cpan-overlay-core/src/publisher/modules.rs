//! Writing the module index of a catalog, and making or correcting that of the
//! current one. See section 7 of `docs/METACPAN-API.md`.

use std::collections::BTreeMap;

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
    let steps = Steps::new(&settings.0, state.number, Some(&new), true);
    if steps.entries.is_empty() && steps.unused.is_empty() {
        env.say("the module index is right already");
        return Ok(());
    }
    let mut after = settings.clone();
    after.0.retain(|key, _| !steps.unused.contains(key));
    after.0.extend(steps.entries.iter().cloned());
    if after.0.len() > catalog::MAX_ENTRIES {
        return Err(one(format!(
            "this needs {} Config Store entries until the old index is deleted, but the limit \
             is {}; first delete old generations (and keep a copy)",
            after.0.len(),
            catalog::MAX_ENTRIES
        )));
    }
    let what = if steps.entries.is_empty() {
        format!(
            "nothing new, but delete {} settings of an unfinished module index",
            steps.unused.len()
        )
    } else {
        format!(
            "a module index of {} releases, in {} settings, for catalog {}",
            new.len(),
            steps.entries.len(),
            state.number
        )
    };
    if !confirmed {
        env.say(&format!("would write {what}"));
        return Ok(());
    }
    env.back_up(&settings).map_err(one)?;
    let pointers = Pointers::of(&settings);
    pointers.check(&env.list().map_err(one)?)?;
    env.say(&format!("writing {what}"));
    write(env, state.number, Some(&new), true)?;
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

/// How to get from the settings that are there to an index.
struct Steps {
    /// Settings that no index uses, the header first.
    unused: Vec<String>,
    /// What to write, the header last. Nothing if the index is there.
    entries: Vec<(String, String)>,
    /// The parts of the index that is replaced.
    replaced: Vec<String>,
}

impl Steps {
    /// If `keep`, the index that is there can be used until the new one is.
    fn new(
        before: &BTreeMap<String, String>,
        number: u32,
        index: Option<&Modules>,
        keep: bool,
    ) -> Self {
        let get = |key: &str| Ok::<_, String>(before.get(key).cloned());
        // A damaged one is of no use.
        let there = Modules::load_stored(number, get).ok().flatten();
        let there = there.filter(|(old, _)| keep || Some(old) == index);
        let (old, used) = there.map_or((None, 0..0), |(old, parts)| (Some(old), parts));
        let entries = match index {
            Some(new) if old.as_ref() != Some(new) => new.entries(number, used.clone()),
            _ => Vec::new(),
        };
        let header = modules::header_key(number);
        let parts: Vec<String> = used.map(|i| modules::part_key(number, i)).collect();
        let is_used = |key: &String| old.is_some() && (*key == header || parts.contains(key));
        // Parts from an earlier try can stay. A header without its index can't.
        let is_written = |key: &String| {
            let same =
                |(new, value): &(String, String)| new == key && before.get(key) == Some(value);
            *key != header && entries.iter().any(same)
        };
        let mut unused: Vec<String> = before
            .keys()
            .filter(|k| modules::numbered(k) == Some(number) && !is_used(k) && !is_written(k))
            .cloned()
            .collect();
        unused.sort_by_key(|k| *k != header);
        Steps {
            unused,
            replaced: if entries.is_empty() {
                Vec::new()
            } else {
                parts
            },
            entries,
        }
    }
}

/// Make this the index of catalog `number`, or have none.
///
/// If the one that is there should be kept until then, it is replaced by changing
/// the header: it may be the only record of what a release provides. In any case
/// nobody can take a mixture for an index, and this can be interrupted and done
/// again.
fn write(
    env: &impl Environment,
    number: u32,
    index: Option<&Modules>,
    keep: bool,
) -> Result<(), Vec<String>> {
    let before = env.list().map_err(one)?.0;
    let steps = Steps::new(&before, number, index, keep);
    for key in &steps.unused {
        delete(env, key)?;
    }
    for (key, value) in &steps.entries {
        if !before.contains_key(key) || steps.unused.contains(key) {
            create(env, key, value, true)?;
        } else if before.get(key) != Some(value) {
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
    for key in &steps.replaced {
        delete(env, key)?;
    }
    Ok(())
}

/// Write the index of a catalog that isn't used yet. What archives need must not
/// wait for this, such as a withdrawal, so a failure is only a warning.
pub(super) fn write_if_possible(env: &impl Environment, number: u32, index: Option<&Modules>) {
    // One that is there was left by something else, and isn't worth keeping.
    if let Err(problems) = write(env, number, index, false) {
        for p in problems {
            env.say(&format!("warning: module index: {p}"));
        }
        env.say("the catalog may have no module index; use the index command afterwards");
    }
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
        let catalog = state(&env.settings.borrow()).catalog.unwrap();
        let a = catalog.artifact_by_path(&path(release)).unwrap();
        let (kind, provides) = index.get(a).expect("not in the index");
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

    /// The index can be the only record of a release, so it must stay until there is
    /// another one.
    #[test]
    fn can_be_interrupted_anywhere() {
        let env = with_history();
        make(
            &env,
            Given {
                manifests: &named(&with_version("0.01", "5")),
                ..Given::default()
            },
        )
        .unwrap();
        add(&env, "3", &with_version("0.03", "0.03"));
        // Nothing else knows about 0.01 now.
        for gone in ["manifest_1", "manifest_2", "modules_1", "modules_2"] {
            forget(&env, gone);
        }
        let known = env.settings.borrow().clone();
        // Only 0.02 is corrected.
        let manifests = &named(&with_version("0.02", "7"));
        let given = Given {
            manifests,
            ..Given::default()
        };
        let mut unfinished = known.clone();
        unfinished.0.insert("modules_3_1".into(), "{}".into());
        unfinished.0.insert("modules_3_5".into(), "{}".into());
        for start in [known, unfinished] {
            let whole = Fake::new(start.clone());
            make(&whole, given).unwrap();
            let want = whole.settings.borrow().clone();
            assert_eq!(
                want.0.keys().filter(|k| k.starts_with("modules_3")).count(),
                2
            );
            for n in 0..whole.writes.get() {
                let env = Fake::new(start.clone());
                env.dies_after.set(Some(n));
                fails(make(&env, given), "connection lost");
                env.server();
                // It is there all the time, either the old or the new one.
                assert_eq!(version(&env, "0.01"), "5", "after {n} writes");
                assert!(["0.02", "7"].contains(&version(&env, "0.02").as_str()));
                env.dies_after.set(None);
                make(&env, given).unwrap();
                assert_eq!(version(&env, "0.01"), "5");
                assert_eq!(*env.settings.borrow(), want, "after {n} writes");
            }
        }
    }

    #[test]
    fn a_correction_needs_space_for_both() {
        let env = with_history();
        let entries = env.settings.borrow().0.len();
        for i in entries..catalog::MAX_ENTRIES {
            let mut s = env.settings.borrow_mut();
            s.0.insert(format!("other_{i}"), String::new());
        }
        let before = env.settings.borrow().clone();
        let manifests = &named(&with_version("0.01", "7"));
        let given = Given {
            manifests,
            ..Given::default()
        };
        fails(make(&env, given), "until the old index is deleted");
        assert_eq!(*env.settings.borrow(), before);
        forget(&env, "other_499");
        make(&env, given).unwrap();
        assert_eq!(version(&env, "0.01"), "7");
    }

    #[test]
    fn one_without_a_header_is_finished() {
        let env = with_history();
        let want = env.settings.borrow().clone();
        env.settings.borrow_mut().0.remove("modules_2");
        make(&env, Given::default()).unwrap();
        assert_eq!(*env.settings.borrow(), want);
        assert_eq!(env.writes.get(), 1);
    }

    /// Version 0.4.0 doesn't know the index, so it can leave one when it discards a
    /// catalog, and then use the number for others.
    #[test]
    fn a_number_that_is_used_again() {
        let env = with_history();
        let before = env.settings.borrow().clone();
        add(&env, "3", &with_version("0.03", "stale"));
        let stale = env.settings.borrow().clone();
        let stale = stale
            .0
            .into_iter()
            .filter(|(k, _)| k.starts_with("modules_3"));

        let env = Fake::new(before);
        let mut other: Value = serde_json::from_str(&with_version("0.03", "0.03")).unwrap();
        other["distributions"][1]["sha256"] = "0".repeat(64).into();
        let other = publish::compact_manifest(&other.to_string()).unwrap();
        add(&env, "3", &other);
        forget(&env, "modules_3");
        env.settings.borrow_mut().0.extend(stale);
        assert_eq!(index_of(&env), None);

        // It is no record for the next one either.
        let reused = env.settings.borrow().clone();
        add(&env, "4", &with_version("0.04", "0.04"));
        assert_eq!(version(&env, "0.03"), "0.03");
        assert_eq!(version(&env, "0.01"), "0.01");
        let env = Fake::new(reused);
        make(&env, Given::default()).unwrap();
        assert_eq!(version(&env, "0.03"), "0.03");
        env.settings
            .borrow_mut()
            .0
            .insert("active".into(), "2".into());
        forget(&env, "modules_3");
        let left = Fake::new(env.settings.borrow().clone());
        forget(&left, "manifest_3");
        fails(
            make(&left, Given::default()),
            &format!("what {} provides", path("0.03")),
        );
    }

    /// 0.02 is active, and has a metadata document that agrees.
    fn with_document() -> Fake {
        let env = with_history();
        let mut c = env.server().2.unwrap();
        let a = c.artifacts.iter_mut().find(|a| a.path == path("0.02"));
        a.unwrap().metadata = Some(Metadata {
            object: "Personal-Tools-0.02.json".into(),
            sha256: "0".repeat(64),
        });
        let artifact = c.artifact_by_path(&path("0.02")).unwrap();
        let doc = Document::from_json(&document("0.02", "0.02"), artifact).unwrap();
        *env.documents.borrow_mut() = vec![doc];
        env.writes.set(0);
        run(&env, &publication(Some(&c), None)).unwrap();
        env.log.borrow_mut().clear();
        env
    }

    /// Publish a manifest without the catalog, which gets what is new in it.
    fn try_manifest(env: &Fake, json: &str) -> Result<(), Vec<String>> {
        env.writes.set(0);
        run(env, &publication(None, Some(json)))
    }

    #[test]
    fn a_manifest_can_not_contradict_a_published_document() {
        const DISAGREE: &str = "0.02.tar.gz: its metadata document has another kind";
        let changed = |release: &str, f: &dyn Fn(&mut Value)| {
            let mut v: Value = serde_json::from_str(&with_version("0.02", "0.02")).unwrap();
            f(&mut v["distributions"][1]);
            if release != "0.02" {
                // Something new as well, so that there is a new catalog.
                let new: Value = serde_json::from_str(&tools(release)).unwrap();
                let mut new = new["distributions"][1].clone();
                new["name"] = "Other-Tools".into();
                new["path"] = format!("L/LO/LOCAL/Other-Tools-{release}.tar.gz").into();
                new["provides"] = json!({"Other::Tools": release});
                v["distributions"].as_array_mut().unwrap().push(new);
            }
            publish::compact_manifest(&v.to_string()).unwrap()
        };
        let provides = |d: &mut Value| d["provides"]["Personal::Tools"] = "9".into();
        let kind = |d: &mut Value| {
            d["kind"] = "patched".into();
            d["upstream"] = json!({
                "path": "A/AU/AUTHOR/Personal-Tools-0.001.tar.gz", "version": "0.001",
            });
        };
        for release in ["0.02", "0.03"] {
            for f in [&provides as &dyn Fn(&mut Value), &kind] {
                let env = with_document();
                fails(try_manifest(&env, &changed(release, f)), DISAGREE);
                // Nor if that can't be found out.
                env.documents.take();
                fails(try_manifest(&env, &changed(release, f)), "no document");
                assert_eq!(env.writes.get(), 0);
                // Nothing changes for this release, so it isn't read.
                try_manifest(
                    &env,
                    &changed(release, &|d| d["object"] = d["object"].clone()),
                )
                .unwrap();
                assert_eq!(version(&env, "0.02"), "0.02");
            }
        }

        // Going back to an old one is the same.
        let env = with_document();
        let wrong = with_version("0.02", "9");
        env.settings
            .borrow_mut()
            .0
            .insert("manifest_0".into(), wrong.clone());
        let back = Publication {
            manifest: Some(super::super::Select::Existing("0")),
            ..publication(None, None)
        };
        env.writes.set(0);
        fails(run(&env, &back), DISAGREE);

        // Version 0.4.0 doesn't notice. That can be corrected, and until then it
        // isn't in the way, and the document is what the index has.
        env.settings
            .borrow_mut()
            .0
            .insert("active".into(), "0".into());
        fails(make(&env, Given::default()), "disagree");
        let start = env.settings.borrow().clone();
        let new = withdraw(&env, "0.01");
        env.writes.set(0);
        run(&env, &publication(Some(&new), None)).unwrap();
        assert_eq!(version(&env, "0.02"), "0.02");
        let unread = Fake::new(start);
        run(&unread, &publication(Some(&new), None)).unwrap();
        assert!(unread.logged("warning: module index: L/LO/LOCAL/Personal-Tools-0.02.tar.gz: no"));
        assert!(unread.logged("no module index: it isn't certain"));
        assert_eq!(unread.server().2, Some(new));
        assert_eq!(index_of(&unread), None);
        // It is still noticed the next time, also if no index is left.
        add_other(&unread, "5");
        assert_eq!(index_of(&unread), None);
        forget(&unread, "modules_");
        add_other(&unread, "6");
        assert_eq!(index_of(&unread), None);
        unread.documents.replace(env.documents.borrow().clone());
        add_other(&unread, "7");
        assert_eq!(version(&unread, "0.02"), "0.02");
        try_manifest(&env, &with_version("0.02", "0.02")).unwrap();
        make(&env, Given::default()).unwrap();
        assert_eq!(version(&env, "0.02"), "0.02");
    }

    /// Publish a catalog with one more release, that no manifest selects, and leave
    /// the manifest alone.
    fn add_other(env: &Fake, version: &str) {
        let mut c = env.server().2.unwrap();
        let mut a = c.artifact_by_path(&path("0.02")).unwrap().clone();
        (a.version, a.path, a.metadata) = (version.into(), path(version), None);
        a.sha256 = crate::sha256_hex(version.as_bytes());
        a.object = Some(format!("Personal-Tools-{version}.tar.gz"));
        c.artifacts.push(a);
        // What it provides is in a generation that isn't active.
        let mut s = env.settings.borrow_mut();
        let json = with_version(version, version);
        s.0.insert(crate::manifest::generation_key(version), json);
        drop(s);
        env.writes.set(0);
        run(env, &publication(Some(&c), None)).unwrap();
    }

    /// Version 0.4.0 has published documents without comparing them, and made no
    /// index.
    #[test]
    fn the_first_index_is_checked_against_documents() {
        for wrong in ["9", "0.02"] {
            let env = with_document();
            forget(&env, "modules_");
            let mut s = env.settings.borrow_mut();
            s.0.insert("manifest_2".into(), with_version("0.02", wrong));
            drop(s);
            let start = env.settings.borrow().clone();
            add_other(&env, "0.03");
            assert_eq!(version(&env, "0.02"), "0.02");

            // Without the document, nobody can tell. The catalog is there anyway.
            let unread = Fake::new(start);
            add_other(&unread, "0.03");
            assert_eq!(unread.get("catalog"), env.get("catalog"));
            assert!(unread.logged("no module index: it isn't certain"));
            assert_eq!(index_of(&unread), None);
            add_other(&unread, "0.04");
            assert_eq!(index_of(&unread), None);
        }
    }

    /// An index from before the document, which an older tool added, proves nothing.
    #[test]
    fn a_document_that_an_index_does_not_know() {
        let env = with_document();
        let doc = Document::from_json(
            &document("0.02", "9"),
            env.server()
                .2
                .unwrap()
                .artifact_by_path(&path("0.02"))
                .unwrap(),
        );
        env.documents.replace(vec![doc.unwrap()]);
        forget(&env, "modules_3");
        assert!(env.get("modules_2").is_some());
        let unread = Fake::new(env.settings.borrow().clone());
        add_other(&env, "0.03");
        assert_eq!(version(&env, "0.02"), "9");
        add_other(&unread, "0.03");
        assert_eq!(index_of(&unread), None);
    }

    #[test]
    fn an_unreadable_document_does_not_stop_a_withdrawal() {
        let env = with_document();
        env.documents.take();
        let new = withdraw(&env, "0.01");
        env.writes.set(0);
        run(&env, &publication(Some(&new), None)).unwrap();
        assert_eq!(env.server().2, Some(new));
        assert_eq!(version(&env, "0.02"), "0.02");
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

    #[test]
    fn a_new_overlay_does_not_need_one() {
        let json = with_version("0.01", "0.01");
        let init = |env: &Fake, resume| {
            env.writes.set(0);
            migrate::init(env, "1", &json, resume, true)
        };
        // It can't be written.
        let env = Fake::new(Settings::default());
        env.refuses.set(Some("modules_"));
        init(&env, false).unwrap();
        assert!(env.logged("warning: module index: modules_1"));
        assert!(env.logged("use the index command"));
        assert_eq!(env.server().0, "1");
        assert_eq!(index_of(&env), None);
        env.refuses.set(None);
        let without = env.settings.borrow().clone();
        make(&env, Given::default()).unwrap();
        assert_eq!(version(&env, "0.01"), "0.01");
        // Or by doing the same again.
        let env = Fake::new(without);
        init(&env, true).unwrap();
        assert_eq!(version(&env, "0.01"), "0.01");

        // Space for all but the index, or not even for all of that.
        let whole = Fake::new(Settings::default());
        init(&whole, false).unwrap();
        let needed = whole.settings.borrow().0.len() - 2;
        let full = |entries: usize| {
            let mut s = Settings::default();
            let others = (0..entries).map(|i| (format!("other_{i}"), String::new()));
            s.0.extend(others);
            s
        };
        let start = full(catalog::MAX_ENTRIES - needed);
        let env = Fake::new(start.clone());
        init(&env, false).unwrap();
        assert!(env.logged("no module index: it doesn't fit"));
        env.server();
        assert_eq!(index_of(&env), None);
        assert_eq!(env.settings.borrow().0.len(), catalog::MAX_ENTRIES);
        let want = env.settings.borrow().clone();
        for n in 1..needed {
            let env = Fake::new(start.clone());
            env.dies_after.set(Some(n));
            fails(init(&env, false), "connection lost");
            env.dies_after.set(None);
            init(&env, true).unwrap();
            assert_eq!(*env.settings.borrow(), want);
        }
        let env = Fake::new(full(catalog::MAX_ENTRIES - needed + 1));
        fails(init(&env, false), "but the limit is 500");
        assert_eq!(env.writes.get(), 0);
    }
}
