//! Minimal homepage. The full website and API are milestone 3; this page
//! only has to make clear that this is an overlay and how to use it.

use std::collections::BTreeMap;

use crate::Prefix;
use crate::index::{SuppressedPackages, package_order};
use crate::manifest::{Entry, Manifest};

const REPO_URL: &str = "https://github.com/uperl/rust-cpan-overlay";

/// Shows and hides the details of a distribution. Without scripts they are all shown,
/// and there are no buttons.
const SCRIPT: &str = "<script>document.addEventListener('click',e=>{\
    const b=e.target.closest('button[aria-controls]');if(!b)return;\
    const open=b.getAttribute('aria-expanded')!=='true';\
    b.setAttribute('aria-expanded',open);b.closest('tr').classList.toggle('open',open)})</script>";

/// `suppressed` is from the merge that made the current index, if that is known.
/// `site.public_url` has the `prefix` already; see [`Prefix::complete`]. Links are
/// relative to the page, whose URL ends with a slash, because a proxy can have the
/// overlay at another path than `prefix`.
pub fn render(
    manifest: &Manifest,
    prefix: &Prefix,
    suppressed: Option<&SuppressedPackages>,
) -> String {
    let title = manifest.site.title.as_deref().unwrap_or("CPAN Overlay");
    let url = address(manifest, prefix);

    let mut html = head(title);
    html.push_str(&format!("<h1>{}</h1>", esc(title)));
    if let Some(desc) = &manifest.site.description {
        html.push_str(&format!("<p>{}</p>", esc(desc)));
    }
    html.push_str(
        "<p><strong>This is a CPAN overlay, not CPAN itself.</strong> It serves the public CPAN \
         index with the explicit amendments listed below; everything else comes from upstream.</p>",
    );

    html.push_str("<h2>Use it</h2><pre>");
    html.push_str(&esc(&format!("cpanm --from {} Some::Module", word(&url))));
    html.push_str(
        "</pre><p><a href=\"configure\">How to configure cpanm, upt, CPAN.pm, Carton and \
         CPANPLUS</a>, for one installation or for all of them.</p>",
    );

    if !manifest.distributions.is_empty() {
        html.push_str(
            "<h2>Distributions</h2><table><thead><tr><th scope=\"col\">Distribution</th>\
             <th scope=\"col\">Version</th><th scope=\"col\">Download</th>\
             <th scope=\"col\">Replaces</th></tr></thead>",
        );
        let mut entries: Vec<_> = manifest.distributions.iter().collect();
        entries.sort_by_cached_key(|e| e.name().to_ascii_lowercase());
        for e in entries {
            html.push_str(&row(e, suppressed));
        }
        html.push_str("</table>");
        html.push_str(SCRIPT);
    }
    html.push_str(&format!(
        "<footer><p><small>Powered by <a href=\"{REPO_URL}\">CPAN Overlay</a> {}</small></p></footer>\
         </body></html>\n",
        crate::VERSION
    ));
    html
}

/// The address of the overlay for clients, without a slash at the end. It is as it was
/// configured, so commands have to quote it; see [`word`].
pub(crate) fn address(manifest: &Manifest, prefix: &Prefix) -> String {
    match &manifest.site.public_url {
        Some(url) => url.trim_end_matches('/').to_string(),
        None => format!("https://this-overlay.example{prefix}"),
    }
}

/// Text as one word of a command, for a shell and also for the one of CPAN.pm.
pub(crate) fn word(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "-._~:/%+=,@".contains(c))
    {
        s.to_string()
    } else {
        quoted(s)
    }
}

/// The same, always with quotes.
pub(crate) fn quoted(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// A page up to the start of its body. Like all links, the one to the icon is relative.
pub(crate) fn head(title: &str) -> String {
    let mut html = String::new();
    html.push_str("<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">");
    html.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">");
    html.push_str(&format!("<title>{}</title>", esc(title)));
    html.push_str("<link rel=\"icon\" href=\"favicon.ico\">");
    html.push_str(
        "<style>body{font-family:system-ui,sans-serif;max-width:50rem;margin:2rem auto;padding:0 1rem;line-height:1.5}\
         code,pre{background:#f3f3f3;padding:.1rem .3rem}pre{padding:.6rem;overflow-x:auto}\
         table{border-collapse:collapse;width:100%}th,td{text-align:left;vertical-align:top;padding:.3rem .6rem .3rem 0}\
         td:nth-child(3),td[colspan]{overflow-wrap:anywhere}@media (max-width:30rem){table{font-size:.85rem}}\
         tbody{border-top:1px solid #8886}td ul,td p{margin:0}td ul{padding-left:1.2rem}\
         button{display:none}.js button{display:block;position:absolute;left:0;top:.3rem;width:1.5rem;height:1.5em;\
         padding:0;border:0;background:none;color:inherit;font:inherit;cursor:pointer}\
         .js th:first-child,.js tr:not(.details)>td:first-child{position:relative;padding-left:1.6rem}\
         button span{display:inline-block}button[aria-expanded=false] span{transform:rotate(-90deg)}\
         .js .details>td{padding-left:1.6rem}.js tr:not(.open)+.details{display:none}\
         @media (prefers-color-scheme:dark){body{background:#111;color:#ddd}code,pre{background:#222}\
         a:link{color:#8ab4f8}a:visited{color:#c58af9}}</style>\
         <script>document.documentElement.className='js'</script>",
    );
    html.push_str("</head><body>");
    html
}

/// One distribution: a `tbody` holding its row and, below it, a full-width row
/// with its details, which the button in the first one shows and hides.
fn row(entry: &Entry, suppressed: Option<&SuppressedPackages>) -> String {
    let (version, download, upstream, summary, packages) = match entry {
        Entry::Release(d) => {
            let href = esc(&format!("authors/id/{}", d.path));
            let download = format!(
                "<a href=\"{href}\">{}</a> (<a href=\"{href}.sha256\" title=\"{}\">SHA-256</a>)",
                esc(d.file_name()),
                esc(&d.sha256)
            );
            let patches: String = d
                .patches
                .iter()
                .map(|p| format!("<li>{}</li>", esc(&p.summary)))
                .collect();
            let summary = if patches.is_empty() {
                patches
            } else {
                format!("<ul>{patches}</ul>")
            };
            let packages = package_list("Provided packages", &d.provides);
            (esc(&d.version), download, &d.upstream, summary, packages)
        }
        Entry::Suppressed(s) => (
            "Suppressed".to_string(),
            "&mdash;".to_string(),
            &s.upstream,
            format!("<p>{}</p>", esc(&s.rationale)),
            match suppressed.and_then(|all| all.get(&s.name)) {
                Some(p) if p.is_empty() => {
                    "<p>Upstream indexes no packages of this distribution.</p>".to_string()
                }
                Some(p) => package_list("Suppressed upstream packages", p),
                None => {
                    "<p>The list of suppressed packages is not available right now.</p>".to_string()
                }
            },
        ),
    };
    let replaces = upstream.as_ref().map_or("&mdash;".to_string(), |u| {
        format!(
            "<a href=\"{}\">{}</a>",
            esc(&format!("authors/id/{}", u.path)),
            esc(&u.version)
        )
    });
    // The name stays plain text; it will link to a details page.
    let name = esc(entry.name());
    format!(
        "<tbody><tr><td><button type=\"button\" aria-expanded=\"false\" aria-controls=\"dist-{name}\" \
         aria-label=\"Details of {name}\"><span aria-hidden=\"true\">&#9662;</span></button>{name}</td>\
         <td>{version}</td><td>{download}</td><td>{replaces}</td></tr>\
         <tr class=\"details\" id=\"dist-{name}\"><td colspan=\"4\">{summary}{packages}</td></tr></tbody>"
    )
}

/// Packages with their own versions, in the order of the index.
fn package_list(title: &str, packages: &BTreeMap<String, Option<String>>) -> String {
    let mut packages: Vec<_> = packages.iter().collect();
    packages.sort_by(|(a, _), (b, _)| package_order(a, b));
    let items: String = packages
        .iter()
        .map(|(name, version)| {
            format!(
                "<li><code>{}</code> {}</li>",
                esc(name),
                esc(version.as_deref().unwrap_or("undef"))
            )
        })
        .collect();
    format!("<p>{title}:</p><ul>{items}</ul>")
}

pub(crate) fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redirect::Url;
    use serde_json::{Value, json};

    fn sample() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/manifest.json")).unwrap()
    }

    fn page(v: &Value, suppressed: Option<&SuppressedPackages>) -> String {
        let manifest = Manifest::from_json(&v.to_string()).unwrap();
        render(&manifest, &Prefix::default(), suppressed)
    }

    /// Whatever the path in the public URL is, and also if it isn't the prefix.
    #[test]
    fn links_are_below_the_public_url() {
        for (prefix, public_url, address) in [
            ("", "https://a.example", "https://a.example"),
            (
                "",
                "https://a.example/perl/cpan",
                "https://a.example/perl/cpan",
            ),
            (
                "/myprefix",
                "https://a.example/",
                "https://a.example/myprefix",
            ),
            (
                "/myprefix",
                "https://a.example/perl/cpan",
                "https://a.example/perl/cpan",
            ),
        ] {
            let prefix = Prefix::from_setting(Some(prefix)).unwrap();
            let mut m = Manifest::from_json(&sample().to_string()).unwrap();
            m.site.public_url = Some(public_url.into());
            prefix.complete(&mut m);
            let html = render(&m, &prefix, None);
            assert!(html.contains(&format!("cpanm --from {address} Some::Module")));
            let page = Url::parse(&format!("{address}/")).unwrap();
            let links: Vec<String> = html
                .split("href=\"")
                .skip(1)
                .map(|l| page.join(l.split('"').next().unwrap()).unwrap().into())
                .collect();
            // An archive, its checksum, and the release that another one replaces.
            for path in [
                "L/LO/LOCAL/Personal-Tools-0.01.tar.gz",
                "L/LO/LOCAL/Personal-Tools-0.01.tar.gz.sha256",
                "A/AU/AUTHOR/Foo-Bar-1.24.tar.gz",
            ] {
                let want = format!("{address}/authors/id/{path}");
                assert!(links.contains(&want), "{want} not in {links:?}");
            }
            let elsewhere = |l: &&String| !l.starts_with(&format!("{address}/authors/id/"));
            assert_eq!(
                links.iter().filter(elsewhere).collect::<Vec<_>>(),
                [
                    &format!("{address}/favicon.ico"),
                    &format!("{address}/configure"),
                    &REPO_URL.to_string()
                ]
            );
        }
        let prefix = Prefix::from_setting(Some("/perl/cpan")).unwrap();
        let mut m = Manifest::from_json(&sample().to_string()).unwrap();
        m.site.public_url = None;
        let html = render(&m, &prefix, None);
        assert!(html.contains("https://this-overlay.example/perl/cpan Some::Module"));
    }

    #[test]
    fn the_command_has_a_quoted_address() {
        for (url, want) in [
            ("http://[::1]:7676", "&#39;http://[::1]:7676&#39;"),
            ("https://a.example/b;c", "&#39;https://a.example/b;c&#39;"),
            ("https://a.example/@b", "https://a.example/@b"),
        ] {
            let mut v = sample();
            v["site"]["public_url"] = url.into();
            let html = page(&v, None);
            assert!(html.contains(&format!("<pre>cpanm --from {want} Some::Module</pre>")));
        }
    }

    /// The row of the distribution `name`, and the one with its details.
    fn rows<'a>(html: &'a str, name: &str) -> (&'a str, &'a str) {
        let body = html
            .split("<tbody>")
            .find(|b| b.contains(&format!("</button>{name}</td>")))
            .unwrap();
        body.split_once("</tr>").unwrap()
    }

    #[test]
    fn escapes_metadata() {
        let mut v = sample();
        v["site"]["title"] = "<script>x</script>".into();
        let html = page(&v, None);
        assert!(!html.contains("<script>x"));
        assert!(html.contains("&lt;script&gt;x"));
        assert!(html.contains("cpanm --from https://cpan.example.com Some::Module"));
        assert!(html.contains("href=\"https://github.com/uperl/rust-cpan-overlay\""));
    }

    #[test]
    fn rows_have_links_and_no_details() {
        let html = page(&sample(), None);
        let (foo, _) = rows(&html, "Foo-Bar");
        // The patched release links to what it replaces; the personal one has nothing to.
        assert!(
            foo.ends_with(
                "<td><a href=\"authors/id/A/AU/AUTHOR/Foo-Bar-1.24.tar.gz\">1.24</a></td>"
            )
        );
        assert!(
            !foo.contains("Fix Perl") && !foo.contains("Foo::Bar"),
            "{foo}"
        );
        let (personal, _) = rows(&html, "Personal-Tools");
        assert!(personal.contains(
            "<a href=\"authors/id/L/LO/LOCAL/Personal-Tools-0.01.tar.gz\">Personal-Tools-0.01.tar.gz</a>"
        ));
        assert!(
            personal.contains("href=\"authors/id/L/LO/LOCAL/Personal-Tools-0.01.tar.gz.sha256\"")
        );
        assert!(personal.ends_with("SHA-256</a>)</td><td>&mdash;</td>"));
    }

    #[test]
    fn each_row_has_its_own_collapsed_button() {
        let html = page(&sample(), None);
        for name in ["Foo-Bar", "Personal-Tools"] {
            let (row, details) = rows(&html, name);
            assert!(row.starts_with(&format!(
                "<tr><td><button type=\"button\" aria-expanded=\"false\" \
                 aria-controls=\"dist-{name}\" aria-label=\"Details of {name}\">"
            )));
            // No link is in the button.
            assert!(row.find("</button>").unwrap() < row.find("<a ").unwrap());
            assert!(details.starts_with(&format!(
                "<tr class=\"details\" id=\"dist-{name}\"><td colspan=\"4\">"
            )));
            assert_eq!(html.matches(&format!("id=\"dist-{name}\"")).count(), 1);
        }
    }

    #[test]
    fn details_list_packages_with_their_own_versions() {
        let mut v = sample();
        v["distributions"][0]["provides"] =
            json!({"Foo::b": "0.5", "Foo::Bar": "1.24.1", "Foo::C": null});
        let html = page(&v, None);
        let (_, foo) = rows(&html, "Foo-Bar");
        assert!(
            foo.contains(
                "<ul><li>Fix Perl 5.42 compatibility</li></ul><p>Provided packages:</p><ul>\
             <li><code>Foo::b</code> 0.5</li><li><code>Foo::Bar</code> 1.24.1</li>\
             <li><code>Foo::C</code> undef</li></ul></td>"
            ),
            "{foo}"
        );
        // There is no summary for this one.
        let (_, personal) = rows(&html, "Personal-Tools");
        assert!(
            personal.contains(
                "<td colspan=\"4\"><p>Provided packages:</p><ul>\
             <li><code>Personal::Tools</code> 0.01</li></ul></td>"
            ),
            "{personal}"
        );
    }

    #[test]
    fn suppressed_rows() {
        let mut v = sample();
        v["distributions"] = json!([
            {"name": "Foo-Bar", "kind": "suppressed", "rationale": "Eats <files>",
             "upstream": {"path": "A/AU/AUTHOR/Foo-Bar-1.24.tar.gz", "version": "1.24"}},
            {"name": "Baz", "kind": "suppressed", "rationale": "Deprecated"}
        ]);
        let html = page(&v, None);
        assert!(!html.contains("SHA-256"));
        let (foo, details) = rows(&html, "Foo-Bar");
        assert!(foo.ends_with(
            "<td>Suppressed</td><td>&mdash;</td>\
             <td><a href=\"authors/id/A/AU/AUTHOR/Foo-Bar-1.24.tar.gz\">1.24</a></td>"
        ));
        assert!(details.contains(
            "<p>Eats &lt;files&gt;</p><p>The list of suppressed packages is not available"
        ));
        let (baz, _) = rows(&html, "Baz");
        assert!(baz.ends_with("<td>Suppressed</td><td>&mdash;</td><td>&mdash;</td>"));
        assert!(html.find("Baz").unwrap() < html.find("Foo-Bar").unwrap());

        let packages = BTreeMap::from([
            ("Foo::Bar".to_string(), Some("1.24".to_string())),
            ("Foo::Bar::Util".to_string(), None),
        ]);
        let known = BTreeMap::from([
            ("Foo-Bar".to_string(), packages),
            ("Baz".to_string(), BTreeMap::new()),
        ]);
        let html = page(&v, Some(&known));
        assert!(rows(&html, "Foo-Bar").1.contains(
            "<p>Suppressed upstream packages:</p><ul><li><code>Foo::Bar</code> 1.24</li>\
             <li><code>Foo::Bar::Util</code> undef</li></ul>"
        ));
        assert!(
            rows(&html, "Baz")
                .1
                .contains("Upstream indexes no packages")
        );
    }
}
