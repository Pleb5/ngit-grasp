//! The class function, plans, and pools. Pure.

pub mod budget;
pub mod plan;
pub mod pools;

use serde::{Deserialize, Serialize};

pub use plan::{ClassTerms, Plan, PlanBook, PlanResolver, SinglePlanResolver, DEFAULT_PLAN};
pub use pools::{admit, pool_for, Admission, PoolUsage};

use crate::blossom::extract::{default_rules, rules_from_toml, ReferenceRule};
use crate::blossom::types::AuthorRole;

/// Everything the class function reads.
#[derive(Debug, Clone, Copy)]
pub struct ClassInput<'a> {
    pub event_kind: u16,
    pub author_role: AuthorRole,
    pub mime: Option<&'a str>,
    /// Declared size at extraction; keeper server size at retain time.
    pub size: Option<u64>,
    pub any_hosted_repository: bool,
    pub rule_id: &'a str,
}

/// One `[[class]]` row. Missing fields match anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClassRule {
    pub id: String,
    #[serde(default)]
    pub kinds: Vec<u16>,
    #[serde(default)]
    pub rule_ids: Vec<String>,
    #[serde(default)]
    pub roles: Vec<AuthorRole>,
    /// Exact types, or `type/*` globs on the first `/`.
    #[serde(default)]
    pub mime: Vec<String>,
    pub max_size: Option<u64>,
    pub min_size: Option<u64>,
    #[serde(default)]
    pub hosted_only: bool,
}

impl ClassRule {
    fn catch_all(id: &str) -> Self {
        Self {
            id: id.to_string(),
            kinds: vec![],
            rule_ids: vec![],
            roles: vec![],
            mime: vec![],
            max_size: None,
            min_size: None,
            hosted_only: false,
        }
    }

    fn is_catch_all(&self) -> bool {
        self.kinds.is_empty()
            && self.rule_ids.is_empty()
            && self.roles.is_empty()
            && self.mime.is_empty()
            && self.max_size.is_none()
            && self.min_size.is_none()
            && !self.hosted_only
    }

    fn matches(&self, input: &ClassInput) -> bool {
        if !self.kinds.is_empty() && !self.kinds.contains(&input.event_kind) {
            return false;
        }
        if !self.rule_ids.is_empty() && !self.rule_ids.iter().any(|id| id == input.rule_id) {
            return false;
        }
        if !self.roles.is_empty() && !self.roles.contains(&input.author_role) {
            return false;
        }
        if !self.mime.is_empty() {
            let Some(mime) = input.mime else {
                return false;
            };
            if !self.mime.iter().any(|pattern| mime_matches(pattern, mime)) {
                return false;
            }
        }
        // An unknown size matches size bands; the cap is re-checked at retain
        // time with the keeper server's size, when the class is recomputed.
        if let (Some(max), Some(size)) = (self.max_size, input.size) {
            if size > max {
                return false;
            }
        }
        if let (Some(min), Some(size)) = (self.min_size, input.size) {
            if size < min {
                return false;
            }
        }
        if self.hosted_only && !input.any_hosted_repository {
            return false;
        }
        true
    }
}

fn mime_matches(pattern: &str, mime: &str) -> bool {
    let mime = mime.split(';').next().unwrap_or("").trim();
    match pattern.split_once('/') {
        Some((major, "*")) => mime
            .split_once('/')
            .is_some_and(|(candidate, _)| candidate.eq_ignore_ascii_case(major)),
        _ => pattern.eq_ignore_ascii_case(mime),
    }
}

/// Ordered class rules ending with a catch-all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassTable {
    rules: Vec<ClassRule>,
}

impl Default for ClassTable {
    fn default() -> Self {
        let mut release = ClassRule::catch_all("release-artifact");
        release.kinds = vec![1063, 30063];
        release.roles = vec![AuthorRole::Maintainer];
        let mut ci_log = ClassRule::catch_all("ci-log");
        ci_log.rule_ids = vec!["ngit-ci".into()];
        ci_log.mime = vec!["text/*".into(), "application/json".into()];
        let mut ci_artifact = ClassRule::catch_all("ci-artifact");
        ci_artifact.rule_ids = vec!["ngit-ci".into()];
        let mut image = ClassRule::catch_all("image");
        image.mime = vec!["image/*".into()];
        image.max_size = Some(10 * 1024 * 1024);
        let mut large_media = ClassRule::catch_all("large-media");
        large_media.mime = vec!["video/*".into(), "audio/*".into()];
        Self {
            rules: vec![
                release,
                ci_log,
                ci_artifact,
                image,
                large_media,
                ClassRule::catch_all("other"),
            ],
        }
    }
}

impl ClassTable {
    pub fn new(rules: Vec<ClassRule>) -> anyhow::Result<Self> {
        match rules.last() {
            Some(last) if last.is_catch_all() => {}
            _ => anyhow::bail!("the class table must end with a catch-all rule"),
        }
        let mut seen = std::collections::HashSet::new();
        for rule in &rules {
            if !seen.insert(rule.id.as_str()) {
                anyhow::bail!("duplicate class id '{}'", rule.id);
            }
        }
        Ok(Self { rules })
    }

    /// The first matching rule's id.
    pub fn classify(&self, input: &ClassInput) -> &str {
        self.rules
            .iter()
            .find(|rule| rule.matches(input))
            .map(|rule| rule.id.as_str())
            .expect("class table ends with a catch-all")
    }

    pub fn ids(&self) -> Vec<&str> {
        self.rules.iter().map(|rule| rule.id.as_str()).collect()
    }

    /// Read `[[class]]` from a parsed policy file; `None` when omitted.
    pub fn from_toml(table: &toml::Table) -> anyhow::Result<Option<Self>> {
        let Some(value) = table.get("class") else {
            return Ok(None);
        };
        let rules: Vec<ClassRule> = value
            .clone()
            .try_into()
            .map_err(|error| anyhow::anyhow!("invalid [[class]] table: {error}"))?;
        Self::new(rules).map(Some)
    }
}

/// The three tables a policy file can override.
#[derive(Debug, Clone)]
pub struct PolicyTables {
    pub rules: Vec<ReferenceRule>,
    pub classes: ClassTable,
    pub plans: PlanBook,
}

impl PolicyTables {
    /// Built-in tables around `base_plan`, which carries the configured pool
    /// totals and history window.
    pub fn builtin(base_plan: Plan) -> Self {
        Self {
            rules: default_rules(),
            classes: ClassTable::default(),
            plans: PlanBook::single(base_plan),
        }
    }

    /// Parse a policy file over the built-in tables. A section the file
    /// omits keeps its built-in default. Errors are fatal at startup.
    pub fn from_toml(text: &str, base_plan: Plan) -> anyhow::Result<Self> {
        let table: toml::Table = toml::from_str(text)
            .map_err(|error| anyhow::anyhow!("invalid policy file: {error}"))?;
        for key in table.keys() {
            if !matches!(key.as_str(), "reference_rule" | "class" | "plan") {
                anyhow::bail!("unknown policy file section '{key}'");
            }
        }
        let mut tables = Self::builtin(base_plan);
        if let Some(rules) = rules_from_toml(&table)? {
            tables.rules = rules;
        }
        if let Some(classes) = ClassTable::from_toml(&table)? {
            tables.classes = classes;
        }
        tables.plans.apply_toml(&table)?;
        tables.plans.validate(&tables.classes.ids())?;
        Ok(tables)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input<'a>(
        kind: u16,
        role: AuthorRole,
        mime: Option<&'a str>,
        size: Option<u64>,
    ) -> ClassInput<'a> {
        ClassInput {
            event_kind: kind,
            author_role: role,
            mime,
            size,
            any_hosted_repository: true,
            rule_id: "conversation",
        }
    }

    #[test]
    fn first_match_wins_with_role_gating() {
        let table = ClassTable::default();
        assert_eq!(
            table.classify(&input(
                1063,
                AuthorRole::Maintainer,
                Some("image/png"),
                None
            )),
            "release-artifact"
        );
        // A member's file metadata is not a release artifact.
        assert_eq!(
            table.classify(&input(1063, AuthorRole::Member, None, None)),
            "other"
        );
        assert_eq!(
            table.classify(&input(1, AuthorRole::Other, Some("image/png"), Some(10))),
            "image"
        );
    }

    #[test]
    fn mime_globs_and_size_bands() {
        let table = ClassTable::default();
        assert_eq!(
            table.classify(&input(1, AuthorRole::Other, Some("IMAGE/JPEG; q=1"), None)),
            "image"
        );
        assert_eq!(
            table.classify(&input(
                1,
                AuthorRole::Other,
                Some("image/png"),
                Some(11 * 1024 * 1024)
            )),
            "other"
        );
        assert_eq!(
            table.classify(&input(1, AuthorRole::Other, Some("video/mp4"), None)),
            "large-media"
        );
        assert_eq!(
            table.classify(&input(1, AuthorRole::Other, None, None)),
            "other"
        );
    }

    #[test]
    fn ci_rules_split_logs_from_artifacts() {
        let table = ClassTable::default();
        let mut log = input(5000, AuthorRole::Other, Some("text/plain"), None);
        log.rule_id = "ngit-ci";
        assert_eq!(table.classify(&log), "ci-log");
        log.mime = Some("application/zip");
        assert_eq!(table.classify(&log), "ci-artifact");
    }

    #[test]
    fn hosted_only_and_min_size() {
        let mut big = ClassRule::catch_all("big-hosted");
        big.min_size = Some(100);
        big.hosted_only = true;
        let table = ClassTable::new(vec![big, ClassRule::catch_all("other")]).unwrap();
        let mut probe = input(1, AuthorRole::Other, None, Some(100));
        assert_eq!(table.classify(&probe), "big-hosted");
        probe.size = Some(99);
        assert_eq!(table.classify(&probe), "other");
        probe.size = Some(100);
        probe.any_hosted_repository = false;
        assert_eq!(table.classify(&probe), "other");
    }

    #[test]
    fn catch_all_is_required_last() {
        let mut image = ClassRule::catch_all("image");
        image.mime = vec!["image/*".into()];
        assert!(ClassTable::new(vec![image]).is_err());
        assert!(ClassTable::new(vec![]).is_err());
    }

    #[test]
    fn policy_file_round_trip_and_partial_files() {
        let builtin = PolicyTables::builtin(Plan::starting_default());
        let partial = PolicyTables::from_toml(
            "[plan.default]\nhistory_retention_secs = 60\n",
            Plan::starting_default(),
        )
        .unwrap();
        assert_eq!(partial.rules, builtin.rules);
        assert_eq!(partial.classes, builtin.classes);
        assert_eq!(
            partial.plans.default_plan().history_retention,
            std::time::Duration::from_secs(60)
        );

        let full = PolicyTables::from_toml(
            r#"
            [[reference_rule]]
            id = "only"
            kinds = [1]
            imeta = true

            [[class]]
            id = "pictures"
            mime = ["image/*"]

            [[class]]
            id = "rest"

            [plan.default.classes.pictures]
            max_blob_bytes = 1000
            [plan.default.classes.rest]
            retention_secs = 86400
            max_blob_bytes = 10
            "#,
            Plan::starting_default(),
        )
        .unwrap();
        assert_eq!(full.rules.len(), 1);
        assert_eq!(full.classes.ids(), vec!["pictures", "rest"]);
        assert_eq!(full.plans.max_blob_bytes(DEFAULT_PLAN, "pictures"), 1000);

        assert!(PolicyTables::from_toml(
            "[[class]]\nid = \"unpriced\"\n",
            Plan::starting_default()
        )
        .is_err());
        assert!(PolicyTables::from_toml("[unknown]\n", Plan::starting_default()).is_err());
        assert!(PolicyTables::from_toml("not toml", Plan::starting_default()).is_err());
    }
}
