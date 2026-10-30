//! Key and value encodings shared by both backends.
//!
//! Keys are fixed-width big-endian byte strings so range scans mean the same
//! thing in LMDB and in a `BTreeMap<Vec<u8>, Vec<u8>>`. Values are JSON
//! objects `{"v": 1, "value": ...}`; old versions are decoded here until
//! removed.

use nostr_sdk::prelude::{EventId, PublicKey, Timestamp};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::blossom::types::{Pool, Sha256, WorkKind};

pub const VALUE_VERSION: u8 = 1;

#[derive(Serialize)]
struct VersionedRef<'a, T> {
    v: u8,
    value: &'a T,
}

#[derive(Deserialize)]
struct Versioned<T> {
    v: u8,
    value: T,
}

pub fn encode<T: Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec(&VersionedRef {
        v: VALUE_VERSION,
        value,
    })
    .expect("index values serialise")
}

pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, String> {
    let versioned: Versioned<T> =
        serde_json::from_slice(bytes).map_err(|error| format!("malformed value: {error}"))?;
    if versioned.v != VALUE_VERSION {
        return Err(format!("unsupported value version {}", versioned.v));
    }
    Ok(versioned.value)
}

/// The smallest key greater than every key with this prefix, or `None` when
/// the prefix is all `0xff`.
pub fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    while let Some(last) = end.pop() {
        if last < 0xff {
            end.push(last + 1);
            return Some(end);
        }
    }
    None
}

/// Inclusive lower bound strictly after one complete key. Appending zero
/// advances even past an all-0xff key; unlike a prefix bound, it never wraps.
/// For our fixed-width table keys, no row can equal this longer bound.
pub fn after_key(key: &[u8]) -> Vec<u8> {
    let mut next = key.to_vec();
    next.push(0);
    next
}

pub fn event_bytes(id: &EventId) -> [u8; 32] {
    id.to_bytes()
}

pub fn pubkey_bytes(key: &PublicKey) -> [u8; 32] {
    key.to_bytes()
}

fn sha_at(bytes: &[u8], at: usize) -> Option<Sha256> {
    bytes
        .get(at..at + 32)
        .and_then(|slice| <[u8; 32]>::try_from(slice).ok())
        .map(Sha256)
}

fn event_at(bytes: &[u8], at: usize) -> Option<EventId> {
    bytes
        .get(at..at + 32)
        .and_then(|slice| EventId::from_slice(slice).ok())
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    bytes
        .get(at..at + 8)
        .and_then(|slice| <[u8; 8]>::try_from(slice).ok())
        .map(u64::from_be_bytes)
}

pub fn blob_key(sha: Sha256) -> Vec<u8> {
    sha.0.to_vec()
}

pub fn parse_blob_key(key: &[u8]) -> Option<Sha256> {
    (key.len() == 32).then(|| sha_at(key, 0)).flatten()
}

pub fn ref_key(sha: Sha256, event: &EventId) -> Vec<u8> {
    [&sha.0[..], &event_bytes(event)].concat()
}

pub fn parse_ref_key(key: &[u8]) -> Option<(Sha256, EventId)> {
    if key.len() != 64 {
        return None;
    }
    Some((sha_at(key, 0)?, event_at(key, 32)?))
}

pub fn event_ref_key(event: &EventId, sha: Sha256) -> Vec<u8> {
    [&event_bytes(event)[..], &sha.0].concat()
}

pub fn parse_event_ref_key(key: &[u8]) -> Option<(EventId, Sha256)> {
    if key.len() != 64 {
        return None;
    }
    Some((event_at(key, 0)?, sha_at(key, 32)?))
}

pub fn author_ref_key(author: &PublicKey, event: &EventId, sha: Sha256) -> Vec<u8> {
    [&pubkey_bytes(author)[..], &event_bytes(event), &sha.0].concat()
}

pub fn parse_author_ref_key(key: &[u8]) -> Option<(EventId, Sha256)> {
    if key.len() != 96 {
        return None;
    }
    Some((event_at(key, 32)?, sha_at(key, 64)?))
}

pub fn deadline_key(deadline: Timestamp, sha: Sha256, event: &EventId) -> Vec<u8> {
    [
        &deadline.as_secs().to_be_bytes()[..],
        &sha.0,
        &event_bytes(event),
    ]
    .concat()
}

pub fn parse_deadline_key(key: &[u8]) -> Option<(Timestamp, Sha256, EventId)> {
    if key.len() != 72 {
        return None;
    }
    Some((
        Timestamp::from(u64_at(key, 0)?),
        sha_at(key, 8)?,
        event_at(key, 40)?,
    ))
}

/// Exclusive upper bound for keys whose leading timestamp is `<= at`.
pub fn time_bound(at: Timestamp) -> Vec<u8> {
    at.as_secs().saturating_add(1).to_be_bytes().to_vec()
}

pub fn work_key(due: Timestamp, kind: WorkKind, sha: Sha256) -> Vec<u8> {
    [&due.as_secs().to_be_bytes()[..], &[kind.code()], &sha.0].concat()
}

pub fn parse_work_key(key: &[u8]) -> Option<(Timestamp, WorkKind, Sha256)> {
    if key.len() != 41 {
        return None;
    }
    Some((
        Timestamp::from(u64_at(key, 0)?),
        WorkKind::from_code(key[8])?,
        sha_at(key, 9)?,
    ))
}

pub fn refused_key(pool: Pool, refused_at: Timestamp, sha: Sha256) -> Vec<u8> {
    [
        &[pool.code()][..],
        &refused_at.as_secs().to_be_bytes(),
        &sha.0,
    ]
    .concat()
}

pub fn parse_refused_key(key: &[u8]) -> Option<(Pool, Timestamp, Sha256)> {
    if key.len() != 41 {
        return None;
    }
    Some((
        Pool::from_code(key[0])?,
        Timestamp::from(u64_at(key, 1)?),
        sha_at(key, 9)?,
    ))
}

pub fn pool_key(pool: Pool) -> Vec<u8> {
    vec![pool.code()]
}

pub fn meta_key(name: &str) -> Vec<u8> {
    name.as_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadline_and_work_key_order_is_numeric_order() {
        let sha_low = Sha256([0xff; 32]);
        let sha_high = Sha256([0x00; 32]);
        let event = EventId::from_byte_array([1; 32]);
        let times = [0u64, 1, 255, 256, 65_535, 1 << 32, u64::MAX - 1];
        for pair in times.windows(2) {
            let (a, b) = (Timestamp::from(pair[0]), Timestamp::from(pair[1]));
            assert!(deadline_key(a, sha_low, &event) < deadline_key(b, sha_high, &event));
            assert!(
                work_key(a, WorkKind::Verify, sha_low) < work_key(b, WorkKind::Retain, sha_high)
            );
            assert!(time_bound(a) <= deadline_key(b, sha_high, &event));
            assert!(deadline_key(a, sha_low, &event) < time_bound(a));
        }
    }

    #[test]
    fn keys_round_trip() {
        let sha = Sha256([7; 32]);
        let event = EventId::from_byte_array([8; 32]);
        let author = nostr_sdk::prelude::Keys::generate().public_key();
        assert_eq!(parse_ref_key(&ref_key(sha, &event)), Some((sha, event)));
        assert_eq!(
            parse_event_ref_key(&event_ref_key(&event, sha)),
            Some((event, sha))
        );
        assert_eq!(
            parse_author_ref_key(&author_ref_key(&author, &event, sha)),
            Some((event, sha))
        );
        let at = Timestamp::from(42);
        assert_eq!(
            parse_deadline_key(&deadline_key(at, sha, &event)),
            Some((at, sha, event))
        );
        assert_eq!(
            parse_work_key(&work_key(at, WorkKind::Release, sha)),
            Some((at, WorkKind::Release, sha))
        );
        assert_eq!(
            parse_refused_key(&refused_key(Pool::NonMember, at, sha)),
            Some((Pool::NonMember, at, sha))
        );
        assert_eq!(parse_blob_key(&blob_key(sha)), Some(sha));
        assert!(parse_ref_key(&[0; 63]).is_none());
    }

    #[test]
    fn values_carry_a_version() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct Row {
            a: u32,
        }
        let bytes = encode(&Row { a: 5 });
        assert_eq!(
            String::from_utf8(bytes.clone()).unwrap(),
            r#"{"v":1,"value":{"a":5}}"#
        );
        assert_eq!(decode::<Row>(&bytes).unwrap(), Row { a: 5 });
        assert!(decode::<Row>(br#"{"v":2,"value":{"a":5}}"#).is_err());
        assert!(decode::<Row>(b"garbage").is_err());
    }

    #[test]
    fn after_key_advances_past_the_maximum_key() {
        assert_eq!(after_key(&[0xff, 0xff]), vec![0xff, 0xff, 0]);
        for key in [vec![0, 0], vec![1, 0xff], vec![0xff, 0xff]] {
            assert!(after_key(&key) > key);
        }
        assert!(after_key(&[1, 0xff]) < vec![2, 0]);
    }

    #[test]
    fn prefix_end_increments() {
        assert_eq!(prefix_end(&[1, 2]), Some(vec![1, 3]));
        assert_eq!(prefix_end(&[1, 0xff]), Some(vec![2]));
        assert_eq!(prefix_end(&[0xff]), None);
    }
}
