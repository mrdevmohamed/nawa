//! Package groups (roadmap Phase 5).
//!
//! A group is metadata that resolves to ordinary package names — never a
//! special archive, never a path around the dependency planner. Group
//! definitions come from authenticated repository metadata; local membership
//! records under `<root>/var/lib/nawa/groups/installed/` remember what the
//! user actually chose (a later remote definition change must not silently
//! alter an installed group).

pub(crate) mod membership;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Group ids become file names under `var/lib/nawa/groups/installed/`, so
/// they use the same conservative alphabet as package names.
pub(crate) fn validate_group_id(id: &str) -> Result<()> {
    if !crate::domain::package::identity::valid_name(id) {
        bail!(
            "invalid group id `{}` (allowed: letters, digits and + _ . -)",
            id.escape_debug()
        );
    }
    Ok(())
}

/// One published group definition (authenticated through the repository
/// index reference, roadmap §9.2). Constructed by the group command layer
/// (Phase 5 CLI).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GroupDefinition {
    pub schema: u32,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Optional localized display name (English). Absent in catalogs that
    /// predate the bilingual fields; consumers fall back to `name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_en: Option<String>,
    /// Optional localized description (English); falls back to
    /// `description` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_en: Option<String>,
    /// Optional localized display name (Arabic); falls back to `name`
    /// when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_ar: Option<String>,
    /// Optional localized description (Arabic); falls back to
    /// `description` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_ar: Option<String>,
    /// Required by the group definition.
    #[serde(default)]
    pub mandatory: Vec<String>,
    /// Installed by default when installing the group.
    #[serde(default)]
    pub default: Vec<String>,
    /// Available for explicit selection (`--with-optional`).
    #[serde(default)]
    pub optional: Vec<String>,
}

impl GroupDefinition {
    /// Validate the whole definition: schema, ids, package names and the
    /// no-duplicates-within-a-category rule (duplicates ACROSS categories
    /// are normalized: mandatory wins over default wins over optional).
    pub fn validate(&self) -> Result<()> {
        if self.schema != 1 {
            bail!("unsupported group schema {} (expected 1)", self.schema);
        }
        validate_group_id(&self.id)?;
        if self.name.trim().is_empty() {
            bail!("group {} has an empty display name", self.id);
        }
        for (list_name, list) in [
            ("mandatory", &self.mandatory),
            ("default", &self.default),
            ("optional", &self.optional),
        ] {
            let mut seen = BTreeSet::new();
            for p in list {
                crate::adapters::db::validate_name(p).with_context(|| {
                    format!("group {} has an invalid {list_name} member", self.id)
                })?;
                if !seen.insert(p.clone()) {
                    bail!("group {} lists `{p}` twice in {list_name}", self.id);
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn from_toml(raw: &str) -> Result<Self> {
        let g: GroupDefinition = toml::from_str(raw).context("corrupt group definition")?;
        g.validate()?;
        Ok(g)
    }

    /// The effective package set for an install: mandatory + default
    /// (+ optional only with `--with-optional`), duplicates normalized.
    pub fn effective_packages(&self, with_optional: bool) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut seen = BTreeSet::new();
        let lists: [&[String]; 3] = if with_optional {
            [&self.mandatory, &self.default, &self.optional]
        } else {
            [&self.mandatory, &self.default, &[]]
        };
        for list in lists {
            for p in list {
                if seen.insert(p.clone()) {
                    out.push(p.clone());
                }
            }
        }
        out
    }
}

/// A repository-published catalog containing one [[group]] table per group.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GroupCatalog {
    #[serde(rename = "group", default)]
    pub groups: Vec<GroupDefinition>,
}

impl GroupCatalog {
    pub fn from_toml(raw: &str) -> Result<Self> {
        let catalog: GroupCatalog = toml::from_str(raw).context("corrupt group catalog")?;
        catalog.validate()?;
        Ok(catalog)
    }

    pub fn validate(&self) -> Result<()> {
        if self.groups.is_empty() {
            bail!("group catalog contains no group definitions");
        }
        let mut ids = BTreeSet::new();
        for group in &self.groups {
            group.validate()?;
            if !ids.insert(group.id.as_str()) {
                bail!("group catalog contains duplicate id {:?}", group.id);
            }
        }
        Ok(())
    }

    pub fn find(&self, id: &str) -> Option<&GroupDefinition> {
        self.groups.iter().find(|group| group.id == id)
    }
}

use anyhow::Context as _;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_rejects_duplicate_ids_and_finds_groups() {
        let raw = r#"
[[group]]
schema = 1
id = "dev"
name = "Development"
mandatory = ["git"]
default = ["cmake"]

[[group]]
schema = 1
id = "desktop"
name = "Desktop"
default = ["sway"]
"#;
        let catalog = GroupCatalog::from_toml(raw).unwrap();
        assert_eq!(catalog.groups.len(), 2);
        assert_eq!(
            catalog.find("dev").unwrap().effective_packages(false),
            vec!["git", "cmake"]
        );
        assert!(GroupCatalog::from_toml(&raw.replace("id = \"desktop\"", "id = \"dev\"")).is_err());
        assert!(GroupCatalog::from_toml(" ").is_err());
    }

    #[test]
    fn ids_and_members_are_validated() {
        assert!(validate_group_id("development").is_ok());
        assert!(validate_group_id("../evil").is_err());
        assert!(validate_group_id("").is_err());

        let good = r#"
schema = 1
id = "development"
name = "Development Tools"
description = "Compilers and build tools"
mandatory = ["gcc", "make"]
default = ["clang", "cmake", "git"]
optional = ["gdb", "ninja"]
"#;
        let g = GroupDefinition::from_toml(good).unwrap();
        assert_eq!(g.effective_packages(false).len(), 5);
        assert_eq!(g.effective_packages(true).len(), 7);

        // duplicate inside one list is rejected
        let dup = good.replace("\"clang\", \"cmake\"", "\"clang\", \"clang\"");
        assert!(GroupDefinition::from_toml(&dup).is_err());
        // path-like member is rejected
        let evil = good.replace("\"gdb\"", "\"../evil\"");
        assert!(GroupDefinition::from_toml(&evil).is_err());
        // bad schema is rejected
        let bad = good.replace("schema = 1", "schema = 2");
        assert!(GroupDefinition::from_toml(&bad).is_err());
    }

    #[test]
    fn cross_category_duplicates_are_normalized() {
        let g = GroupDefinition {
            schema: 1,
            id: "mix".into(),
            name: "Mixed".into(),
            description: String::new(),
            name_en: None,
            description_en: None,
            name_ar: None,
            description_ar: None,
            mandatory: vec!["gcc".into()],
            default: vec!["gcc".into(), "git".into()],
            optional: vec!["git".into()],
        };
        g.validate().unwrap();
        assert_eq!(
            g.effective_packages(false),
            vec!["gcc".to_string(), "git".to_string()]
        );
        assert_eq!(
            g.effective_packages(true),
            vec!["gcc".to_string(), "git".to_string()]
        );
    }

    #[test]
    fn bilingual_fields_parse_and_are_optional() {
        // Catalog with all four bilingual fields.
        let raw = r#"
[[group]]
schema = 1
id = "dev"
name = "Development"
description = "Compilers and build tools"
name_en = "Development"
description_en = "Compilers and build tools"
name_ar = "التطوير"
description_ar = "المترجمات وأدوات البناء"
mandatory = ["git"]
"#;
        let catalog = GroupCatalog::from_toml(raw).unwrap();
        let g = catalog.find("dev").unwrap();
        assert_eq!(g.name_en.as_deref(), Some("Development"));
        assert_eq!(
            g.description_en.as_deref(),
            Some("Compilers and build tools")
        );
        assert_eq!(g.name_ar.as_deref(), Some("التطوير"));
        assert_eq!(g.description_ar.as_deref(), Some("المترجمات وأدوات البناء"));

        // Partial localization is fine too.
        let partial = raw.replace("name_en = \"Development\"\n", "");
        let catalog = GroupCatalog::from_toml(&partial).unwrap();
        let g = catalog.find("dev").unwrap();
        assert_eq!(g.name_en, None);
        assert_eq!(g.name_ar.as_deref(), Some("التطوير"));

        // An old catalog without any bilingual fields still parses, with
        // every localized field absent.
        let old = r#"
[[group]]
schema = 1
id = "dev"
name = "Development"
description = "Compilers and build tools"
mandatory = ["git"]
"#;
        let catalog = GroupCatalog::from_toml(old).unwrap();
        let g = catalog.find("dev").unwrap();
        assert_eq!(g.name_en, None);
        assert_eq!(g.description_en, None);
        assert_eq!(g.name_ar, None);
        assert_eq!(g.description_ar, None);

        // Truly unknown fields stay rejected (deny_unknown_fields), so a
        // typo like `name_enn` is a parse error, not silently dropped.
        let typo = raw.replace("name_en", "name_enn");
        assert!(GroupCatalog::from_toml(&typo).is_err());
        let unknown_top = format!("bogus = 1\n{old}");
        assert!(GroupCatalog::from_toml(&unknown_top).is_err());
    }
}
