//! Pure budget accounting and eviction planning. The index supplies a consistent
//! snapshot and commits the resulting victims atomically; this module does no I/O.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::blossom::types::Sha256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Member,
    NonMember,
    CiLog,
    CiArtifact,
}

impl Category {
    pub const ALL: [Self; 4] = [Self::Member, Self::NonMember, Self::CiLog, Self::CiArtifact];

    pub fn is_ci(self) -> bool {
        matches!(self, Self::CiLog | Self::CiArtifact)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Member => "member",
            Self::NonMember => "non_member",
            Self::CiLog => "ci_log",
            Self::CiArtifact => "ci_artifact",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Shares {
    pub logs: u64,
    pub artifacts: u64,
}

impl Shares {
    pub fn get(self, category: Category) -> u64 {
        match category {
            Category::CiLog => self.logs,
            Category::CiArtifact => self.artifacts,
            _ => 0,
        }
    }
}

/// Finite caps. Zero disables admission in a category; it is never unlimited.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetPolicy {
    pub total_bytes: u64,
    pub member_bytes: u64,
    pub non_member_bytes: u64,
    pub log_bytes: u64,
    pub artifact_bytes: u64,
    #[serde(default)]
    pub default_share: Shares,
    #[serde(default)]
    pub repositories: BTreeMap<String, Shares>,
}

impl BudgetPolicy {
    pub fn cap(&self, category: Category) -> u64 {
        match category {
            Category::Member => self.member_bytes,
            Category::NonMember => self.non_member_bytes,
            Category::CiLog => self.log_bytes,
            Category::CiArtifact => self.artifact_bytes,
        }
    }

    pub fn share(&self, repository: &str, category: Category) -> u64 {
        self.repositories
            .get(repository)
            .copied()
            .unwrap_or(self.default_share)
            .get(category)
    }

    /// Overrides never confer eligibility. Validate against the actual allowlist.
    pub fn validate(&self, opted_in: &BTreeSet<String>) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.total_bytes > 0,
            "overall Blossom budget must be positive"
        );
        let sum: u128 = Category::ALL.into_iter().map(|c| self.cap(c) as u128).sum();
        anyhow::ensure!(
            sum <= self.total_bytes as u128,
            "Blossom category budgets exceed overall budget"
        );
        for repo in self.repositories.keys() {
            anyhow::ensure!(
                opted_in.contains(repo),
                "budget override for repository outside Blossom allowlist: {repo}"
            );
        }
        for category in [Category::CiLog, Category::CiArtifact] {
            let shares: u128 = opted_in
                .iter()
                .map(|r| self.share(r, category) as u128)
                .sum();
            anyhow::ensure!(
                shares <= self.cap(category) as u128,
                "repository shares exceed {} budget",
                category.label()
            );
        }
        Ok(())
    }
}

/// One repository/category's reasons for a hash, already grouped by the index.
/// A group is eligible only if every reason has verified CI authorization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    pub newest_run_at: u64,
    pub newest_run_id: String,
    pub evictable: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Charge {
    pub bytes: u64,
    /// Ownership or a durable reservation consumes physical budget.
    pub physical: bool,
    /// In-flight transfers, uncertain ownership, and strays cannot be victims.
    pub pinned: bool,
    pub groups: BTreeMap<Category, BTreeMap<String, Group>>,
}

pub type Snapshot = BTreeMap<Sha256, Charge>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Usage {
    pub physical: u128,
    pub categories: BTreeMap<Category, u128>,
    pub repositories: BTreeMap<(String, Category), u128>,
}

impl Usage {
    pub fn of(snapshot: &Snapshot) -> Self {
        let mut usage = Self::default();
        for charge in snapshot.values() {
            if charge.physical {
                usage.physical += charge.bytes as u128;
            }
            for (category, groups) in &charge.groups {
                if !groups.is_empty() {
                    *usage.categories.entry(*category).or_default() += charge.bytes as u128;
                }
                for repo in groups.keys() {
                    *usage
                        .repositories
                        .entry((repo.clone(), *category))
                        .or_default() += charge.bytes as u128;
                }
            }
        }
        usage
    }

    fn fits(&self, policy: &BudgetPolicy) -> bool {
        self.physical <= policy.total_bytes as u128
            && Category::ALL
                .into_iter()
                .all(|c| self.categories.get(&c).copied().unwrap_or(0) <= policy.cap(c) as u128)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Victim {
    pub hash: Sha256,
    pub categories: BTreeSet<Category>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Admit,
    Reclaim(Vec<Victim>),
    Refuse,
}

/// An exact rational comparison without overflow. Byte counters are u128, so
/// use division/remainders instead of multiplying two potentially large values.
fn ratio_cmp(mut a: u128, mut b: u128, mut c: u128, mut d: u128) -> Ordering {
    if b == 0 || d == 0 {
        return (b == 0).cmp(&(d == 0));
    }
    let mut reverse = false;
    loop {
        let ord = (a / b).cmp(&(c / d));
        if ord != Ordering::Equal {
            return if reverse { ord.reverse() } else { ord };
        }
        let (ar, cr) = (a % b, c % d);
        if ar == 0 || cr == 0 {
            let ord = (ar != 0).cmp(&(cr != 0));
            return if reverse { ord.reverse() } else { ord };
        }
        (a, b, c, d) = (b, ar, d, cr);
        reverse = !reverse;
    }
}

/// Evaluate a tentative admission. `incoming` is the complete post-admission
/// charge for this hash, including existing reasons. No victim is returned unless
/// the whole plan is feasible. The caller must not credit physical space until
/// confirmed release, and must revalidate the plan under the index writer.
pub fn plan(
    policy: &BudgetPolicy,
    snapshot: &Snapshot,
    hash: Sha256,
    incoming: Charge,
) -> Decision {
    plan_with_reason(policy, snapshot, hash, incoming).0
}

/// The decision plus a stable refusal reason for operational diagnostics.
pub fn plan_with_reason(
    policy: &BudgetPolicy,
    snapshot: &Snapshot,
    hash: Sha256,
    incoming: Charge,
) -> (Decision, Option<&'static str>) {
    if incoming.bytes > policy.total_bytes
        || incoming
            .groups
            .keys()
            .any(|c| policy.cap(*c) == 0 || incoming.bytes > policy.cap(*c))
    {
        return (Decision::Refuse, Some("incoming_exceeds_limit"));
    }
    let mut proposed = snapshot.clone();
    proposed.insert(hash, incoming);
    let mut victims = Vec::new();
    loop {
        let usage = Usage::of(&proposed);
        if usage.fits(policy) {
            return (
                if victims.is_empty() {
                    Decision::Admit
                } else {
                    Decision::Reclaim(victims)
                },
                None,
            );
        }
        // A single admission never monopolizes the scheduler or creates an
        // unbounded writer transaction. Refusing leaves every reason intact.
        if victims.len() >= 64 {
            return (Decision::Refuse, Some("victim_limit_reached"));
        }
        let physical_pressure = usage.physical > policy.total_bytes as u128;
        let pressured_categories: BTreeSet<_> = Category::ALL
            .into_iter()
            .filter(|c| usage.categories.get(c).copied().unwrap_or(0) > policy.cap(*c) as u128)
            .collect();
        let mut borrowers: Vec<_> = usage
            .repositories
            .iter()
            .filter(|((repo, category), bytes)| {
                category.is_ci()
                    && **bytes > policy.share(repo, *category) as u128
                    && (pressured_categories.contains(category)
                        || (physical_pressure && pressured_categories.is_empty()))
            })
            .collect();
        borrowers.sort_by(|((ra, ca), ua), ((rb, cb), ub)| {
            ratio_cmp(
                **ub,
                policy.share(rb, *cb) as u128,
                **ua,
                policy.share(ra, *ca) as u128,
            )
            .then_with(|| ra.cmp(rb))
            .then_with(|| ca.cmp(cb))
        });
        let mut selected = None;
        for ((repo, category), _) in borrowers {
            let mut candidates: Vec<_> = proposed
                .iter()
                .filter_map(|(sha, charge)| {
                    if *sha == hash || charge.pinned {
                        return None;
                    }
                    let group = charge.groups.get(category)?.get(repo)?;
                    Some((sha, charge, group))
                })
                .collect();
            candidates.sort_by(|(ha, _, a), (hb, _, b)| {
                a.newest_run_at
                    .cmp(&b.newest_run_at)
                    .then_with(|| a.newest_run_id.cmp(&b.newest_run_id))
                    .then_with(|| ha.cmp(hb))
            });
            for (sha, charge, _) in candidates {
                let categories: BTreeSet<_> = if physical_pressure {
                    if !charge.physical {
                        continue;
                    }
                    // Category pressure cannot consume another category's history,
                    // even when the same admission also exceeds the physical cap.
                    if !pressured_categories.is_empty()
                        && charge
                            .groups
                            .keys()
                            .any(|c| !pressured_categories.contains(c))
                    {
                        continue;
                    }
                    charge.groups.keys().copied().collect()
                } else {
                    BTreeSet::from([*category])
                };
                let safe = !categories.is_empty()
                    && categories.iter().all(|c| {
                        c.is_ci()
                            && charge.groups[c].iter().all(|(r, g)| {
                                g.evictable
                                    && usage.repositories[&(r.clone(), *c)]
                                        >= charge.bytes as u128 + policy.share(r, *c) as u128
                            })
                    });
                if safe {
                    selected = Some(Victim {
                        hash: *sha,
                        categories,
                    });
                    break;
                }
            }
            if selected.is_some() {
                break;
            }
        }
        let Some(victim) = selected else {
            return (Decision::Refuse, Some("no_safe_victim"));
        };
        let charge = proposed
            .get_mut(&victim.hash)
            .expect("selected charge exists");
        for category in &victim.categories {
            charge.groups.remove(category);
        }
        if charge.groups.is_empty() {
            charge.physical = false;
        }
        victims.push(victim);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> BudgetPolicy {
        BudgetPolicy {
            total_bytes: 200,
            member_bytes: 0,
            non_member_bytes: 0,
            log_bytes: 100,
            artifact_bytes: 100,
            default_share: Shares {
                logs: 40,
                artifacts: 40,
            },
            repositories: BTreeMap::new(),
        }
    }
    fn charge(repo: &str, bytes: u64, time: u64) -> Charge {
        Charge {
            bytes,
            physical: true,
            pinned: false,
            groups: BTreeMap::from([(
                Category::CiLog,
                BTreeMap::from([(
                    repo.into(),
                    Group {
                        newest_run_at: time,
                        newest_run_id: time.to_string(),
                        evictable: true,
                    },
                )]),
            )]),
        }
    }
    fn hash(n: u8) -> Sha256 {
        Sha256([n; 32])
    }

    #[test]
    fn diagnostics_distinguish_size_pressure_and_bounded_planning() {
        let mut policy = policy();
        assert_eq!(
            plan_with_reason(&policy, &Snapshot::new(), hash(0), charge("a", 101, 0)),
            (Decision::Refuse, Some("incoming_exceeds_limit"))
        );
        let mut pinned = charge("a", 50, 0);
        pinned.pinned = true;
        assert_eq!(
            plan_with_reason(
                &policy,
                &Snapshot::from([(hash(1), pinned)]),
                hash(0),
                charge("a", 60, 1)
            ),
            (Decision::Refuse, Some("no_safe_victim"))
        );
        policy.default_share.logs = 0;
        let snapshot: Snapshot = (1..=65)
            .map(|n| (hash(n), charge("a", 1, n.into())))
            .collect();
        assert_eq!(
            plan_with_reason(&policy, &snapshot, hash(0), charge("a", 100, 100)),
            (Decision::Refuse, Some("victim_limit_reached"))
        );
        assert_eq!(
            plan_with_reason(&policy, &Snapshot::new(), hash(0), charge("a", 1, 0)),
            (Decision::Admit, None)
        );
    }

    #[test]
    fn borrowing_and_oldest_first_preserve_other_repository_share() {
        let mut snapshot = Snapshot::from([
            (hash(1), charge("a", 40, 1)),
            (hash(2), charge("a", 10, 2)),
            (hash(3), charge("a", 20, 3)),
            (hash(4), charge("b", 10, 4)),
        ]);
        assert_eq!(
            plan(&policy(), &snapshot, hash(5), charge("b", 10, 5)),
            Decision::Admit
        );
        assert_eq!(
            plan(&policy(), &snapshot, hash(5), charge("b", 30, 5)),
            Decision::Reclaim(vec![Victim {
                hash: hash(2),
                categories: BTreeSet::from([Category::CiLog])
            }])
        );
        snapshot.remove(&hash(2));
        snapshot.remove(&hash(3));
        snapshot.insert(hash(4), charge("b", 40, 4));
        assert_eq!(
            plan(&policy(), &snapshot, hash(5), charge("c", 30, 5)),
            Decision::Refuse
        );
    }

    #[test]
    fn shared_hash_requires_all_charged_repositories_to_have_excess() {
        let mut shared = charge("a", 30, 1);
        shared.groups.get_mut(&Category::CiLog).unwrap().insert(
            "b".into(),
            charge("b", 30, 1).groups[&Category::CiLog]["b"].clone(),
        );
        let snapshot = Snapshot::from([
            (hash(1), shared),
            (hash(2), charge("a", 40, 2)),
            (hash(3), charge("b", 20, 3)),
        ]);
        assert_eq!(Usage::of(&snapshot).physical, 90);
        assert_eq!(
            plan(&policy(), &snapshot, hash(4), charge("c", 20, 4)),
            Decision::Refuse
        );
    }

    #[test]
    fn category_reclamation_does_not_pretend_to_free_shared_physical_bytes() {
        let mut shared = charge("a", 30, 1);
        shared.groups.insert(
            Category::Member,
            BTreeMap::from([(
                "a".into(),
                Group {
                    newest_run_at: 1,
                    newest_run_id: "1".into(),
                    evictable: false,
                },
            )]),
        );
        let snapshot = Snapshot::from([(hash(1), shared), (hash(2), charge("a", 40, 2))]);
        let mut p = policy();
        p.total_bytes = 100;
        p.member_bytes = 30;
        assert_eq!(
            plan(&p, &snapshot, hash(3), charge("b", 40, 3)),
            Decision::Refuse
        );
        p.total_bytes = 200;
        assert!(matches!(
            plan(&p, &snapshot, hash(3), charge("b", 40, 3)),
            Decision::Reclaim(_)
        ));
    }

    #[test]
    fn no_partial_plan_when_reclamation_is_insufficient() {
        let snapshot = Snapshot::from([
            (hash(1), charge("a", 20, 1)),
            (hash(2), charge("a", 40, 2)),
            (hash(3), charge("b", 40, 3)),
        ]);
        assert_eq!(
            plan(&policy(), &snapshot, hash(4), charge("c", 30, 4)),
            Decision::Refuse
        );
    }

    #[test]
    fn pinned_transfers_and_unverified_reasons_are_not_victims() {
        let mut c = charge("a", 100, 1);
        c.pinned = true;
        let mut p = policy();
        p.default_share = Shares::default();
        assert_eq!(
            plan(
                &p,
                &Snapshot::from([(hash(1), c.clone())]),
                hash(2),
                charge("b", 1, 2)
            ),
            Decision::Refuse
        );
        c.pinned = false;
        c.groups
            .get_mut(&Category::CiLog)
            .unwrap()
            .get_mut("a")
            .unwrap()
            .evictable = false;
        assert_eq!(
            plan(
                &p,
                &Snapshot::from([(hash(1), c)]),
                hash(2),
                charge("b", 1, 2)
            ),
            Decision::Refuse
        );
    }

    #[test]
    fn shares_and_partitions_are_validated_without_enabling_repositories() {
        let p = policy();
        assert!(p
            .validate(&BTreeSet::from(["a".into(), "b".into()]))
            .is_ok());
        assert!(p
            .validate(&BTreeSet::from(["a".into(), "b".into(), "c".into()]))
            .is_err());
        let mut p = p;
        p.repositories.insert("unknown".into(), Shares::default());
        assert!(p.validate(&BTreeSet::new()).is_err());
        p.repositories.clear();
        p.total_bytes = 199;
        assert!(p.validate(&BTreeSet::new()).is_err());
    }

    #[test]
    fn rational_order_is_exact_even_at_counter_limits() {
        for a in 0..20 {
            for b in 1..20 {
                for c in 0..20 {
                    for d in 1..20 {
                        assert_eq!(ratio_cmp(a, b, c, d), (a * d).cmp(&(c * b)));
                    }
                }
            }
        }
        assert_eq!(
            ratio_cmp(u128::MAX, u64::MAX as u128, u128::MAX - 1, u64::MAX as u128),
            Ordering::Greater
        );
        assert_eq!(ratio_cmp(1, 0, u128::MAX, 1), Ordering::Greater);
    }

    #[test]
    fn proportional_excess_wins_over_absolute_usage() {
        let mut p = policy();
        p.repositories.insert(
            "b".into(),
            Shares {
                logs: 10,
                artifacts: 0,
            },
        );
        let snapshot = Snapshot::from([
            (hash(1), charge("a", 40, 1)),
            (hash(2), charge("a", 30, 2)),
            (hash(3), charge("b", 10, 3)),
            (hash(4), charge("b", 10, 4)),
        ]);
        assert_eq!(
            plan(&p, &snapshot, hash(5), charge("c", 20, 5)),
            Decision::Reclaim(vec![Victim {
                hash: hash(3),
                categories: BTreeSet::from([Category::CiLog]),
            }])
        );
    }

    #[test]
    fn artifact_pressure_cannot_evict_logs_or_an_oversized_admission_evict_anything() {
        let mut p = policy();
        p.default_share = Shares::default();
        let mut artifact = charge("a", 100, 1);
        let groups = artifact.groups.remove(&Category::CiLog).unwrap();
        artifact.groups.insert(Category::CiArtifact, groups);
        let snapshot =
            Snapshot::from([(hash(1), charge("a", 100, 1)), (hash(2), artifact.clone())]);
        artifact.bytes = 1;
        assert_eq!(
            plan(&p, &snapshot, hash(3), artifact.clone()),
            Decision::Reclaim(vec![Victim {
                hash: hash(2),
                categories: BTreeSet::from([Category::CiArtifact]),
            }])
        );
        artifact.bytes = 101;
        assert_eq!(plan(&p, &snapshot, hash(3), artifact), Decision::Refuse);
    }
    #[test]
    fn zero_category_cap_disables_even_empty_blob_admission() {
        let mut policy = policy();
        policy.log_bytes = 0;
        policy.default_share.logs = 0;
        let incoming = charge("a", 0, 1);
        assert_eq!(
            plan(&policy, &Snapshot::new(), Sha256([0; 32]), incoming),
            Decision::Refuse
        );
    }
}
