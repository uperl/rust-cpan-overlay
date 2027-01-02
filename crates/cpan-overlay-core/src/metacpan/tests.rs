use std::collections::BTreeMap;

use super::*;
use crate::index::{Index, merge};
use crate::manifest::{Entry, Manifest};
use crate::modules::Source;

const URL: &str = "https://cpan.example.com/perl/";
/// Something valid.
const SHA256: &str = "fcde2b2edba56bf408601fb721fe9b5c338d10ee429ea04fae5511b68fbf8fb9";

/// `Foo-Bar` 1.24.1 is a patch, and `Personal-Tools` 0.01 is active. The catalog also
/// has versions 1.0 of `Old-Public`, which is public now, and of `Old-Secret`.
struct World {
    manifest: Manifest,
    catalog: Catalog,
    modules: Modules,
}

impl World {
    fn new() -> Self {
        let text = include_str!("../../tests/fixtures/manifest.json");
        let mut manifest = Manifest::from_json(text).unwrap();
        manifest.site.public_url = Some(URL.into());
        let mut all: Value = serde_json::from_str(text).unwrap();
        for name in ["Old-Public", "Old-Secret"] {
            all["distributions"].as_array_mut().unwrap().push(json!({
                "name": name, "kind": "personal", "version": "1.0",
                "path": format!("L/LO/LOCAL/{name}-1.0.tar.gz"),
                "backend": "github", "object": format!("{name}-1.0.tar.gz"),
                "provides": {name.replace('-', "::"): "1.0"},
                "sha256": "0".repeat(64), "md5": "1".repeat(32), "mtime": "2026-11-26",
            }));
        }
        let all = Manifest::from_json(&all.to_string()).unwrap();
        let catalog = Catalog {
            catalog_version: catalog::CATALOG_VERSION,
            namespace: "LOCAL".into(),
            backends: manifest.backends.clone(),
            retired_backends: Default::default(),
            moved: false,
            artifacts: all.releases().map(crate::publish::artifact).collect(),
        };
        let modules = Modules::collect(&catalog, &[Source::Manifest(&all)]).unwrap();
        World {
            manifest,
            catalog,
            modules,
        }
    }

    fn stored(&self) -> Stored {
        Stored::new(Some(self.catalog.clone()), Some(self.modules.clone()))
    }

    /// Ask with this query string, and with MetaCPAN's answers. Also returns what
    /// MetaCPAN was asked.
    fn ask(&self, name: &str, text: &str, replies: &[Reply]) -> (Result<Value, Failure>, Vec<Ask>) {
        self.ask_with(&self.stored(), name, text, replies)
    }

    fn ask_with(
        &self,
        stored: &Stored,
        name: &str,
        text: &str,
        replies: &[Reply],
    ) -> (Result<Value, Failure>, Vec<Ask>) {
        let rows = "Foo::Bar 1.24 A/AU/AUTHOR/Foo-Bar-1.24.tar.gz\n\
                    Foo::Bar::Legacy 1 A/AU/AUTHOR/Foo-Bar-1.24.tar.gz\n\
                    Old::Public 2.0 A/AU/AUTHOR/Old-Public-2.0.tar.gz\n";
        let index = format!("Line-Count: 3\n\n{rows}");
        let upstream = Index::parse(&index).unwrap();
        let merged = merge(&upstream, &self.manifest).unwrap();
        let names = Names::new(&stored.overlay(&self.manifest), &upstream, &merged);
        let mut asked = Vec::new();
        let result = Call::new("GET", &format!("/v1/download_url/{name}"));
        let Call::DownloadUrl(name) = result else {
            panic!("{result:?}");
        };
        let result = query(name, text).and_then(|query| {
            download_url(&self.manifest, stored, &names, &query, |ask| {
                asked.push(ask.clone());
                Ok(replies[asked.len() - 1].clone())
            })
        });
        (result.map(|s| serde_json::from_str(&s).unwrap()), asked)
    }
}

fn reply(status: u16, body: Value) -> Reply {
    let body = body.to_string();
    Reply { status, body }
}

fn answer(distribution: &str, version: &str, status: &str) -> Value {
    json!({
        "checksum_sha256": SHA256, "distribution": distribution, "status": status,
        "download_url": format!("https://example.com/{distribution}-{version}.tar.gz"),
        "release": format!("{distribution}-{version}"), "version": version, "more": "kept",
    })
}

fn hit(distribution: &str, version: &str, status: &str, module: Value) -> Value {
    let mut source = answer(distribution, version, status);
    source.as_object_mut().unwrap().remove("checksum_sha256");
    source["author"] = "AUTHOR".into();
    let module = json!({"_source": {"name": "Old::Public", "version": module}});
    json!({"_source": source, "inner_hits": {"module": {"hits": {"hits": [module]}}}})
}

fn found(hits: Vec<Value>) -> Reply {
    reply(
        200,
        json!({"timed_out": false, "_shards": {"failed": 0}, "hits": {"hits": hits}}),
    )
}

#[test]
fn releases_of_the_overlay() {
    let w = World::new();
    let sha256 = "2c26b46b68ffc68ff99b453c1d30413413422d706483bfa0f98a5e886266e7ae";
    for (name, version) in [
        ("Foo::Bar", ""),
        ("distribution/Foo-Bar", "version=%3E%3D1.01"),
    ] {
        let (got, asked) = w.ask(name, version, &[]);
        assert_eq!(
            got.unwrap(),
            json!({
                "checksum_sha256": sha256,
                "distribution": "Foo-Bar",
                "download_url":
                    "https://cpan.example.com/perl/authors/id/L/LO/LOCAL/Foo-Bar-1.24.1.tar.gz",
                "release": "Foo-Bar-1.24.1",
                "status": "latest",
                "version": "1.24.1",
            })
        );
        assert!(asked.is_empty());
    }
    let (got, asked) = w.ask("Old::Secret", "version===1.0", &[]);
    assert_eq!(
        got.unwrap(),
        json!({
            "checksum_md5": "1".repeat(32),
            "checksum_sha256": "0".repeat(64),
            "date": "2026-11-26T00:00:00",
            "distribution": "Old-Secret",
            "download_url":
                "https://cpan.example.com/perl/authors/id/L/LO/LOCAL/Old-Secret-1.0.tar.gz",
            "release": "Old-Secret-1.0",
            "status": "cpan",
            "version": "1.0",
        })
    );
    assert!(asked.is_empty());
    for name in ["Old::Secret", "distribution/Old-Secret", "Foo::Bar::Legacy"] {
        assert_eq!(w.ask(name, "", &[]), (Err(Failure::NotFound), vec![]));
    }
}

#[test]
fn public_answers_are_unchanged() {
    let w = World::new();
    let public = answer("Old-Public", "2.0", "latest");
    for (name, text, path) in [
        ("Old::Public", "", "download_url/Old::Public"),
        (
            "Old::Public",
            "version=%3E%3D+1.5,%3C3&x=y&dev=0",
            "download_url/Old::Public?version=%3E%3D1.5%2C%3C3",
        ),
        (
            "distribution/Old-Public",
            "dev=1&version===2.0",
            "download_url/distribution/Old-Public?version=%3D%3D2.0&dev=1",
        ),
        ("distribution/a%2Bb", "", "download_url/distribution/a%2Bb"),
    ] {
        let mut public = public.clone();
        if name.ends_with("%2Bb") {
            public["distribution"] = "a+b".into();
        }
        let (got, asked) = w.ask(name, text, &[reply(200, public.clone())]);
        assert_eq!(got.unwrap(), public);
        let path = path.into();
        assert_eq!(asked, [Ask { path, body: None }]);
    }
    let none = reply(404, json!({"code": 404, "message": "Not found"}));
    assert_eq!(w.ask("X", "", &[none]).0, Err(Failure::NotFound));
}

#[test]
fn a_search_decides() {
    let w = World::new();
    let old = answer("Old-Public", "0.9", "cpan");
    let sums = found(vec![json!({"_source": {
        "author": "AUTHOR", "name": "Another-1.5", "checksum_sha256": "a".repeat(64),
    }})]);
    // Not the active one, so the module's version counts.
    for (hits, want, requests) in [
        (
            vec![hit("Old-Public", "0.9", "cpan", json!("0.9"))],
            "Old-Public-1.0",
            2,
        ),
        (
            vec![hit("Old-Public", "0.9", "cpan", json!("1.1"))],
            "Old-Public-0.9",
            2,
        ),
        (
            vec![hit("Old-Public", "0.9", "cpan", Value::Null)],
            "Old-Public-1.0",
            2,
        ),
        // The first one is covered.
        (
            vec![
                hit("Foo-Bar", "3", "cpan", json!("3")),
                hit("Another", "1.5", "cpan", json!(2)),
            ],
            "Another-1.5",
            3,
        ),
    ] {
        let replies = [reply(200, old.clone()), found(hits), sums.clone()];
        let (got, asked) = w.ask("Old::Public", "version=%3C2.5", &replies);
        let got = got.unwrap();
        assert_eq!(got["release"], want);
        assert_eq!(asked.len(), requests, "{want}");
        match want {
            "Old-Public-0.9" => assert_eq!(got, old),
            "Another-1.5" => {
                assert_eq!(got["checksum_sha256"], "a".repeat(64));
                assert!(got.get("checksum_md5").is_none() && got.get("author").is_none());
                let body: Value = serde_json::from_str(asked[2].body.as_ref().unwrap()).unwrap();
                assert_eq!(
                    body["query"]["bool"]["must"],
                    json!([{"term": {"author": "AUTHOR"}}, {"term": {"name": "Another-1.5"}}])
                );
            }
            _ => assert_eq!(got["status"], "cpan"),
        }
        assert_eq!(asked[1].path, "file/_search");
        // Neither the names of covered distributions, nor of others here.
        let body = asked[1].body.as_ref().unwrap();
        for name in ["Foo", "Secret", "Personal", "LOCAL", "example"] {
            assert!(!body.contains(name), "{body}");
        }
    }
}

#[test]
fn searches_have_the_rules_of_metacpan() {
    let body = |text: &str| -> Value {
        let query = query(Name::Module("Foo".into()), text).unwrap();
        serde_json::from_str(&search(&query, json!(FILE_FIELDS)).body.unwrap()).unwrap()
    };
    let backpan = json!({"bool": {"must_not": [{"term": {"status": "backpan"}}]}});
    let released = json!({"term": {"maturity": "released"}});
    for (text, scored, filters) in [
        ("", true, vec![&backpan, &released]),
        ("version=1", true, vec![&backpan, &released]),
        ("version===1", true, vec![]),
        ("dev=1", false, vec![&backpan]),
        ("dev=1&version=<1", false, vec![&backpan]),
        ("dev=1&version===1", false, vec![]),
    ] {
        let v = body(text);
        assert_eq!(v["query"].get("function_score").is_some(), scored, "{text}");
        let found = match scored {
            true => &v["query"]["function_score"]["query"],
            false => &v["query"],
        };
        if scored {
            // The first that matches.
            let functions = v["query"]["function_score"]["functions"].as_array();
            let weights: Vec<_> = functions.unwrap().iter().map(|f| &f["weight"]).collect();
            assert_eq!(weights, [3, 2, 1]);
        }
        let must = found["bool"]["must"].as_array().unwrap();
        assert_eq!(must[1..].iter().collect::<Vec<_>>(), filters, "{text}");
        // Only the highest of several, which the others are sorted by too.
        assert_eq!(
            must[0]["nested"]["inner_hits"],
            json!({
                "size": 1,
                "sort": [{"module.version_numified": {"order": "desc"}}],
                "_source": ["module.name", "module.version"],
            })
        );
        // It sorts by the same module that it finds.
        let module = &must[0]["nested"]["query"];
        let sort = &v["sort"][1]["module.version_numified"];
        assert_eq!(sort["nested"]["filter"], *module);
        let terms = module["bool"]["must"].to_string();
        for term in [
            r#"{"module.name":"Foo"}"#,
            "module.indexed",
            "module.authorized",
        ] {
            assert!(terms.contains(term), "{terms}");
        }
        assert_eq!(terms.contains("version_numified"), text.contains("version"));
    }
}

#[test]
fn unexpected_answers_are_errors() {
    let w = World::new();
    let good = answer("Old-Public", "0.9", "cpan");
    let edit = |field: &str, value: Value| {
        let mut v = good.clone();
        v[field] = value;
        reply(200, v)
    };
    let html = |status| Reply {
        status,
        body: "<html>".into(),
    };
    let good_hit = || hit("Old-Public", "0.9", "cpan", json!("0.9"));
    let mut no_module = good_hit();
    no_module["inner_hits"] = json!({});
    let mut no_url = good_hit();
    no_url["_source"]["download_url"] = Value::Null;
    let mut two_modules = good_hit();
    let modules = &mut two_modules["inner_hits"]["module"]["hits"]["hits"];
    modules
        .as_array_mut()
        .unwrap()
        .push(json!({"_source": {"name": "Old::Public", "version": "7"}}));
    let first = reply(200, good.clone());
    let covered = found(vec![hit("Another", "3", "cpan", json!("3"))]);
    let many = (0..MAX_HITS).map(|i| hit(&format!("D{i}"), "3", "cpan", json!("3")));
    for replies in [
        vec![html(200)],
        vec![html(404)],
        vec![reply(404, json!({"message": "Page not found"}))],
        vec![reply(500, json!({"code": 500}))],
        vec![reply(400, json!({"message": "Invalid version parameter"}))],
        vec![reply(302, json!({}))],
        vec![first.clone(), found(vec![two_modules])],
        vec![
            first.clone(),
            covered.clone(),
            found(vec![
                json!({"_source": {"author": "AUTHOR", "name": "Another-3", "checksum_sha256": "abc"}}),
            ]),
        ],
        vec![first.clone(), html(200)],
        vec![first.clone(), reply(403, json!({"message": "no"}))],
        vec![first.clone(), reply(200, json!({"hits": {"hits": []}}))],
        vec![
            first.clone(),
            reply(
                200,
                json!({"timed_out": true, "_shards": {"failed": 0}, "hits": {"hits": []}}),
            ),
        ],
        vec![
            first.clone(),
            reply(
                200,
                json!({"timed_out": false, "_shards": {"failed": 1}, "hits": {"hits": []}}),
            ),
        ],
        vec![first.clone(), found(vec![no_module])],
        vec![first.clone(), found(vec![no_url])],
        vec![first.clone(), found(many.collect())],
        vec![first.clone(), covered.clone(), found(vec![])],
        vec![first.clone(), covered, reply(500, json!({}))],
    ] {
        let (got, asked) = w.ask("Old::Public", "version=0.5", &replies);
        let failure = got.unwrap_err();
        assert_eq!(failure.status(), 502, "{replies:?}: {failure}");
        assert_eq!(asked.len(), replies.len());
    }
    // Fields that every client needs, and invalid ones, in both kinds of answers.
    for (field, invalid) in [
        (
            "version",
            vec![Value::Null, json!(""), json!([1]), json!(1.5)],
        ),
        ("release", vec![Value::Null, json!(""), json!(1)]),
        ("distribution", vec![Value::Null, json!("")]),
        ("status", vec![Value::Null, json!("deleted")]),
        (
            "download_url",
            [
                "",
                "x",
                "/authors/id/x.tar.gz",
                "//example.com/x.tar.gz",
                "file:///x",
                "ftp://example.com/x",
                "https://",
            ]
            .map(Value::from)
            .into_iter()
            .chain([Value::Null])
            .collect(),
        ),
        ("date", vec![json!(1), json!("")]),
        ("checksum_md5", vec![json!("abc"), json!(1), json!(SHA256)]),
        (
            "checksum_sha256",
            vec![json!("abc"), json!(""), json!(SHA256.to_uppercase())],
        ),
    ] {
        for value in invalid {
            let replies = [edit(field, value.clone())];
            let (got, _) = w.ask("Old::Public", "", &replies);
            let failure = got.unwrap_err();
            assert_eq!(failure.status(), 502, "{field} {value}: {failure}");

            let mut hit = good_hit();
            hit["_source"][field] = value.clone();
            let (got, _) = w.ask(
                "Old::Public",
                "version=0.5",
                &[first.clone(), found(vec![hit])],
            );
            let failure = got.unwrap_err();
            assert_eq!(failure.status(), 502, "{field} {value}: {failure}");
        }
    }
    // What is found has to be what was asked for. Otherwise the module would seem to have
    // no version, and the overlay's older release would win.
    for module in [
        json!({}),
        json!(null),
        json!({"_source": null}),
        json!({"_source": []}),
        json!({"_source": {}}),
        json!({"_source": {"version": "0.9"}}),
        json!({"_source": {"name": "Old::Publi", "version": "0.9"}}),
        json!({"_source": {"name": ["Old::Public"], "version": "0.9"}}),
        json!({"_source": {"name": "Old::Public", "version": ["0.9"]}}),
    ] {
        let mut hit = good_hit();
        hit["inner_hits"]["module"]["hits"]["hits"] = json!([module]);
        let replies = [first.clone(), found(vec![hit])];
        let (got, _) = w.ask("Old::Public", "version=0.5", &replies);
        assert_eq!(got.map_err(|e| e.status()), Err(502), "{module}");
    }
    // But a module can really have no version.
    for module in [
        json!({"name": "Old::Public"}),
        json!({"name": "Old::Public", "version": null}),
    ] {
        let mut hit = good_hit();
        hit["inner_hits"]["module"]["hits"]["hits"] = json!([{"_source": module}]);
        let replies = [first.clone(), found(vec![hit])];
        let (got, _) = w.ask("Old::Public", "version=%3C2", &replies);
        assert_eq!(got.unwrap()["release"], "Old-Public-1.0");
    }
    // The same for checksums.
    let another = found(vec![hit("Another", "3", "cpan", json!("3"))]);
    for (release, want) in [
        (json!({"author": "AUTHOR", "name": "Another-3"}), Ok(())),
        (json!({}), Err(502)),
        (json!(null), Err(502)),
        (json!({"author": "AUTHOR", "name": "Another-4"}), Err(502)),
        (json!({"author": "OTHER", "name": "Another-3"}), Err(502)),
        (
            json!({"author": "AUTHOR", "name": "Another-3", "checksum_sha256": "abc"}),
            Err(502),
        ),
    ] {
        let sums = found(vec![json!({"_source": release})]);
        let replies = [first.clone(), another.clone(), sums];
        let (got, _) = w.ask("Old::Public", "version=0.5", &replies);
        assert_eq!(got.map(drop).map_err(|e| e.status()), want, "{release}");
    }
    // Checksums and the date can be missing.
    let mut bare = good.clone();
    bare.as_object_mut().unwrap().remove("checksum_sha256");
    let (got, _) = w.ask("Old::Public", "", &[reply(200, bare.clone())]);
    assert_eq!(got.unwrap(), bare);

    // About something else.
    let (got, _) = w.ask("distribution/Other", "", &[first]);
    assert_eq!(got.unwrap_err().status(), 502);
}

#[test]
fn queries() {
    let q = |text| query(Name::Module("Foo".into()), text);
    for (text, dev) in [
        ("", false),
        ("dev=0", false),
        ("dev=", false),
        ("dev=1", true),
    ] {
        let q = q(text).unwrap();
        assert_eq!((q.requirement, q.dev), (None, dev), "{text}");
    }
    for text in ["version=x", "version=1&version=2", "dev=1&dev=0"] {
        assert_eq!(q(text).unwrap_err().status(), 400, "{text}");
    }
    let failure = Failure::MetaCpan("details".into()).json();
    let failure: Value = serde_json::from_str(&failure).unwrap();
    assert_eq!(failure["code"], 502);
    assert!(!failure.to_string().contains("details"));
}

#[test]
fn stored_settings() {
    let w = World::new();
    let mut all: BTreeMap<String, String> = BTreeMap::new();
    all.insert("catalog_mode".into(), "required".into());
    all.insert("catalog".into(), "1".into());
    let packed = w.catalog.pack(1, None).unwrap();
    all.insert(
        "catalog_1".into(),
        serde_json::to_string(&packed.header).unwrap(),
    );
    for (i, part) in packed.parts.into_iter().enumerate() {
        all.insert(catalog::part_key(1, i), part);
    }
    let load =
        |all: &BTreeMap<String, String>| Stored::load(|key| Ok::<_, String>(all.get(key).cloned()));

    let without = load(&all);
    assert!(matches!(without.catalog, Ok(Some(_))) && without.modules.is_none());
    assert_eq!(without.problems, ["no module index: there is none"]);

    all.extend(w.modules.entries(1, 0..0));
    let whole = load(&all);
    assert_eq!(whole.problems, [""; 0]);
    assert_eq!(whole.modules, Some(w.modules.clone()));
    assert_ne!(whole.id, without.id);
    assert_eq!(load(&all).id, whole.id);

    // A correction: names that were cached with the old index don't belong to it.
    let mut corrected = w.manifest.clone();
    let Some(crate::manifest::Entry::Release(d)) = corrected.distributions.first_mut() else {
        panic!("the first one is a release");
    };
    d.provides.insert("Foo::New".into(), None);
    let sources = [Source::Manifest(&corrected), Source::Index(&w.modules)];
    let index = Modules::collect(&w.catalog, &sources).unwrap();
    let new = index.entries(1, 0..1);
    let mut other = all.clone();
    other.extend(new.clone());
    let other = load(&other);
    assert_eq!(other.modules, Some(index));
    assert_ne!(other.id, whole.id);

    // The correction arrives between any two reads. What was loaded and its identity
    // still belong together.
    let mut after = all.clone();
    after.extend(new);
    for reads in 0..12 {
        let count = std::cell::Cell::new(0);
        let mixed = Stored::load(|key| {
            let from = if count.get() < reads { &all } else { &after };
            count.set(count.get() + 1);
            Ok::<_, String>(from.get(key).cloned())
        });
        let same = if mixed.modules == whole.modules {
            &whole
        } else {
            &other
        };
        assert_eq!(
            (&mixed.modules, &mixed.id),
            (&same.modules, &same.id),
            "{reads}"
        );
    }

    all.insert("modules_1".into(), "nonsense".into());
    assert!(load(&all).problems[0].starts_with("no module index: modules_1"));
    all.remove("catalog");
    let none = load(&all);
    assert!(none.catalog.is_err() && none.problems[0].contains("catalog is missing"));
    all.insert("catalog_mode".into(), "legacy".into());
    assert_eq!(load(&all).problems, ["catalog_mode is legacy"]);
}

#[test]
fn archives_that_cannot_be_downloaded() {
    let w = World::new();
    // The active release, and one in the history.
    let ask = |stored: &Stored| {
        [("Foo::Bar", ""), ("Old::Secret", "version===1.0")].map(|(name, version)| {
            let (got, asked) = w.ask_with(stored, name, version, &[]);
            assert!(asked.is_empty());
            got.map_or_else(|e| e.status(), |_| 200)
        })
    };
    let with = |f: &dyn Fn(&mut Catalog)| {
        let mut catalog = w.catalog.clone();
        f(&mut catalog);
        let mut stored = Stored::new(Some(catalog), Some(w.modules.clone()));
        stored.problems.push("x".into());
        stored
    };
    assert_eq!(ask(&w.stored()), [200, 200]);
    let first = |c: &Catalog| {
        let path = |a: &crate::catalog::Artifact| a.name == "Foo-Bar";
        c.artifacts.iter().position(path).unwrap()
    };

    // Withdrawn, but an older manifest is still there.
    let withdrawn = with(&|c| {
        let i = first(c);
        let a = &mut c.artifacts[i];
        (a.backend, a.object) = (None, None);
        a.withdrawn = Some(crate::catalog::Withdrawn {
            date: "2026-12-01".into(),
            category: crate::catalog::Category::Security,
            note: Some("Use another".into()),
        });
    });
    assert_eq!(ask(&withdrawn), [410, 200]);
    let (got, _) = w.ask_with(&withdrawn, "distribution/Foo-Bar", "dev=1", &[]);
    let failure: Value = serde_json::from_str(&got.unwrap_err().json()).unwrap();
    let why = "withdrawn on 2026-12-01 (security): Use another";
    assert_eq!(failure, json!({"code": 410, "message": why}));

    // Another archive, or none yet.
    let other = with(&|c| {
        let i = first(c);
        c.artifacts[i].sha256 = "1".repeat(64);
    });
    assert_eq!(ask(&other)[0], 503);
    let none = with(&|c| {
        let i = first(c);
        c.artifacts.remove(i);
    });
    assert_eq!(ask(&none)[0], 503);
    let namespace = with(&|c| c.namespace = "OTHER".into());
    assert_eq!(ask(&namespace), [503, 503]);

    // No catalog, although there should be one. Legacy mode is something else.
    let mut missing = Stored::new(None, None);
    assert_eq!(ask(&missing), [200, 503]);
    missing.catalog = Err("catalog is missing".into());
    assert_eq!(ask(&missing), [503, 503]);
}

#[test]
fn long_answers() {
    let max = MAX_REPLY_LEN as usize;
    let read = |bytes: &[u8]| Reply::read(200, bytes);
    assert_eq!(read(&vec![b' '; max]).unwrap().body.len(), max);
    assert!(
        read(&vec![b' '; max + 1])
            .unwrap_err()
            .contains("more than")
    );
    // However much there is, no more is read.
    assert!(Reply::read(200, std::io::repeat(b' ')).is_err());
    assert!(read(b"\xff").is_err());

    // Metadata documents: as long as they can be published.
    let max = crate::release::MAX_DOCUMENT_LEN;
    assert_eq!(Object::read(&vec![b' '; max][..]).unwrap().len(), max);
    assert!(Object::read(&vec![b' '; max + 1][..]).is_err());
    assert!(Object::read(std::io::repeat(b' ')).is_err());
}

impl World {
    fn names(&self, stored: &Stored) -> Names {
        let rows = "Config 5 A/AU/AUTHOR/perl-5.42.0.tar.gz\n\
                    Old::Public 2.0 A/AU/AUTHOR/Old-Public-2.0.tar.gz\n";
        let index = format!("Line-Count: 2\n\n{rows}");
        let upstream = Index::parse(&index).unwrap();
        let merged = merge(&upstream, &self.manifest).unwrap();
        Names::new(&stored.overlay(&self.manifest), &upstream, &merged)
    }

    /// The document of a module, or of a distribution if it has no `::`.
    fn document(&self, name: &str, reply: Option<Reply>) -> (Result<Value, u16>, Vec<Ask>) {
        let name = match name.contains("::") {
            true => Name::Module(name.into()),
            false => Name::Distribution(name.into()),
        };
        let (stored, mut asked) = (self.stored(), Vec::new());
        let ask = |ask: &Ask| {
            asked.push(ask.clone());
            Ok(reply.clone().unwrap())
        };
        let names = self.names(&stored);
        let got = document(&self.manifest, &stored, &names, name, ask, |_| {
            panic!("there is no document")
        });
        let got = got.map(|s| serde_json::from_str(&s).unwrap());
        (got.map_err(|e| e.status()), asked)
    }

    fn search_perl(&self, search: &PerlSearch, reply: Option<Reply>) -> Result<Value, u16> {
        let stored = self.stored();
        let names = self.names(&stored);
        let got = search_perl(&self.manifest, &stored, &names, search, |ask| {
            assert_eq!(ask.path, "release/_search");
            Ok(reply.clone().unwrap())
        });
        got.map(|s| serde_json::from_str(&s).unwrap())
            .map_err(|e| e.status())
    }
}

/// In the document of a file.
fn package(name: &str, version: Value, numified: f64) -> Value {
    json!({
        "name": name, "version": version, "version_numified": numified,
        "indexed": true, "authorized": true,
    })
}

/// A release document.
fn release_hit(distribution: &str, version: &str) -> Value {
    let mut source = answer(distribution, version, "latest");
    source["name"] = source["release"].take();
    source.as_object_mut().unwrap().remove("release");
    source["author"] = "AUTHOR".into();
    json!({"_source": source})
}

#[test]
fn public_documents() {
    let w = World::new();
    let mut hit = hit("Old-Public", "2.0", "latest", json!("2.0"));
    hit["_source"]["module"] = json!([package("Old::Public", json!("2.0"), 2.0)]);
    let (got, asked) = w.document("Old::Public", Some(found(vec![hit.clone()])));
    assert_eq!(got.unwrap(), hit["_source"]);
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].path, "file/_search");
    let body: Value = serde_json::from_str(asked[0].body.as_ref().unwrap()).unwrap();
    assert_eq!(body["_source"], json!({"excludes": ["pod"]}));

    let good = release_hit("Old-Public", "2.0");
    let (got, asked) = w.document("Old-Public", Some(found(vec![good.clone()])));
    assert_eq!(got.unwrap(), good["_source"]);
    assert_eq!(asked[0].path, "release/_search");
    let body: Value = serde_json::from_str(asked[0].body.as_ref().unwrap()).unwrap();
    let query = &body["query"]["function_score"]["query"]["bool"]["must"];
    assert_eq!(
        query[0]["bool"]["must"],
        json!([{"term": {"authorized": true}}, {"term": {"distribution": "Old-Public"}}])
    );
    assert_eq!(query.as_array().unwrap().len(), 3, "{query}");
    assert_eq!(body["size"], 1);
    assert!(body.get("collapse").is_none());
    assert_eq!(
        body["sort"],
        json!(["_score", {"version_numified": {"order": "desc"}}, {"date": {"order": "desc"}}])
    );

    for (name, hits, status) in [
        ("Old::Public", vec![], 404),
        ("Old-Public", vec![], 404),
        // About something else, or more than there can be.
        ("Old-Public", vec![release_hit("Other", "2.0")], 502),
        ("Old-Public", vec![good.clone(), good.clone()], 502),
    ] {
        let (got, _) = w.document(name, Some(found(hits)));
        assert_eq!(got, Err(status), "{name}");
    }
    for field in ["name", "author", "distribution", "version", "download_url"] {
        let mut bad = good.clone();
        bad["_source"][field] = Value::Null;
        let (got, _) = w.document("Old-Public", Some(found(vec![bad])));
        assert_eq!(got, Err(502), "{field}");
    }
}

#[test]
fn public_documents_have_the_module() {
    let w = World::new();
    let ask = |selected: Value, modules: Value| {
        let mut hit = hit("Old-Public", "2.0", "latest", selected);
        hit["_source"]["module"] = modules;
        let got = w.document("Old::Public", Some(found(vec![hit]))).0;
        got.map(|v| v["module"].clone())
    };
    let old = |version, numified| package("Old::Public", version, numified);
    let other = || package("Old::Other", json!("9"), 9.0);
    let one = || old(json!("1.0"), 1.0);
    let two = || old(json!("2.0"), 2.0);
    let none = || old(Value::Null, 0.0);
    let mut absent = none();
    absent.as_object_mut().unwrap().remove("version");
    let not = |field: &str| {
        let mut v = old(json!("3.0"), 3.0);
        v[field] = false.into();
        v
    };
    for (selected, modules, want) in [
        (
            json!("2.0"),
            json!([other(), two()]),
            json!([two(), other()]),
        ),
        // Clients take the first, and that must be the one that was selected.
        (
            json!("2.0"),
            json!([one(), other(), two(), none()]),
            json!([two(), one(), other(), none()]),
        ),
        (
            json!("2.0"),
            json!([not("indexed"), not("authorized"), two()]),
            json!([two(), not("indexed"), not("authorized")]),
        ),
        // Really without a version.
        (
            Value::Null,
            json!([other(), none()]),
            json!([none(), other()]),
        ),
        (Value::Null, json!([absent]), json!([absent])),
    ] {
        assert_eq!(ask(selected, modules.clone()), Ok(want), "{modules}");
    }
    let mut no_name = two();
    no_name["name"] = Value::Null;
    for (selected, modules) in [
        (json!("2.0"), Value::Null),
        (json!("2.0"), json!([])),
        (json!("2.0"), json!({})),
        (json!("2.0"), json!([other()])),
        (json!("2.0"), json!([one()])),
        (json!("2.0"), json!([none()])),
        (json!("2.0"), json!([no_name])),
        (json!("3.0"), json!([not("indexed")])),
        (json!("3.0"), json!([not("authorized")])),
        (json!("2.0"), json!([old(json!(["2.0"]), 2.0)])),
        (Value::Null, json!([two()])),
        // Not the highest one.
        (json!("1.0"), json!([one(), two()])),
        (Value::Null, json!([none(), two()])),
    ] {
        assert_eq!(
            ask(selected.clone(), modules.clone()),
            Err(502),
            "{selected} {modules}"
        );
    }
}

#[test]
fn documents_of_the_overlay() {
    let w = World::new();
    let common = json!({
        "author": "LOCAL",
        "authorized": true,
        "distribution": "Foo-Bar",
        "download_url": "https://cpan.example.com/perl/authors/id/L/LO/LOCAL/Foo-Bar-1.24.1.tar.gz",
        "maturity": "released",
        "status": "latest",
        "version": "1.24.1",
    });
    let mut file = common.clone();
    file["indexed"] = true.into();
    file["release"] = "Foo-Bar-1.24.1".into();
    let (got, _) = w.document("Foo::Bar", None);
    let mut got = got.unwrap();
    let module = got["module"].take();
    got.as_object_mut().unwrap().remove("module");
    // In particular no checksums, as on MetaCPAN.
    assert_eq!(got, file);
    assert_eq!(module.as_array().unwrap().len(), 1);
    assert_eq!(module[0]["name"], "Foo::Bar");

    let mut release = common;
    release["archive"] = "Foo-Bar-1.24.1.tar.gz".into();
    release["checksum_sha256"] =
        "2c26b46b68ffc68ff99b453c1d30413413422d706483bfa0f98a5e886266e7ae".into();
    release["name"] = "Foo-Bar-1.24.1".into();
    release["x_overlay"] = json!({"prerequisites": "unknown"});
    assert_eq!(w.document("Foo-Bar", None).0, Ok(release));
}

#[test]
fn documents_of_developer_releases() {
    let mut w = World::new();
    for (version, maturity) in [("1.24.1", "released"), ("1.25_01", "developer")] {
        for d in &mut w.manifest.distributions {
            if let Entry::Release(d) = d
                && d.name == "Foo-Bar"
            {
                d.version = version.into();
            }
        }
        for name in ["Foo::Bar", "Foo-Bar"] {
            let (got, asked) = w.document(name, None);
            assert_eq!(got.unwrap()["maturity"], maturity, "{name} {version}");
            assert!(asked.is_empty());
        }
    }
}

#[test]
fn searches_for_perl() {
    let w = World::new();
    let list = json!({
        "query": {"term": {"distribution": "perl"}}, "size": 1000, "sort": [{"date": "desc"}],
    });
    let find = |name: &str, version: &str| {
        json!({
            "query": {"bool": {
                "must": [{"term": {"distribution": "perl"}}],
                "should": [{"term": {"name": name}}, {"term": {"version": version}}],
                "minimum_should_match": 1,
            }},
            "size": 5,
            "sort": [{"date": "desc"}],
        })
    };
    let parse = |v: &Value| PerlSearch::parse(v.to_string().as_bytes());
    assert_eq!(parse(&list), Ok(PerlSearch::List));
    for (name, version) in [
        ("perl-5.42.0", "5.42.0"),
        ("perl-5.42.0", "perl-5.42.0"),
        ("perl-5.42.0-RC1", "5.42.0-RC1"),
        ("perl-5.005_04", "5.005_04"),
    ] {
        let want = PerlSearch::Find(version.into());
        assert_eq!(parse(&find(name, version)), Ok(want));
    }
    for (name, version) in [
        ("perl-5.42.0", "5.42.1"),
        ("Secret-1", "5.42.0"),
        ("perl-", ""),
        ("perl-Secret", "Secret"),
        ("perl-5/x", "5/x"),
        ("perl-5 x", "5 x"),
        ("perl-5\u{e9}", "5\u{e9}"),
    ] {
        let got = parse(&find(name, version));
        assert_eq!(got, Err(Failure::Unsupported), "{name} {version}");
    }
    for (field, value) in [
        ("size", json!(1001)),
        ("sort", json!([])),
        ("from", json!(0)),
        ("query", json!({"term": {"distribution": "Secret"}})),
    ] {
        let mut other = list.clone();
        other[field] = value;
        assert_eq!(parse(&other), Err(Failure::Unsupported), "{field}");
    }
    let long = format!("{list}{}", " ".repeat(MAX_SEARCH_LEN as usize));
    assert_eq!(
        PerlSearch::parse(long.as_bytes()),
        Err(Failure::Unsupported)
    );
    assert_eq!(PerlSearch::parse(&b"{"[..]).unwrap_err().status(), 400);

    let perl = || {
        let mut hit = release_hit("perl", "5.042000");
        hit["_source"]["maturity"] = "released".into();
        hit
    };
    let named = |name: &str| {
        let mut hit = perl();
        hit["_source"]["name"] = name.into();
        hit
    };
    // By the name or the version, and nothing else.
    for (version, names, want) in [
        ("5.42.0", vec!["perl-5.42.0"], Ok(())),
        ("perl-5.42.0", vec!["perl-5.42.0"], Ok(())),
        ("5.042000", vec!["perl-5.42.0-RC1", "perl-5.42.0"], Ok(())),
        ("5.42.0", vec![], Ok(())),
        ("5.42.1", vec!["perl-5.42.0"], Err(502)),
        ("5.42.0", vec!["perl-5.42.0", "perl-5.42.1"], Err(502)),
        ("5.42", vec!["perl-5.42.0"], Err(502)),
        ("perl-5.042000", vec!["perl-5.42.0"], Err(502)),
    ] {
        let hits = names.iter().map(|n| named(n)).collect();
        let got = w.search_perl(&PerlSearch::Find(version.into()), Some(found(hits)));
        assert_eq!(got.map(drop), want, "{version} {names:?}");
    }
    for (maturity, want) in [
        (json!("developer"), Ok(())),
        (Value::Null, Err(502)),
        (json!(""), Err(502)),
        (json!("stable"), Err(502)),
        (json!(1), Err(502)),
    ] {
        let mut hit = named("perl-5.42.0");
        hit["_source"]["maturity"] = maturity.clone();
        for search in [PerlSearch::List, PerlSearch::Find("5.42.0".into())] {
            let got = w.search_perl(&search, Some(found(vec![hit.clone()])));
            assert_eq!(got.map(drop), want, "{search:?} {maturity}");
        }
    }
    let some = found(vec![perl()]);
    let got = w.search_perl(&PerlSearch::List, Some(some.clone()));
    assert_eq!(got.unwrap()["hits"]["hits"], json!([perl()]));
    let mut other = perl();
    other["_source"]["distribution"] = "Other".into();
    let mut no_url = perl();
    no_url["_source"]["download_url"] = Value::Null;
    let mut no_author = perl();
    no_author["_source"]["author"] = Value::Null;
    for hits in [
        vec![perl(), other],
        vec![no_url],
        vec![no_author],
        vec![perl(); MAX_PERLS],
    ] {
        let got = w.search_perl(&PerlSearch::List, Some(found(hits)));
        assert_eq!(got, Err(502));
    }
    // One that the overlay has a word in, even if only in the past.
    let mut covered = World::new();
    let artifacts = &mut covered.catalog.artifacts;
    let old = artifacts.iter_mut().find(|a| a.name == "Old-Public");
    old.unwrap().name = "perl".into();
    let stored = covered.stored();
    assert!(stored.modules.is_some());
    assert_eq!(covered.search_perl(&PerlSearch::List, Some(some)), Err(501));
}

/// Ask for one release like `LOCAL/Foo-Bar-1.0`. `documents` are the metadata documents
/// by name.
fn one(
    w: &World,
    stored: &Stored,
    release: &str,
    reply: Option<Reply>,
    documents: &BTreeMap<String, String>,
) -> (Result<Value, Failure>, Vec<Ask>) {
    let Call::Release { author, name } = Call::new("GET", &format!("/v1/release/{release}")) else {
        panic!("{release}");
    };
    let mut asked = Vec::new();
    let ask = |ask: &Ask| {
        asked.push(ask.clone());
        Ok(reply.clone().unwrap())
    };
    let read = |o: &Object| {
        assert!(o.backends.contains_key(o.backend), "{o:?}");
        documents
            .get(o.object)
            .cloned()
            .ok_or("no such object".into())
    };
    let names = w.names(stored);
    let got = super::release(&w.manifest, stored, &names, (&author, &name), ask, read);
    (got.map(|s| serde_json::from_str(&s).unwrap()), asked)
}

/// The same without documents, and with only the status of an error.
fn status(w: &World, stored: &Stored, release: &str) -> Result<Value, u16> {
    let (got, asked) = one(w, stored, release, None, &BTreeMap::new());
    assert!(asked.is_empty());
    got.map_err(|e| e.status())
}

#[test]
fn one_release_of_the_overlay() {
    let w = World::new();
    let stored = w.stored();
    let got = status(&w, &stored, "LOCAL/Foo-Bar-1.24.1").unwrap();
    // The same document as by distribution, but MetaCPAN has more around this one.
    let document = w.document("Foo-Bar", None).0.unwrap();
    assert_eq!(got, json!({"release": document, "total": 1}));
    assert_eq!(document["x_overlay"]["prerequisites"], "unknown");

    // By identity: not active, and not the one that a name without a version finds.
    let old = status(&w, &stored, "LOCAL/Old-Public-1.0").unwrap();
    assert_eq!(old["release"]["status"], "cpan");
    assert_eq!(old["release"]["name"], "Old-Public-1.0");
    for none in ["Old-Public-2.0", "Old-Public", "Foo-Bar-1.24.1.tar.gz", "X"] {
        assert_eq!(status(&w, &stored, &format!("LOCAL/{none}")), Err(404));
    }

    // That doesn't need the module index. Without a catalog, only the active one is known.
    let no_index = Stored::new(Some(w.catalog.clone()), None);
    let legacy = Stored::new(None, None);
    let mut missing = Stored::new(None, None);
    missing.catalog = Err("x".into());
    let both = |stored| {
        ["LOCAL/Foo-Bar-1.24.1", "LOCAL/Old-Public-1.0"]
            .map(|r| status(&w, stored, r).map_or_else(|e| e, |_| 200))
    };
    assert_eq!(both(&no_index), [200, 200]);
    assert_eq!(both(&legacy), [200, 503]);
    assert_eq!(both(&missing), [503, 503]);
}

#[test]
fn one_release_that_cannot_be_downloaded() {
    let w = World::new();
    let position = |c: &Catalog, name: &str| c.artifacts.iter().position(|a| a.name == name);
    let withdraw = |a: &mut catalog::Artifact| {
        (a.backend, a.object) = (None, None);
        a.withdrawn = Some(catalog::Withdrawn {
            date: "2026-12-01".into(),
            category: catalog::Category::Legal,
            note: None,
        });
    };
    for name in ["Foo-Bar-1.24.1", "Old-Secret-1.0"] {
        let mut c = w.catalog.clone();
        let i = position(&c, name.rsplit_once('-').unwrap().0).unwrap();
        withdraw(&mut c.artifacts[i]);
        let release = format!("LOCAL/{name}");
        let stored = Stored::new(Some(c.clone()), None);
        assert_eq!(status(&w, &stored, &release), Err(410), "{name}");

        // Another archive of the same release, whatever the order.
        if name == "Old-Secret-1.0" {
            let mut zip = w.catalog.artifacts[i].clone();
            zip.path = zip.path.replace(".tar.gz", ".zip");
            for at in [0, c.artifacts.len()] {
                let mut c = c.clone();
                c.artifacts.insert(at, zip.clone());
                let got = status(&w, &Stored::new(Some(c), None), &release).unwrap();
                assert_eq!(got["release"]["archive"], "Old-Secret-1.0.zip");
            }
        }
    }
    // An older manifest still has the one that was withdrawn.
    let mut c = w.catalog.clone();
    let i = position(&c, "Foo-Bar").unwrap();
    let mut zip = c.artifacts[i].clone();
    zip.path = zip.path.replace(".tar.gz", ".zip");
    c.artifacts.push(zip);
    let foo_bar = |c: &Catalog| {
        let got = status(
            &w,
            &Stored::new(Some(c.clone()), None),
            "LOCAL/Foo-Bar-1.24.1",
        )?;
        let field = |f: &str| got["release"][f].as_str().unwrap().to_string();
        Ok((field("archive"), field("status")))
    };
    let found = |ext: &str, status: &str| Ok((format!("Foo-Bar-1.24.1.{ext}"), status.into()));
    assert_eq!(foo_bar(&c), found("tar.gz", "latest"));
    withdraw(&mut c.artifacts[i]);
    assert_eq!(foo_bar(&c), found("zip", "cpan"));
    // The archive itself, and the release by distribution, are still gone.
    let source = Ok(Some(c.clone()));
    let path = &w.catalog.artifacts[i].path;
    let lookup = published::lookup(&w.manifest, &published::Source::new(&source), path);
    assert!(matches!(lookup, Lookup::Withdrawn(_)), "{lookup:?}");
    withdraw(c.artifacts.last_mut().unwrap());
    assert_eq!(foo_bar(&c), Err(410));

    // The manifest is newer than the catalog.
    let mut c = w.catalog.clone();
    c.artifacts.remove(position(&c, "Foo-Bar").unwrap());
    let stored = Stored::new(Some(c), None);
    assert_eq!(status(&w, &stored, "LOCAL/Foo-Bar-1.24.1"), Err(503));
}

#[test]
fn a_selected_release_that_is_not_in_the_index() {
    // A patch until there is a newer public release, and there is one.
    let mut w = World::new();
    for d in &mut w.manifest.distributions {
        if let Entry::Release(d) = d
            && d.name == "Foo-Bar"
        {
            d.policy = Some(crate::manifest::Policy::UntilNewer);
        }
    }
    let index = "Line-Count: 1\n\nFoo::Bar 9 A/AU/AUTHOR/Foo-Bar-9.tar.gz\n";
    let upstream = Index::parse(index).unwrap();
    let merged = merge(&upstream, &w.manifest).unwrap();
    let mut without = w.catalog.clone();
    without.artifacts.retain(|a| a.name != "Foo-Bar");
    for (catalog, want) in [
        (Some(w.catalog.clone()), Ok("cpan")),
        // Legacy mode.
        (None, Ok("cpan")),
        (Some(without), Err(503)),
    ] {
        let stored = Stored::new(catalog, None);
        let names = Names::new(&stored.overlay(&w.manifest), &upstream, &merged);
        let release = ("LOCAL", "Foo-Bar-1.24.1");
        let no_ask = |_: &Ask| panic!("asked MetaCPAN");
        let no_read = |_: &Object| panic!("there is no document");
        let got = super::release(&w.manifest, &stored, &names, release, no_ask, no_read);
        let got = got.map(|s| serde_json::from_str::<Value>(&s).unwrap());
        let got = got.map(|v| v["release"]["status"].as_str().unwrap().to_string());
        assert_eq!(got.as_deref().map_err(|e| e.status()), want);
    }
}

#[test]
fn prerequisites_of_the_overlay() {
    let w = World::new();
    let all = json!({
        "develop": {"recommends": {"Test::X": ">= 1.2, < 2"}},
        "runtime": {
            "conflicts": {"Bad": "<= 1"},
            "requires": {"Carp": "0", "perl": "5.010"},
        },
    });
    let list = json!([
        {"module": "Test::X", "phase": "develop", "relationship": "recommends", "version": ">= 1.2, < 2"},
        {"module": "Bad", "phase": "runtime", "relationship": "conflicts", "version": "<= 1"},
        {"module": "Carp", "phase": "runtime", "relationship": "requires", "version": "0"},
        {"module": "perl", "phase": "runtime", "relationship": "requires", "version": "5.010"},
    ]);
    let optional = json!({"x": {"phases": {"runtime": {"requires": {"Optional": "1"}}}}});
    let i = w.catalog.artifacts.iter();
    let i = i.clone().position(|a| a.name == "Old-Secret").unwrap();
    // The catalog and the document with these prerequisites.
    let described = |prerequisites: &Value| {
        let mut c = w.catalog.clone();
        let a = &mut c.artifacts[i];
        let document = json!({
            "metadata_version": 1, "name": a.name, "version": a.version, "path": a.path,
            "sha256": a.sha256, "kind": "personal", "provides": {"Old::Secret": "1.0"},
            "prerequisites": prerequisites,
        })
        .to_string();
        a.metadata = Some(catalog::Metadata {
            object: "x/Old-Secret-1.0.json".into(),
            sha256: sha256_hex(document.as_bytes()),
        });
        (c, document)
    };
    let get = |c: Catalog, document: Option<&str>| {
        let documents = document.map(|d| ("x/Old-Secret-1.0.json".to_string(), d.to_string()));
        let stored = Stored::new(Some(c), None);
        let documents = documents.into_iter().collect();
        let (got, asked) = one(&w, &stored, "LOCAL/Old-Secret-1.0", None, &documents);
        assert!(asked.is_empty());
        got.map(|mut v| v["release"].take())
    };
    for (prerequisites, status, want) in [
        (
            json!({"status": "complete", "phases": all}),
            "complete",
            Some(&list),
        ),
        (
            json!({"status": "dynamic", "phases": all, "optional_features": optional}),
            "dynamic",
            Some(&list),
        ),
        // None, which is something else than not knowing.
        (
            json!({"status": "complete", "phases": {}}),
            "complete",
            Some(&json!([])),
        ),
        (json!({"status": "unknown"}), "unknown", None),
    ] {
        let (c, document) = described(&prerequisites);
        let got = get(c, Some(&document)).unwrap();
        assert_eq!(got["x_overlay"], json!({"prerequisites": status}));
        assert_eq!(got.get("dependency"), want, "{prerequisites}");
    }

    // A document that can't be used is an error, and not `unknown`.
    let (c, document) = described(&json!({"status": "complete", "phases": all}));
    let mut of_another = c.clone();
    of_another.artifacts[i].version = "1.1".into();
    for (c, document, why) in [
        (c.clone(), None, "no such object"),
        (c, Some(document.replace("Carp", "Cart")), "SHA-256"),
        (of_another, Some(document), "version is 1.0"),
    ] {
        let failure = get(c, document.as_deref()).unwrap_err();
        assert_eq!(failure.status(), 502);
        assert!(failure.to_string().contains(why), "{failure}");
        // Where it is stored is nobody's business.
        assert!(!failure.json().contains("x/Old"), "{}", failure.json());
    }
}

#[test]
fn one_public_release() {
    let w = World::new();
    let stored = w.stored();
    let hit = |name: &str, version: &str| {
        let mut hit = release_hit(name, version);
        hit["_source"]["status"] = "backpan".into();
        hit["_source"]["dependency"] = json!([{"module": "X"}]);
        hit
    };
    let ask = |release: &str, reply: Reply| {
        let (got, asked) = one(&w, &stored, release, Some(reply), &BTreeMap::new());
        (got.map_err(|e| e.status()), asked)
    };
    // The overlay replaces this, but it is still there.
    let original = hit("Foo-Bar", "1.24");
    let (got, asked) = ask("AUTHOR/Foo-Bar-1.24", found(vec![original.clone()]));
    assert_eq!(got, Ok(json!({"release": original["_source"], "total": 1})));
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].path, "release/_search");
    let body: Value = serde_json::from_str(asked[0].body.as_ref().unwrap()).unwrap();
    // In particular without conditions for its status.
    assert_eq!(
        body,
        json!({
            "query": {"bool": {"must": [
                {"term": {"author": "AUTHOR"}},
                {"term": {"name": "Foo-Bar-1.24"}},
            ]}},
            "size": 1,
            "_source": {"excludes": ["metadata", "provides"]},
        })
    );

    assert_eq!(ask("AUTHOR/Foo-Bar-1.24", found(vec![])).0, Err(404));
    let mut other_author = original.clone();
    other_author["_source"]["author"] = "OTHER".into();
    let mut no_url = original;
    no_url["_source"]["download_url"] = Value::Null;
    for bad in [
        found(vec![other_author]),
        found(vec![hit("Foo-Bar", "1.25")]),
        found(vec![no_url]),
        reply(200, json!({"release": null})),
        reply(404, json!({"code": 404})),
    ] {
        assert_eq!(ask("AUTHOR/Foo-Bar-1.24", bad).0, Err(502));
    }
}

#[test]
fn private_releases() {
    let w = World::new();
    let stored = w.stored();
    for name in [
        "Old-Secret-1.0",
        "Old-Secret-9",
        "Old-Secret-v9.1-TRIAL",
        "Old-Secret",
        "Old-Secret-latest",
        "Old-Secret-1.0-latest",
        "Old::Secret-1.0",
        "Old%3A%3ASecret-1.0",
        "Personal-Tools-0.01",
    ] {
        assert_eq!(
            status(&w, &stored, &format!("AUTHOR/{name}")),
            Err(404),
            "{name}"
        );
    }
    // These only look similar.
    for name in ["Old-Secret-Service-1.0", "Old-1.0", "Old-Public-1.0"] {
        let release = format!("AUTHOR/{name}");
        let (got, asked) = one(&w, &stored, &release, Some(found(vec![])), &BTreeMap::new());
        assert_eq!((got, asked.len()), (Err(Failure::NotFound), 1), "{name}");
    }
    // Nobody knows what is private.
    for stored in [
        Stored::new(Some(w.catalog.clone()), None),
        Stored::new(None, None),
    ] {
        assert_eq!(status(&w, &stored, "AUTHOR/Old-Public-1.0"), Err(503));
    }
}
