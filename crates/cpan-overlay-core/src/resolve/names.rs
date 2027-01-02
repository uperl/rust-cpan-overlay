//! What a lookup by name needs from the merged index. That is far too large to read
//! for each request, so this is kept when it is built.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::Overlay;
use crate::distname;
use crate::index::{Change, Index, Merged};
use crate::manifest::Kind;

/// See section 5.1 of `docs/METACPAN-API.md`. It belongs to one manifest, catalog,
/// module index and upstream index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Names {
    /// The distributions in the manifest whose release is in the index.
    pub(super) active: BTreeSet<String>,
    /// The public distributions that the overlay suppresses, or replaces.
    pub(super) covered: BTreeSet<String>,
    /// The modules that aren't in the index because of the overlay.
    pub(super) gone: BTreeSet<String>,
    /// `None` if it isn't known, because there is no module index.
    pub(super) private: Option<Private>,
}

/// Names that only the overlay has. MetaCPAN must never be asked about them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Private {
    pub modules: BTreeSet<String>,
    pub distributions: BTreeSet<String>,
}

impl Names {
    /// `merged` is made from `upstream` and the manifest of `overlay`.
    pub fn new(overlay: &Overlay, upstream: &Index, merged: &Merged) -> Self {
        let active: BTreeSet<String> = merged
            .distributions
            .iter()
            .filter(|d| d.active && d.suppressed.is_none())
            .map(|d| d.name.clone())
            .collect();
        let manifest = overlay.manifest;
        let replaced: Vec<_> = manifest
            .releases()
            .filter(|d| d.kind == Kind::Patched && active.contains(&d.name))
            .collect();
        let suppressed = manifest.suppressions().map(|s| &s.name);
        let covered = replaced.iter().map(|d| &d.name).chain(suppressed);

        // What is listed in `removes` may be gone from upstream's current release
        // too, but a public one that had it is as unwanted as before.
        let removed = merged.changes.iter().filter_map(|c| match c {
            Change::Removed { package, .. } => Some(*package),
            _ => None,
        });
        let gone = removed
            .chain(
                replaced
                    .iter()
                    .flat_map(|d| d.removes.iter().map(String::as_str)),
            )
            .filter(|p| merged.index.get(p).is_none());
        Names {
            covered: covered.cloned().collect(),
            gone: gone.map(str::to_string).collect(),
            private: private(overlay, upstream),
            active,
        }
    }
}

/// Section 5.5 of the design. `None` without a module index.
fn private(overlay: &Overlay, upstream: &Index) -> Option<Private> {
    let modules = overlay.modules?;
    let mut packages: BTreeSet<&str> = BTreeSet::new();
    // Whether a distribution has only personal releases.
    let mut personal: BTreeMap<&str, bool> = BTreeMap::new();
    // Withdrawn releases too: their names are still private.
    let old = overlay.catalog?.artifacts.iter().filter_map(|a| {
        let (kind, provides) = modules.get(a)?;
        Some((a.name.as_str(), kind, provides))
    });
    let new = overlay.manifest.releases();
    for (name, kind, provides) in old.chain(new.map(|d| (d.name.as_str(), d.kind, &d.provides))) {
        packages.extend(provides.keys().map(String::as_str));
        *personal.entry(name).or_insert(true) &= kind == Kind::Personal;
    }

    let is_public_module = |name: &str| upstream.get(name).is_some();
    // Whatever is asked about is one of these, in one form or the other.
    let mut public_distributions: BTreeSet<String> = BTreeSet::new();
    let known: BTreeSet<String> = packages
        .iter()
        .chain(personal.keys())
        .map(|name| as_distribution(name))
        .collect();
    let mut last = "";
    for row in &upstream.rows {
        // Most rows have the same release as the one before.
        if row.path != last {
            last = row.path;
            // `Foo-0.6-1` may be a release of `Foo`, which says nothing about a private
            // `Foo-0.6`, or the other way round. So neither is known to be public.
            if let Some(name) = distname::certain_name(row.path)
                && known.contains(name)
            {
                public_distributions.insert(name.to_string());
            }
        }
    }
    // There is a public original, even if it isn't in the index any more.
    let patched = personal.iter().filter(|(_, personal)| !**personal);
    public_distributions.extend(patched.map(|(name, _)| name.to_string()));

    // `upt` asks for the distribution `Foo-Bar` if there is no module `Foo::Bar`, so
    // either is as private as the other, unless it is public itself.
    let secret_modules = packages.iter().filter(|p| !is_public_module(p));
    let secret_distributions = personal
        .keys()
        .filter(|name| !public_distributions.contains(**name));
    let secret: BTreeSet<&str> = secret_modules
        .chain(secret_distributions)
        .copied()
        .collect();
    Some(Private {
        modules: secret
            .iter()
            .map(|name| as_module(name))
            .filter(|name| !is_public_module(name))
            .collect(),
        distributions: secret
            .iter()
            .map(|name| as_distribution(name))
            .filter(|name| !public_distributions.contains(name))
            .collect(),
    })
}

/// `Foo::Bar` for `Foo-Bar`.
pub(super) fn as_module(name: &str) -> String {
    name.replace('-', "::")
}

/// `Foo-Bar` for `Foo::Bar`.
pub(super) fn as_distribution(name: &str) -> String {
    name.replace("::", "-")
}
