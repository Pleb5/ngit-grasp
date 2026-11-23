//! Response validation for the read and write probe paths.

/// NIP-11 fields are optional, but the document must be a JSON object.
pub(super) fn nip11_detail(body: &[u8]) -> Result<String, String> {
    let document = serde_json::from_slice::<serde_json::Value>(body)
        .map_err(|error| format!("invalid NIP-11 JSON: {error}"))?;
    let fields = document
        .as_object()
        .ok_or("expected a NIP-11 JSON object")?;
    let field = |key| {
        fields
            .get(key)
            .and_then(|value| value.as_str())
            .unwrap_or("unknown")
    };
    let software = field("software")
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("unknown");
    Ok(format!(
        "{} ({software} v{})",
        field("name"),
        field("version")
    ))
}

fn packet<'a>(input: &mut &'a [u8]) -> Result<Option<&'a [u8]>, String> {
    let (header, rest) = input
        .split_at_checked(4)
        .ok_or("truncated Git packet header")?;
    if !header.iter().all(u8::is_ascii_hexdigit) {
        return Err("invalid Git packet header".into());
    }
    let length = usize::from_str_radix(std::str::from_utf8(header).unwrap(), 16).unwrap();
    if length == 0 {
        *input = rest;
        return Ok(None);
    }
    let payload_len = length
        .checked_sub(4)
        .ok_or("unexpected Git packet control code")?;
    let (payload, rest) = rest
        .split_at_checked(payload_len)
        .ok_or("truncated Git packet payload")?;
    *input = rest;
    Ok(Some(payload))
}

/// Smart HTTP v0 uses length-prefixed binary packets. A flush has no newline
/// and often sits immediately before the first advertised ref.
pub(super) fn advertised_refs(mut input: &[u8]) -> Result<Vec<(String, String)>, String> {
    if packet(&mut input)?.map(|line| line.strip_suffix(b"\n").unwrap_or(line))
        != Some(b"# service=git-upload-pack")
        || packet(&mut input)?.is_some()
    {
        return Err("expected a git-upload-pack service advertisement".into());
    }
    let mut refs = Vec::new();
    while let Some(line) = packet(&mut input)? {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let record = line.split(|byte| *byte == 0).next().unwrap_or_default();
        let separator = record
            .iter()
            .position(|byte| *byte == b' ')
            .ok_or("invalid Git ref record")?;
        let (hash, name) = record.split_at(separator);
        let name = &name[1..];
        if !matches!(hash.len(), 40 | 64)
            || !hash.iter().all(u8::is_ascii_hexdigit)
            || name.is_empty()
            || name
                .iter()
                .any(|ch| ch.is_ascii_whitespace() || ch.is_ascii_control())
        {
            return Err("invalid Git ref advertisement".into());
        }
        if name.starts_with(b"refs/heads/") || name.starts_with(b"refs/tags/") {
            let name = std::str::from_utf8(name)
                .map_err(|_| "Git ref cannot be represented in Nostr state")?;
            refs.push((
                name.to_owned(),
                std::str::from_utf8(hash).unwrap().to_owned(),
            ));
        }
    }
    if !input.is_empty() {
        return Err("unexpected trailing data in Git advertisement".into());
    }
    Ok(refs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_nip11_document() {
        assert!(nip11_detail(b"{}").is_ok());
        assert!(nip11_detail(b"[]").is_err());
        assert!(nip11_detail(b"<html>OK</html>").is_err());
    }

    #[test]
    fn parses_first_branch_after_service_flush_and_tags_without_newlines() {
        let mut body = Vec::from(&b"001e# service=git-upload-pack\n0000"[..]);
        let hash = "a".repeat(40);
        let names = ["refs/heads/main", "refs/tags/v1", "refs/tags/v1^{}"];
        for (index, name) in names.iter().enumerate() {
            let caps = if index == 0 { "\0thin-pack" } else { "" };
            let line = format!("{hash} {name}{caps}");
            body.extend_from_slice(format!("{:04x}{line}", line.len() + 4).as_bytes());
        }
        body.extend_from_slice(b"0000");
        assert_eq!(
            advertised_refs(&body).unwrap(),
            names.map(|name| (name.to_owned(), hash.clone()))
        );
    }

    #[test]
    fn distinguishes_empty_repository_from_invalid_or_incomplete_advertisement() {
        let prefix = b"001e# service=git-upload-pack\n0000";
        assert_eq!(
            advertised_refs(&[prefix.as_slice(), b"0000"].concat()).unwrap(),
            vec![]
        );
        for tail in [
            b"".as_slice(),
            b"ffff",
            b"0001",
            b"0008oops0000",
            b"0000extra",
            b"\xF0\x9F\x99\x820000",
        ] {
            assert!(advertised_refs(&[prefix.as_slice(), tail].concat()).is_err());
        }
        assert!(advertised_refs(b"<html>OK</html>").is_err());
    }
}
