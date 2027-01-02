//! The page about configuring CPAN clients. `examples/viceroy/test-clients.py` runs
//! the commands on it, which it finds by the ids of their blocks.

use crate::Prefix;
use crate::home::{address, esc, head};
use crate::manifest::{DEFAULT_NAMESPACE, Manifest};

/// Where CPANPLUS gets everything from by default.
const CPANPLUS_DEFAULT: &str = "http://www.cpan.org";

/// See [`home::render`](crate::home::render) about the URL and the links.
pub fn render(manifest: &Manifest, prefix: &Prefix) -> String {
    let title = manifest.site.title.as_deref().unwrap_or("CPAN Overlay");
    let url = address(manifest, prefix);

    let mut html = head(&format!("Client configuration - {title}"));
    html.push_str(&format!(
        "<p><a href=\"./\">{}</a></p><h1>Client configuration</h1>",
        esc(title)
    ));
    html.push_str(
        "<p>A client has to look modules up in the index of this overlay. If it asks a public \
         service such as MetaCPAN instead, it gets the public releases, without the changes that \
         are made here. The commands below avoid that.</p>",
    );
    if manifest.site.public_url.is_none() {
        html.push_str(
            "<p><strong>This overlay isn't configured with its own address</strong>, so the \
             commands have an example. Replace it with the address of this site.</p>",
        );
    } else if url.starts_with("http://") {
        html.push_str(
            "<p><strong>This overlay has a plain HTTP address.</strong> Nothing protects what you \
             install from being changed on the way, so only use it on a network that you \
             trust.</p>",
        );
    }
    html.push_str(
        "<ul><li><a href=\"#cpanm\">cpanm</a></li><li><a href=\"#upt\">upt</a></li>\
         <li><a href=\"#cpan\">CPAN.pm</a></li><li><a href=\"#carton\">Carton</a></li>\
         <li><a href=\"#cpanplus\">CPANPLUS</a></li>\
         <li><a href=\"#reinstall\">Modules that you already have</a></li>\
         <li><a href=\"#tested\">What was tested</a></li></ul>",
    );

    cpanm(&mut html, &url);
    upt(&mut html, &url, manifest.metacpan.is_some());
    cpan(&mut html, &url);
    carton(&mut html, &url);
    cpanplus(&mut html, &url, &manifest.namespace);

    section(&mut html, "reinstall", "Modules that you already have");
    html.push_str(
        "<p>Clients leave a module alone if its version is current. To replace one that has the \
         same version here, install it again:</p>",
    );
    block(
        &mut html,
        "cpanm-again",
        &format!("cpanm --from {} --reinstall Some::Module", word(&url)),
    );
    html.push_str(
        "<p>upt has <code>--reinstall</code> too. In the shell of CPAN.pm, use \
         <code>force install Some::Module</code>, and with CPANPLUS, \
         <code>cpanp -i --force Some::Module</code>. The last two also install it if its tests \
         fail.</p>",
    );

    section(&mut html, "tested", "What was tested");
    html.push_str(
        "<p>These commands were tested on Linux with cpanm 1.7049, upt 0.1.9, CPAN.pm 2.38, \
         Carton 1.0.35 and CPANPLUS 0.9916. Other versions may differ. Other clients, such as cpm \
         and Carmel, and other systems were not tested. On Windows, variables are set and commands \
         are quoted in another way.</p></body></html>\n",
    );
    html
}

fn cpanm(html: &mut String, url: &str) {
    section(html, "cpanm", "cpanm");
    html.push_str("<p>For one installation:</p>");
    block(
        html,
        "cpanm-once",
        &format!("cpanm --from {} Some::Module", word(url)),
    );
    html.push_str(
        "<p>For all of them, put this in the startup file of your shell. If you have other options \
         in that variable, keep them.</p>",
    );
    block(
        html,
        "cpanm-always",
        &format!("export PERL_CPANM_OPT=\"--from {url}\""),
    );
    html.push_str("<p>To undo that, remove the line, and in a shell that is already open:</p>");
    block(html, "cpanm-undo", "unset PERL_CPANM_OPT");
    html.push_str(
        "<p>Don't use <code>--mirror</code> alone: cpanm then still asks public services where a \
         module is. A <code>--from</code> in <code>PERL_CPANM_OPT</code> also takes precedence \
         over <code>--mirror</code>, but not over another <code>--from</code>.</p>",
    );
}

fn upt(html: &mut String, url: &str, api: bool) {
    let (source, setting, base) = if api {
        let base = format!("{url}/metacpan/v1/");
        ("metacpan", "metacpan-base-url", base)
    } else {
        ("mirror", "mirror-base-url", url.to_string())
    };
    section(html, "upt", "upt");
    html.push_str("<p>For one installation:</p>");
    block(
        html,
        "upt-once",
        &format!(
            "upt cpan install --source {source} --{setting} {} Some::Module",
            word(&base)
        ),
    );
    html.push_str(
        "<p>For all of them, set this in the configuration file. <code>upt --help</code> says where \
         that is.</p>",
    );
    block(
        html,
        "upt-always",
        &format!("[cpan]\nsource = \"{source}\"\n{setting} = \"{base}\""),
    );
    html.push_str("<p>To undo that, remove the two settings.</p>");
    if api {
        html.push_str(
            "<p>This uses the part of the MetaCPAN API that this overlay has, which knows the \
             changes that are made here.</p>",
        );
    }
}

fn cpan(html: &mut String, url: &str) {
    section(html, "cpan", "CPAN.pm");
    html.push_str(
        "<p>Since version 2.29, CPAN.pm ignores the configured mirrors, also those given with \
         <code>cpan -M</code>, and only uses <code>cpan.org</code>, unless \
         <code>pushy_https</code> is off. Start <code>cpan</code>, and first see what you have, \
         so that you can go back to it. An older version warns that it doesn't know \
         <code>pushy_https</code>, and doesn't need it.</p>",
    );
    block(html, "cpan-show", "o conf pushy_https\no conf urllist");
    html.push_str("<p>For this session:</p>");
    let set = format!("o conf pushy_https 0\no conf urllist {url}\n");
    block(
        html,
        "cpan-once",
        &format!("{set}reload index\ninstall Some::Module"),
    );
    html.push_str(
        "<p>CPAN.pm keeps the index for a day, so start the next session with \
         <code>reload index</code>. If <code>auto_commit</code> is on, the settings are saved \
         too.</p><p>For all sessions:</p>",
    );
    block(
        html,
        "cpan-always",
        &format!("{set}o conf commit\nreload index"),
    );
    html.push_str("<p>To undo that, and use <code>cpan.org</code> again:</p>");
    block(
        html,
        "cpan-undo",
        "o conf pushy_https 1\no conf commit\nreload index",
    );
    html.push_str(
        "<p>If <code>pushy_https</code> was off before, or isn't known, set \
         <code>urllist</code> to what it was instead.</p>",
    );
}

fn carton(html: &mut String, url: &str) {
    section(html, "carton", "Carton");
    html.push_str("<p>For one installation, in the directory of the project:</p>");
    block(
        html,
        "carton-once",
        &format!("PERL_CARTON_MIRROR={} carton install", word(url)),
    );
    html.push_str("<p>For all of them, put this in the startup file of your shell:</p>");
    block(
        html,
        "carton-always",
        &format!("export PERL_CARTON_MIRROR={}", word(url)),
    );
    html.push_str("<p>To undo that, remove the line, and in a shell that is already open:</p>");
    block(html, "carton-undo", "unset PERL_CARTON_MIRROR");
    html.push_str(
        "<p>A release that is in <code>cpanfile.snapshot</code> stays as it is. To get the one that \
         this overlay has now, use <code>carton update Some::Module</code>.</p>\
         <p><strong>If Carton can't get an archive from this overlay, it asks public mirrors for \
         it</strong>, over plain HTTP. They then see its name, and if they have an archive with \
         the same path, that one is installed.</p>",
    );
}

fn cpanplus(html: &mut String, url: &str, namespace: &str) {
    section(html, "cpanplus", "CPANPLUS");
    if namespace != DEFAULT_NAMESPACE {
        html.push_str(&format!(
            "<p><strong>CPANPLUS may not find the releases of this overlay.</strong> It skips those \
             of authors that CPAN doesn't list, and here the author is <code>{}</code>.</p>",
            esc(namespace)
        ));
    }
    html.push_str(
        "<p>It has no option for one installation. This replaces the configured mirrors, and gets \
         the index:</p>",
    );
    block(html, "cpanplus-always", &cpanplus_hosts(url));
    html.push_str("<p>Then install as usual:</p>");
    block(html, "cpanplus-install", "cpanp -i Some::Module");
    html.push_str("<p>To undo that, and use the default mirror again:</p>");
    block(html, "cpanplus-undo", &cpanplus_hosts(CPANPLUS_DEFAULT));
}

/// Commands that make this the only mirror.
fn cpanplus_hosts(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("https", url));
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    format!(
        "perl -MCPANPLUS::Backend -e '\n  \
         my $conf = CPANPLUS::Backend->new->configure_object;\n  \
         $conf->set_conf(hosts => [{{scheme => \"{scheme}\", host => \"{host}\", path => \"/{path}\"}}]);\n  \
         $conf->save'\n\
         cpanp 'x --update_source'"
    )
}

fn section(html: &mut String, id: &str, title: &str) {
    html.push_str(&format!("<h2 id=\"{id}\">{}</h2>", esc(title)));
}

/// Something to copy.
fn block(html: &mut String, id: &str, text: &str) {
    html.push_str(&format!("<pre id=\"{id}\">{}</pre>", esc(text)));
}

/// For a shell. [`address`] leaves nothing in a URL that has a meaning in quotes, but
/// the brackets of an IPv6 address are a pattern.
fn word(url: &str) -> String {
    if url.contains(['[', ']']) {
        format!("'{url}'")
    } else {
        url.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn sample() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/manifest.json")).unwrap()
    }

    fn page(change: impl Fn(&mut Value), prefix: &str) -> String {
        let mut v = sample();
        change(&mut v);
        let mut m = Manifest::from_json(&v.to_string()).unwrap();
        let prefix = Prefix::from_setting(Some(prefix)).unwrap();
        prefix.complete(&mut m);
        render(&m, &prefix)
    }

    fn with_url(url: &str) -> String {
        page(|v| v["site"]["public_url"] = url.into(), "")
    }

    fn get<'a>(html: &'a str, id: &str) -> &'a str {
        let (_, rest) = html.split_once(&format!("<pre id=\"{id}\">")).unwrap();
        rest.split_once("</pre>").unwrap().0
    }

    #[test]
    fn commands_have_the_public_url() {
        for (url, prefix, want) in [
            ("https://a.example/", "", "https://a.example"),
            ("https://a.example", "/perl", "https://a.example/perl"),
            ("http://192.168.1.5:8080", "", "http://192.168.1.5:8080"),
        ] {
            let html = page(|v| v["site"]["public_url"] = url.into(), prefix);
            for (id, command) in [
                ("cpanm-once", format!("cpanm --from {want} Some::Module")),
                (
                    "cpanm-always",
                    format!("export PERL_CPANM_OPT=&quot;--from {want}&quot;"),
                ),
                (
                    "carton-once",
                    format!("PERL_CARTON_MIRROR={want} carton install"),
                ),
                (
                    "cpan-always",
                    format!(
                        "o conf pushy_https 0\no conf urllist {want}\no conf commit\nreload index"
                    ),
                ),
            ] {
                assert_eq!(get(&html, id), command);
            }
            assert_eq!(
                html.contains("plain HTTP address"),
                want.starts_with("http:")
            );
            assert!(!html.contains("isn't configured with its own address"));
        }
    }

    #[test]
    fn says_if_the_address_is_an_example() {
        let html = page(|v| v["site"]["public_url"] = Value::Null, "/perl");
        assert!(html.contains("isn't configured with its own address"));
        assert!(get(&html, "cpanm-once").contains("https://this-overlay.example/perl "));
    }

    #[test]
    fn cpanplus_has_the_parts_of_the_url() {
        for (url, parts) in [
            (
                "https://a.example",
                r#"scheme => "https", host => "a.example", path => "/""#,
            ),
            (
                "http://a.example:81/perl/cpan/",
                r#"scheme => "http", host => "a.example:81", path => "/perl/cpan""#,
            ),
        ] {
            let html = with_url(url);
            let want = esc(&format!("hosts => [{{{parts}}}]"));
            assert!(get(&html, "cpanplus-always").contains(&want), "{html}");
        }
        assert!(get(&with_url("https://a.example"), "cpanplus-undo").contains("www.cpan.org"));
    }

    #[test]
    fn cpanplus_needs_a_listed_author() {
        assert!(!page(|_| (), "").contains("may not find the releases"));
        let html = page(
            |v| {
                v["namespace"] = "MYTEAM".into();
                v["distributions"] = json!([]);
            },
            "",
        );
        assert!(html.contains("may not find the releases"));
        assert!(html.contains("<code>MYTEAM</code>"));
    }

    #[test]
    fn upt_uses_the_api_if_there_is_one() {
        let html = with_url("https://a.example");
        assert!(get(&html, "upt-once").contains("--source mirror --mirror-base-url https://a"));
        assert!(!html.contains("/metacpan/v1/"));
        let html = page(
            |v| v["metacpan"] = json!({"backend": v["upstream"]["backend"]}),
            "/perl",
        );
        let base = "https://cpan.example.com/perl/metacpan/v1/";
        assert!(
            get(&html, "upt-once")
                .contains(&format!("--source metacpan --metacpan-base-url {base} "))
        );
        assert_eq!(
            get(&html, "upt-always"),
            format!(
                "[cpan]\nsource = &quot;metacpan&quot;\nmetacpan-base-url = &quot;{base}&quot;"
            )
        );
    }

    /// Nothing in a URL ends a string or a command, in a shell, Perl or TOML.
    #[test]
    fn urls_are_safe_to_paste() {
        let html = with_url("https://a.example/a'b\"c$(d)`e`;f&g|h<i>@j*");
        let url = "https://a.example/a%27b%22c%24%28d%29%60e%60%3Bf%26g%7Ch%3Ci%3E%40j%2A";
        assert_eq!(
            get(&html, "cpanm-once"),
            format!("cpanm --from {url} Some::Module")
        );
        assert!(get(&html, "cpanplus-always").contains(&url["https://a.example".len()..]));
        let html = with_url("http://[::1]:7676");
        assert_eq!(
            get(&html, "cpanm-once"),
            "cpanm --from &#39;http://[::1]:7676&#39; Some::Module"
        );
    }

    #[test]
    fn links_stay_on_the_page_or_go_home() {
        let html = page(|v| v["site"]["title"] = "<b>x".into(), "/perl");
        assert!(!html.contains("<b>"));
        for link in html.split("href=\"").skip(1) {
            let link = link.split('"').next().unwrap();
            match link.strip_prefix('#') {
                Some(id) => assert!(html.contains(&format!("<h2 id=\"{id}\">")), "{id}"),
                None => assert_eq!(link, "./"),
            }
        }
    }
}
