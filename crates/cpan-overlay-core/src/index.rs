//! Merge the overlay manifest into an upstream `02packages.details.txt`.
//!
//! The full CPAN index is ~271k rows / ~24 MB of text, and Fastly Compute
//! instances have a 128 MB heap. Rows therefore borrow `&str` slices of the
//! decompressed text (and of the manifest) instead of owning strings, the
//! sort does not allocate per-row keys, and output is streamed straight into
//! the gzip encoder. Peak memory is roughly the text plus 48 bytes per row, and
//! [`Limits`] bounds both before anything is allocated for them.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Read, Write};

use serde::Serialize;

use crate::manifest::{Distribution, Entry, Kind, Manifest, Policy};
use crate::{Error, distname, version};

/// The largest upstream index that is accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Decompressed.
    pub bytes: usize,
    pub rows: usize,
    /// About how many bytes [`merge_limited`] may use for the upstream packages of the
    /// distributions that the manifest patches or suppresses.
    pub affected: usize,
}

impl Default for Limits {
    /// For a computer. The real index has about 25 MB and 280,000 rows today.
    fn default() -> Self {
        Limits {
            bytes: 128 * 1024 * 1024,
            rows: 2_000_000,
            affected: 256 * 1024 * 1024,
        }
    }
}

/// The header has a few hundred bytes. Its values are copied.
const MAX_HEADER_BYTES: usize = 64 * 1024;
/// A package, version or path. The longest on CPAN has 128.
const MAX_FIELD_BYTES: usize = 1024;
/// How many upstream packages that a patch forgets are listed.
const MAX_FORGOTTEN: usize = 100;

/// Decompress (if gzipped) an upstream index into text, refusing to
/// inflate beyond `max_bytes`.
///
/// The text never moves to a larger buffer, as it and its copy may not both fit
/// into memory.
pub fn decode_index(data: &[u8], max_bytes: usize) -> Result<String, Error> {
    let invalid = |e: String| Error::Index(e);
    let too_long = || invalid(format!("decompressed index exceeds {max_bytes} bytes"));
    if !data.starts_with(&[0x1f, 0x8b]) {
        if data.len() > max_bytes {
            return Err(too_long());
        }
        let text = std::str::from_utf8(data).map_err(|e| invalid(e.to_string()))?;
        return Ok(text.to_string());
    }
    // Gzip has the length at the end.
    let len = data.last_chunk().map_or(0, |b| u32::from_le_bytes(*b)) as usize;
    if len > max_bytes {
        return Err(too_long());
    }
    let mut text = Vec::new();
    text.reserve_exact(len);
    let mut decoder = flate2::bufread::GzDecoder::new(data);
    let read = decoder.by_ref().take(len as u64).read_to_end(&mut text);
    // At the end, this also checks the checksum.
    let more = read.and_then(|_| decoder.read(&mut [0]));
    if more.map_err(|e| invalid(e.to_string()))? > 0 {
        return Err(invalid("the gzip data has more than it says".into()));
    }
    // Then the length was that of something else, such as a second gzip member.
    if !decoder.into_inner().is_empty() {
        return Err(invalid("something follows the gzip data".into()));
    }
    String::from_utf8(text).map_err(|e| invalid(e.to_string()))
}

/// The start of something in a message, as there can be a lot of it.
fn excerpt(s: &str) -> &str {
    &s[..s.floor_char_boundary(200)]
}

/// The single, well-formed `Line-Count` header value.
fn declared_line_count(header: &[(&str, String)]) -> Result<usize, Error> {
    let mut values = header
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("Line-Count"))
        .map(|(_, v)| v.as_str());
    let v = values
        .next()
        .ok_or_else(|| Error::Index("missing Line-Count header".into()))?;
    if values.next().is_some() {
        return Err(Error::Index("more than one Line-Count header".into()));
    }
    if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::Index(format!("malformed Line-Count {v:?}")));
    }
    v.parse()
        .map_err(|_| Error::Index(format!("malformed Line-Count {v:?}")))
}

/// One package row. `version` is the literal field, so `undef` stays `undef`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row<'a> {
    pub package: &'a str,
    pub version: &'a str,
    pub path: &'a str,
}

impl<'a> Row<'a> {
    pub fn version(&self) -> Option<&'a str> {
        (self.version != "undef").then_some(self.version)
    }
}

/// A parsed index borrowing its text.
#[derive(Debug, Clone)]
pub struct Index<'a> {
    /// Header fields in file order.
    pub header: Vec<(&'a str, String)>,
    /// Rows, sorted case-insensitively by package as PAUSE does.
    pub rows: Vec<Row<'a>>,
}

impl<'a> Index<'a> {
    /// Parse an upstream index. Rejects anything that may be incomplete: a
    /// missing header/body boundary, a missing, repeated or malformed
    /// `Line-Count`, a row count that differs from it, or text that does not
    /// end with a newline. An index that fails here must never be merged,
    /// cached or served.
    pub fn parse(text: &'a str) -> Result<Self, Error> {
        Self::parse_limited(text, Limits::default().rows)
    }

    /// The same, but refusing more than `max_rows`.
    pub fn parse_limited(text: &'a str, max_rows: usize) -> Result<Self, Error> {
        if !text.ends_with('\n') {
            return Err(Error::Index(
                "index does not end with a newline (truncated?)".into(),
            ));
        }
        let mut lines = text.lines().enumerate();
        let mut header = Vec::new();
        let mut boundary = false;
        let mut header_len = 0;
        for (n, line) in &mut lines {
            header_len += line.len() + 1;
            if header_len > MAX_HEADER_BYTES {
                return Err(Error::Index(format!(
                    "the header has more than {MAX_HEADER_BYTES} bytes"
                )));
            }
            if line.trim().is_empty() {
                boundary = true;
                break;
            }
            let (k, v) = line.split_once(':').ok_or_else(|| {
                Error::Index(format!(
                    "invalid header line {}: {:?}",
                    n + 1,
                    excerpt(line)
                ))
            })?;
            header.push((k.trim(), v.trim().to_string()));
        }
        if !boundary {
            return Err(Error::Index(
                "no blank line between header and package lines (truncated?)".into(),
            ));
        }
        let declared = declared_line_count(&header)?;
        if declared > max_rows {
            return Err(Error::Index(format!(
                "the index has {declared} package lines, and {max_rows} is the most"
            )));
        }
        let mut rows = Vec::with_capacity(declared);
        let mut found = 0;
        for (n, line) in lines {
            let mut f = line.split_ascii_whitespace();
            match (f.next(), f.next(), f.next(), f.next()) {
                (None, ..) => continue,
                (Some(package), Some(version), Some(path), None) => {
                    if [package, version, path]
                        .iter()
                        .any(|f| f.len() > MAX_FIELD_BYTES)
                    {
                        return Err(Error::Index(format!(
                            "package line {} has a field with more than {MAX_FIELD_BYTES} bytes: {:?}",
                            n + 1,
                            excerpt(line)
                        )));
                    }
                    found += 1;
                    // Never more than there is room for.
                    if found <= declared {
                        rows.push(Row {
                            package,
                            version,
                            path,
                        });
                    }
                }
                _ => {
                    return Err(Error::Index(format!(
                        "invalid package line {}: {:?}",
                        n + 1,
                        excerpt(line)
                    )));
                }
            }
        }
        if found != declared {
            return Err(Error::Index(format!(
                "Line-Count declares {declared} package lines but {found} were found (truncated or corrupt index)"
            )));
        }
        // Unstable, as that needs no memory. No two are equal, or that is an error.
        rows.sort_unstable_by(|a, b| package_order(a.package, b.package));
        if let Some(w) = rows.windows(2).find(|w| w[0].package == w[1].package) {
            return Err(Error::Index(format!(
                "duplicate package {}",
                excerpt(w[0].package)
            )));
        }
        Ok(Index { header, rows })
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn header(&self, key: &str) -> Option<&str> {
        self.header
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }

    fn set_header(&mut self, key: &'static str, value: String) {
        match self
            .header
            .iter_mut()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
        {
            Some(slot) => slot.1 = value,
            None => self.header.push((key, value)),
        }
    }

    /// Binary search by package name.
    pub fn get(&self, package: &str) -> Option<&Row<'a>> {
        self.rows
            .binary_search_by(|r| package_order(r.package, package))
            .ok()
            .map(|i| &self.rows[i])
    }

    /// Write the plain-text file in PAUSE's layout.
    pub fn write_plain(&self, w: &mut impl Write) -> std::io::Result<()> {
        for (k, v) in &self.header {
            writeln!(w, "{:<13} {v}", format!("{k}:"))?;
        }
        writeln!(w)?;
        for r in &self.rows {
            // PAUSE: "%-30s %8s  %s", with the version field narrowed by
            // however far the package name overflows its 30 columns.
            let vw = 8usize.saturating_sub(r.package.len().saturating_sub(30));
            writeln!(w, "{:<30} {:>vw$}  {}", r.package, r.version, r.path)?;
        }
        Ok(())
    }

    pub fn to_plain_string(&self) -> String {
        let mut out = Vec::new();
        self.write_plain(&mut out)
            .expect("writing to a Vec cannot fail");
        String::from_utf8(out).expect("index text is UTF-8")
    }

    /// Gzip with a fixed (zero) mtime so output is deterministic.
    pub fn to_gz_bytes(&self) -> Result<Vec<u8>, Error> {
        let enc = flate2::GzBuilder::new()
            .mtime(0)
            .write(Vec::new(), flate2::Compression::default());
        let mut buf = std::io::BufWriter::with_capacity(64 * 1024, enc);
        self.write_plain(&mut buf)
            .and_then(|_| buf.into_inner().map_err(|e| e.into_error()))
            .and_then(|enc| enc.finish())
            .map_err(|e| Error::Index(e.to_string()))
    }
}

/// PAUSE's order: case-insensitive, ties broken bytewise. Allocation-free.
pub fn package_order(a: &str, b: &str) -> Ordering {
    a.bytes()
        .map(|c| c.to_ascii_lowercase())
        .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
        .then_with(|| a.cmp(b))
}

/// One difference between the merged index and the immediate upstream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "change", rename_all = "kebab-case")]
pub enum Change<'a> {
    Added {
        package: &'a str,
        version: Option<&'a str>,
        path: &'a str,
    },
    Replaced {
        package: &'a str,
        from_version: Option<&'a str>,
        from_path: &'a str,
        version: Option<&'a str>,
        path: &'a str,
    },
    Removed {
        package: &'a str,
        from_version: Option<&'a str>,
        from_path: &'a str,
    },
}

impl Change<'_> {
    pub fn package(&self) -> &str {
        match self {
            Change::Added { package, .. }
            | Change::Replaced { package, .. }
            | Change::Removed { package, .. } => package,
        }
    }
}

/// How a configured distribution relates to the current upstream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DistributionStatus {
    pub name: String,
    pub active: bool,
    /// Why the distribution is suppressed; `None` for one that is not.
    pub suppressed: Option<String>,
    /// Why an override is inactive, when it is.
    pub reason: Option<String>,
    /// Upstream release path(s) currently indexed for this distribution.
    pub upstream_paths: Vec<String>,
    /// Whether upstream has released something newer than the patch base;
    /// `None` when that cannot be determined. Never evidence of a fix.
    pub newer_upstream: Option<bool>,
}

/// The upstream packages that each suppressed distribution keeps out of the index,
/// by distribution name, with their upstream versions. A distribution that upstream
/// does not index has none.
pub type SuppressedPackages = BTreeMap<String, BTreeMap<String, Option<String>>>;

/// The effective overlay index.
#[derive(Debug, Clone)]
pub struct Merged<'a> {
    pub index: Index<'a>,
    pub changes: Vec<Change<'a>>,
    pub distributions: Vec<DistributionStatus>,
    pub suppressed_packages: SuppressedPackages,
    /// Non-fatal findings worth showing an operator.
    pub warnings: Vec<String>,
}

impl Merged<'_> {
    pub fn to_gz_bytes(&self) -> Result<Vec<u8>, Error> {
        self.index.to_gz_bytes()
    }
}

#[derive(Default)]
struct UpstreamDist<'a> {
    packages: BTreeMap<&'a str, Row<'a>>,
    paths: BTreeSet<&'a str>,
}

/// Apply `manifest` to `upstream`. Ambiguities and unexplained omissions
/// fail the whole merge: a partially applied overlay is never produced.
///
/// Suppressions come first: the remaining rules treat the packages of a
/// suppressed distribution as if upstream did not index them, so another
/// distribution may provide them.
pub fn merge<'a>(upstream: &Index<'a>, manifest: &'a Manifest) -> Result<Merged<'a>, Error> {
    merge_limited(upstream, manifest, Limits::default().affected)
}

/// About how much memory [`merge_limited`] and what is made from its result need for
/// an upstream package of a distribution that is patched or suppressed. Its name can be
/// in two lists and their JSON.
fn cost(r: &Row) -> usize {
    160 + 4 * r.package.len() + 2 * r.version.len() + r.path.len()
}

/// The same, but refusing more than [`Limits::affected`].
pub fn merge_limited<'a>(
    upstream: &Index<'a>,
    manifest: &'a Manifest,
    max_affected: usize,
) -> Result<Merged<'a>, Error> {
    let mut problems = Vec::new();

    // Upstream package sets of every distribution we patch or suppress, by
    // dist name. A name is never both: validation rejects duplicates.
    let overridden: BTreeSet<&str> = manifest
        .releases()
        .filter(|d| d.kind == Kind::Patched)
        .map(|d| d.name.as_str())
        .chain(manifest.suppressions().map(|s| s.name.as_str()))
        .collect();
    let mut by_dist: HashMap<&str, UpstreamDist<'a>> = HashMap::new();
    let mut affected = 0;
    if !overridden.is_empty() {
        for r in &upstream.rows {
            // Where a file name is ambiguous, a name in the manifest decides.
            if let Some(&name) = distname::readings(r.path).find_map(|i| overridden.get(i.name)) {
                affected += cost(r);
                if affected > max_affected {
                    return Err(Error::Merge(vec![format!(
                        "upstream has too many packages in the distributions that are patched or \
                         suppressed: more than {max_affected} bytes of memory are needed, at {name}"
                    )]));
                }
                let d = by_dist.entry(name).or_default();
                d.packages.insert(r.package, *r);
                d.paths.insert(r.path);
            }
        }
    }

    let suppressed: BTreeSet<&str> = manifest
        .suppressions()
        .filter_map(|s| by_dist.get(s.name.as_str()))
        .flat_map(|up| up.packages.keys().copied())
        .collect();

    let suppressed_packages = manifest
        .suppressions()
        .map(|s| {
            let rows = by_dist.get(s.name.as_str()).map(|up| up.packages.values());
            let packages = rows
                .into_iter()
                .flatten()
                .map(|r| (r.package.to_string(), r.version().map(str::to_string)))
                .collect();
            (s.name.clone(), packages)
        })
        .collect();

    // Decide which distributions are active, and what each one claims.
    let mut warnings = Vec::new();
    let mut statuses = Vec::new();
    let mut claims: BTreeMap<&'a str, &'a Distribution> = BTreeMap::new();
    let mut removals: BTreeMap<&'a str, &'a Distribution> = BTreeMap::new();
    for entry in &manifest.distributions {
        let up = by_dist.get(entry.name());
        let upstream_paths = up
            .map(|u| u.paths.iter().map(|p| p.to_string()).collect())
            .unwrap_or_default();
        let d = match entry {
            Entry::Release(d) => &**d,
            Entry::Suppressed(s) => {
                if up.is_none() {
                    warnings.push(format!(
                        "{}: suppressed, but upstream indexes no distribution of that name",
                        s.name
                    ));
                }
                statuses.push(DistributionStatus {
                    name: s.name.clone(),
                    active: true,
                    suppressed: Some(s.rationale.clone()),
                    reason: None,
                    upstream_paths,
                    newer_upstream: None,
                });
                continue;
            }
        };
        let (active, reason, newer) = decide(d, up, &mut problems);
        statuses.push(DistributionStatus {
            name: d.name.clone(),
            active,
            suppressed: None,
            reason,
            upstream_paths,
            newer_upstream: newer,
        });
        if !active {
            continue;
        }

        for pkg in d.provides.keys() {
            if let Some(other) = claims.insert(pkg, d) {
                problems.push(format!(
                    "package {pkg} is claimed by both {} and {}",
                    other.name, d.name
                ));
            }
            let owned_here = up.is_some_and(|u| u.packages.contains_key(pkg.as_str()));
            if let Some(r) = upstream.get(pkg)
                && !owned_here
                && !suppressed.contains(pkg.as_str())
            {
                let owner = distname::parse(r.path).map_or(r.path, |i| i.name);
                problems.push(match d.kind {
                    Kind::Personal => format!(
                        "{}: package {pkg} collides with upstream {}; declare a patched distribution to override it",
                        d.name, r.path
                    ),
                    Kind::Patched => format!(
                        "{}: package {pkg} belongs to unrelated upstream distribution {owner} ({})",
                        d.name, r.path
                    ),
                });
            }
        }

        if let Some(up) = up {
            let mut forgotten = 0;
            for &pkg in up.packages.keys() {
                if d.provides.contains_key(pkg) {
                    continue;
                }
                match d.removes.iter().find(|r| *r == pkg) {
                    Some(r) => {
                        removals.insert(r, d);
                    }
                    None => {
                        forgotten += 1;
                        if forgotten <= MAX_FORGOTTEN {
                            problems.push(format!(
                                "{}: upstream package {pkg} is neither provided nor listed in removes",
                                d.name
                            ));
                        }
                    }
                }
            }
            if forgotten > MAX_FORGOTTEN {
                problems.push(format!(
                    "{}: and {} more upstream packages",
                    d.name,
                    forgotten - MAX_FORGOTTEN
                ));
            }
        }
    }
    for (pkg, d) in &removals {
        if let Some(other) = claims.get(pkg) {
            problems.push(format!(
                "package {pkg} is removed by {} but provided by {}",
                d.name, other.name
            ));
        }
    }
    if !problems.is_empty() {
        return Err(Error::Merge(problems));
    }

    // A replacement whose version does not sort above what it replaces is
    // allowed (some patches keep versions on purpose) but clients that
    // already have the upstream version installed will skip it.
    for (pkg, d) in &claims {
        let (Some(new), Some(old)) = (
            d.provides[*pkg].as_deref(),
            upstream.get(pkg).and_then(Row::version),
        ) else {
            continue;
        };
        match version::compare(new, old) {
            Some(Ordering::Greater) => {}
            Some(_) => warnings.push(format!(
                "{}: {pkg} {new} is not newer than upstream {old} under Perl version rules; \
                 clients with {old} installed will not upgrade to the patched release",
                d.name
            )),
            None => warnings.push(format!(
                "{}: {pkg} version {new} cannot be compared with upstream {old}",
                d.name
            )),
        }
    }

    // Apply. Only rows we touch are copied into `changes`.
    let local_row = |pkg: &'a str, d: &'a Distribution| Row {
        package: pkg,
        version: d.provides[pkg].as_deref().unwrap_or("undef"),
        path: &d.path,
    };
    let mut changes = Vec::new();
    let mut rows: Vec<Row<'a>> = Vec::with_capacity(upstream.len() + claims.len());
    for r in &upstream.rows {
        if let Some((&pkg, &d)) = claims.get_key_value(r.package) {
            let new = local_row(pkg, d);
            changes.push(Change::Replaced {
                package: pkg,
                from_version: r.version(),
                from_path: r.path,
                version: new.version(),
                path: new.path,
            });
            rows.push(new);
        } else if removals.contains_key(r.package) || suppressed.contains(r.package) {
            changes.push(Change::Removed {
                package: r.package,
                from_version: r.version(),
                from_path: r.path,
            });
        } else {
            rows.push(*r);
        }
    }
    for (&pkg, &d) in &claims {
        if upstream.get(pkg).is_none() {
            let new = local_row(pkg, d);
            changes.push(Change::Added {
                package: pkg,
                version: new.version(),
                path: new.path,
            });
            rows.push(new);
        }
    }
    rows.sort_unstable_by(|a, b| package_order(a.package, b.package));
    changes.sort_unstable_by(|a, b| package_order(a.package(), b.package()));

    let mut index = Index {
        header: upstream.header.clone(),
        rows,
    };
    index.set_header("Line-Count", index.rows.len().to_string());
    let written_by = match upstream.header("Written-By") {
        Some(w) => format!("CPAN Overlay {} (upstream: {w})", crate::VERSION),
        None => format!("CPAN Overlay {}", crate::VERSION),
    };
    index.set_header("Written-By", written_by);
    if let Some(url) = &manifest.site.public_url {
        index.set_header(
            "URL",
            format!(
                "{}/modules/02packages.details.txt",
                url.trim_end_matches('/')
            ),
        );
    }

    Ok(Merged {
        index,
        changes,
        distributions: statuses,
        suppressed_packages,
        warnings,
    })
}

/// Returns (active, inactive reason, newer upstream release?).
fn decide(
    d: &Distribution,
    up: Option<&UpstreamDist<'_>>,
    problems: &mut Vec<String>,
) -> (bool, Option<String>, Option<bool>) {
    let Some(base) = &d.upstream else {
        // Personal distribution.
        return (true, None, None);
    };
    let Some(up) = up else {
        return if d.effective_policy() == Policy::ExactUpstream {
            (
                false,
                Some(format!("upstream distribution {} is not indexed", d.name)),
                None,
            )
        } else {
            (true, None, Some(false))
        };
    };
    let paths = || up.paths.iter().copied().collect::<Vec<_>>().join(", ");

    // Compare every currently indexed upstream release against the base.
    let mut newer = Some(false);
    for path in &up.paths {
        match distname::parse_as(path, &d.name)
            .and_then(|i| version::compare(i.version, &base.version))
        {
            Some(Ordering::Greater) => {
                if newer.is_some() {
                    newer = Some(true);
                }
            }
            Some(_) => {}
            None => newer = None,
        }
    }

    match d.effective_policy() {
        Policy::Force | Policy::Private => (true, None, newer),
        Policy::ExactUpstream => {
            if up.paths.len() == 1 && up.paths.contains(base.path.as_str()) {
                (true, None, newer)
            } else {
                (
                    false,
                    Some(format!(
                        "upstream is {} rather than the declared base {}",
                        paths(),
                        base.path
                    )),
                    newer,
                )
            }
        }
        Policy::UntilNewer => match newer {
            Some(true) => (
                false,
                Some(format!(
                    "upstream has a release newer than the patch base {}",
                    base.version
                )),
                newer,
            ),
            Some(false) => (true, None, newer),
            None => {
                problems.push(format!(
                    "{}: policy until-newer cannot compare upstream {} with base version {}",
                    d.name,
                    paths(),
                    base.version
                ));
                (true, None, None)
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../tests/fixtures/02packages.details.txt");

    fn manifest_with(edit: impl FnOnce(&mut serde_json::Value)) -> Manifest {
        try_manifest_with(edit).unwrap()
    }

    fn try_manifest_with(edit: impl FnOnce(&mut serde_json::Value)) -> Result<Manifest, Error> {
        let mut v: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/manifest.json")).unwrap();
        edit(&mut v);
        Manifest::from_json(&v.to_string())
    }

    type MergeParts<'a> = (
        String,
        Vec<Change<'a>>,
        Vec<DistributionStatus>,
        Vec<String>,
    );

    fn merge_text<'a>(text: &'a str, m: &'a Manifest) -> Result<MergeParts<'a>, Error> {
        let up = Index::parse(text)?;
        let merged = merge(&up, m)?;
        Ok((
            merged.index.to_plain_string(),
            merged.changes,
            merged.distributions,
            merged.warnings,
        ))
    }

    #[test]
    fn layout_matches_pause() {
        // Round-tripping an unmodified PAUSE index reproduces it exactly.
        let up = Index::parse(FIXTURE).unwrap();
        assert_eq!(up.to_plain_string(), FIXTURE);
    }

    #[test]
    fn merges_patched_and_personal() {
        let m = manifest_with(|_| {});
        let up = Index::parse(FIXTURE).unwrap();
        let merged = merge(&up, &m).unwrap();
        let ix = &merged.index;
        assert_eq!(
            ix.get("Foo::Bar").unwrap().path,
            "L/LO/LOCAL/Foo-Bar-1.24.1.tar.gz"
        );
        assert_eq!(ix.get("Foo::Bar::Util").unwrap().version(), Some("1.24.1"));
        assert!(ix.get("Foo::Bar::Legacy").is_none());
        assert_eq!(
            ix.get("Personal::Tools").unwrap().path,
            "L/LO/LOCAL/Personal-Tools-0.01.tar.gz"
        );
        // Unrelated packages untouched, including the similarly named one.
        assert_eq!(
            ix.get("Foo::Barista").unwrap().path,
            "B/BA/BARISTA/Foo-Barista-2.0.tar.gz"
        );
        assert_eq!(ix.header("Line-Count"), Some(ix.len().to_string().as_str()));
        assert!(
            ix.header("Written-By")
                .unwrap()
                .starts_with("CPAN Overlay ")
        );
        assert_eq!(
            ix.header("URL"),
            Some("https://cpan.example.com/modules/02packages.details.txt")
        );
        // The fixture's 1.24.1 sorts *below* 1.24 under version.pm rules.
        assert_eq!(merged.warnings.len(), 2, "{:?}", merged.warnings);
        assert!(merged.warnings[0].contains("Foo::Bar 1.24.1 is not newer than upstream 1.24"));

        assert_eq!(
            merged.changes,
            vec![
                Change::Replaced {
                    package: "Foo::Bar",
                    from_version: Some("1.24"),
                    from_path: "A/AU/AUTHOR/Foo-Bar-1.24.tar.gz",
                    version: Some("1.24.1"),
                    path: "L/LO/LOCAL/Foo-Bar-1.24.1.tar.gz",
                },
                Change::Removed {
                    package: "Foo::Bar::Legacy",
                    from_version: None,
                    from_path: "A/AU/AUTHOR/Foo-Bar-1.24.tar.gz",
                },
                Change::Replaced {
                    package: "Foo::Bar::Util",
                    from_version: Some("1.24"),
                    from_path: "A/AU/AUTHOR/Foo-Bar-1.24.tar.gz",
                    version: Some("1.24.1"),
                    path: "L/LO/LOCAL/Foo-Bar-1.24.1.tar.gz",
                },
                Change::Added {
                    package: "Personal::Tools",
                    version: Some("0.01"),
                    path: "L/LO/LOCAL/Personal-Tools-0.01.tar.gz",
                },
            ]
        );
    }

    #[test]
    fn output_is_sorted_case_insensitively_and_deterministic() {
        let m = manifest_with(|_| {});
        let up = Index::parse(FIXTURE).unwrap();
        let a = merge(&up, &m).unwrap();
        let b = merge(&up, &m).unwrap();
        assert_eq!(a.to_gz_bytes().unwrap(), b.to_gz_bytes().unwrap());
        let pkgs: Vec<&str> = a.index.rows.iter().map(|r| r.package).collect();
        let mut sorted = pkgs.clone();
        sorted.sort_by(|x, y| package_order(x, y));
        assert_eq!(pkgs, sorted);
        // '_' sorts before 'a' once lower-cased, as on PAUSE.
        let third = pkgs.iter().position(|p| *p == "A_Third_Package").unwrap();
        let aaa = pkgs.iter().position(|p| *p == "AAA::Demo").unwrap();
        assert!(third < aaa);
    }

    #[test]
    fn unexplained_omission_fails() {
        let m = manifest_with(|v| v["distributions"][0]["removes"] = serde_json::json!([]));
        let err = merge_text(FIXTURE, &m).unwrap_err().to_string();
        assert!(
            err.contains("Foo::Bar::Legacy is neither provided nor listed in removes"),
            "{err}"
        );
    }

    #[test]
    fn personal_collision_fails() {
        let m = manifest_with(|v| {
            v["distributions"][1]["provides"]["Foo::Barista"] = "0.01".into();
        });
        let err = merge_text(FIXTURE, &m).unwrap_err().to_string();
        assert!(err.contains("collides with upstream"), "{err}");
    }

    #[test]
    fn patched_cannot_take_unrelated_package() {
        let m = manifest_with(|v| {
            v["distributions"][0]["provides"]["Foo::Barista"] = "1.24.1".into();
        });
        let err = merge_text(FIXTURE, &m).unwrap_err().to_string();
        assert!(
            err.contains("unrelated upstream distribution Foo-Barista"),
            "{err}"
        );
    }

    #[test]
    fn conflicting_claims_fail() {
        let m = manifest_with(|v| {
            v["distributions"][1]["provides"]["Foo::Bar"] = "0.01".into();
        });
        let err = merge_text(FIXTURE, &m).unwrap_err().to_string();
        assert!(
            err.contains("claimed by both Foo-Bar and Personal-Tools"),
            "{err}"
        );
    }

    fn with_upstream_version(v: &str) -> String {
        FIXTURE.replace("Foo-Bar-1.24.tar.gz", &format!("Foo-Bar-{v}.tar.gz"))
    }

    #[test]
    fn force_stays_active_when_upstream_is_newer() {
        let (_, _, statuses, _) =
            merge_text(&with_upstream_version("1.25"), &manifest_with(|_| {})).unwrap();
        assert!(statuses[0].active);
        assert_eq!(statuses[0].newer_upstream, Some(true));
    }

    #[test]
    fn until_newer_deactivates() {
        let m = manifest_with(|v| v["distributions"][0]["policy"] = "until-newer".into());
        let text = with_upstream_version("1.25");
        let up = Index::parse(&text).unwrap();
        let merged = merge(&up, &m).unwrap();
        assert!(!merged.distributions[0].active);
        assert_eq!(
            merged.index.get("Foo::Bar").unwrap().path,
            "A/AU/AUTHOR/Foo-Bar-1.25.tar.gz"
        );
        assert!(merged.index.get("Foo::Bar::Legacy").is_some());

        let (_, _, statuses, _) = merge_text(FIXTURE, &m).unwrap();
        assert!(statuses[0].active);
    }

    #[test]
    fn until_newer_with_incomparable_version_fails() {
        let m = manifest_with(|v| v["distributions"][0]["policy"] = "until-newer".into());
        let err = merge_text(&with_upstream_version("1.25-TRIAL"), &m)
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot compare"), "{err}");
    }

    #[test]
    fn exact_upstream() {
        let m = manifest_with(|v| v["distributions"][0]["policy"] = "exact-upstream".into());
        assert!(merge_text(FIXTURE, &m).unwrap().2[0].active);
        let (_, _, statuses, _) = merge_text(&with_upstream_version("1.23"), &m).unwrap();
        assert!(!statuses[0].active);
        assert!(
            statuses[0]
                .reason
                .as_deref()
                .unwrap()
                .contains("declared base")
        );
    }

    /// FIXTURE plus `extra` rows, with Line-Count kept accurate.
    fn fixture_with(extra: &[&str]) -> String {
        let n = Index::parse(FIXTURE).unwrap().len() + extra.len();
        let mut text = FIXTURE.replace("Line-Count:   8\n", &format!("Line-Count:   {n}\n"));
        for row in extra {
            text.push_str(row);
            text.push('\n');
        }
        text
    }

    fn suppress(name: &str) -> impl FnOnce(&mut serde_json::Value) {
        let entry = serde_json::json!({"name": name, "kind": "suppressed", "rationale": "Broken"});
        move |v| v["distributions"].as_array_mut().unwrap().push(entry)
    }

    /// Only a suppression of Foo-Bar, which has three packages upstream.
    fn suppress_foo_bar() -> Manifest {
        manifest_with(|v| {
            v["distributions"] = serde_json::json!([]);
            suppress("Foo-Bar")(v);
        })
    }

    #[test]
    fn suppression_removes_the_whole_distribution_only() {
        let m = suppress_foo_bar();
        let up = Index::parse(FIXTURE).unwrap();
        let merged = merge(&up, &m).unwrap();
        // Everything else is untouched, including Foo::Barista.
        let expected: Vec<_> = up
            .rows
            .iter()
            .filter(|r| !r.path.contains("/Foo-Bar-"))
            .copied()
            .collect();
        assert_eq!(expected.len(), up.len() - 3);
        assert_eq!(merged.index.rows, expected);
        assert_eq!(merged.index.header("Line-Count"), Some("5"));
        assert_eq!(merged.changes.len(), 3);
        // What was removed, with the versions it has upstream.
        let removed: BTreeMap<_, _> = merged
            .changes
            .iter()
            .map(|c| match c {
                Change::Removed {
                    package,
                    from_version,
                    ..
                } => (package.to_string(), from_version.map(str::to_string)),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            merged.suppressed_packages,
            BTreeMap::from([("Foo-Bar".to_string(), removed)])
        );
        assert!(
            merged
                .changes
                .iter()
                .all(|c| matches!(c, Change::Removed { .. }))
        );
        assert_eq!(
            merged.distributions,
            [DistributionStatus {
                name: "Foo-Bar".into(),
                active: true,
                suppressed: Some("Broken".into()),
                reason: None,
                upstream_paths: vec!["A/AU/AUTHOR/Foo-Bar-1.24.tar.gz".into()],
                newer_upstream: None,
            }]
        );
        assert!(merged.warnings.is_empty(), "{:?}", merged.warnings);
    }

    #[test]
    fn suppression_covers_every_release_until_lifted() {
        // Other versions, another author, packages split over two releases,
        // and a release inherited from an upstream overlay.
        for text in [
            with_upstream_version("1.25"),
            with_upstream_version("2.0-1"),
            FIXTURE.replace("A/AU/AUTHOR/Foo-Bar-1.24", "N/NE/NEWBIE/Foo-Bar-3.0"),
            FIXTURE.replace("A/AU/AUTHOR/Foo-Bar-1.24", "L/LO/LOCAL/Foo-Bar-1.2401"),
            fixture_with(&["Foo::Bar::Old 0.9 A/AU/AUTHOR/Foo-Bar-0.9.tar.gz"]),
        ] {
            let (merged, ..) = merge_text(&text, &suppress_foo_bar()).unwrap();
            assert!(!merged.contains("Foo-Bar-"), "{merged}");
            assert!(merged.contains("Foo::Barista"));
        }
        let lifted = manifest_with(|v| v["distributions"] = serde_json::json!([]));
        let up = Index::parse(FIXTURE).unwrap();
        assert_eq!(merge(&up, &lifted).unwrap().index.rows, up.rows);
    }

    #[test]
    fn a_configured_name_settles_ambiguous_paths() {
        let text = with_upstream_version("1.2-3");
        let paths = |names: &[&str]| -> Vec<usize> {
            let m = manifest_with(|v| {
                v["distributions"] = serde_json::json!([]);
                for name in names {
                    suppress(name)(v);
                }
            });
            let (_, _, statuses, _) = merge_text(&text, &m).unwrap();
            statuses.iter().map(|s| s.upstream_paths.len()).collect()
        };
        assert_eq!(paths(&["Foo-Bar"]), [1]);
        assert_eq!(paths(&["Foo-Bar-1.2"]), [1]);
        // With both configured, the longer name is the more specific.
        assert_eq!(paths(&["Foo-Bar", "Foo-Bar-1.2"]), [0, 1]);

        // Versions are compared under the configured name: 3 against 2.
        let m = manifest_with(|v| {
            let d = &mut v["distributions"][0];
            d["name"] = "Foo-Bar-1.2".into();
            d["path"] = "L/LO/LOCAL/Foo-Bar-1.2-2.1.tar.gz".into();
            d["upstream"] =
                serde_json::json!({"path": "A/AU/AUTHOR/Foo-Bar-1.2-2.tar.gz", "version": "2"});
        });
        let (_, _, statuses, _) = merge_text(&text, &m).unwrap();
        assert_eq!(statuses[0].newer_upstream, Some(true));
    }

    #[test]
    fn suppressing_something_not_indexed_warns() {
        // Names match exactly: neither a prefix nor another case will do.
        for name in ["Foo", "foo-barista"] {
            let (text, _, statuses, warnings) =
                merge_text(FIXTURE, &manifest_with(suppress(name))).unwrap();
            assert!(text.contains("Foo::Barista"));
            assert!(statuses[2].upstream_paths.is_empty());
            assert!(
                warnings[0].contains("indexes no distribution"),
                "{warnings:?}"
            );
        }
    }

    #[test]
    fn packages_of_a_suppressed_distribution_can_be_provided_locally() {
        let provide = |v: &mut serde_json::Value| {
            v["distributions"][1]["provides"]["Foo::Barista"] = "3.0".into();
        };
        // An error without the suppression: see personal_collision_fails.
        let m = manifest_with(|v| {
            provide(v);
            suppress("Foo-Barista")(v);
        });
        let up = Index::parse(FIXTURE).unwrap();
        let merged = merge(&up, &m).unwrap();
        assert_eq!(
            merged.index.get("Foo::Barista").unwrap().path,
            "L/LO/LOCAL/Personal-Tools-0.01.tar.gz"
        );
        assert!(merged.changes.iter().any(|c| matches!(
            c,
            Change::Replaced { from_path, .. } if *from_path == "B/BA/BARISTA/Foo-Barista-2.0.tar.gz"
        )));
    }

    fn parse_err(text: &str) -> String {
        Index::parse(text).unwrap_err().to_string()
    }

    #[test]
    fn invalid_upstream() {
        let dup = fixture_with(&["Foo::Bar 1.0 X/XX/XXX/Foo-Bar-1.0.tar.gz"]);
        assert!(parse_err(&dup).contains("duplicate package Foo::Bar"));
        let bad = fixture_with(&["Foo::Baz 1.0"]);
        assert!(parse_err(&bad).contains("invalid package line"));
        assert!(try_manifest_with(|_| {}).is_ok());
    }

    #[test]
    fn line_count_must_match() {
        assert_eq!(Index::parse(&fixture_with(&[])).unwrap().len(), 8);
        let extra = fixture_with(&["Zzz 1.0 Z/ZZ/ZZZ/Zzz-1.0.tar.gz"]);
        assert_eq!(Index::parse(&extra).unwrap().len(), 9);

        // A row too many or too few for the declared count.
        let more = format!("{FIXTURE}Zzz 1.0 Z/ZZ/ZZZ/Zzz-1.0.tar.gz\n");
        assert!(parse_err(&more).contains("Line-Count declares 8 package lines but 9"));
        let fewer = FIXTURE.replace("Line-Count:   8", "Line-Count:   9");
        assert!(parse_err(&fewer).contains("declares 9 package lines but 8"));

        for (value, want) in [
            ("", "malformed Line-Count \"\""),
            ("8x", "malformed Line-Count \"8x\""),
            ("-8", "malformed Line-Count \"-8\""),
            ("8 8", "malformed Line-Count \"8 8\""),
            ("+8", "malformed Line-Count \"+8\""),
            ("99999999999999999999999", "malformed Line-Count"),
        ] {
            let text = FIXTURE.replace("Line-Count:   8", &format!("Line-Count: {value}"));
            let err = parse_err(&text);
            assert!(err.contains(want), "{value:?}: {err}");
        }

        let missing = FIXTURE.replace("Line-Count:   8\n", "");
        assert!(parse_err(&missing).contains("missing Line-Count header"));
        let twice = FIXTURE.replace("Line-Count:   8\n", "Line-Count:   8\nline-count: 8\n");
        assert!(parse_err(&twice).contains("more than one Line-Count header"));
    }

    #[test]
    fn header_body_boundary() {
        let header_end = FIXTURE.find("\n\n").unwrap() + 1;
        let header_only = &FIXTURE[..header_end];
        assert!(parse_err(header_only).contains("no blank line between header"));
        // The boundary itself with no rows: a count mismatch, not "empty".
        let no_rows = &FIXTURE[..header_end + 1];
        assert!(parse_err(no_rows).contains("declares 8 package lines but 0"));
        let empty = "Line-Count: 0\n\n";
        assert!(Index::parse(empty).unwrap().is_empty());
    }

    /// Cutting the index anywhere must be detected, whether the cut lands
    /// between rows, inside a row, inside the header or in the gzip stream.
    #[test]
    fn truncated_input_is_rejected() {
        assert!(parse_err(FIXTURE.trim_end()).contains("does not end with a newline"));
        for cut in 0..FIXTURE.len() {
            assert!(
                Index::parse(&FIXTURE[..cut]).is_err(),
                "accepted plain index truncated to {cut} bytes"
            );
        }
        let gz = Index::parse(FIXTURE).unwrap().to_gz_bytes().unwrap();
        for cut in 0..gz.len() {
            let accepted = decode_index(&gz[..cut], Limits::default().bytes)
                .ok()
                .is_some_and(|text| Index::parse(&text).is_ok());
            assert!(!accepted, "accepted gzip index truncated to {cut} bytes");
        }
    }

    #[test]
    fn decode_is_bounded() {
        let gz = Index::parse(FIXTURE).unwrap().to_gz_bytes().unwrap();
        assert_eq!(decode_index(&gz, Limits::default().bytes).unwrap(), FIXTURE);
        let err = decode_index(&gz, 100).unwrap_err().to_string();
        assert!(err.contains("exceeds 100 bytes"), "{err}");
    }

    #[test]
    fn decoding_is_bounded_and_exact() {
        let gz = Index::parse(FIXTURE).unwrap().to_gz_bytes().unwrap();
        let len = decode_index(&gz, 1 << 20).unwrap().len();
        // The buffer never had to grow, which takes twice the memory.
        let text = decode_index(&gz, len).unwrap();
        assert_eq!((text.len(), text.capacity()), (len, len));
        let message = |data: &[u8], max| decode_index(data, max).unwrap_err().to_string();
        assert!(message(&gz, len - 1).contains("exceeds"));
        assert_eq!(decode_index(text.as_bytes(), len).unwrap(), text);
        assert!(message(text.as_bytes(), len - 1).contains("exceeds"));

        // A wrong length at the end: more than that, less, and far too much.
        let with = |declared: u32| {
            let mut gz = gz.clone();
            let at = gz.len() - 4;
            gz[at..].copy_from_slice(&declared.to_le_bytes());
            message(&gz, len)
        };
        assert!(with(len as u32 - 1).contains("more than it says"));
        assert!(with(0).contains("more than it says"));
        assert!(with(u32::MAX).contains("exceeds"));
        assert!(decode_index(&[0x1f, 0x8b], len).is_err());

        // Something after it, whose end isn't the length of the index, or by chance is.
        let after = |more: &[u8]| message(&[&gz, more].concat(), 1 << 20);
        let second = Index::parse(FIXTURE).unwrap().to_gz_bytes().unwrap();
        assert!(after(&second).contains("something follows"));
        assert!(after(&(len as u32).to_le_bytes()).contains("something follows"));
        assert!(after(&(len as u32 + 1).to_le_bytes()).contains("something follows"));
        for more in [&b"\0"[..], &[0; 512], b"junk"] {
            after(more);
        }
    }

    #[test]
    fn rows_and_header_are_bounded() {
        let err = |text: &str, max| Index::parse_limited(text, max).unwrap_err().to_string();
        assert_eq!(Index::parse_limited(FIXTURE, 8).unwrap().len(), 8);
        assert!(err(FIXTURE, 7).contains("has 8 package lines, and 7 is the most"));
        // What it declares counts, even if there is less, and no row is kept beyond it.
        let many = FIXTURE.replace("Line-Count:   8", "Line-Count: 99999999999");
        assert!(err(&many, 8).contains("99999999999 package lines"));
        let few = FIXTURE.replace("Line-Count:   8", "Line-Count: 1");
        assert!(err(&few, 8).contains("declares 1 package lines but 8"));

        let header = |len: usize| format!("X: {}\nLine-Count: 0\n\n", "x".repeat(len));
        let most = MAX_HEADER_BYTES - header(0).len();
        assert!(Index::parse(&header(most)).unwrap().is_empty());
        assert!(err(&header(most + 1), 8).contains("the header has more than"));
        assert!(err(&":\n".repeat(MAX_HEADER_BYTES), 8).contains("the header has more than"));

        // Messages don't repeat all of a long line.
        let long = "é".repeat(10_000);
        let bad = format!("Line-Count: 2\n\n{long} 1 x y\n");
        let twice = format!("Line-Count: 2\n\n{long} 1 x\n{long} 1 x\n");
        for text in [&bad, &twice, &format!("{long}\n\n")] {
            let err = err(text, 8);
            assert!(err.contains('é') && err.len() < 300, "{err}");
        }
    }

    #[test]
    fn fields_are_bounded() {
        let row = |f: [usize; 3]| {
            let [p, v, a] = f.map(|n| "x".repeat(n));
            let text = format!("Line-Count: 1\n\n{p} {v} {a}\n");
            Index::parse(&text)
                .map(|i| i.len())
                .map_err(|e| e.to_string())
        };
        assert_eq!(row([MAX_FIELD_BYTES; 3]), Ok(1));
        for i in 0..3 {
            let mut f = [1; 3];
            f[i] = MAX_FIELD_BYTES + 1;
            let err = row(f).unwrap_err();
            assert!(
                err.contains("more than 1024 bytes") && err.len() < 400,
                "{err}"
            );
        }
    }

    #[test]
    fn affected_packages_are_bounded() {
        let up = Index::parse(FIXTURE).unwrap();
        for m in [manifest_with(|_| {}), suppress_foo_bar()] {
            let foo_bar = up.rows.iter().filter(|r| r.path.contains("/Foo-Bar-"));
            let needed: usize = foo_bar.map(cost).sum();
            assert!(needed > 0);
            merge_limited(&up, &m, needed).unwrap();
            let err = merge_limited(&up, &m, needed - 1).unwrap_err().to_string();
            assert!(
                err.contains("too many packages") && err.contains("Foo-Bar"),
                "{err}"
            );
        }
    }

    #[test]
    fn a_patch_that_forgets_many_packages() {
        let more: Vec<_> = (0..250)
            .map(|i| format!("Foo::Bar::X{i:03} 1.0 B/BA/BAR/Foo-Bar-1.24.tar.gz"))
            .collect();
        let text = fixture_with(&more.iter().map(String::as_str).collect::<Vec<_>>());
        let m = manifest_with(|_| {});
        let Error::Merge(problems) = merge_text(&text, &m).unwrap_err() else {
            panic!();
        };
        assert_eq!(problems.len(), MAX_FORGOTTEN + 1, "{problems:?}");
        assert_eq!(
            problems.last().unwrap(),
            "Foo-Bar: and 150 more upstream packages"
        );
    }
}
