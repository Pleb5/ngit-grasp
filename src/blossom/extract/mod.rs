//! Turning one event into blob references. Pure: no I/O, no policy.

pub mod imeta;
pub mod rules;
pub mod scan;

use indexmap::IndexMap;
use nostr_sdk::prelude::Event;
use nostr_sdk::prelude::Url;

pub use rules::{default_rules, rules_from_toml, ReferenceRule, GENERIC_RULE_ID};

use crate::blossom::types::{ExtractedReference, Sha256};

/// Applies the reference rule table to events.
#[derive(Debug, Clone)]
pub struct Extractor {
    rules: Vec<ReferenceRule>,
}

impl Default for Extractor {
    fn default() -> Self {
        Self::new(default_rules())
    }
}

#[derive(Default)]
struct Candidate {
    sources: Vec<Url>,
    mime: Option<String>,
    size: Option<u64>,
}

impl Candidate {
    fn add_source(&mut self, url: Url) {
        if !self.sources.contains(&url) {
            self.sources.push(url);
        }
    }

    fn offer_metadata(&mut self, mime: Option<String>, size: Option<u64>) {
        if self.mime.is_none() {
            self.mime = mime;
        }
        if self.size.is_none() {
            self.size = size;
        }
    }
}

impl Extractor {
    pub fn new(rules: Vec<ReferenceRule>) -> Self {
        Self { rules }
    }

    pub fn rules(&self) -> &[ReferenceRule] {
        &self.rules
    }

    /// The first rule listing the kind, if any.
    pub fn rule_for(&self, kind: u16) -> Option<&ReferenceRule> {
        self.rules.iter().find(|rule| rule.kinds.contains(&kind))
    }

    /// Every blob the event references, merged by hash in order of first
    /// appearance.
    pub fn extract(&self, event: &Event) -> Vec<ExtractedReference> {
        let rule = self.rule_for(event.kind.as_u16());
        let rule_id = rule.map_or(GENERIC_RULE_ID, |rule| rule.id.as_str());
        let mut candidates: IndexMap<Sha256, Candidate> = IndexMap::new();

        if let Some(rule) = rule {
            self.apply_rule(rule, event, &mut candidates);
        }
        if rule.is_none_or(|rule| rule.generic_scan) {
            generic_scan(rule, event, &mut candidates);
        }

        candidates
            .into_iter()
            .map(|(sha256, candidate)| ExtractedReference {
                sha256,
                sources: candidate.sources,
                mime: candidate.mime,
                declared_size: candidate.size,
                rule_id: rule_id.to_string(),
            })
            .collect()
    }

    fn apply_rule(
        &self,
        rule: &ReferenceRule,
        event: &Event,
        candidates: &mut IndexMap<Sha256, Candidate>,
    ) {
        let first_value = |names: &[String]| {
            event.tags.iter().find_map(|tag| {
                let values = tag.as_slice();
                (values.len() >= 2 && names.contains(&values[0])).then(|| values[1].clone())
            })
        };
        let mime = first_value(&rule.mime_tags).map(|mime| mime.to_ascii_lowercase());
        let size = first_value(&rule.size_tags).and_then(|size| size.parse::<u64>().ok());

        let mut hashes = Vec::new();
        for tag in event.tags.iter() {
            let values = tag.as_slice();
            if values.len() >= 2 && rule.hash_tags.contains(&values[0]) {
                if let Some(sha) = Sha256::parse_hex(values[1].trim()) {
                    if !hashes.contains(&sha) {
                        hashes.push(sha);
                    }
                }
            }
        }
        // A file metadata event describes one file: its hash pairs with URL
        // tags that do not name a hash themselves.
        let sole_hash = (hashes.len() == 1).then(|| hashes[0]);
        for sha in &hashes {
            candidates
                .entry(*sha)
                .or_default()
                .offer_metadata(mime.clone(), size);
        }

        for tag in event.tags.iter() {
            let values = tag.as_slice();
            if values.len() < 2 {
                continue;
            }
            if rule.url_tags.contains(&values[0]) {
                let value = values[1].trim();
                if let Some((sha, url)) = scan::blob_url(value) {
                    let candidate = candidates.entry(sha).or_default();
                    candidate.add_source(url);
                    if hashes.contains(&sha) {
                        candidate.offer_metadata(mime.clone(), size);
                    }
                } else if let (Some(sha), Ok(url)) = (sole_hash, Url::parse(value)) {
                    if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() {
                        candidates.entry(sha).or_default().add_source(url);
                    }
                }
            } else if rule.imeta {
                if let Some(parsed) = imeta::parse(values) {
                    let candidate = candidates.entry(parsed.sha256).or_default();
                    for url in parsed.sources {
                        candidate.add_source(url);
                    }
                    candidate.offer_metadata(parsed.mime, parsed.size);
                }
            }
        }
    }
}

/// Scan content and, for tags the rule did not claim, `tag[1]` and `tag[2]`.
fn generic_scan(
    rule: Option<&ReferenceRule>,
    event: &Event,
    candidates: &mut IndexMap<Sha256, Candidate>,
) {
    let mut hits = Vec::new();
    for tag in event.tags.iter() {
        let values = tag.as_slice();
        let Some(name) = values.first() else {
            continue;
        };
        let claimed = rule.is_some_and(|rule| {
            rule.url_tags.contains(name)
                || rule.hash_tags.contains(name)
                || (rule.imeta && name == "imeta")
        });
        if claimed {
            continue;
        }
        for value in values.iter().skip(1).take(2) {
            scan::scan_token(value, &mut hits);
        }
    }
    if rule.is_none_or(|rule| rule.scan_content) {
        scan::scan_text(&event.content, &mut hits);
    }

    for hit in hits {
        let candidate = candidates.entry(hit.sha256).or_default();
        for url in hit.source.into_iter().chain(hit.hinted_sources) {
            candidate.add_source(url);
        }
        candidate.offer_metadata(None, hit.size);
    }
}

#[cfg(test)]
mod tests {
    use nostr_sdk::prelude::*;

    use super::*;

    fn hex(byte: char) -> String {
        std::iter::repeat_n(byte, 64).collect()
    }

    fn event(kind: u16, content: &str, tags: Vec<Vec<String>>) -> Event {
        let tags = tags
            .into_iter()
            .map(|values| Tag::parse(values).unwrap())
            .collect::<Vec<_>>();
        EventBuilder::new(Kind::from_u16(kind), content)
            .tags(tags)
            .finalize(&Keys::generate())
            .unwrap()
    }

    fn tag(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn ngit_ci_results_keep_logs_manifests_and_archives_under_finite_classes() {
        use crate::blossom::policy::{ClassInput, ClassTable};
        use crate::blossom::AuthorRole;
        for kind in [9841, 39846] {
            let refs = Extractor::default().extract(&event(
                kind,
                "",
                vec![
                    tag(&["logs", &format!("https://cdn.example/{}", hex('a'))]),
                    tag(&[
                        "artifact",
                        &format!("https://cdn.example/{}", hex('b')),
                        "binary",
                        "release",
                    ]),
                    tag(&[
                        "artifacts",
                        &format!("https://cdn.example/{}", hex('c')),
                        &format!("https://cdn.example/{}", hex('d')),
                        "3",
                    ]),
                ],
            ));
            assert_eq!(refs.len(), 4);
            for reference in refs {
                assert_eq!(reference.rule_id, "ngit-ci");
                let classes = ClassTable::default();
                let class = classes.classify(&ClassInput {
                    event_kind: kind,
                    author_role: AuthorRole::Other,
                    mime: reference.mime.as_deref(),
                    size: reference.declared_size,
                    any_hosted_repository: true,
                    rule_id: &reference.rule_id,
                });
                assert_eq!(class, "ci-artifact");
            }
        }
    }

    #[test]
    fn ci_log_tails_do_not_create_blob_references_but_explicit_tags_still_do() {
        let content = format!(
            "copying from http://10.231.0.1:17845/repositories/{}; fetched https://cache.example/{}",
            hex('e'), hex('f')
        );
        for kind in [9841, 39846] {
            let refs = Extractor::default().extract(&event(
                kind,
                &content,
                vec![
                    tag(&["logs", &format!("https://cdn.example/{}.txt", hex('a'))]),
                    tag(&[
                        "artifacts",
                        &format!("https://cdn.example/{}.json", hex('b')),
                        &format!("https://cdn.example/{}.tar", hex('c')),
                    ]),
                    tag(&[
                        "x",
                        &hex('d'),
                        &format!("https://cdn.example/{}.json", hex('d')),
                    ]),
                ],
            ));
            let hashes: Vec<_> = refs.iter().map(|r| r.sha256.to_hex()).collect();
            assert_eq!(hashes, vec![hex('a'), hex('b'), hex('c'), hex('d')]);
        }
        // Conversation content still supplies attachment references.
        assert_eq!(
            Extractor::default()
                .extract(&event(1621, &content, vec![]))
                .len(),
            2
        );
        // Custom rule tables retain their explicit content-scanning opt-in.
        let mut rules = default_rules();
        rules
            .iter_mut()
            .find(|r| r.id == "ngit-ci")
            .unwrap()
            .scan_content = true;
        assert_eq!(
            Extractor::new(rules)
                .extract(&event(9841, &content, vec![]))
                .len(),
            2
        );
    }

    #[test]
    fn nip94_file_pairs_hash_url_mime_and_size() {
        let a = hex('a');
        let refs = Extractor::default().extract(&event(
            1063,
            "",
            vec![
                tag(&["x", &a]),
                tag(&["url", "https://cdn.example/download/file.tar.gz"]),
                tag(&["fallback", &format!("https://mirror.example/{a}")]),
                tag(&["m", "application/gzip"]),
                tag(&["size", "4096"]),
            ],
        ));
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].sha256.to_hex(), a);
        assert_eq!(refs[0].sources.len(), 2);
        assert_eq!(refs[0].mime.as_deref(), Some("application/gzip"));
        assert_eq!(refs[0].declared_size, Some(4096));
        assert_eq!(refs[0].rule_id, "nip94-file");
    }

    #[test]
    fn nip82_release_hash_without_source() {
        let a = hex('b');
        let refs = Extractor::default().extract(&event(
            30063,
            "",
            vec![tag(&["x", &a]), tag(&["d", "v1"])],
        ));
        assert_eq!(refs.len(), 1);
        assert!(refs[0].sources.is_empty());
        assert_eq!(refs[0].rule_id, "nip82-release");
    }

    #[test]
    fn conversation_imeta_and_content_merge_by_hash() {
        let a = hex('c');
        let b = hex('d');
        let refs = Extractor::default().extract(&event(
            1621,
            &format!("screenshot https://cdn.example/{a}.png and https://other.example/{b}"),
            vec![tag(&[
                "imeta",
                &format!("url https://cdn.example/{a}.png"),
                "m image/png",
                &format!("fallback https://backup.example/{a}.png"),
            ])],
        ));
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].sha256.to_hex(), a);
        // Deduplicated, imeta order first.
        assert_eq!(refs[0].sources.len(), 2);
        assert_eq!(refs[0].mime.as_deref(), Some("image/png"));
        assert_eq!(refs[0].rule_id, "conversation");
        assert_eq!(refs[1].sha256.to_hex(), b);
    }

    #[test]
    fn unknown_kinds_get_generic_scan_only() {
        let a = hex('e');
        let refs = Extractor::default().extract(&event(
            30617,
            "",
            vec![
                tag(&["web", &format!("https://cdn.example/{a}")]),
                tag(&["x", &hex('f')]),
            ],
        ));
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].rule_id, GENERIC_RULE_ID);
    }

    #[test]
    fn generic_scan_reads_only_tag_one_and_two() {
        let a = hex('1');
        let refs = Extractor::default().extract(&event(
            30617,
            "",
            vec![tag(&["r", "x", "y", &format!("https://cdn.example/{a}")])],
        ));
        assert!(refs.is_empty());
    }

    #[test]
    fn blossom_uri_in_content() {
        let a = hex('2');
        let refs = Extractor::default().extract(&event(1, &format!("get blossom:{a}.bin"), vec![]));
        assert_eq!(refs.len(), 1);
        assert!(refs[0].sources.is_empty());
    }

    #[test]
    fn generic_scan_can_be_disabled() {
        let a = hex('3');
        let mut rules = default_rules();
        rules[2].generic_scan = false;
        let refs =
            Extractor::new(rules).extract(&event(1, &format!("https://cdn.example/{a}"), vec![]));
        assert!(refs.is_empty());
    }

    #[test]
    fn events_without_references_produce_nothing() {
        assert!(Extractor::default()
            .extract(&event(1, "hello https://example.com", vec![]))
            .is_empty());
    }
}
