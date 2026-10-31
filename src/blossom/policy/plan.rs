//! Plans supply the numbers: class durations and caps, pool totals, and the
//! history window. The resolver maps a reference to a plan.

use std::collections::BTreeMap;
use std::time::Duration;

use nostr_sdk::prelude::{PublicKey, Timestamp};
use serde::Deserialize;

use crate::blossom::types::{Reference, ReferenceState, RepoCoordinate, Sha256};

/// The id of the plan every reference resolves to in the first version.
pub const DEFAULT_PLAN: &str = "default";

const GIB: u64 = 1024 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;
const DAY: u64 = 24 * 60 * 60;

/// How long one class is kept and how large one blob may be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClassTerms {
    /// `None` is indefinite: kept while the reference is a reason.
    pub retention: Option<Duration>,
    pub max_blob_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub id: String,
    pub classes: BTreeMap<String, ClassTerms>,
    /// `None` is unlimited.
    pub total_member_bytes: Option<u64>,
    pub total_non_member_bytes: Option<u64>,
    pub history_retention: Duration,
}

impl Plan {
    /// The parent design's starting defaults.
    pub fn starting_default() -> Self {
        let terms = |retention_days: Option<u64>, max_blob_bytes| ClassTerms {
            retention: retention_days.map(|days| Duration::from_secs(days * DAY)),
            max_blob_bytes,
        };
        let classes = BTreeMap::from([
            ("release-artifact".to_string(), terms(None, 2 * GIB)),
            ("ci-log".to_string(), terms(Some(14), 64 * MIB)),
            ("ci-artifact".to_string(), terms(Some(60), GIB)),
            ("image".to_string(), terms(None, 10 * MIB)),
            ("large-media".to_string(), terms(None, 256 * MIB)),
            ("other".to_string(), terms(None, 64 * MIB)),
        ]);
        Self {
            id: DEFAULT_PLAN.to_string(),
            classes,
            total_member_bytes: Some(50 * GIB),
            total_non_member_bytes: Some(10 * GIB),
            history_retention: Duration::from_secs(DAY),
        }
    }

    pub fn terms(&self, class: &str) -> Option<&ClassTerms> {
        self.classes.get(class)
    }

    pub fn allowance(&self, pool: crate::blossom::types::Pool) -> Option<u64> {
        match pool {
            crate::blossom::types::Pool::Member => self.total_member_bytes,
            crate::blossom::types::Pool::NonMember => self.total_non_member_bytes,
        }
    }
}

/// Every plan by id. Always contains [`DEFAULT_PLAN`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanBook {
    plans: BTreeMap<String, Plan>,
}

impl Default for PlanBook {
    fn default() -> Self {
        Self::single(Plan::starting_default())
    }
}

impl PlanBook {
    pub fn single(plan: Plan) -> Self {
        let mut plan = plan;
        plan.id = DEFAULT_PLAN.to_string();
        Self {
            plans: BTreeMap::from([(DEFAULT_PLAN.to_string(), plan)]),
        }
    }

    pub fn default_plan(&self) -> &Plan {
        &self.plans[DEFAULT_PLAN]
    }

    /// The named plan, falling back to the default when it no longer exists.
    pub fn plan(&self, id: &str) -> &Plan {
        self.plans.get(id).unwrap_or_else(|| self.default_plan())
    }

    pub fn plans(&self) -> impl Iterator<Item = &Plan> {
        self.plans.values()
    }

    /// The per-blob cap for a class under a plan; unknown classes fall back to
    /// the default plan's `other` cap, else unlimited.
    pub fn max_blob_bytes(&self, plan: &str, class: &str) -> u64 {
        self.plan(plan)
            .terms(class)
            .or_else(|| self.default_plan().terms("other"))
            .map_or(u64::MAX, |terms| terms.max_blob_bytes)
    }

    /// CI lifetimes start at signed event time, capped at first acceptance so
    /// future-dated events cannot extend retention. History may shorten that
    /// lifetime but never restart it. Other classes keep their lifecycle policy.
    pub fn deadline(&self, reference: &Reference) -> Option<Timestamp> {
        let plan = self.plan(&reference.plan);
        let duration = plan
            .terms(&reference.class)
            .and_then(|terms| terms.retention);
        let ci_deadline = matches!(reference.class.as_str(), "ci-log" | "ci-artifact")
            .then(|| {
                duration.map(|duration| {
                    let start = reference
                        .event_created_at
                        .unwrap_or(reference.accepted_at)
                        .min(reference.accepted_at);
                    add(start, duration)
                })
            })
            .flatten();
        let lifecycle = match reference.state {
            ReferenceState::Served => duration.map(|duration| add(reference.accepted_at, duration)),
            ReferenceState::History { superseded_at } => {
                Some(add(superseded_at, plan.history_retention))
            }
            ReferenceState::Provisional | ReferenceState::Held { .. } => None,
        };
        match (ci_deadline, lifecycle) {
            (Some(ci), Some(state)) => Some(ci.min(state)),
            (Some(ci), None) => Some(ci),
            (None, state) => state,
        }
    }

    /// Whether the reference is a reason to keep its blob at `now`.
    pub fn is_reason(&self, reference: &Reference, now: Timestamp) -> bool {
        if reference.budget.as_ref().is_some_and(|budget| {
            !reference
                .repositories
                .iter()
                .any(|repo| repo.hosted && budget.admitted.contains(&repo.address()))
        }) {
            return false;
        }
        match reference.state {
            ReferenceState::Held { .. } => false,
            _ => self
                .deadline(reference)
                .is_none_or(|deadline| deadline > now),
        }
    }

    /// A hash of every duration in the book. A change means the derived
    /// deadline view must be rebuilt.
    pub fn fingerprint(&self) -> String {
        let mut text = String::from("ci-event-time-v1;");
        for plan in self.plans.values() {
            text.push_str(&format!(
                "plan {} history {};",
                plan.id,
                plan.history_retention.as_secs()
            ));
            for (class, terms) in &plan.classes {
                let retention = terms
                    .retention
                    .map_or("inf".to_string(), |r| r.as_secs().to_string());
                text.push_str(&format!("{class}={retention};"));
            }
        }
        Sha256::digest(text.as_bytes()).to_hex()
    }

    /// Overlay `[plan.<id>]` sections from a policy file. Missing fields keep
    /// the base plan's values; a plan other than the default starts as a copy
    /// of the default.
    pub fn apply_toml(&mut self, table: &toml::Table) -> anyhow::Result<()> {
        let Some(plans) = table.get("plan") else {
            return Ok(());
        };
        let plans: BTreeMap<String, PlanToml> = plans
            .clone()
            .try_into()
            .map_err(|error| anyhow::anyhow!("invalid [plan] table: {error}"))?;
        for (id, overlay) in plans {
            let mut plan = self
                .plans
                .get(&id)
                .cloned()
                .unwrap_or_else(|| self.default_plan().clone());
            plan.id = id.clone();
            if let Some(secs) = overlay.history_retention_secs {
                plan.history_retention = Duration::from_secs(secs);
            }
            for (class, terms) in overlay.classes {
                let base = plan.classes.get(&class).copied();
                let max_blob_bytes = terms
                    .max_blob_bytes
                    .or(base.map(|base| base.max_blob_bytes))
                    .ok_or_else(|| {
                        anyhow::anyhow!("plan '{id}' class '{class}' needs max_blob_bytes")
                    })?;
                plan.classes.insert(
                    class,
                    ClassTerms {
                        retention: terms.retention_secs.map(Duration::from_secs),
                        max_blob_bytes,
                    },
                );
            }
            self.plans.insert(id, plan);
        }
        Ok(())
    }

    /// Every class in `class_ids` must have terms in every plan.
    pub fn validate(&self, class_ids: &[&str]) -> anyhow::Result<()> {
        for plan in self.plans.values() {
            for class in class_ids {
                if !plan.classes.contains_key(*class) {
                    anyhow::bail!("plan '{}' has no terms for class '{class}'", plan.id);
                }
            }
        }
        Ok(())
    }
}

fn add(at: Timestamp, duration: Duration) -> Timestamp {
    Timestamp::from(at.as_secs().saturating_add(duration.as_secs()))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanToml {
    history_retention_secs: Option<u64>,
    #[serde(default)]
    classes: BTreeMap<String, ClassTermsToml>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClassTermsToml {
    /// Absent is indefinite.
    retention_secs: Option<u64>,
    max_blob_bytes: Option<u64>,
}

/// Maps a reference's repositories and author to a plan id.
pub trait PlanResolver: Send + Sync {
    fn resolve(&self, repositories: &[RepoCoordinate], author: &PublicKey) -> &str;
}

/// The first version's resolver: every reference gets the default plan.
#[derive(Debug, Clone, Copy, Default)]
pub struct SinglePlanResolver;

impl PlanResolver for SinglePlanResolver {
    fn resolve(&self, _repositories: &[RepoCoordinate], _author: &PublicKey) -> &str {
        DEFAULT_PLAN
    }
}

#[cfg(test)]
mod tests {
    use nostr_sdk::prelude::{EventId, Keys};

    use super::*;
    use crate::blossom::types::{AuthorRole, Outcome};

    fn reference(class: &str, state: ReferenceState) -> Reference {
        Reference {
            manifest: None,
            budget: None,
            sha256: Sha256([0; 32]),
            event_id: EventId::from_byte_array([0; 32]),
            event_kind: 1,
            author: Keys::generate().public_key(),
            author_role: AuthorRole::Other,
            repositories: vec![],
            sources: vec![],
            fallback_servers: vec![],
            mime: None,
            declared_size: None,
            class: class.into(),
            plan: DEFAULT_PLAN.into(),
            event_created_at: None,
            accepted_at: Timestamp::from(1_000),
            state,
            state_changed_at: Timestamp::from(1_000),
            outcome: Outcome::Pending,
            rule_id: "x".into(),
        }
    }

    #[test]
    fn ci_event_age_survives_backfill_history_and_future_timestamps() {
        let book = PlanBook::default();
        for (class, days) in [("ci-log", 14), ("ci-artifact", 60)] {
            let mut r = reference(class, ReferenceState::Served);
            r.accepted_at = Timestamp::from(100 * DAY);
            r.event_created_at = Some(Timestamp::from(DAY));
            let deadline = Timestamp::from((days + 1) * DAY);
            for state in [
                ReferenceState::Served,
                ReferenceState::Provisional,
                ReferenceState::History {
                    superseded_at: r.accepted_at,
                },
            ] {
                r.state = state;
                assert_eq!(book.deadline(&r), Some(deadline));
                assert!(!book.is_reason(&r, deadline));
            }
            r.state = ReferenceState::Served;
            r.event_created_at = Some(Timestamp::from(200 * DAY));
            assert_eq!(book.deadline(&r), Some(Timestamp::from((100 + days) * DAY)));
            r.event_created_at = None;
            assert_eq!(book.deadline(&r), Some(Timestamp::from((100 + days) * DAY)));
        }
        for class in ["image", "release-artifact"] {
            let mut r = reference(class, ReferenceState::Served);
            r.event_created_at = Some(Timestamp::from(0));
            assert_eq!(book.deadline(&r), None);
        }
    }

    #[test]
    fn deadlines_follow_state() {
        let book = PlanBook::default();
        assert_eq!(
            book.deadline(&reference("other", ReferenceState::Served)),
            None
        );
        assert_eq!(
            book.deadline(&reference("ci-log", ReferenceState::Served)),
            Some(Timestamp::from(1_000 + 14 * DAY))
        );
        assert_eq!(
            book.deadline(&reference(
                "other",
                ReferenceState::History {
                    superseded_at: Timestamp::from(5_000)
                }
            )),
            Some(Timestamp::from(5_000 + DAY))
        );
        assert_eq!(
            book.deadline(&reference("ci-log", ReferenceState::Provisional)),
            Some(Timestamp::from(1_000 + 14 * DAY))
        );
        let held = reference(
            "other",
            ReferenceState::Held {
                since: Timestamp::from(2_000),
            },
        );
        assert!(!book.is_reason(&held, Timestamp::from(0)));
        let log = reference("ci-log", ReferenceState::Served);
        assert!(book.is_reason(&log, Timestamp::from(1_000 + 14 * DAY - 1)));
        assert!(!book.is_reason(&log, Timestamp::from(1_000 + 14 * DAY)));
    }

    #[test]
    fn overlay_changes_durations_and_fingerprint() {
        let mut book = PlanBook::default();
        let before = book.fingerprint();
        let table: toml::Table = toml::from_str(
            r#"
            [plan.default]
            history_retention_secs = 3600
            [plan.default.classes.ci-log]
            retention_secs = 86400
            [plan.default.classes.release-artifact]
            "#,
        )
        .unwrap();
        book.apply_toml(&table).unwrap();
        let plan = book.default_plan();
        assert_eq!(plan.history_retention, Duration::from_secs(3600));
        assert_eq!(
            plan.classes["ci-log"].retention,
            Some(Duration::from_secs(86400))
        );
        assert_eq!(plan.classes["ci-log"].max_blob_bytes, 64 * MIB);
        assert_eq!(plan.classes["release-artifact"].retention, None);
        assert_ne!(before, book.fingerprint());
    }

    #[test]
    fn new_class_needs_a_cap() {
        let mut book = PlanBook::default();
        let table: toml::Table =
            toml::from_str("[plan.default.classes.new]\nretention_secs = 1\n").unwrap();
        assert!(book.apply_toml(&table).is_err());
        assert!(book.validate(&["new"]).is_err());
        assert!(book.validate(&["other", "image"]).is_ok());
    }

    #[test]
    fn single_resolver_returns_default() {
        assert_eq!(
            SinglePlanResolver.resolve(&[], &Keys::generate().public_key()),
            DEFAULT_PLAN
        );
    }
}
