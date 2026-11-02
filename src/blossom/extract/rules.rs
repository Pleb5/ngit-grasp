//! The reference rule table: which tags of which kinds carry blob references.

use serde::{Deserialize, Serialize};

/// One row of the `[[reference_rule]]` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReferenceRule {
    pub id: String,
    #[serde(default)]
    pub kinds: Vec<u16>,
    /// Tags whose `tag[1]` is a 64-hex SHA-256.
    #[serde(default)]
    pub hash_tags: Vec<String>,
    /// Tags whose `tag[1]` is a URL.
    #[serde(default)]
    pub url_tags: Vec<String>,
    #[serde(default)]
    pub mime_tags: Vec<String>,
    #[serde(default)]
    pub size_tags: Vec<String>,
    /// Parse NIP-92 `imeta` tags.
    #[serde(default)]
    pub imeta: bool,
    #[serde(default = "default_true")]
    pub generic_scan: bool,
    /// Include event content in generic scanning, in addition to unclaimed tags.
    #[serde(default = "default_true")]
    pub scan_content: bool,
}

fn default_true() -> bool {
    true
}

/// Rule id given to references found in events no rule matches.
pub const GENERIC_RULE_ID: &str = "generic";

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

/// The built-in table used when no policy file overrides it.
pub fn default_rules() -> Vec<ReferenceRule> {
    vec![
        ReferenceRule {
            id: "nip94-file".into(),
            kinds: vec![1063],
            hash_tags: strings(&["x"]),
            url_tags: strings(&["url", "fallback"]),
            mime_tags: strings(&["m"]),
            size_tags: strings(&["size"]),
            imeta: false,
            generic_scan: true,
            scan_content: true,
        },
        ReferenceRule {
            id: "nip82-release".into(),
            kinds: vec![30063],
            hash_tags: strings(&["x"]),
            url_tags: strings(&["url"]),
            mime_tags: vec![],
            size_tags: vec![],
            imeta: false,
            generic_scan: true,
            scan_content: true,
        },
        ReferenceRule {
            id: "conversation".into(),
            kinds: vec![
                1, 11, 1111, 1617, 1618, 1619, 1621, 1622, 1630, 1631, 1632, 1633,
            ],
            hash_tags: vec![],
            url_tags: vec![],
            mime_tags: vec![],
            size_tags: vec![],
            imeta: true,
            generic_scan: true,
            scan_content: true,
        },
        // CI content is a log tail, not a declaration of retained artifacts.
        // ngit-ci Job Result and replaceable Job Progress events.
        // Leave `artifacts` to generic scanning: tag[1] is the manifest and
        // tag[2] may name a separate archive, and both must be retained.
        ReferenceRule {
            id: "ngit-ci".into(),
            kinds: vec![9841, 39846],
            hash_tags: vec![],
            url_tags: strings(&["artifact", "logs"]),
            mime_tags: vec![],
            size_tags: vec![],
            imeta: true,
            generic_scan: true,
            scan_content: false,
        },
    ]
}

/// Read `[[reference_rule]]` from a parsed policy file. `None` when the file
/// omits the section, so the built-in defaults stay in force.
pub fn rules_from_toml(table: &toml::Table) -> anyhow::Result<Option<Vec<ReferenceRule>>> {
    let Some(value) = table.get("reference_rule") else {
        return Ok(None);
    };
    let rules: Vec<ReferenceRule> = value
        .clone()
        .try_into()
        .map_err(|error| anyhow::anyhow!("invalid [[reference_rule]] table: {error}"))?;
    let mut seen = std::collections::HashSet::new();
    for rule in &rules {
        if !seen.insert(rule.id.as_str()) {
            anyhow::bail!("duplicate reference rule id '{}'", rule.id);
        }
    }
    Ok(Some(rules))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_section_keeps_defaults() {
        let table: toml::Table = toml::from_str("[[class]]\nid = \"other\"\n").unwrap();
        assert!(rules_from_toml(&table).unwrap().is_none());
    }

    #[test]
    fn section_round_trips_and_defaults_generic_scan() {
        let table: toml::Table = toml::from_str(
            r#"
            [[reference_rule]]
            id = "custom"
            kinds = [9999]
            url_tags = ["blob"]
            "#,
        )
        .unwrap();
        let rules = rules_from_toml(&table).unwrap().unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].kinds, vec![9999]);
        assert!(rules[0].generic_scan);
        assert!(rules[0].scan_content);
        assert!(!rules[0].imeta);
    }

    #[test]
    fn unknown_fields_and_duplicates_fail() {
        let table: toml::Table =
            toml::from_str("[[reference_rule]]\nid = \"a\"\nbogus = 1\n").unwrap();
        assert!(rules_from_toml(&table).is_err());
        let table: toml::Table =
            toml::from_str("[[reference_rule]]\nid = \"a\"\n[[reference_rule]]\nid = \"a\"\n")
                .unwrap();
        assert!(rules_from_toml(&table).is_err());
    }
}
