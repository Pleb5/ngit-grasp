//! Plain data shared by every seam of the retention module.
//!
//! Nothing here performs I/O. Types use `nostr` primitives only, so the
//! module's boundaries stay free of relay types.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use nostr_sdk::prelude::Url;
use nostr_sdk::prelude::{EventId, PublicKey, Timestamp};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A SHA-256 blob hash: lowercase hex on the wire, 32 raw bytes in keys.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sha256(pub [u8; 32]);

impl Sha256 {
    /// Parse exactly 64 hex characters, case-insensitively.
    pub fn parse_hex(value: &str) -> Option<Self> {
        if value.len() != 64 {
            return None;
        }
        let mut bytes = [0u8; 32];
        for (index, chunk) in value.as_bytes().chunks(2).enumerate() {
            let high = hex_value(chunk[0])?;
            let low = hex_value(chunk[1])?;
            bytes[index] = (high << 4) | low;
        }
        Some(Self(bytes))
    }

    /// Hash arbitrary bytes.
    pub fn digest(bytes: &[u8]) -> Self {
        Self(bitcoin_hashes::sha256::Hash::hash(bytes).to_byte_array())
    }

    pub fn to_hex(&self) -> String {
        let mut out = String::with_capacity(64);
        for byte in self.0 {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
        out
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

const HEX: &[u8; 16] = b"0123456789abcdef";

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

impl fmt::Display for Sha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Sha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Sha256({})", self.to_hex())
    }
}

impl FromStr for Sha256 {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse_hex(value).ok_or_else(|| format!("not a 64-character hex SHA-256: {value}"))
    }
}

impl Serialize for Sha256 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Sha256 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}

/// The author's relationship to the event's repositories. Resolved by the
/// integration, never by this module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorRole {
    /// Confirmed maintainer of a repository the event relates to (maintainer
    /// protocol roster). Repository-scoped. The only role the class function
    /// reads, so only maintainers publish release artifacts.
    Maintainer,
    /// An author the service vouches for regardless of repository, such as a
    /// future paid subscriber. Service-scoped. Empty set in the first version.
    /// Read only by pool selection.
    Member,
    /// Everyone else, including invitees and former maintainers.
    Other,
}

/// Which relay-total allowance a retained blob is charged to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Pool {
    Member,
    NonMember,
}

impl Pool {
    pub const ALL: [Pool; 2] = [Pool::Member, Pool::NonMember];

    /// Stable one-byte key prefix.
    pub fn code(self) -> u8 {
        match self {
            Pool::Member => 1,
            Pool::NonMember => 2,
        }
    }

    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Pool::Member),
            2 => Some(Pool::NonMember),
            _ => None,
        }
    }

    /// Metric label value.
    pub fn label(self) -> &'static str {
        match self {
            Pool::Member => "member",
            Pool::NonMember => "non_member",
        }
    }
}

impl From<AuthorRole> for Pool {
    fn from(role: AuthorRole) -> Self {
        match role {
            AuthorRole::Maintainer | AuthorRole::Member => Pool::Member,
            AuthorRole::Other => Pool::NonMember,
        }
    }
}

/// A repository coordinate an event relates to.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RepoCoordinate {
    pub kind: u16,
    pub owner: PublicKey,
    pub identifier: String,
    /// Hosted by this relay. Recorded for every coordinate; charged only when
    /// true.
    pub hosted: bool,
}

/// What extraction produces. No policy applied yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedReference {
    pub sha256: Sha256,
    pub sources: Vec<Url>,
    pub mime: Option<String>,
    pub declared_size: Option<u64>,
    pub rule_id: String,
}

/// Where the referencing event currently lives in the relay's stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ReferenceState {
    Served,
    Provisional,
    History { superseded_at: Timestamp },
    Held { since: Timestamp },
}

impl ReferenceState {
    /// Metric label value.
    pub fn label(&self) -> &'static str {
        match self {
            ReferenceState::Served => "served",
            ReferenceState::Provisional => "provisional",
            ReferenceState::History { .. } => "history",
            ReferenceState::Held { .. } => "held",
        }
    }
}

/// Why a blob is not retained.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", content = "detail", rename_all = "snake_case")]
pub enum RefusalReason {
    Allowance(Pool),
    SizeCap,
    NoSource,
    Permanent(String),
    Parked,
}

/// The retention outcome of a blob, mirrored onto its references.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    Pending,
    Retained,
    Refused {
        reason: RefusalReason,
        at: Timestamp,
    },
}

impl Outcome {
    pub fn refused(reason: RefusalReason, at: Timestamp) -> Self {
        Outcome::Refused { reason, at }
    }

    /// The pool when refused for allowance.
    pub fn allowance_pool(&self) -> Option<Pool> {
        match self {
            Outcome::Refused {
                reason: RefusalReason::Allowance(pool),
                ..
            } => Some(*pool),
            _ => None,
        }
    }

    pub fn is_size_cap(&self) -> bool {
        matches!(
            self,
            Outcome::Refused {
                reason: RefusalReason::SizeCap,
                ..
            }
        )
    }

    pub fn is_refused(&self) -> bool {
        matches!(self, Outcome::Refused { .. })
    }
}

/// One row per `(sha256, event_id)`: the source of truth.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reference {
    /// Bounded expansion of a hash-addressed individual-file CI manifest.
    #[serde(default)]
    pub manifest: Option<crate::blossom::manifest::Expansion>,
    /// Absent on legacy rows. Budget-enabled admission persists explicit scopes
    /// separately from event lifecycle; an empty set retains no bytes.
    #[serde(default)]
    pub budget: Option<ReferenceBudget>,
    pub sha256: Sha256,
    pub event_id: EventId,
    pub event_kind: u16,
    pub author: PublicKey,
    pub author_role: AuthorRole,
    /// Hosted and unhosted coordinates.
    pub repositories: Vec<RepoCoordinate>,
    pub sources: Vec<Url>,
    /// The author's BUD-03 list at record time.
    pub fallback_servers: Vec<Url>,
    pub mime: Option<String>,
    pub declared_size: Option<u64>,
    /// Class id, remembered across states.
    pub class: String,
    /// Plan id from the resolver at record time.
    pub plan: String,
    /// Signed event timestamp. Legacy rows fall back to first-seen until replayed.
    #[serde(default)]
    pub event_created_at: Option<Timestamp>,
    /// First-seen time; never reset.
    pub accepted_at: Timestamp,
    pub state: ReferenceState,
    pub state_changed_at: Timestamp,
    /// Cached copy of the blob's outcome.
    pub outcome: Outcome,
    pub rule_id: String,
}

/// Immutable verified run provenance. The adapter checks the signed evidence;
/// the index only consumes this value and never infers trust from an event kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiRun {
    pub id: String,
    pub created_at: Timestamp,
    pub coordinator: PublicKey,
    pub allocation: Option<EventId>,
    pub authorization: EventId,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferenceBudget {
    pub run: Option<CiRun>,
    /// Fresh proof permits new admission; expiry does not discard retained history.
    #[serde(default)]
    pub authorized_until: Option<Timestamp>,
    pub admitted: BTreeSet<String>,
    /// Reserved estimate until the keeper confirms the hash's physical size.
    #[serde(default)]
    pub bytes: u64,
}

impl RepoCoordinate {
    pub fn address(&self) -> String {
        format!("{}:{}:{}", self.kind, self.owner, self.identifier)
    }
}

/// Accounting scopes derived from a reference. Recorded for work package 7;
/// only `Total` is enforced in the first version.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Scope {
    Repository(RepoCoordinate),
    Author(PublicKey),
    Total(Pool),
}

impl Reference {
    /// Hosted repositories, the author, and the relay-total pool for the
    /// author's role. Unhosted coordinates never appear.
    pub fn scopes(&self) -> Vec<Scope> {
        let mut scopes: Vec<Scope> = self
            .repositories
            .iter()
            .filter(|repository| repository.hosted)
            .cloned()
            .map(Scope::Repository)
            .collect();
        scopes.push(Scope::Author(self.author));
        scopes.push(Scope::Total(Pool::from(self.author_role)));
        scopes
    }

    pub fn any_hosted_repository(&self) -> bool {
        self.repositories.iter().any(|repository| repository.hosted)
    }
}

/// The keeper's ownership of a blob on the keeper server, as last observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "ownership", rename_all = "snake_case")]
pub enum Ownership {
    /// Never checked.
    Unknown,
    /// The keeper server does not list the keeper.
    NotOwned,
    /// Keeper ownership confirmed by a descriptor or `list`.
    Owned { since: Timestamp },
    /// `DELETE` sent, result uncertain.
    Releasing,
    /// The index said owned and the keeper server disagrees.
    Lost { at: Timestamp },
}

impl Ownership {
    pub fn is_owned(&self) -> bool {
        matches!(self, Ownership::Owned { .. })
    }
}

/// The kind of a queued work item. The discriminant is its key byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkKind {
    Retain = 1,
    Release = 2,
    Verify = 3,
}

impl WorkKind {
    pub fn code(self) -> u8 {
        self as u8
    }

    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(WorkKind::Retain),
            2 => Some(WorkKind::Release),
            3 => Some(WorkKind::Verify),
            _ => None,
        }
    }
}

/// Why a work item was queued; decides which budget it is served from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkOrigin {
    #[default]
    Live,
    Backfill,
    Reconcile,
}

/// One row per blob ever referenced and not yet forgotten.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobRecord {
    pub sha256: Sha256,
    /// Keeper-server-reported; authoritative for charging.
    pub size: Option<u64>,
    pub mime: Option<String>,
    pub first_seen: Timestamp,
    pub ownership: Ownership,
    /// Pool and bytes currently charged.
    pub charged: Option<(Pool, u64)>,
    /// Authoritative; mirrored onto references.
    pub outcome: Outcome,
    /// The one queued item, for replacement.
    pub work: Option<(WorkKind, Timestamp)>,
    pub last_verified_at: Option<Timestamp>,
    /// The keeper server lists it and the index has no reference.
    pub stray_since: Option<Timestamp>,
}

impl BlobRecord {
    pub fn new(sha256: Sha256, first_seen: Timestamp) -> Self {
        Self {
            sha256,
            size: None,
            mime: None,
            first_seen,
            ownership: Ownership::Unknown,
            charged: None,
            outcome: Outcome::Pending,
            work: None,
            last_verified_at: None,
            stray_since: None,
        }
    }
}

/// Why references end. Kept on the log line only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndCause {
    RepositoryIneligible,
    EventRemoved,
    PurgatoryExpired,
    HoldingCleanup,
    ManualEject,
    HistoryDropped,
    ReplacedWithoutHistory,
}

/// What the integration knows about an event when it calls a hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventContext {
    pub author_role: AuthorRole,
    pub repositories: Vec<RepoCoordinate>,
    /// BUD-03 list, may be empty.
    pub author_servers: Vec<Url>,
    /// Relay-observed, not `event.created_at`.
    pub accepted_at: Timestamp,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_hex_round_trip_normalises_case() {
        let upper = "AB".repeat(32);
        let sha = Sha256::parse_hex(&upper).unwrap();
        assert_eq!(sha.to_hex(), "ab".repeat(32));
        assert!(Sha256::parse_hex(&"ab".repeat(31)).is_none());
        assert!(Sha256::parse_hex(&"zz".repeat(32)).is_none());
        let json = serde_json::to_string(&sha).unwrap();
        assert_eq!(serde_json::from_str::<Sha256>(&json).unwrap(), sha);
    }

    #[test]
    fn digest_matches_known_vector() {
        assert_eq!(
            Sha256::digest(b"").to_hex(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn roles_map_to_pools() {
        assert_eq!(Pool::from(AuthorRole::Maintainer), Pool::Member);
        assert_eq!(Pool::from(AuthorRole::Member), Pool::Member);
        assert_eq!(Pool::from(AuthorRole::Other), Pool::NonMember);
    }

    #[test]
    fn unhosted_coordinates_produce_no_scope() {
        let author = nostr_sdk::prelude::Keys::generate().public_key();
        let hosted = RepoCoordinate {
            kind: 30617,
            owner: author,
            identifier: "hosted".into(),
            hosted: true,
        };
        let unhosted = RepoCoordinate {
            identifier: "elsewhere".into(),
            hosted: false,
            ..hosted.clone()
        };
        let reference = Reference {
            manifest: None,
            budget: None,
            sha256: Sha256([1; 32]),
            event_id: EventId::from_byte_array([0; 32]),
            event_kind: 1,
            author,
            author_role: AuthorRole::Other,
            repositories: vec![hosted.clone(), unhosted],
            sources: vec![],
            fallback_servers: vec![],
            mime: None,
            declared_size: None,
            class: "other".into(),
            plan: "default".into(),
            event_created_at: None,
            accepted_at: Timestamp::from(1),
            state: ReferenceState::Served,
            state_changed_at: Timestamp::from(1),
            outcome: Outcome::Pending,
            rule_id: "conversation".into(),
        };
        assert_eq!(
            reference.scopes(),
            vec![
                Scope::Repository(hosted),
                Scope::Author(author),
                Scope::Total(Pool::NonMember)
            ]
        );
    }
}
