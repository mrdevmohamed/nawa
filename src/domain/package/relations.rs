//! Package relations contract 1, carried by archive metadata and signed index 5.
//! One candidate per package is already selected by source/version policy; this
//! module defines comparisons, not another dependency resolver.

use super::identity::{valid_name, valid_version};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Requirement {
    pub(crate) name: String,
    pub(crate) comparison: Option<(String, String)>,
}

impl Requirement {
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        let split = raw.find(['<', '>', '=', '!']);
        let (name, comparison) = match split {
            None => (raw, None),
            Some(at) => {
                let rest = &raw[at..];
                let operator = [">=", "<=", "!=", "=", ">", "<"]
                    .into_iter()
                    .find(|op| rest.starts_with(op))
                    .ok_or_else(|| format!("invalid package requirement {raw:?}"))?;
                let version = rest[operator.len()..].trim();
                let (base, rel) = version.rsplit_once('-').ok_or_else(|| {
                    format!("requirement {raw:?} needs an exact version-rel boundary")
                })?;
                if !valid_version(base) || rel.parse::<u32>().ok().filter(|r| *r > 0).is_none() {
                    return Err(format!("invalid version-rel in requirement {raw:?}"));
                }
                (
                    raw[..at].trim(),
                    Some((operator.to_string(), version.to_string())),
                )
            }
        };
        if !valid_name(name) {
            return Err(format!("invalid package name in requirement {raw:?}"));
        }
        Ok(Self {
            name: name.to_string(),
            comparison,
        })
    }

    pub(crate) fn canonical(&self) -> String {
        match &self.comparison {
            None => self.name.clone(),
            Some((op, v)) => format!("{}{op}{v}", self.name),
        }
    }

    pub(crate) fn matches(&self, version: &str) -> bool {
        let Some((operator, wanted)) = &self.comparison else {
            return true;
        };
        let order = super::version::vercmp(version, wanted);
        match operator.as_str() {
            "=" => order == Ordering::Equal,
            "!=" => order != Ordering::Equal,
            ">" => order == Ordering::Greater,
            "<" => order == Ordering::Less,
            ">=" => order != Ordering::Less,
            "<=" => order != Ordering::Greater,
            _ => false,
        }
    }
}

pub(crate) fn normalize_requirements(
    values: &[String],
    field: &str,
) -> Result<Vec<String>, String> {
    let mut result = Vec::new();
    for raw in values {
        let value = Requirement::parse(raw)?.canonical();
        if result.contains(&value) {
            return Err(format!(
                "{field} declares {value:?} twice after normalization"
            ));
        }
        result.push(value);
    }
    Ok(result)
}

pub(crate) fn depends_on(raw: &str, name: &str) -> bool {
    Requirement::parse(raw).is_ok_and(|requirement| requirement.name == name)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PackageRelations {
    pub(crate) schema: u32,
    /// Both fields are required. Missing is never an empty declaration.
    pub(crate) conflicts: Vec<String>,
    pub(crate) replaces: Vec<String>,
}

impl PackageRelations {
    pub(crate) fn normalized(&self) -> Result<Self, String> {
        if self.schema != 1 {
            return Err(format!(
                "unsupported package relations schema {}",
                self.schema
            ));
        }
        Ok(Self {
            schema: 1,
            conflicts: normalize_requirements(&self.conflicts, "conflicts")?,
            replaces: normalize_requirements(&self.replaces, "replaces")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn requirement_comparison_uses_the_shared_version_order() {
        for (raw, have, expected) in [
            ("lib >= 2.0-2", "2.0-1", false),
            ("lib<2.0-1", "1.9-9", true),
            ("lib!=2-1", "2-1", false),
            ("lib=2-1", "2-1", true),
            ("lib", "9-1", true),
        ] {
            assert_eq!(
                Requirement::parse(raw).unwrap().matches(have),
                expected,
                "{raw}"
            );
        }
        assert_eq!(
            Requirement::parse(" lib >= 2-1 ").unwrap().canonical(),
            "lib>=2-1"
        );
    }
    #[test]
    fn malformed_or_ambiguous_relations_are_rejected() {
        for raw in [
            "",
            "../lib",
            "lib||other",
            "lib>=1",
            "lib==1-1",
            "lib!1-1",
            "lib>=1-0",
            "lib>=1-1,other",
            "lib=1-1 <2-1",
        ] {
            assert!(Requirement::parse(raw).is_err(), "{raw}");
        }
        assert!(
            normalize_requirements(&["lib >= 1-1".into(), "lib>=1-1".into()], "rundeps").is_err()
        );
        assert!(toml::from_str::<PackageRelations>("schema=1\nconflicts=[]").is_err());
    }

    #[test]
    fn every_operator_at_the_boundary() {
        // at exactly the wanted version only =, >= and <= hold
        for (op, at_equal) in [
            ("=", true),
            ("!=", false),
            (">", false),
            ("<", false),
            (">=", true),
            ("<=", true),
        ] {
            let req = Requirement::parse(&format!("lib{op}2-1")).unwrap();
            assert_eq!(req.matches("2-1"), at_equal, "lib{op}2-1 vs 2-1");
        }
        // one release either side flips the strict operators
        assert!(Requirement::parse("lib>2-1").unwrap().matches("2-2"));
        assert!(!Requirement::parse("lib>2-1").unwrap().matches("2-0"));
        assert!(Requirement::parse("lib<2-1").unwrap().matches("2-0"));
        assert!(Requirement::parse("lib!=2-1").unwrap().matches("2-2"));
        assert!(!Requirement::parse("lib>=2-1").unwrap().matches("1-99"));
        assert!(!Requirement::parse("lib<=2-1").unwrap().matches("3-1"));
    }

    #[test]
    fn epoch_and_leading_zero_release_in_requirements() {
        let req = Requirement::parse("lib>=1:2.0-01").unwrap();
        assert_eq!(req.canonical(), "lib>=1:2.0-01");
        assert!(req.matches("1:2.0-1"), "rel 01 is rel 1");
        assert!(req.matches("1:2.0-2"));
        assert!(!req.matches("2.0-99"), "no epoch loses to epoch 1");
        assert!(Requirement::parse("lib=1-01").unwrap().matches("1-1"));
    }

    #[test]
    fn package_name_boundaries() {
        assert!(Requirement::parse(&"a".repeat(128)).is_ok());
        assert!(Requirement::parse(&"a".repeat(129)).is_err());
        for ok in ["libstdc++", "Lib-1.2_x", "7zip"] {
            assert!(Requirement::parse(ok).is_ok(), "{ok}");
        }
        for bad in ["+lib", "-lib", ".lib", "lib foo", "lib/foo", "lib:foo"] {
            assert!(Requirement::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn version_rel_boundaries() {
        // the release must fit a u32 and be positive
        assert!(Requirement::parse("lib>=1-4294967295").is_ok());
        assert!(Requirement::parse("lib>=1-4294967296").is_err());
        for bad in ["lib>=", "lib>=-1", "lib>=1-", "lib>=.1-1", "lib>=-"] {
            assert!(Requirement::parse(bad).is_err(), "{bad}");
        }
        assert!(Requirement::parse("lib>=1~rc1-1").is_ok());
        let long = format!("lib>={}-1", "1".repeat(129));
        assert!(Requirement::parse(&long).is_err(), "version over 128 chars");
    }

    #[test]
    fn normalize_preserves_order_and_relations_schema_is_checked() {
        // distinct constraints on one name coexist, in declaration order
        assert_eq!(
            normalize_requirements(&["lib>=1-1".into(), "lib<3-1".into()], "rundeps").unwrap(),
            vec!["lib>=1-1".to_string(), "lib<3-1".to_string()]
        );
        let dup = normalize_requirements(&["lib".into(), " lib ".into()], "conflicts")
            .unwrap_err();
        assert!(dup.contains("conflicts"), "{dup}");
        for schema in [0, 2] {
            let rel = PackageRelations {
                schema,
                conflicts: vec![],
                replaces: vec![],
            };
            assert!(rel.normalized().is_err(), "schema {schema}");
        }
        let rel = PackageRelations {
            schema: 1,
            conflicts: vec![" old < 2-1 ".into()],
            replaces: vec!["old".into()],
        }
        .normalized()
        .unwrap();
        assert_eq!(rel.conflicts, vec!["old<2-1".to_string()]);
        assert_eq!(rel.replaces, vec!["old".to_string()]);
    }

    #[test]
    fn depends_on_matches_the_exact_name_only() {
        assert!(depends_on("lib>=1-1", "lib"));
        assert!(depends_on("lib", "lib"));
        assert!(!depends_on("libx>=1-1", "lib"), "no prefix matching");
        assert!(!depends_on("lib", "libx"));
        assert!(!depends_on("lib>>1-1", "lib"), "malformed never matches");
        assert!(!depends_on("", "lib"));
    }
}
