//! Individual-file CI manifests inherit the signed event's lifecycle and
//! verified run. Never recursively interpret blobs or accept unsigned scope.

use super::{Inner, Reference, Sha256};
use anyhow::{ensure, Context};
use nostr_sdk::prelude::{Event, Timestamp, Url};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::Arc;

pub const MAX_BYTES: u64 = 1024 * 1024;
pub const MAX_FILES: usize = 4096;
pub const PAGE: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Expansion {
    pub count: Option<usize>,
    pub next: usize,
    pub complete: bool,
}

impl Expansion {
    pub fn from_event(event: &Event, hash: Sha256) -> Option<Self> {
        if !matches!(event.kind.as_u16(), 9841 | 39846) {
            return None;
        }
        let mut matches = event.tags.iter().filter_map(|tag| {
            let t = tag.as_slice();
            if t.first().map(String::as_str) != Some("artifacts")
                || !(2..=5).contains(&t.len())
                || t.get(2).is_some_and(|s| !s.is_empty())
                || super::extract::scan::blob_url(&t[1]).map(|(h, _)| h) != Some(hash)
            {
                return None;
            }
            let count = match t.get(3).filter(|s| !s.is_empty()) {
                Some(s) => {
                    if s.starts_with('0') || !s.bytes().all(|c| c.is_ascii_digit()) {
                        return None;
                    }
                    let n: usize = s.parse().ok()?;
                    if n > MAX_FILES {
                        return None;
                    }
                    Some(n)
                }
                None => None,
            };
            Some(Self {
                count,
                next: 0,
                complete: false,
            })
        });
        let value = matches.next()?;
        matches.next().is_none().then_some(value)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    files: Vec<(String, String, String)>,
}

pub(super) fn parse(bytes: &[u8], expected: Option<usize>) -> anyhow::Result<Vec<(Sha256, Url)>> {
    ensure!(
        bytes.len() as u64 <= MAX_BYTES,
        "CI manifest exceeds byte bound"
    );
    let manifest: Manifest = serde_json::from_slice(bytes)?;
    ensure!(manifest.version == 1, "unsupported CI manifest version");
    ensure!(
        !manifest.files.is_empty() && manifest.files.len() <= MAX_FILES,
        "CI manifest exceeds file bound"
    );
    ensure!(
        expected.is_none_or(|n| n == manifest.files.len()),
        "CI manifest count mismatch"
    );
    let mut paths = BTreeSet::new();
    manifest
        .files
        .into_iter()
        .map(|(url, path, name)| {
            ensure!(
                !name.is_empty()
                    && !name.contains(['/', '\\', '\0'])
                    && name != "."
                    && name != "..",
                "invalid artifact name"
            );
            ensure!(
                !path.is_empty()
                    && !path.contains(['\\', '\0'])
                    && path
                        .split('/')
                        .all(|p| !p.is_empty() && p != "." && p != ".."),
                "invalid artifact path"
            );
            ensure!(
                paths.insert(format!("{name}/{path}")),
                "duplicate artifact destination"
            );
            let (hash, url) = super::extract::scan::blob_url(&url)
                .context("artifact URL must contain a SHA-256")?;
            ensure!(
                url.username().is_empty() && url.password().is_none(),
                "artifact URL contains credentials"
            );
            Ok((hash, url))
        })
        .collect()
}

pub(super) fn candidate(reference: &Reference) -> bool {
    reference.rule_id == "ngit-ci"
        && reference.class == "ci-artifact"
        && reference.manifest.as_ref().is_some_and(|m| !m.complete)
        && reference
            .budget
            .as_ref()
            .is_some_and(|b| b.run.is_some() && !b.admitted.is_empty())
}

pub(super) fn eligible(reference: &Reference, now: Timestamp) -> bool {
    candidate(reference)
        && reference
            .budget
            .as_ref()
            .is_some_and(|b| b.authorized_until.is_some_and(|until| until > now))
}

impl Inner {
    pub(super) async fn expand_manifest(
        self: &Arc<Self>,
        now: Timestamp,
        batch: usize,
    ) -> anyhow::Result<()> {
        if self.cfg.budget_policy.is_none() {
            return Ok(());
        }
        let Some(parent) = self.index.next_manifest(now, batch).await? else {
            return Ok(());
        };
        let Ok(_permit) = self.limiter.keeper() else {
            return Ok(());
        };
        let body = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            self.server.fetch(parent.sha256, MAX_BYTES),
        )
        .await??;
        let manifest = parent.manifest.as_ref().expect("selected manifest");
        let files = parse(&body.read_all()?, manifest.count)?;
        let end = manifest.next.saturating_add(PAGE).min(files.len());
        ensure!(
            manifest.next <= files.len(),
            "manifest cursor beyond content"
        );
        let page = files[manifest.next..end].to_vec();
        let effects = self
            .index
            .record_manifest_page(parent, page, end, end == files.len(), now)
            .await?;
        self.spawn_effects(effects);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr_sdk::prelude::*;

    #[test]
    fn manifest_content_and_count_are_bounded_and_hash_addressed() {
        let url = format!("https://files.example/{}.html", "a".repeat(64));
        let bytes = serde_json::to_vec(
            &serde_json::json!({"version":1,"files":[[url,"index.html","site"]]}),
        )
        .unwrap();
        assert_eq!(parse(&bytes, Some(1)).unwrap().len(), 1);
        assert!(parse(&bytes, Some(2)).is_err());
        for value in [
            serde_json::json!({"version":2,"files":[[url,"index.html","site"]]}),
            serde_json::json!({"version":1,"files":[["https://files.example/nohash","index.html","site"]]}),
            serde_json::json!({"version":1,"files":[[url,"../index.html","site"]]}),
            serde_json::json!({"version":1,"files":[[url,"index.html","site"],[url,"index.html","site"]]}),
            serde_json::json!({"version":1,"files":[],"surprise":true}),
        ] {
            assert!(parse(&serde_json::to_vec(&value).unwrap(), None).is_err());
        }
        assert!(parse(&vec![b' '; MAX_BYTES as usize + 1], None).is_err());
    }

    #[test]
    fn only_individual_file_ci_tags_are_expanded() {
        let keys = Keys::generate();
        let hash = Sha256([10; 32]);
        let url = format!("https://files.example/{hash}.json");
        let event = |kind, fields: Vec<String>| {
            EventBuilder::new(Kind::from(kind), "")
                .tags([Tag::custom("artifacts", fields)])
                .finalize(&keys)
                .unwrap()
        };
        assert!(Expansion::from_event(
            &event(9841, vec![url.clone(), "".into(), "2".into()]),
            hash
        )
        .is_some());
        assert!(Expansion::from_event(
            &event(9841, vec![url.clone(), url.clone(), "2".into()]),
            hash
        )
        .is_none());
        assert!(Expansion::from_event(&event(1, vec![url.clone()]), hash).is_none());
        assert!(Expansion::from_event(
            &event(9841, vec![url, "".into(), (MAX_FILES + 1).to_string()]),
            hash
        )
        .is_none());
    }
}
