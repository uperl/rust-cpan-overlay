use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::*;
use crate::index::{Index, merge};
use crate::manifest::Kind;
use crate::modules::Source;

/// Modules with their versions.
type Has = &'static [(&'static str, &'static str)];

#[derive(Clone)]
struct Local {
    kind: Kind,
    name: &'static str,
    version: &'static str,
    has: Has,
    withdrawn: bool,
}

#[derive(Clone)]
struct Public {
    name: &'static str,
    version: &'static str,
    status: Status,
    has: Has,
}

/// An overlay, and the public CPAN. What is `latest` there is in the upstream index.
#[derive(Clone, Default)]
struct World {
    /// Every one of the overlay's releases.
    ours: Vec<Local>,
    /// Which of them the manifest has, with what they remove.
    selected: Vec<(&'static str, &'static [&'static str])>,
    /// More fields for the selected ones.
    policy: Option<&'static str>,
    suppressed: Vec<&'static str>,
    public: Vec<Public>,
    no_index: bool,
    no_catalog: bool,
    /// Every name that MetaCPAN was asked about.
    asked: RefCell<Vec<String>>,
}

fn patched(name: &'static str, version: &'static str, has: Has) -> Local {
    Local {
        kind: Kind::Patched,
        name,
        version,
        has,
        withdrawn: false,
    }
}

fn personal(name: &'static str, version: &'static str, has: Has) -> Local {
    Local {
        kind: Kind::Personal,
        ..patched(name, version, has)
    }
}

fn public(name: &'static str, version: &'static str, status: Status, has: Has) -> Public {
    Public {
        name,
        version,
        status,
        has,
    }
}

impl Local {
    fn provides(&self) -> Value {
        let version = |v: &str| if v == "undef" { Value::Null } else { v.into() };
        let all = self.has.iter().map(|(m, v)| (m.to_string(), version(v)));
        Value::Object(all.collect())
    }

    fn file(&self) -> String {
        format!("{}-{}", self.name, self.version)
    }

    fn entry(&self) -> Value {
        let mut v = json!({
            "name": self.name, "version": self.version, "backend": "b",
            "path": format!("L/LO/LOCAL/{}.tar.gz", self.file()),
            "object": format!("{}.tar.gz", self.file()),
            "sha256": crate::sha256_hex(self.file().as_bytes()),
            "kind": "personal", "provides": self.provides(),
        });
        if self.kind == Kind::Patched {
            v["kind"] = "patched".into();
            let path = format!("A/AU/AUTHOR/{}-1.24.tar.gz", self.name);
            v["upstream"] = json!({"version": "1.24", "path": path});
        }
        v
    }
}

fn manifest(distributions: Vec<Value>) -> Manifest {
    let http = |url| json!({"type": "http", "base_url": url});
    Manifest::from_json(
        &json!({
            "schema_version": 1, "upstream": {"backend": "cpan"},
            "site": {"public_url": "https://cpan.example.com"},
            "backends": {"cpan": http("https://cpan.example.com"), "b": http("https://b.example.com")},
            "distributions": distributions,
        })
        .to_string(),
    )
    .unwrap()
}

impl World {
    fn index(&self) -> String {
        let latest = self.public.iter().filter(|p| p.status == Status::Latest);
        let mut rows = BTreeMap::new();
        for p in latest {
            for (module, version) in p.has {
                let path = format!("A/AU/AUTHOR/{}-{}.tar.gz", p.name, p.version);
                let row = format!("{module} {version} {path}\n");
                rows.entry(module).or_insert(row);
            }
        }
        let count = rows.len();
        let rows: String = rows.into_values().collect();
        format!("Line-Count: {count}\n\n{rows}")
    }

    fn matching(&self, query: &Query) -> Vec<(Hit, &'static str)> {
        let mut hits: Vec<(Hit, &str)> = self
            .public
            .iter()
            .filter(|p| p.status != Status::Backpan || exact(query))
            .filter(|p| !is_developer(p.version) || query.dev || exact(query))
            .filter_map(|p| {
                let version = match &query.name {
                    Name::Module(name) => p.has.iter().find(|(m, _)| m == name)?.1,
                    Name::Distribution(name) => (p.name == name).then_some(p.version)?,
                };
                let hit = Hit {
                    distribution: p.name.into(),
                    version: (version != "undef").then(|| version.into()),
                    status: p.status,
                };
                Some((hit, p.version))
            })
            .filter(|(h, _)| query.accepts(&Version::new(h.version.as_deref())))
            .collect();
        // `find_download_url` in metacpan-api: by status without `dev`, then by the
        // version of the module, then by date.
        hits.sort_by_key(|(h, _)| {
            let status = match h.status {
                _ if query.dev => 0,
                Status::Latest => 3,
                Status::Cpan => 2,
                Status::Backpan => 1,
            };
            Reverse((status, Version::new(h.version.as_deref())))
        });
        hits
    }

    /// The best one of each distribution, and the versions of the releases.
    fn search(&self, query: &Query) -> (Vec<Hit>, Vec<&'static str>) {
        let mut seen = Vec::new();
        let mut hits = self.matching(query);
        hits.retain(|(h, _)| {
            let new = !seen.contains(&h.distribution);
            seen.push(h.distribution.clone());
            new
        });
        hits.into_iter().unzip()
    }

    fn try_ask(&self, query: &Query) -> Result<String, Unavailable> {
        self.ask_all(std::slice::from_ref(query)).remove(0)
    }

    fn ask_all(&self, queries: &[Query]) -> Vec<Result<String, Unavailable>> {
        let mut entries = Vec::new();
        for (file, removes) in &self.selected {
            let l = self.ours.iter().find(|l| l.file() == *file).unwrap();
            let mut entry = l.entry();
            if l.kind == Kind::Patched {
                entry["removes"] = json!(removes);
                if let Some(policy) = self.policy {
                    entry["policy"] = policy.into();
                }
            }
            entries.push(entry);
        }
        for name in &self.suppressed {
            entries.push(json!({"name": name, "kind": "suppressed", "rationale": "x"}));
        }
        let manifest = manifest(entries);

        // Each release was in a manifest once.
        let all: Vec<Manifest> = self
            .ours
            .iter()
            .map(|l| super::tests::manifest(vec![l.entry()]))
            .collect();
        let mut catalog = Catalog {
            catalog_version: crate::catalog::CATALOG_VERSION,
            namespace: "LOCAL".into(),
            backends: manifest.backends.clone(),
            retired_backends: Default::default(),
            moved: false,
            artifacts: all
                .iter()
                .flat_map(|m| m.releases().map(crate::publish::artifact))
                .collect(),
        };
        let sources: Vec<Source> = all.iter().map(Source::Manifest).collect();
        let modules = Modules::collect(&catalog, &sources).unwrap();
        for (a, l) in catalog.artifacts.iter_mut().zip(&self.ours) {
            if l.withdrawn {
                (a.backend, a.object) = (None, None);
                a.withdrawn = Some(crate::catalog::Withdrawn {
                    date: "2026-12-31".into(),
                    category: crate::catalog::Category::Security,
                    note: None,
                });
            }
        }
        catalog.validate().unwrap();

        let catalog = (!self.no_catalog).then_some(&catalog);
        let modules = (!self.no_index).then_some(&modules);
        let overlay = Overlay::new(&manifest, catalog, modules);
        let text = self.index();
        let upstream = Index::parse(&text).unwrap();
        let merged = merge(&upstream, &manifest).unwrap();
        let names = Names::new(&overlay, &upstream, &merged);
        // It is kept as JSON.
        let names: Names = serde_json::from_str(&serde_json::to_string(&names).unwrap()).unwrap();

        let ask = |q: &Query| self.answer(&overlay, &names, q);
        queries.iter().map(ask).collect()
    }

    fn answer(
        &self,
        overlay: &Overlay,
        names: &Names,
        query: &Query,
    ) -> Result<String, Unavailable> {
        let show = |r: &Release| {
            assert_eq!(
                r.sha256,
                crate::sha256_hex(format!("{}-{}", r.name, r.version).as_bytes())
            );
            format!("LOCAL {}-{}", r.name, r.version)
        };
        let question = match overlay.plan(names, query)? {
            Plan::Known(None) => return Ok("404".into()),
            Plan::Known(Some(r)) => return Ok(show(&r)),
            Plan::Ask(question) => question,
        };
        self.asked.borrow_mut().push(match &query.name {
            Name::Module(name) | Name::Distribution(name) => name.clone(),
        });
        let public = |d: &str, v: &str| format!("{d}-{v}");
        let (hits, releases) = self.search(query);
        let by_search = match question.choose(&hits) {
            Choice::NotFound => "404".into(),
            Choice::Local(r) => show(&r),
            Choice::Public(i) => public(&hits[i].distribution, releases[i]),
        };
        let answer = self
            .matching(query)
            .into_iter()
            .next()
            .map(|(h, release)| Answer {
                distribution: h.distribution,
                version: release.into(),
                status: h.status,
            });
        let answer_first = answer.clone();
        let by_answer = match question.after(answer.as_ref()) {
            None => by_search.clone(),
            Some(Choice::NotFound) => "404".into(),
            Some(Choice::Local(r)) => show(&r),
            Some(Choice::Public(_)) => {
                let answer = answer.unwrap();
                public(&answer.distribution, &answer.version)
            }
        };
        // `download_url` and `module` must agree.
        assert_eq!(by_answer, by_search, "{query:?}");
        let served = self.serve(overlay, names, query, answer_first, &hits, &releases);
        assert_eq!(served, by_search, "{query:?}");
        Ok(by_search)
    }

    /// The same through the API, with MetaCPAN's answers as JSON.
    fn serve(
        &self,
        overlay: &Overlay,
        names: &Names,
        query: &Query,
        answer: Option<Answer>,
        hits: &[Hit],
        releases: &[&str],
    ) -> String {
        use crate::metacpan::{Ask, Failure, Reply, Stored, document as document_of, download_url};
        let status = |s| match s {
            Status::Latest => "latest",
            Status::Cpan => "cpan",
            Status::Backpan => "backpan",
        };
        let document = |d: &str, v: &str, s| {
            let release = format!("{d}-{v}");
            json!({
                "distribution": d, "version": v, "status": status(s), "release": release,
                "download_url": format!("https://example.com/{release}"),
            })
        };
        let (Name::Module(module) | Name::Distribution(module)) = &query.name;
        // What a search says.
        let documents: Vec<Value> = hits
            .iter()
            .zip(releases)
            .map(|(h, release)| {
                let mut source = document(&h.distribution, release, h.status);
                source["author"] = "AUTHOR".into();
                let module = json!({
                    "name": module, "version": h.version, "indexed": true, "authorized": true,
                });
                source["module"] = json!([module]);
                let module = json!({"_source": module});
                json!({"_source": source, "inner_hits": {"module": {"hits": {"hits": [module]}}}})
            })
            .collect();
        let stored = Stored::new(overlay.catalog.cloned(), overlay.modules.cloned());
        let whole = (query.requirement.is_none() && !query.dev).then(|| {
            let name = query.name.clone();
            let is_module = matches!(name, Name::Module(_));
            let ask = |ask: &Ask| {
                let mut hits = documents.clone();
                if !is_module {
                    assert_eq!(ask.path, "release/_search");
                    for hit in &mut hits {
                        hit["_source"]["name"] = hit["_source"]["release"].take();
                    }
                }
                let hits =
                    json!({"timed_out": false, "_shards": {"failed": 0}, "hits": {"hits": hits}});
                Ok(Reply {
                    status: 200,
                    body: hits.to_string(),
                })
            };
            let none = |_: &crate::metacpan::Object| panic!("there is no document");
            let answer = document_of(overlay.manifest, &stored, names, name, ask, none);
            match answer {
                Err(Failure::NotFound) => "404".into(),
                Err(other) => panic!("{other}"),
                Ok(text) => {
                    let v: Value = serde_json::from_str(&text).unwrap();
                    let release = &v[if is_module { "release" } else { "name" }];
                    let local = if v["author"] == "LOCAL" { "LOCAL " } else { "" };
                    format!("{local}{}", release.as_str().unwrap())
                }
            }
        });
        let mut asked = 0;
        let ask = |ask: &Ask| {
            asked += 1;
            let mut code = 200;
            let found = |hits| json!({"timed_out": false, "_shards": {"failed": 0}, "hits": {"hits": hits}});
            let body = match (asked, ask.path.as_str()) {
                (1, path) if path.starts_with("download_url/") => match &answer {
                    Some(a) => {
                        let mut v = document(&a.distribution, &a.version, a.status);
                        let release = v["release"].as_str().unwrap();
                        v["checksum_sha256"] = crate::sha256_hex(release.as_bytes()).into();
                        v
                    }
                    None => {
                        code = 404;
                        json!({"code": 404, "message": "Not found"})
                    }
                },
                (2, "file/_search") => found(json!(documents)),
                (3, "release/_search") => {
                    let body: Value = serde_json::from_str(ask.body.as_ref().unwrap()).unwrap();
                    let terms = &body["query"]["bool"]["must"];
                    assert_eq!(terms[0]["term"]["author"], "AUTHOR");
                    let release = terms[1]["term"]["name"].as_str().unwrap();
                    let sha256 = crate::sha256_hex(release.as_bytes());
                    found(json!([{"_source": {
                        "author": "AUTHOR", "name": release, "checksum_sha256": sha256,
                    }}]))
                }
                _ => panic!("{asked}: {ask:?}"),
            };
            Ok(Reply {
                status: code,
                body: body.to_string(),
            })
        };
        let release: String = match download_url(overlay.manifest, &stored, names, query, ask) {
            Err(Failure::NotFound) => "404".into(),
            Err(other) => panic!("{other}"),
            Ok(text) => {
                let v: Value = serde_json::from_str(&text).unwrap();
                assert!(v.get("author").is_none(), "{v}");
                let release = v["release"].as_str().unwrap();
                match v["download_url"].as_str().unwrap() {
                    url if url.contains("/L/LO/LOCAL/") => format!("LOCAL {release}"),
                    _ => {
                        let sha256 = crate::sha256_hex(release.as_bytes());
                        assert_eq!(v["checksum_sha256"], sha256);
                        release.into()
                    }
                }
            }
        };
        // Whoever installs what `download_url` says has what `module` and `release` say.
        if let Some(whole) = whole {
            assert_eq!(whole, release, "{query:?}");
        }
        release
    }

    /// Ask for a module, or a distribution if it isn't one, like `Foo::Bar <2 dev`.
    fn ask(&self, text: &str) -> String {
        self.try_ask(&query(text)).unwrap()
    }

    #[track_caller]
    fn check(&self, name: &str, table: &[(&str, &str)]) {
        for (version, want) in table {
            assert_eq!(
                self.ask(&format!("{name} {version}")),
                *want,
                "{name} {version}"
            );
        }
    }
}

fn exact(query: &Query) -> bool {
    query.requirement.as_ref().is_some_and(|r| r.is_exact())
}

fn query(text: &str) -> Query {
    let mut words: Vec<&str> = text.split_whitespace().collect();
    let dev = words.last() == Some(&"dev");
    if dev {
        words.pop();
    }
    let name = words[0].to_string();
    Query {
        name: if name.contains("::") {
            Name::Module(name)
        } else {
            Name::Distribution(name)
        },
        requirement: Requirement::from_query(words.get(1).unwrap_or(&"")).unwrap(),
        dev,
    }
}

/// Public Foo-Bar 1.24 and 1.25, and patched 1.2401 and 1.2402.
fn foo_bar() -> World {
    World {
        ours: vec![
            patched(
                "Foo-Bar",
                "1.2401",
                &[("Foo::Bar", "1.2401"), ("Foo::Legacy", "1.2401")],
            ),
            patched("Foo-Bar", "1.2402", &[("Foo::Bar", "1.2402")]),
        ],
        public: vec![
            public(
                "Foo-Bar",
                "1.24",
                Status::Cpan,
                &[("Foo::Bar", "1.24"), ("Foo::Legacy", "1.24")],
            ),
            public("Foo-Bar", "1.25", Status::Latest, &[("Foo::Bar", "1.25")]),
        ],
        ..World::default()
    }
}

fn active(mut w: World) -> World {
    w.selected = vec![("Foo-Bar-1.2402", &["Foo::Legacy"])];
    w
}

fn suppressed(mut w: World) -> World {
    w.suppressed = vec!["Foo-Bar"];
    w
}

#[test]
fn patched_retired_and_suppressed() {
    // The same for the module and the distribution.
    for name in ["Foo::Bar", "Foo-Bar"] {
        active(foo_bar()).check(
            name,
            &[
                ("", "LOCAL Foo-Bar-1.2402"),
                ("<1.2402", "LOCAL Foo-Bar-1.2401"),
                ("==1.24", "404"),
                (">=1.25", "404"),
            ],
        );
        foo_bar().check(
            name,
            &[
                ("", "Foo-Bar-1.25"),
                ("<1.2402", "LOCAL Foo-Bar-1.2401"),
                ("==1.24", "Foo-Bar-1.24"),
                (">=1.25", "Foo-Bar-1.25"),
                ("==1,<1", "404"),
            ],
        );
        suppressed(foo_bar()).check(
            name,
            &[
                ("", "404"),
                ("dev", "404"),
                ("<1.2402", "LOCAL Foo-Bar-1.2401"),
                ("==1.24", "404"),
                (">=1.25", "404"),
            ],
        );
    }
    // What the overlay replaces is never asked about.
    for w in [active(foo_bar()), suppressed(foo_bar())] {
        w.ask("Foo::Bar >=1.25");
        w.ask("Foo-Bar ==1.24 dev");
        assert!(w.asked.borrow().is_empty());
    }
}

#[test]
fn a_patch_that_is_not_active_any_more() {
    // The manifest still has it, but public 1.25 is newer than its base.
    let mut w = active(foo_bar());
    w.policy = Some("until-newer");
    w.check(
        "Foo::Bar",
        &[
            ("", "Foo-Bar-1.25"),
            ("==1.2402", "LOCAL Foo-Bar-1.2402"),
            ("<1.25", "LOCAL Foo-Bar-1.2402"),
            ("==1.24", "Foo-Bar-1.24"),
        ],
    );
}

fn with_old_foo(mut w: World) -> World {
    let has = &[("Foo::Legacy", "0.9")];
    w.public.push(public("Old-Foo", "0.9", Status::Latest, has));
    w
}

#[test]
fn a_module_that_was_removed() {
    active(foo_bar()).check(
        "Foo::Legacy",
        &[
            ("", "404"),
            ("dev", "404"),
            (">=1.0", "LOCAL Foo-Bar-1.2401"),
            ("==0.9", "404"),
        ],
    );
    with_old_foo(foo_bar()).check(
        "Foo::Legacy",
        &[
            ("", "Old-Foo-0.9"),
            ("dev", "LOCAL Foo-Bar-1.2401"),
            (">=1.0", "LOCAL Foo-Bar-1.2401"),
            ("==0.9", "Old-Foo-0.9"),
        ],
    );
    let private = foo_bar();
    private.check(
        "Foo::Legacy",
        &[
            ("", "404"),
            ("dev", "404"),
            (">=1.0", "LOCAL Foo-Bar-1.2401"),
            ("==0.9", "404"),
        ],
    );
    assert!(private.asked.borrow().is_empty());

    // Another distribution had it once, but isn't indexed for it.
    let mut w = active(foo_bar());
    let has = &[("Foo::Legacy", "0.9")];
    w.public.push(public("Old-Foo", "0.9", Status::Cpan, has));
    w.check("Foo::Legacy", &[("", "404"), ("==0.9", "404")]);
    assert!(w.asked.borrow().is_empty());
    // If it is, then the module isn't gone.
    let w = with_old_foo(active(foo_bar()));
    w.check("Foo::Legacy", &[("", "Old-Foo-0.9"), ("==1.24", "404")]);
}

#[test]
fn covered_releases_that_metacpan_prefers() {
    // Foo::Extra was in a release of Foo-Bar, and the overlay never had it.
    let has = &[("Foo::Bar", "1.23"), ("Foo::Extra", "3")];
    let mut w = active(foo_bar());
    w.public.push(public("Foo-Bar", "1.23", Status::Cpan, has));
    assert_eq!(w.ask("Foo::Extra"), "404");
    assert_eq!(w.asked.borrow().len(), 1);
    let has = &[("Foo::Extra", "2")];
    w.public.push(public("Extra", "2.0", Status::Cpan, has));
    w.check(
        "Foo::Extra",
        &[("", "Extra-2.0"), ("dev", "Extra-2.0"), (">2", "404")],
    );
}

/// 0.9 and 1.1_01 in the history, and 1.0.
fn developer(new: fn(&'static str, &'static str, Has) -> Local) -> World {
    World {
        ours: vec![
            new("Foo-Bar", "0.9", &[("Foo::Bar", "0.9")]),
            new("Foo-Bar", "1.0", &[("Foo::Bar", "1.0")]),
            new("Foo-Bar", "1.1_01", &[("Foo::Bar", "1.1_01")]),
        ],
        ..World::default()
    }
}

#[test]
fn developer_releases() {
    for name in ["Foo::Bar", "Foo-Bar"] {
        for new in [patched, personal] {
            let mut w = developer(new);
            w.selected = vec![("Foo-Bar-1.0", &[])];
            w.check(
                name,
                &[
                    ("", "LOCAL Foo-Bar-1.0"),
                    ("dev", "LOCAL Foo-Bar-1.1_01"),
                    (">=1.0", "LOCAL Foo-Bar-1.0"),
                    (">=1.0 dev", "LOCAL Foo-Bar-1.1_01"),
                    ("==1.1_01", "LOCAL Foo-Bar-1.1_01"),
                    ("<1.0 dev", "LOCAL Foo-Bar-0.9"),
                    (">1.0", "404"),
                ],
            );
        }
        let mut w = developer(patched);
        w.public = vec![
            public("Foo-Bar", "1.2", Status::Latest, &[("Foo::Bar", "1.2")]),
            public("Foo-Bar", "1.3_01", Status::Cpan, &[("Foo::Bar", "1.3_01")]),
        ];
        w.check(
            name,
            &[
                ("", "Foo-Bar-1.2"),
                ("dev", "Foo-Bar-1.3_01"),
                (">=1.0", "Foo-Bar-1.2"),
                (">=1.0 dev", "Foo-Bar-1.3_01"),
                ("==1.1_01", "LOCAL Foo-Bar-1.1_01"),
                ("<1.2", "LOCAL Foo-Bar-1.0"),
            ],
        );
        developer(personal).check(
            name,
            &[
                ("", "404"),
                ("dev", "404"),
                (">=1.0", "LOCAL Foo-Bar-1.0"),
                (">=1.0 dev", "LOCAL Foo-Bar-1.1_01"),
                ("==1.1_01", "LOCAL Foo-Bar-1.1_01"),
            ],
        );
    }
}

#[test]
fn the_version_of_the_module_counts() {
    let w = World {
        ours: vec![patched("Foo-Bar", "2.5", &[("Foo::Bar::Util", "1.2")])],
        public: vec![public(
            "Foo-Bar",
            "3.0",
            Status::Latest,
            &[("Foo::Bar::Util", "1.1")],
        )],
        ..World::default()
    };
    w.check(
        "Foo::Bar::Util",
        &[
            ("", "Foo-Bar-3.0"),
            ("dev", "LOCAL Foo-Bar-2.5"),
            (">=1.0", "Foo-Bar-3.0"),
            (">=1.0 dev", "LOCAL Foo-Bar-2.5"),
            (">=1.2", "LOCAL Foo-Bar-2.5"),
        ],
    );
    // For the distribution, its own.
    w.check(
        "Foo-Bar",
        &[("dev", "Foo-Bar-3.0"), ("<3", "LOCAL Foo-Bar-2.5")],
    );
}

#[test]
fn equal_versions() {
    let has: Has = &[("Foo::Bar", "1.0")];
    let mut w = World {
        ours: vec![
            personal("Foo-Bar", "1.2", has),
            personal("Foo-Bar", "1.10", has),
            personal("Foo-Bar", "1.3", has),
        ],
        ..World::default()
    };
    // The highest release, and versions aren't text.
    w.check("Foo::Bar", &[("==1", "LOCAL Foo-Bar-1.3")]);
    // But the active one comes first, also with `dev`.
    w.selected = vec![("Foo-Bar-1.2", &[])];
    w.check(
        "Foo::Bar",
        &[("==1", "LOCAL Foo-Bar-1.2"), ("dev", "LOCAL Foo-Bar-1.2")],
    );

    // Ours before a public one, unless that is active.
    let mut w = World {
        ours: vec![patched("Foo-Bar", "1.1", has)],
        public: vec![
            public("Foo-Bar", "1.4", Status::Cpan, has),
            public("Foo-Bar", "1.5", Status::Latest, &[("Foo::Bar", "2")]),
        ],
        ..World::default()
    };
    w.check(
        "Foo::Bar",
        &[("<2", "LOCAL Foo-Bar-1.1"), ("", "Foo-Bar-1.5")],
    );
    w.public[1].has = has;
    w.check(
        "Foo::Bar",
        &[("==1.0", "Foo-Bar-1.5"), ("dev", "LOCAL Foo-Bar-1.1")],
    );
}

#[test]
fn modules_without_a_version() {
    let has: Has = &[("Foo::Bar", "undef")];
    let mut w = World {
        ours: vec![
            personal("Foo-Bar", "1.0", has),
            personal("Foo-Bar", "1.1", has),
        ],
        ..World::default()
    };
    w.check(
        "Foo::Bar",
        &[
            (">=0", "LOCAL Foo-Bar-1.1"),
            (">0", "404"),
            ("==0", "LOCAL Foo-Bar-1.1"),
        ],
    );
    w.selected = vec![("Foo-Bar-1.0", &[])];
    w.check(
        "Foo::Bar",
        &[("", "LOCAL Foo-Bar-1.0"), ("0", "LOCAL Foo-Bar-1.0")],
    );
}

#[test]
fn releases_that_are_only_on_backpan() {
    let public = vec![
        public("Foo-Bar", "1.0", Status::Backpan, &[("Foo::Bar", "1.0")]),
        public("Foo-Bar", "1.5", Status::Latest, &[("Foo::Bar", "1.5")]),
        public("Foo-Bar", "1.2", Status::Backpan, &[("Foo::Bar", "1.2")]),
    ];
    let mut w = World {
        public,
        ..World::default()
    };
    for name in ["Foo::Bar", "Foo-Bar"] {
        w.check(
            name,
            &[
                ("==1.0", "Foo-Bar-1.0"),
                ("<1.5", "404"),
                ("<1.5 dev", "404"),
            ],
        );
    }
    w.ours = vec![patched("Foo-Bar", "1.1", &[("Foo::Bar", "1.1")])];
    for name in ["Foo::Bar", "Foo-Bar"] {
        w.check(
            name,
            &[
                ("", "Foo-Bar-1.5"),
                ("==1.0", "Foo-Bar-1.0"),
                ("<1.5", "LOCAL Foo-Bar-1.1"),
                ("==1.2", "Foo-Bar-1.2"),
            ],
        );
    }
    // MetaCPAN has only that, with status `cpan`.
    w.ours.clear();
    w.public = vec![super::tests::public(
        "Foo-Bar",
        "1.0",
        Status::Cpan,
        &[("Foo::Bar", "1.0")],
    )];
    w.check("Foo::Bar", &[("", "Foo-Bar-1.0")]);
}

#[test]
fn withdrawn_releases_are_no_answer() {
    let mut w = foo_bar();
    w.ours[1].withdrawn = true;
    w.check(
        "Foo::Bar",
        &[("==1.2402", "404"), ("<1.25", "LOCAL Foo-Bar-1.2401")],
    );
}

/// Every form of asking for these names.
fn ask_everything(w: &World, names: &[&str]) {
    for name in names {
        for version in ["", "dev", "==1.0", ">=0.1", "==7", "<9 dev", ">=99"] {
            w.ask(&format!("{name} {version}"));
        }
    }
}

#[test]
fn private_names_are_never_sent() {
    let mut w = foo_bar();
    w.ours.extend([
        personal(
            "Secret-Tools",
            "1.0",
            &[("Secret::Tools", "1.0"), ("Secret::Tools::Key", "1")],
        ),
        personal("Hidden", "2.0", &[("Hidden::Plan", "2")]),
        patched(
            "Foo-Bar",
            "1.2399",
            &[("Foo::Bar", "1.2399"), ("Foo::Bar::Internal", "1")],
        ),
    ]);
    w.ours[3].withdrawn = true;
    let secret = [
        "Secret::Tools",
        "Secret-Tools",
        "Secret::Tools::Key",
        // What `upt` asks for if there is no such module.
        "Secret-Tools-Key",
        "Hidden",
        "Hidden::Plan",
        "Hidden-Plan",
        "Foo::Bar::Internal",
        "Foo-Bar-Internal",
        "Foo::Legacy",
    ];
    // In the history, withdrawn, active, and next to a suppression.
    ask_everything(&w, &secret);
    ask_everything(&suppressed(w.clone()), &secret);
    let mut selected = w.clone();
    selected.selected = vec![
        ("Secret-Tools-1.0", &[]),
        ("Foo-Bar-1.2402", &["Foo::Legacy"]),
    ];
    ask_everything(&selected, &secret);
    for w in [&w, &selected] {
        assert_eq!(*w.asked.borrow(), [""; 0]);
    }

    // Others are asked about, such as the public original of a patch.
    ask_everything(&w, &["Foo::Bar", "Foo-Bar", "Other::Module"]);
    assert_eq!(w.asked.borrow().len(), 21);
}

#[test]
fn a_private_name_can_become_public() {
    let mut w = World {
        ours: vec![personal(
            "My-Tools",
            "1.0",
            &[("My::Tools", "1.0"), ("My::Tools::X", "1.0")],
        )],
        ..World::default()
    };
    assert_eq!(w.ask("My::Tools"), "404");
    assert_eq!(w.ask("My-Tools"), "404");
    assert!(w.asked.borrow().is_empty());
    w.public = vec![public(
        "My-Tools",
        "2.0",
        Status::Latest,
        &[("My::Tools", "2.0")],
    )];
    assert_eq!(w.ask("My::Tools"), "My-Tools-2.0");
    assert_eq!(w.ask("My-Tools"), "My-Tools-2.0");
    assert_eq!(w.asked.take().len(), 2);
    // Only what is public there.
    assert_eq!(w.ask("My::Tools::X"), "404");
    assert!(w.asked.borrow().is_empty());

    // A module that is now in another distribution says nothing about this one.
    w.public[0].name = "Tools-Collection";
    assert_eq!(w.ask("My::Tools"), "Tools-Collection-2.0");
    w.asked.take();
    assert_eq!(w.ask("My-Tools"), "404");
    assert!(w.asked.borrow().is_empty());
}

#[test]
fn an_ambiguous_file_name_makes_no_name_public() {
    let foo = personal("Foo", "3.0", &[("Foo::Own", "3")]);
    let dotted = personal("Foo-0.6", "2", &[("Foo::Six", "2")]);
    for (name, version) in [
        ("Foo", "0.6-1"),
        ("Foo-0.6", "1"),
        ("Foo", "0.6-1.0"),
        ("Foo-0.6", ".7"),
    ] {
        let mut w = World {
            ours: vec![foo.clone(), dotted.clone()],
            public: vec![public(
                name,
                version,
                Status::Latest,
                &[("Foo::Public", "1")],
            )],
            ..World::default()
        };
        ask_everything(&w, &["Foo-0.6", "Foo", "Foo::Six", "Foo::Own"]);
        assert_eq!(*w.asked.borrow(), [""; 0], "{name}-{version}");
        // The overlay's own releases are still there.
        w.check("Foo-0.6", &[("", "404"), ("==2", "LOCAL Foo-0.6-2")]);
        w.check("Foo", &[("==3.0", "LOCAL Foo-3.0")]);

        // Another file name settles it, but only for the name that it has.
        w.public
            .push(public("Foo", "0.7", Status::Latest, &[("Foo::New", "1")]));
        ask_everything(&w, &["Foo-0.6"]);
        assert_eq!(*w.asked.borrow(), [""; 0], "{name}-{version}");
        w.ask("Foo");
        assert_eq!(w.asked.take(), ["Foo"]);
    }
}

#[test]
fn a_patch_has_a_public_original() {
    // Even if that isn't indexed any more, and a personal release came later.
    let mut w = World {
        ours: vec![
            patched("Foo-Bar", "1.1", &[("Foo::Bar", "1.1")]),
            personal("Foo-Bar", "1.2", &[("Foo::Bar", "1.2")]),
        ],
        public: vec![public(
            "Foo-Bar",
            "1.0",
            Status::Cpan,
            &[("Foo::Bar", "1.0")],
        )],
        ..World::default()
    };
    w.check("Foo-Bar", &[("==1.0", "Foo-Bar-1.0")]);
    // MetaCPAN doesn't know it either, so without a version there is no such thing.
    let public = std::mem::take(&mut w.public);
    w.check(
        "Foo-Bar",
        &[("dev", "404"), ("", "404"), (">1.1", "LOCAL Foo-Bar-1.2")],
    );
    w.public = public;
    w.asked.take();
    w.check("Foo-Bar", &[("==1.0", "Foo-Bar-1.0")]);
    assert_eq!(w.asked.take(), ["Foo-Bar"]);
    // The module isn't in the index, so this errs on the side of silence.
    w.check("Foo::Bar", &[("==1.0", "404")]);
    assert!(w.asked.borrow().is_empty());
    w.ours.remove(0);
    w.check("Foo-Bar", &[("==1.0", "404")]);
    assert!(w.asked.borrow().is_empty());
}

#[test]
fn without_a_module_index() {
    for no_catalog in [false, true] {
        let mut w = active(foo_bar());
        (w.no_index, w.no_catalog) = (true, no_catalog);
        let modules = Err(if no_catalog {
            Unavailable::Catalog
        } else {
            Unavailable::Modules
        });
        let known = |s: &str| Ok(s.to_string());
        let of_catalog = |s: &str| {
            if no_catalog {
                modules.clone()
            } else {
                known(s)
            }
        };
        for (text, want) in [
            // The active release, and what the index lacks, need nothing else.
            ("Foo::Bar", known("LOCAL Foo-Bar-1.2402")),
            ("Foo::Bar ==1.2402", known("LOCAL Foo-Bar-1.2402")),
            ("Foo::Legacy", known("404")),
            ("Foo::Bar <1.2402", modules.clone()),
            ("Foo::Bar dev", modules.clone()),
            ("Foo::Legacy ==1", modules.clone()),
            ("Foo-Bar", known("LOCAL Foo-Bar-1.2402")),
            // The catalog has the versions of distributions.
            ("Foo-Bar <1.2402", of_catalog("LOCAL Foo-Bar-1.2401")),
            ("Foo-Bar dev", of_catalog("LOCAL Foo-Bar-1.2402")),
            // It may be private.
            ("Other::Module", modules.clone()),
            ("Other", modules.clone()),
        ] {
            assert_eq!(w.try_ask(&query(text)), want, "{text}");
        }
        assert!(w.asked.borrow().is_empty());
    }
}

/// One of another catalog could lack private names.
#[test]
fn a_module_index_that_does_not_fit() {
    let l = personal("Secret-Tools", "1.0", &[("Secret::Tools", "1.0")]);
    let m = manifest(vec![l.entry()]);
    let mut catalog = Catalog {
        catalog_version: crate::catalog::CATALOG_VERSION,
        namespace: "LOCAL".into(),
        backends: m.backends.clone(),
        retired_backends: Default::default(),
        moved: false,
        artifacts: m.releases().map(crate::publish::artifact).collect(),
    };
    let modules = Modules::collect(&catalog, &[Source::Manifest(&m)]).unwrap();
    assert!(
        Overlay::new(&m, Some(&catalog), Some(&modules))
            .modules
            .is_some()
    );
    assert!(Overlay::new(&m, None, Some(&modules)).modules.is_none());
    catalog.artifacts[0].sha256 = "0".repeat(64);
    assert!(
        Overlay::new(&m, Some(&catalog), Some(&modules))
            .modules
            .is_none()
    );
}

/// Whatever there is, `download_url` and `module` agree, which asking checks. MetaCPAN's
/// own order decides between public releases with equal versions.
#[test]
fn both_ways_always_agree() {
    const MODULES: [Has; 5] = [
        &[("Foo::Bar", "1.0")],
        &[("Foo::Bar", "1.1_01"), ("Foo::Baz", "undef")],
        &[("Foo::Bar", "2.0")],
        &[("Foo::Baz", "1.0")],
        &[("Foo::Bar", "undef"), ("Foo::Baz", "2.0")],
    ];
    const VERSIONS: [&str; 5] = ["0.5", "1.0", "1.1_01", "1.2-TRIAL", "2.0"];
    const NAMES: [&str; 3] = ["Foo-Bar", "Foo-Baz", "Other"];
    let mut seed = 1u64;
    // Numerical Recipes' generator, so that a failure can be repeated.
    let mut pick = |n: usize| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223) % (1 << 32);
        (seed >> 16) as usize % n
    };
    let queries: Vec<Query> = ["Foo::Bar", "Foo::Baz", "Foo-Bar", "Foo-Baz"]
        .iter()
        .flat_map(|name| {
            ["", "dev", "==1.0", "<2", ">=1.0 dev", ">1.0"]
                .map(|version| query(&format!("{name} {version}")))
        })
        .collect();
    let (mut public_ones, mut ours, mut none) = (0, 0, 0);
    for _ in 0..1500 {
        let mut w = World::default();
        for name in NAMES {
            for version in VERSIONS {
                let has = MODULES[pick(5)];
                match pick(8) {
                    0 | 1 => w.public.push(public(name, version, Status::Cpan, has)),
                    2 => w.public.push(public(name, version, Status::Backpan, has)),
                    3 => w.ours.push(patched(name, version, has)),
                    4 => w.ours.push(personal(name, version, has)),
                    _ => {}
                }
            }
            // The index has each module once, but MetaCPAN may have several.
            let has: Has = [&[("Foo::Bar", "1.0")][..], &[("Foo::Baz", "1.0")], &[]][pick(3)];
            w.public.push(public(name, "1.5", Status::Latest, has));
        }
        w.suppressed = [vec![], vec!["Foo-Bar"], vec!["Other"]][pick(3)].clone();
        for answer in w.ask_all(&queries) {
            match answer.unwrap().as_str() {
                "404" => none += 1,
                answer if answer.starts_with("LOCAL") => ours += 1,
                _ => public_ones += 1,
            }
        }
    }
    assert!(public_ones.min(ours).min(none) > 1000);
}
