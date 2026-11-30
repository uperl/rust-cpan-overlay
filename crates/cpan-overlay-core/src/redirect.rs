//! Bounded server-side redirect following for proxied HTTP backends.
//!
//! The runtime adapter supplies a `send` closure that performs one request;
//! everything that decides *whether* and *where* to follow lives here, so
//! the rules are the same on every runtime and are tested natively.
//!
//! Rules:
//!
//! * Only 301, 302, 303, 307 and 308 are followed. Anything else (including
//!   304 and 300) is the final response.
//! * A backend without a `redirects` policy follows nothing; a redirect is an
//!   error, as before.
//! * At most `max_hops` redirects are followed, and revisiting a URL is a loop.
//! * The method is never changed. Callers only send GET and HEAD, which are
//!   safe to repeat on every status, including 303.
//! * Destinations are resolved relative to the current URL and must not carry
//!   credentials. HTTPS never downgrades to HTTP.
//! * A destination with the backend's own scheme, host and port is the origin
//!   and uses the backend itself. Any other destination must be HTTPS on the
//!   default port, and its host must be listed in `allow`, exactly.
//! * Only [`Target::Origin`] hops may carry origin-specific credentials.

use serde::{Deserialize, Serialize};
use url::Host;
pub use url::Url;

/// Hard ceiling for `max_hops`, whatever the manifest says.
pub const MAX_HOPS_LIMIT: u8 = 10;

fn default_max_hops() -> u8 {
    5
}

/// Per-backend redirect policy (`backends.<name>.redirects`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedirectPolicy {
    /// Maximum number of redirects followed for one request (1..=10).
    #[serde(default = "default_max_hops")]
    pub max_hops: u8,
    /// Hosts other than the origin that redirects may lead to.
    #[serde(default)]
    pub allow: Vec<AllowedHost>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllowedHost {
    /// Exact DNS host name, lowercase, e.g. `release-assets.githubusercontent.com`.
    pub host: String,
    /// Runtime backend to use for this host. Without one, the runtime creates
    /// a TLS backend for the host itself (a Fastly dynamic backend).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
}

impl RedirectPolicy {
    /// Structural problems, for manifest validation.
    pub fn problems(&self) -> Vec<String> {
        let mut p = Vec::new();
        if self.max_hops == 0 || self.max_hops > MAX_HOPS_LIMIT {
            p.push(format!(
                "max_hops must be between 1 and {MAX_HOPS_LIMIT}, not {}",
                self.max_hops
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        for a in &self.allow {
            if !valid_dns_name(&a.host) {
                p.push(format!(
                    "allowed host {:?} must be a lowercase DNS name (no scheme, port, path or IP address)",
                    a.host
                ));
            }
            if !seen.insert(a.host.as_str()) {
                p.push(format!("allowed host {:?} is listed twice", a.host));
            }
        }
        p
    }

    fn allowed(&self, host: &str) -> Option<&AllowedHost> {
        self.allow.iter().find(|a| a.host == host)
    }
}

/// Where a hop is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target<'a> {
    /// The backend's own origin; origin credentials may be attached.
    Origin,
    /// An allowed host with a named runtime backend.
    Static { host: String, backend: &'a str },
    /// An allowed host without a named backend; the runtime connects to
    /// `host:443` over TLS, verifying the certificate for `host` and sending
    /// it as SNI and `Host`.
    Dynamic { host: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hop<'a> {
    pub url: Url,
    pub target: Target<'a>,
}

impl Hop<'_> {
    /// Whether origin-specific credentials may be sent on this hop.
    pub fn is_origin(&self) -> bool {
        self.target == Target::Origin
    }
}

/// What one request returned, as far as redirect handling cares.
pub struct Reply<R> {
    pub status: u16,
    pub location: Option<String>,
    pub response: R,
}

#[derive(Debug)]
pub struct Followed<R> {
    pub response: R,
    pub status: u16,
    /// URL that produced `response`.
    pub url: Url,
    /// Number of redirects followed.
    pub redirects: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum FollowError<E> {
    #[error("request to {url} failed: {error}")]
    Transport { url: String, error: E },
    #[error("{url} redirected but redirects are not enabled for this backend")]
    Disabled { url: String },
    #[error("{url} redirected without a Location header")]
    MissingLocation { url: String },
    #[error("{url} redirected to invalid destination {location:?}: {reason}")]
    InvalidDestination {
        url: String,
        location: String,
        reason: String,
    },
    #[error("redirect loop at {url}")]
    Loop { url: String },
    #[error("more than {max} redirects starting at {start}")]
    TooManyHops { start: String, max: u8 },
}

pub fn is_followed(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Send `start` (which must be on the origin `base`) and follow redirects
/// according to `policy`.
pub fn follow<'p, R, E>(
    base: &Url,
    policy: Option<&'p RedirectPolicy>,
    start: Url,
    mut send: impl FnMut(&Hop<'p>) -> Result<Reply<R>, E>,
) -> Result<Followed<R>, FollowError<E>> {
    let mut hop = Hop {
        url: start.clone(),
        target: Target::Origin,
    };
    let mut visited = vec![strip_fragment(start.clone())];
    let mut redirects = 0usize;
    loop {
        let reply = send(&hop).map_err(|error| FollowError::Transport {
            url: hop.url.to_string(),
            error,
        })?;
        if !is_followed(reply.status) {
            return Ok(Followed {
                response: reply.response,
                status: reply.status,
                url: hop.url,
                redirects,
            });
        }
        let Some(policy) = policy else {
            return Err(FollowError::Disabled {
                url: hop.url.into(),
            });
        };
        let Some(location) = reply.location else {
            return Err(FollowError::MissingLocation {
                url: hop.url.into(),
            });
        };
        drop(reply.response);
        if redirects >= usize::from(policy.max_hops.min(MAX_HOPS_LIMIT)) {
            return Err(FollowError::TooManyHops {
                start: start.into(),
                max: policy.max_hops,
            });
        }
        let next = destination(base, &hop.url, &location, policy).map_err(|reason| {
            FollowError::InvalidDestination {
                url: hop.url.to_string(),
                location: location.clone(),
                reason,
            }
        })?;
        if visited.contains(&next.url) {
            return Err(FollowError::Loop {
                url: next.url.into(),
            });
        }
        visited.push(next.url.clone());
        redirects += 1;
        hop = next;
    }
}

/// Resolve and vet one `Location`.
pub fn destination<'p>(
    base: &Url,
    current: &Url,
    location: &str,
    policy: &'p RedirectPolicy,
) -> Result<Hop<'p>, String> {
    let url = current
        .join(location.trim())
        .map_err(|e| format!("cannot resolve: {e}"))?;
    let url = strip_fragment(url);
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("scheme {:?} is not allowed", url.scheme()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("credentials in URL are not allowed".into());
    }
    if current.scheme() == "https" && url.scheme() != "https" {
        return Err("would downgrade from https to http".into());
    }
    if url.scheme() == base.scheme()
        && url.host() == base.host()
        && url.port_or_known_default() == base.port_or_known_default()
    {
        return Ok(Hop {
            url,
            target: Target::Origin,
        });
    }
    if url.scheme() != "https" {
        return Err("cross-origin redirects must use https".into());
    }
    if url.port().is_some() {
        return Err("cross-origin redirects must use the default port".into());
    }
    let host = match url.host() {
        Some(Host::Domain(h)) => h.to_string(),
        Some(_) => return Err("IP address destinations are not allowed".into()),
        None => return Err("no host".into()),
    };
    let Some(allowed) = policy.allowed(&host) else {
        return Err(format!(
            "host {host:?} is not in the backend's redirect allow list"
        ));
    };
    let target = match &allowed.backend {
        Some(b) => Target::Static { host, backend: b },
        None => Target::Dynamic { host },
    };
    Ok(Hop { url, target })
}

fn strip_fragment(mut url: Url) -> Url {
    url.set_fragment(None);
    url
}

fn valid_dns_name(s: &str) -> bool {
    if s.is_empty() || s.len() > 253 || !s.contains('.') {
        return false;
    }
    let labels: Vec<&str> = s.split('.').collect();
    // A numeric final label means an IPv4 address (or nonsense).
    if labels
        .last()
        .is_some_and(|l| l.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    labels.iter().all(|l| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const GH: &str = "https://github.com/o/r/releases/download/t/A-1.tar.gz";
    const ASSET: &str = "https://release-assets.githubusercontent.com/x/1?sig=abc";
    const OBJ: &str = "https://objects.example.net/a/1";

    fn base() -> Url {
        Url::parse("https://github.com").unwrap()
    }

    fn policy(max_hops: u8) -> RedirectPolicy {
        RedirectPolicy {
            max_hops,
            allow: vec![
                AllowedHost {
                    host: "release-assets.githubusercontent.com".into(),
                    backend: None,
                },
                AllowedHost {
                    host: "objects.example.net".into(),
                    backend: Some("objects".into()),
                },
            ],
        }
    }

    /// Fake origin: URL -> (status, Location). Records every hop sent.
    struct Fake {
        routes: HashMap<String, (u16, Option<String>)>,
        sent: Vec<(String, Target<'static>)>,
    }

    impl Fake {
        fn new(routes: &[(&str, u16, Option<&str>)]) -> Self {
            Fake {
                routes: routes
                    .iter()
                    .map(|(u, s, l)| (u.to_string(), (*s, l.map(str::to_string))))
                    .collect(),
                sent: Vec::new(),
            }
        }

        fn run(
            &mut self,
            policy: Option<&'static RedirectPolicy>,
            start: &str,
        ) -> Result<Followed<String>, FollowError<String>> {
            follow(&base(), policy, Url::parse(start).unwrap(), |hop| {
                self.sent.push((hop.url.to_string(), hop.target.clone()));
                let (status, location) = self
                    .routes
                    .get(hop.url.as_str())
                    .cloned()
                    .ok_or_else(|| format!("no route for {}", hop.url))?;
                Ok(Reply {
                    status,
                    location,
                    response: format!("body of {}", hop.url),
                })
            })
        }
    }

    fn leak(p: RedirectPolicy) -> &'static RedirectPolicy {
        Box::leak(Box::new(p))
    }

    #[test]
    fn multi_hop_across_hosts() {
        let p = leak(policy(5));
        let mut f = Fake::new(&[
            (GH, 302, Some(ASSET)),
            (ASSET, 307, Some(OBJ)),
            (OBJ, 200, None),
        ]);
        let got = f.run(Some(p), GH).unwrap();
        assert_eq!(got.status, 200);
        assert_eq!(got.redirects, 2);
        assert_eq!(got.url.as_str(), OBJ);
        assert_eq!(got.response, format!("body of {OBJ}"));
        let targets: Vec<_> = f.sent.iter().map(|(_, t)| t.clone()).collect();
        assert_eq!(
            targets,
            vec![
                Target::Origin,
                Target::Dynamic {
                    host: "release-assets.githubusercontent.com".into()
                },
                Target::Static {
                    host: "objects.example.net".into(),
                    backend: "objects"
                },
            ]
        );
    }

    #[test]
    fn relative_and_back_to_origin_is_origin() {
        let p = leak(policy(5));
        let mut f = Fake::new(&[
            (GH, 301, Some("/o/r/moved")),
            ("https://github.com/o/r/moved", 302, Some(ASSET)),
            (ASSET, 302, Some("https://github.com/o/r/final#frag")),
            ("https://github.com/o/r/final", 200, None),
        ]);
        let got = f.run(Some(p), GH).unwrap();
        assert_eq!(got.redirects, 3);
        let origin: Vec<bool> = f.sent.iter().map(|(_, t)| *t == Target::Origin).collect();
        assert_eq!(origin, vec![true, true, false, true]);
    }

    #[test]
    fn non_followed_statuses_are_final() {
        let p = leak(policy(5));
        for status in [200, 206, 300, 304, 404, 500] {
            let mut f = Fake::new(&[(GH, status, Some(ASSET))]);
            let got = f.run(Some(p), GH).unwrap();
            assert_eq!((got.status, got.redirects), (status, 0));
            assert_eq!(f.sent.len(), 1);
        }
    }

    #[test]
    fn disabled_without_policy() {
        let mut f = Fake::new(&[(GH, 302, Some(ASSET)), (ASSET, 200, None)]);
        assert!(matches!(f.run(None, GH), Err(FollowError::Disabled { .. })));
        assert_eq!(f.sent.len(), 1);
    }

    #[test]
    fn invalid_destinations() {
        let p = leak(policy(5));
        for (location, why) in [
            (
                "https://evil.example.com/x",
                "not in the backend's redirect allow list",
            ),
            ("http://release-assets.githubusercontent.com/x", "downgrade"),
            ("http://github.com/x", "downgrade"),
            (
                "https://release-assets.githubusercontent.com:8443/x",
                "default port",
            ),
            (
                "https://user:pw@release-assets.githubusercontent.com/x",
                "credentials",
            ),
            ("https://1.2.3.4/x", "IP address"),
            ("https://[::1]/x", "IP address"),
            ("ftp://release-assets.githubusercontent.com/x", "scheme"),
            ("file:///etc/passwd", "scheme"),
            ("https://", "cannot resolve"),
            (
                "https://sub.release-assets.githubusercontent.com/x",
                "allow list",
            ),
            ("https://github.com.evil.example/x", "allow list"),
        ] {
            let mut f = Fake::new(&[(GH, 302, Some(location))]);
            match f.run(Some(p), GH) {
                Err(FollowError::InvalidDestination { reason, .. }) => {
                    assert!(reason.contains(why), "{location}: {reason}")
                }
                other => panic!("{location}: {other:?}"),
            }
            assert_eq!(f.sent.len(), 1, "{location} must not be requested");
        }

        let mut f = Fake::new(&[(GH, 302, None)]);
        assert!(matches!(
            f.run(Some(p), GH),
            Err(FollowError::MissingLocation { .. })
        ));
    }

    #[test]
    fn http_origin_may_upgrade_but_not_downgrade() {
        let base = Url::parse("http://mirror.lan:8080").unwrap();
        let p = policy(5);
        let cur = Url::parse("http://mirror.lan:8080/a").unwrap();
        assert_eq!(
            destination(&base, &cur, "/b", &p).unwrap().target,
            Target::Origin
        );
        assert!(destination(&base, &cur, ASSET, &p).is_ok());
        // Same host on another port is not the origin.
        assert!(destination(&base, &cur, "http://mirror.lan:9090/b", &p).is_err());
        let https = Url::parse(ASSET).unwrap();
        assert!(destination(&base, &https, "http://mirror.lan:8080/b", &p).is_err());
    }

    #[test]
    fn loops() {
        let p = leak(policy(10));
        let mut f = Fake::new(&[(GH, 302, Some(GH))]);
        assert!(matches!(f.run(Some(p), GH), Err(FollowError::Loop { .. })));
        assert_eq!(f.sent.len(), 1);

        let mut f = Fake::new(&[
            (GH, 302, Some(ASSET)),
            (ASSET, 302, Some(OBJ)),
            (OBJ, 302, Some(GH)),
        ]);
        assert!(matches!(f.run(Some(p), GH), Err(FollowError::Loop { .. })));
        assert_eq!(f.sent.len(), 3);

        // A fragment does not make a new URL.
        let mut f = Fake::new(&[(GH, 302, Some(&format!("{GH}#again")))]);
        assert!(matches!(f.run(Some(p), GH), Err(FollowError::Loop { .. })));
    }

    #[test]
    fn hop_limit() {
        let chain: Vec<String> = (0..5)
            .map(|i| format!("https://github.com/hop/{i}"))
            .collect();
        let mut routes: Vec<(&str, u16, Option<&str>)> = chain
            .windows(2)
            .map(|w| (w[0].as_str(), 302, Some(w[1].as_str())))
            .collect();
        routes.push((chain[4].as_str(), 200, None));

        // 4 redirects with max_hops 4: fine.
        let mut f = Fake::new(&routes);
        assert_eq!(
            f.run(Some(leak(policy(4))), &chain[0]).unwrap().redirects,
            4
        );

        // ...but not with max_hops 3, and the 5th URL is never requested.
        let mut f = Fake::new(&routes);
        assert!(matches!(
            f.run(Some(leak(policy(3))), &chain[0]),
            Err(FollowError::TooManyHops { max: 3, .. })
        ));
        assert_eq!(f.sent.len(), 4);
    }

    #[test]
    fn transport_errors_name_the_hop() {
        let p = leak(policy(5));
        let mut f = Fake::new(&[(GH, 302, Some(ASSET))]);
        match f.run(Some(p), GH) {
            Err(FollowError::Transport { url, .. }) => assert_eq!(url, ASSET),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn policy_problems() {
        let mut p = policy(0);
        p.allow.push(AllowedHost {
            host: "objects.example.net".into(),
            backend: None,
        });
        for host in [
            "https://x.com",
            "X.com",
            "x.com:443",
            "1.2.3.4",
            "localhost",
            "x.com/a",
            "-a.com",
        ] {
            p.allow.push(AllowedHost {
                host: host.into(),
                backend: None,
            });
        }
        let problems = p.problems();
        assert!(problems[0].contains("max_hops"));
        assert!(problems.iter().any(|m| m.contains("listed twice")));
        assert_eq!(
            problems.iter().filter(|m| m.contains("DNS name")).count(),
            7,
            "{problems:#?}"
        );
        assert!(policy(5).problems().is_empty());
        assert!(policy(11).problems()[0].contains("max_hops"));
    }
}
