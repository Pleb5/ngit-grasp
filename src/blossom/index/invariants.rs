//! The index invariants, checked in tests after every scripted operation on
//! both backends.

use std::collections::{BTreeMap, BTreeSet};

use nostr_sdk::prelude::Timestamp;

use super::{codec, Index, RefusedEntry, Table, View, WorkItem};
use crate::blossom::policy::PoolUsage;
use crate::blossom::types::{BlobRecord, Ownership, Pool, Reference, ReferenceState, WorkKind};

/// Panic with a description of the first violated invariant.
pub async fn check(index: &Index, now: Timestamp) {
    let violations = index
        .read(move |view| Ok(violations(view, now)))
        .await
        .expect("read index");
    assert!(
        violations.is_empty(),
        "index invariants violated:\n{}",
        violations.join("\n")
    );
}

fn all(view: &View, table: Table) -> Vec<(Vec<u8>, Vec<u8>)> {
    view.range(table, &[], None, usize::MAX).expect("range")
}

pub fn violations(view: &View, now: Timestamp) -> Vec<String> {
    let mut out = Vec::new();
    let refs: Vec<Reference> = all(view, Table::Refs)
        .into_iter()
        .map(|(_, value)| codec::decode(&value).expect("ref decodes"))
        .collect();
    let blobs: BTreeMap<_, BlobRecord> = all(view, Table::Blobs)
        .into_iter()
        .map(|(_, value)| {
            let blob: BlobRecord = codec::decode(&value).expect("blob decodes");
            (blob.sha256, blob)
        })
        .collect();

    // 1. refs ⇔ event_refs ⇔ author_refs.
    let ref_keys: BTreeSet<_> = refs
        .iter()
        .map(|r| codec::event_ref_key(&r.event_id, r.sha256))
        .collect();
    let event_keys: BTreeSet<_> = all(view, Table::EventRefs)
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    if ref_keys != event_keys {
        out.push("1: refs and event_refs disagree".into());
    }
    let author_expected: BTreeSet<_> = refs
        .iter()
        .map(|r| codec::author_ref_key(&r.author, &r.event_id, r.sha256))
        .collect();
    let author_keys: BTreeSet<_> = all(view, Table::AuthorRefs)
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    if author_expected != author_keys {
        out.push("1: refs and author_refs disagree".into());
    }

    // 2. Deadline rows name existing served or history references with that
    // deadline, and every such reference with a future deadline has a row.
    let plans = &view.policy().plans;
    let expected: BTreeMap<Vec<u8>, &Reference> = refs
        .iter()
        .filter(|r| {
            matches!(
                r.state,
                ReferenceState::Served | ReferenceState::History { .. }
            )
        })
        .filter_map(|r| {
            plans
                .deadline(r)
                .map(|d| (codec::deadline_key(d, r.sha256, &r.event_id), r))
        })
        .collect();
    let rows: BTreeSet<_> = all(view, Table::Deadlines)
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    for row in &rows {
        if !expected.contains_key(row) {
            out.push(format!(
                "2: stray deadline row {:?}",
                codec::parse_deadline_key(row)
            ));
        }
    }
    for (key, reference) in &expected {
        let (deadline, _, _) = codec::parse_deadline_key(key).expect("key");
        if deadline > now && !rows.contains(key) {
            out.push(format!(
                "2: missing deadline row for {}/{}",
                reference.sha256, reference.event_id
            ));
        }
    }

    let mut charged: BTreeMap<Pool, PoolUsage> = BTreeMap::new();
    let work_rows: BTreeMap<Vec<u8>, WorkItem> = all(view, Table::Work)
        .into_iter()
        .map(|(k, v)| (k, codec::decode(&v).expect("work decodes")))
        .collect();
    let refused_rows: BTreeSet<Vec<u8>> = all(view, Table::Refused)
        .into_iter()
        .map(|(k, v)| {
            let _: RefusedEntry = codec::decode(&v).expect("refused decodes");
            k
        })
        .collect();
    let mut named_work = BTreeSet::new();
    let mut expected_refused = BTreeSet::new();

    for (sha, blob) in &blobs {
        let blob_refs: Vec<&Reference> = refs.iter().filter(|r| r.sha256 == *sha).collect();
        let reasons = blob_refs.iter().filter(|r| plans.is_reason(r, now)).count();
        let wanted = reasons > 0 && !blob.outcome.is_size_cap();
        let stray = blob.stray_since.is_some();
        let kind = blob.work.map(|(kind, _)| kind);

        // 3. Owned or releasing ⇔ charged, strays excepted.
        match (
            matches!(
                blob.ownership,
                Ownership::Owned { .. } | Ownership::Releasing
            ),
            blob.charged.is_some(),
            stray,
        ) {
            (true, true, false) | (false, false, _) | (true, false, true) => {}
            _ => out.push(format!(
                "3: {sha} ownership {:?} charged {:?}",
                blob.ownership, blob.charged
            )),
        }
        if let Some((pool, bytes)) = blob.charged {
            charged.entry(pool).or_default().charge(bytes);
        }

        // 5. Wanted and not owned, not refused: a retain item.
        let unowned = matches!(
            blob.ownership,
            Ownership::Unknown
                | Ownership::NotOwned
                | Ownership::Lost { .. }
                | Ownership::Releasing
        );
        if wanted && unowned && !blob.outcome.is_refused() && kind != Some(WorkKind::Retain) {
            out.push(format!(
                "5: {sha} wanted, {:?}, no retain item ({kind:?})",
                blob.ownership
            ));
        }
        // 6. Not wanted and owned (or releasing): a release item.
        let holding = blob.ownership.is_owned() && !stray || blob.ownership == Ownership::Releasing;
        if !wanted && holding && kind != Some(WorkKind::Release) {
            out.push(format!(
                "6: {sha} unwanted, {:?}, no release item ({kind:?})",
                blob.ownership
            ));
        }

        // 7. blobs.work names its row.
        if let Some((kind, due)) = blob.work {
            let key = codec::work_key(due, kind, *sha);
            if !work_rows.contains_key(&key) {
                out.push(format!("7: {sha} names a missing work row"));
            }
            named_work.insert(key);
        }

        // 8. Refused-for-allowance blobs have exactly their row.
        if let Some(key) = super::Tx::refused_row(blob) {
            expected_refused.insert(key);
        }

        // 9. References mirror the outcome.
        for reference in &blob_refs {
            if reference.outcome != blob.outcome {
                out.push(format!("9: {sha}/{} outcome differs", reference.event_id));
            }
        }

        // 10. Rows without references are owned, releasing, or strays.
        if blob_refs.is_empty()
            && !blob.ownership.is_owned()
            && blob.ownership != Ownership::Releasing
            && !stray
        {
            out.push(format!(
                "10: {sha} has no references and is {:?}",
                blob.ownership
            ));
        }
    }
    for reference in &refs {
        if !blobs.contains_key(&reference.sha256) {
            out.push(format!("refs: {} has no blob row", reference.sha256));
        }
    }

    // 4. Pools equal the sum of charges.
    for pool in Pool::ALL {
        let stored = view.pool_usage(pool).expect("pool");
        let expected = charged.get(&pool).copied().unwrap_or_default();
        if stored != expected {
            out.push(format!(
                "4: pool {pool:?} is {stored:?}, charges sum to {expected:?}"
            ));
        }
    }
    let mut reserved = [0u64; 2];
    for (key, value) in all(view, Table::Reservations) {
        let sha = codec::parse_blob_key(&key).expect("reservation key");
        let row: super::Reservation = codec::decode(&value).expect("reservation decodes");
        let charge = view.blob(sha).expect("blob").and_then(|blob| blob.charged);
        reserved[super::pool_slot(row.pool)] += super::reservation_extra(&row, charge);
    }
    let totals: [u64; 2] = view
        .accounting_meta(super::RESERVATION_TOTALS)
        .expect("reservation totals");
    if totals != reserved {
        out.push(format!(
            "reservations: totals {totals:?}, row sum {reserved:?}"
        ));
    }

    // 7. No orphan work rows.
    for key in work_rows.keys() {
        if !named_work.contains(key) {
            out.push(format!(
                "7: orphan work row {:?}",
                codec::parse_work_key(key)
            ));
        }
    }
    // 8. Refused rows match.
    if expected_refused != refused_rows {
        out.push("8: refused rows disagree with refused outcomes".into());
    }
    out
}
