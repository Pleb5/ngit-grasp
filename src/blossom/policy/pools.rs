//! Relay-total pools: which pool a blob draws on and whether it fits.

use serde::{Deserialize, Serialize};

use crate::blossom::types::{AuthorRole, Pool};

/// Cached charged bytes and blob count for one pool.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolUsage {
    pub bytes: u64,
    pub blobs: u64,
}

impl PoolUsage {
    pub fn charge(&mut self, bytes: u64) {
        self.bytes = self.bytes.saturating_add(bytes);
        self.blobs = self.blobs.saturating_add(1);
    }

    pub fn uncharge(&mut self, bytes: u64) {
        self.bytes = self.bytes.saturating_sub(bytes);
        self.blobs = self.blobs.saturating_sub(1);
    }
}

/// Member if any live reason has a member role. Role decides which pool
/// pays, never how long a blob lives.
pub fn pool_for(reasons: impl IntoIterator<Item = AuthorRole>) -> Pool {
    if reasons
        .into_iter()
        .any(|role| Pool::from(role) == Pool::Member)
    {
        Pool::Member
    } else {
        Pool::NonMember
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Admit,
    Refuse(Pool),
}

/// Whether a blob of `size` fits `pool` under `allowance` (`None` is
/// unlimited). Refuse-never-evict: nothing is released to make room.
pub fn admit(pool: Pool, usage: &PoolUsage, allowance: Option<u64>, size: u64) -> Admission {
    match allowance {
        Some(allowance) if usage.bytes.saturating_add(size) > allowance => Admission::Refuse(pool),
        _ => Admission::Admit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_member_reason_selects_member_pool() {
        assert_eq!(pool_for([]), Pool::NonMember);
        assert_eq!(pool_for([AuthorRole::Other]), Pool::NonMember);
        assert_eq!(
            pool_for([AuthorRole::Other, AuthorRole::Maintainer]),
            Pool::Member
        );
        assert_eq!(pool_for([AuthorRole::Member]), Pool::Member);
    }

    #[test]
    fn admission_respects_allowance() {
        let usage = PoolUsage {
            bytes: 90,
            blobs: 3,
        };
        assert_eq!(
            admit(Pool::NonMember, &usage, Some(100), 10),
            Admission::Admit
        );
        assert_eq!(
            admit(Pool::NonMember, &usage, Some(100), 11),
            Admission::Refuse(Pool::NonMember)
        );
        assert_eq!(
            admit(Pool::Member, &usage, None, u64::MAX),
            Admission::Admit
        );
    }

    #[test]
    fn usage_saturates() {
        let mut usage = PoolUsage::default();
        usage.charge(5);
        usage.uncharge(10);
        usage.uncharge(1);
        assert_eq!(usage, PoolUsage::default());
    }
}
