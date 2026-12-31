//! The version that a client asks for: `1.2`, `==1.2` or `>=1.2, <2, !=1.5`.

use std::fmt;

use serde_json::{Value, json};

use crate::release;
use crate::version::Version;

/// Which versions of a module or distribution will do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requirement {
    /// All of them must be met. There is at least one.
    clauses: Vec<Clause>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Clause {
    op: Op,
    version: Version,
    /// As it was given.
    text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Less,
    AtMost,
    Exactly,
    Not,
    AtLeast,
    More,
}

impl Clause {
    fn allows(&self, v: &Version) -> bool {
        match self.op {
            Op::Less => *v < self.version,
            Op::AtMost => *v <= self.version,
            Op::Exactly => *v == self.version,
            Op::Not => *v != self.version,
            Op::AtLeast => *v >= self.version,
            Op::More => *v > self.version,
        }
    }
}

impl Requirement {
    /// Parse the `version` of a query. Like MetaCPAN, `None` if any will do: that is
    /// what an empty one and `0` mean.
    pub fn from_query(text: &str) -> Result<Option<Self>, String> {
        if text.is_empty() || text == "0" {
            return Ok(None);
        }
        // `?version===1.0` arrives without the first `=`.
        let restored = match text.strip_prefix('=') {
            Some(rest) if !rest.starts_with('=') => format!("=={rest}"),
            _ => text.to_string(),
        };
        let clauses = release::clauses(&restored)
            .ok_or_else(|| format!("invalid version {text:?}"))?
            .into_iter()
            .map(|(op, version)| Clause {
                op: match op {
                    "<" => Op::Less,
                    "<=" => Op::AtMost,
                    "==" => Op::Exactly,
                    "!=" => Op::Not,
                    ">" => Op::More,
                    _ => Op::AtLeast,
                },
                version: Version::new(Some(version)),
                text: version.to_string(),
            })
            .collect();
        Ok(Some(Requirement { clauses }))
    }

    pub fn allows(&self, version: &Version) -> bool {
        self.clauses.iter().all(|c| c.allows(version))
    }

    /// Whether this names one version. Then any release that has it will do.
    pub fn is_exact(&self) -> bool {
        self.exact().is_some()
    }

    /// Whether this names a version that it excludes as well, like `==1,<1`.
    pub fn is_contradictory(&self) -> bool {
        self.exact().is_some_and(|c| !self.allows(&c.version))
    }

    /// Clauses with the same meaning, for MetaCPAN: that only understands `==` alone, and
    /// of several with the same operator only considers the last.
    fn reduced(&self) -> Vec<&Clause> {
        if let Some(exact) = self.exact() {
            return vec![exact];
        }
        let of = |ops: [Op; 2]| self.clauses.iter().filter(move |c| ops.contains(&c.op));
        // Of those with the same version, the one that excludes it is stricter.
        let lower = of([Op::AtLeast, Op::More]).max_by_key(|c| (&c.version, c.op == Op::More));
        let upper = of([Op::AtMost, Op::Less]).min_by_key(|c| (&c.version, c.op == Op::AtMost));
        let not = self.clauses.iter().filter(|c| c.op == Op::Not);
        lower.into_iter().chain(upper).chain(not).collect()
    }

    /// The same for a search: what `field` must be, and what it must not be.
    pub(crate) fn filters(&self, field: &str) -> (Vec<Value>, Vec<Value>) {
        let (mut must, mut must_not) = (Vec::new(), Vec::new());
        for c in self.reduced() {
            let version = c.version.numify();
            let range = |op: &str| json!({"range": {field: {op: version}}});
            match c.op {
                Op::Less => must.push(range("lt")),
                Op::AtMost => must.push(range("lte")),
                Op::AtLeast => must.push(range("gte")),
                Op::More => must.push(range("gt")),
                Op::Exactly => must.push(json!({"term": {field: version}})),
                Op::Not => must_not.push(json!({"term": {field: version}})),
            }
        }
        (must, must_not)
    }

    fn exact(&self) -> Option<&Clause> {
        self.clauses.iter().find(|c| c.op == Op::Exactly)
    }
}

/// For MetaCPAN, which has the same syntax.
impl fmt::Display for Requirement {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for (i, c) in self.reduced().into_iter().enumerate() {
            let op = match c.op {
                Op::Less => "<",
                Op::AtMost => "<=",
                Op::Exactly => "==",
                Op::Not => "!=",
                Op::AtLeast => ">=",
                Op::More => ">",
            };
            write!(f, "{}{op}{}", if i > 0 { "," } else { "" }, c.text)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Requirement {
        Requirement::from_query(text).unwrap().unwrap()
    }

    #[test]
    fn allows_what_perl_does() {
        for (text, yes, no) in [
            (
                "1.2",
                &["1.2", "1.20", "v1.200", "2"][..],
                &["1.1", "undef"][..],
            ),
            (">=1.2", &["1.2", "1.2_01"], &["1.1"]),
            (">1.2", &["1.21"], &["1.2", "1.200"]),
            ("<=1.2", &["1.2", "undef", "1.2.10"], &["1.3"]),
            ("<1.2", &["1.1", "0"], &["1.2"]),
            ("!=1.2", &["1.1", "1.3"], &["1.200"]),
            ("==1.2", &["1.2", "1.20"], &["1.21"]),
            (
                "==.1.2",
                &[".1.2", "0.001002", "v0.1.2"],
                &["undef", "0", ".1"],
            ),
            (">=.1.2.3", &["0.001002003", ".1.3"], &["undef", ".1.2"]),
            // As it arrives.
            ("=1.2", &["1.2"], &["1.3"]),
            (">=1.2, <2, !=1.5", &["1.2", "1.99"], &["1.5", "2", "1"]),
            (">= 1.2,< 2", &["1.2"], &["2"]),
            (">=0", &["undef", "3"], &[]),
        ] {
            let r = parse(text);
            for v in yes {
                assert!(r.allows(&Version::new(Some(v))), "{text} {v}");
            }
            for v in no {
                assert!(!r.allows(&Version::new(Some(v))), "{text} {v}");
            }
        }
    }

    #[test]
    fn any_version_and_invalid_ones() {
        for text in ["", "0"] {
            assert_eq!(Requirement::from_query(text), Ok(None));
        }
        for text in [
            "x",
            "=",
            "==",
            "===1.0",
            ">=",
            "=>1",
            "1.0,",
            "1.0 ",
            "1.0-TRIAL",
            "undef",
            "==é",
        ] {
            let err = Requirement::from_query(text).unwrap_err();
            assert!(err.contains("invalid version"), "{text}");
        }
    }

    #[test]
    fn exact_ones() {
        assert!(parse("==1.0").is_exact());
        assert!(parse(">=1.0,==1.5").is_exact());
        assert!(!parse(">=1.0").is_exact());
        assert!(!parse("1.0").is_exact());
        assert!(parse("==1.0,>1.0").is_contradictory());
        assert!(parse("==1.0,==2").is_contradictory());
        assert!(!parse("==1.0,==1.00").is_contradictory());
        assert!(!parse(">=1.0").is_contradictory());
    }

    #[test]
    fn metacpan_gets_the_same_meaning() {
        for (text, want) in [
            ("1.2", ">=1.2"),
            ("=1.2", "==1.2"),
            (">=1.0,==1.5", "==1.5"),
            (">=1.0, >=1.5, >=1.2", ">=1.5"),
            (">=1.5,>1.5", ">1.5"),
            (">1.5,>=1.5", ">1.5"),
            (">=.1.2,>=0", ">=.1.2"),
            ("<=2,<2,<3", "<2"),
            ("<3,<=2", "<=2"),
            (
                "!=1.3, < v2.0.0, 1.1_01, !=1.4",
                ">=1.1_01,<v2.0.0,!=1.3,!=1.4",
            ),
        ] {
            assert_eq!(parse(text).to_string(), want);
        }
        let (must, must_not) = parse(">=1.2,>1,<v2.0.1,!=1.5").filters("v");
        assert_eq!(
            json!([must, must_not]),
            json!([
                [{"range": {"v": {"gte": "1.200"}}}, {"range": {"v": {"lt": "2.000001"}}}],
                [{"term": {"v": "1.500"}}],
            ])
        );
        let (must, must_not) = parse("==.1.2,<3").filters("v");
        assert_eq!(
            json!([must, must_not]),
            json!([[{"term": {"v": "0.001002"}}], []])
        );
    }
}
