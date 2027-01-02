//! Which release answers a question for a module or distribution, following section 5
//! of `docs/METACPAN-API.md`.
//!
//! Nothing here talks to MetaCPAN. [`Overlay::plan`] either knows the answer, or says
//! that MetaCPAN has to be asked, and then [`Question`] decides with what that says.

mod names;

use crate::catalog::{Artifact, Catalog};
use crate::manifest::{Distribution, Manifest};
use crate::modules::{Modules, Provides};
use crate::requirement::Requirement;
use crate::version::{Version, is_developer};
use crate::{distname, published};

pub use names::Names;

/// The overlay's own releases.
#[derive(Debug, Clone, Copy)]
pub struct Overlay<'a> {
    manifest: &'a Manifest,
    catalog: Option<&'a Catalog>,
    /// Only if it belongs to the catalog.
    modules: Option<&'a Modules>,
}

/// What a client asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    pub name: Name,
    /// `None` if any version will do.
    pub requirement: Option<Requirement>,
    /// Whether developer releases will do.
    pub dev: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Name {
    Module(String),
    Distribution(String),
}

/// A release of the overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Release<'a> {
    pub name: &'a str,
    pub version: &'a str,
    /// Relative to `authors/id/`.
    pub path: &'a str,
    pub sha256: &'a str,
    pub md5: Option<&'a str>,
    /// As `YYYY-MM-DD`.
    pub mtime: Option<&'a str>,
    /// Whether it is in the index, and not an older one.
    pub active: bool,
    /// `None` if there is no module index. Then a distribution was asked for.
    pub provides: Option<&'a Provides>,
}

/// The status of a public release on MetaCPAN.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Latest,
    Cpan,
    Backpan,
}

/// MetaCPAN's answer for `download_url`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub distribution: String,
    /// Of the release, even if a module was asked for.
    pub version: String,
    pub status: Status,
}

/// One of the releases that a search on MetaCPAN finds: the best of its distribution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub distribution: String,
    /// Of what was asked for, so of the module if it was one. `None` for `undef`.
    pub version: Option<String>,
    pub status: Status,
}

/// How to answer a query.
#[derive(Debug, Clone)]
pub enum Plan<'a> {
    /// From the overlay alone. `None` is a 404.
    Known(Option<Release<'a>>),
    /// MetaCPAN has to be asked.
    Ask(Question<'a>),
}

/// The answer, if MetaCPAN was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice<'a> {
    NotFound,
    Local(Release<'a>),
    /// The one with this index in what MetaCPAN said.
    Public(usize),
}

/// What is missing for an answer. MetaCPAN must not be asked instead, because the
/// name may be private.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Unavailable {
    #[error("there is no catalog")]
    Catalog,
    #[error("there is no module index that belongs to the catalog")]
    Modules,
}

/// Something to ask MetaCPAN: the same query, and maybe a search for the best release
/// of each distribution. The names that it finds may be covered.
#[derive(Debug, Clone)]
pub struct Question<'a> {
    is_module: bool,
    dev: bool,
    has_requirement: bool,
    names: &'a Names,
    /// The best older release of the overlay that would do.
    history: Option<Candidate<'a>>,
}

/// A release, and the version of it that counts.
#[derive(Debug, Clone)]
struct Candidate<'a> {
    version: Version,
    release: Release<'a>,
}

impl Candidate<'_> {
    /// If versions are equal, the active one wins, and then the newer release. The path
    /// only makes sure that the answer is always the same.
    fn rank(&self) -> impl Ord + use<> {
        let r = &self.release;
        (
            self.version.clone(),
            r.active,
            Version::new(Some(r.version)),
            r.path.to_string(),
        )
    }
}

impl Query {
    fn accepts(&self, version: &Version) -> bool {
        self.requirement.as_ref().is_none_or(|r| r.allows(version))
    }

    fn accepts_developer_releases(&self) -> bool {
        self.dev || self.requirement.as_ref().is_some_and(Requirement::is_exact)
    }
}

impl<'a> Overlay<'a> {
    /// `catalog` is the current one, if the overlay has one, and `modules` its index.
    /// One that belongs to another catalog is as good as none.
    pub fn new(
        manifest: &'a Manifest,
        catalog: Option<&'a Catalog>,
        modules: Option<&'a Modules>,
    ) -> Self {
        let fits = |m: &&Modules| catalog.is_some_and(|c| m.check_complete(c).is_ok());
        Overlay {
            manifest,
            catalog,
            modules: modules.filter(fits),
        }
    }

    /// Answer a query as far as possible. `names` must be from this manifest, catalog
    /// and module index.
    pub fn plan(&self, names: &'a Names, query: &Query) -> Result<Plan<'a>, Unavailable> {
        let requirement = query.requirement.as_ref();
        if requirement.is_some_and(Requirement::is_contradictory) {
            return Ok(Plan::Known(None));
        }
        let active = self.active(names, &query.name);
        let fits = active.as_ref().is_some_and(|a| query.accepts(&a.version));
        if fits && !query.dev {
            return Ok(Plan::Known(active.map(|a| a.release)));
        }

        // Whether MetaCPAN is no source, for a reason that is no secret.
        let ours = active.is_some()
            || match &query.name {
                Name::Module(name) => names.gone.contains(name),
                Name::Distribution(name) => names.covered.contains(name),
            };
        let private = || {
            let private = self.private(names)?;
            Ok(match &query.name {
                Name::Module(name) => private.modules.contains(&names::as_module(name)),
                Name::Distribution(name) => private
                    .distributions
                    .contains(&names::as_distribution(name)),
            })
        };
        let known = ours || private()?;

        // Without a version, this has to agree with the index about whether there is
        // such a module, so older releases alone don't count.
        let older = requirement.is_some() || (query.dev && (active.is_some() || !known));
        let history = if older {
            self.history(names, query)?
        } else {
            None
        };
        if known {
            let all = active.filter(|_| fits).into_iter().chain(history);
            let best = all.max_by_key(Candidate::rank);
            return Ok(Plan::Known(best.map(|c| c.release)));
        }
        Ok(Plan::Ask(Question {
            is_module: matches!(query.name, Name::Module(_)),
            dev: query.dev,
            has_requirement: requirement.is_some(),
            names,
            history,
        }))
    }

    /// The overlay's own release with this name, like `Foo-Bar-1.0`, withdrawn or not.
    pub fn release(&self, names: &Names, name: &str) -> Result<Option<Release<'a>>, Unavailable> {
        let is_it = |path: &str| {
            let file = published::file_name(path);
            distname::stem(file).unwrap_or(file) == name
        };
        // An older manifest can still have an archive that was withdrawn.
        let is_withdrawn = |d: &&Distribution| {
            let a = self.catalog.and_then(|c| c.artifact_by_path(&d.path));
            a.is_some_and(|a| a.withdrawn.is_some())
        };
        let mut selected = self.manifest.releases().filter(|d| is_it(&d.path));
        if let Some(d) = selected.next().filter(|d| !is_withdrawn(d)) {
            return Ok(Some(Release {
                active: names.active.contains(&d.name),
                ..self.selected(d)
            }));
        }
        let catalog = self.catalog.ok_or(Unavailable::Catalog)?;
        // There can be another archive, such as a `.zip`.
        let found = catalog.artifacts.iter().filter(|a| is_it(&a.path));
        let found = found.min_by_key(|a| (a.withdrawn.is_some(), &a.path));
        Ok(found.map(|a| self.older(a)))
    }

    /// Whether the public release `name` may be of a distribution that only the overlay has.
    pub fn is_private_release(&self, names: &Names, name: &str) -> Result<bool, Unavailable> {
        let private = self.private(names)?;
        Ok(distname::possible_names(&names::as_distribution(name))
            .any(|name| private.distributions.contains(name)))
    }

    /// The names that MetaCPAN must not be asked about.
    fn private<'n>(&self, names: &'n Names) -> Result<&'n names::Private, Unavailable> {
        let private = names.private.as_ref().filter(|_| self.modules.is_some());
        private.ok_or(self.missing())
    }

    /// Whether MetaCPAN alone knows about the releases with this name.
    pub fn is_only_public(&self, names: &'a Names, name: Name) -> Result<bool, Unavailable> {
        // Every release counts with `dev`.
        let query = Query {
            name,
            requirement: None,
            dev: true,
        };
        let plan = self.plan(names, &query)?;
        Ok(matches!(plan, Plan::Ask(question) if question.history.is_none()))
    }

    fn missing(&self) -> Unavailable {
        match self.catalog {
            Some(_) => Unavailable::Modules,
            None => Unavailable::Catalog,
        }
    }

    /// The overlay's release that the index has for this name.
    fn active(&self, names: &Names, name: &Name) -> Option<Candidate<'a>> {
        let mut active = self
            .manifest
            .releases()
            .filter(|d| names.active.contains(&d.name));
        let (d, version) = match name {
            // The index has no package twice.
            Name::Module(name) => {
                active.find_map(|d| Some((d, d.provides.get(name)?.as_deref())))?
            }
            Name::Distribution(name) => {
                let d = active.find(|d| d.name == *name)?;
                (d, Some(d.version.as_str()))
            }
        };
        Some(Candidate {
            version: Version::new(version),
            release: self.selected(d),
        })
    }

    fn selected(&self, d: &'a Distribution) -> Release<'a> {
        // The catalog may know more, or have a correction.
        let a = self.catalog.and_then(|c| c.artifact_by_path(&d.path));
        let a = a.map(|a| (a.md5.as_deref(), a.mtime.as_deref()));
        let (md5, mtime) = a.unwrap_or_default();
        Release {
            name: &d.name,
            version: &d.version,
            path: &d.path,
            sha256: &d.sha256,
            md5: md5.or(d.md5.as_deref()),
            mtime: mtime.or(d.mtime.as_deref()),
            active: true,
            provides: Some(&d.provides),
        }
    }

    /// A release that isn't active.
    fn older(&self, a: &'a Artifact) -> Release<'a> {
        Release {
            name: &a.name,
            version: &a.version,
            path: &a.path,
            sha256: &a.sha256,
            md5: a.md5.as_deref(),
            mtime: a.mtime.as_deref(),
            active: false,
            provides: self.modules.and_then(|m| Some(m.get(a)?.1)),
        }
    }

    /// The best release that will do, of those that aren't active or withdrawn.
    fn history(&self, names: &Names, query: &Query) -> Result<Option<Candidate<'a>>, Unavailable> {
        let catalog = self.catalog.ok_or(Unavailable::Catalog)?;
        if self.modules.is_none() && matches!(query.name, Name::Module(_)) {
            return Err(Unavailable::Modules);
        }
        // The manifest says what these provide, even if the module index is wrong.
        let is_active = |a: &Artifact| {
            let d = self.manifest.distribution_by_path(&a.path);
            d.is_some_and(|d| names.active.contains(&d.name))
        };
        let candidates = catalog
            .artifacts
            .iter()
            .filter(|a| a.withdrawn.is_none() && !is_active(a))
            .filter(|a| query.accepts_developer_releases() || !is_developer(&a.version))
            .filter_map(|a| {
                let release = self.older(a);
                let version = match &query.name {
                    Name::Module(name) => release.provides?.get(name)?.as_deref(),
                    Name::Distribution(name) if a.name == *name => Some(a.version.as_str()),
                    Name::Distribution(_) => return None,
                };
                Some(Candidate {
                    version: Version::new(version),
                    release,
                })
            })
            .filter(|c| query.accepts(&c.version));
        Ok(candidates.max_by_key(Candidate::rank))
    }
}

impl<'a> Question<'a> {
    /// Decide with MetaCPAN's answer to the same query, `None` for a 404. If this is
    /// `None`, a search is necessary, for [`Question::choose`].
    pub fn after(&self, answer: Option<&Answer>) -> Option<Choice<'a>> {
        let Some(answer) = answer else {
            return Some(self.choose(&[]));
        };
        if !self.is_module {
            return Some(self.choose(&[Hit {
                distribution: answer.distribution.clone(),
                version: Some(answer.version.clone()),
                status: answer.status,
            }]));
        }
        // Another distribution may have the module too.
        if self.names.covered.contains(&answer.distribution) {
            return None;
        }
        // It is the active one, which only counts for more without `dev`. Otherwise
        // the version of the module decides, which this answer doesn't have.
        let decided = self.history.is_none() || (answer.status == Status::Latest && !self.dev);
        decided.then_some(Choice::Public(0))
    }

    /// Decide with the best release of each distribution, in MetaCPAN's order: without
    /// `dev`, those that are `latest` come first, and then the highest version. All of
    /// them must be there.
    pub fn choose(&self, hits: &[Hit]) -> Choice<'a> {
        // Following that order for equal versions gives the same as its own answer.
        let best = hits
            .iter()
            .position(|h| !self.names.covered.contains(&h.distribution));
        match (best, &self.history) {
            (Some(i), Some(ours)) => {
                let active = !self.dev && hits[i].status == Status::Latest;
                if active || Version::new(hits[i].version.as_deref()) > ours.version {
                    Choice::Public(i)
                } else {
                    Choice::Local(ours.release)
                }
            }
            (Some(i), None) => Choice::Public(i),
            (None, Some(ours)) if self.has_requirement => Choice::Local(ours.release),
            (None, _) => Choice::NotFound,
        }
    }
}

#[cfg(test)]
mod tests;
