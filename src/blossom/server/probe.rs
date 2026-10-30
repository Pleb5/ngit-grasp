//! The startup capability probe of the HTTP client.
//!
//! Compares what the keeper server shows with the configured capabilities.
//! The report is only logged by the facade; it never changes behaviour.

use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE};

use super::auth::AuthAction;
use super::http::{HttpBlossomServer, Operation, REQUEST_TIMEOUT};
use super::{Observation, ProbeReport};
use crate::blossom::types::Sha256;

/// The 32-byte probe blob: `sha256("ngit-grasp blossom probe" ‖ keeper)`.
pub fn probe_blob(keeper: &[u8; 32]) -> Vec<u8> {
    let mut seed = b"ngit-grasp blossom probe".to_vec();
    seed.extend_from_slice(keeper);
    Sha256::digest(&seed).0.to_vec()
}

fn unverifiable(what: impl std::fmt::Display) -> Observation {
    Observation::Unverifiable(what.to_string())
}

pub(crate) async fn run(server: &HttpBlossomServer) -> ProbeReport {
    let blob = probe_blob(&server.keys.public_key().to_bytes());
    let sha = Sha256::digest(&blob);
    let upload_url = {
        let mut url = server.base.clone();
        url.set_path("/upload");
        url
    };

    // Auth: upload the probe blob with its body.
    let uploaded = server
        .authed(
            AuthAction::Upload,
            Some(sha),
            Operation::Probe,
            REQUEST_TIMEOUT,
            |client| {
                Ok(client
                    .put(upload_url.clone())
                    .header("X-SHA-256", sha.to_hex())
                    .header(CONTENT_TYPE, "application/octet-stream")
                    .body(blob.clone()))
            },
        )
        .await;
    let hash_short_circuit = match uploaded.map(|response| response.status().as_u16()) {
        Ok(401 | 403) => {
            return ProbeReport {
                auth_ok: false,
                hash_short_circuit: unverifiable("keeper authorization refused"),
                mirror: unverifiable("keeper authorization refused"),
                list: unverifiable("keeper authorization refused"),
            };
        }
        Ok(200 | 201) => {
            // Short-circuit: the same hash again without a body.
            let observation = match server
                .authed(
                    AuthAction::Upload,
                    Some(sha),
                    Operation::Probe,
                    REQUEST_TIMEOUT,
                    |client| {
                        Ok(client
                            .put(upload_url.clone())
                            .header("X-SHA-256", sha.to_hex())
                            .header(CONTENT_LENGTH, 0)
                            .body(Vec::<u8>::new()))
                    },
                )
                .await
                .map(|response| response.status().as_u16())
            {
                Ok(200 | 201) => Observation::Confirmed,
                Ok(400 | 409 | 411 | 413) => Observation::Contradicted,
                Ok(status) => unverifiable(format!("body-less upload returned HTTP {status}")),
                Err(error) => unverifiable(error),
            };
            let delete_url = super::blob_url_on(&server.base, sha);
            let deleted = server
                .authed(
                    AuthAction::Delete,
                    Some(sha),
                    Operation::Probe,
                    REQUEST_TIMEOUT,
                    |client| Ok(client.delete(delete_url.clone())),
                )
                .await
                .map(|response| response.status().is_success());
            if !matches!(deleted, Ok(true)) {
                tracing::warn!(%sha, "Blossom probe could not delete its probe blob");
            }
            observation
        }
        Ok(status) => unverifiable(format!("probe upload returned HTTP {status}")),
        Err(error) => unverifiable(error),
    };

    // Mirror: an empty body with no hash fetches nothing.
    let mirror_url = {
        let mut url = server.base.clone();
        url.set_path("/mirror");
        url
    };
    let mirror = match server
        .authed(
            AuthAction::Upload,
            None,
            Operation::Probe,
            REQUEST_TIMEOUT,
            |client| {
                Ok(client
                    .put(mirror_url.clone())
                    .header(CONTENT_TYPE, "application/json")
                    .body("{}"))
            },
        )
        .await
        .map(|response| response.status().as_u16())
    {
        Ok(400) => Observation::Confirmed,
        Ok(404 | 405 | 501) => Observation::Contradicted,
        Ok(status) => unverifiable(format!("mirror probe returned HTTP {status}")),
        Err(error) => unverifiable(error),
    };

    let mut list_url = server.base.clone();
    list_url.set_path(&format!("/list/{}", server.keys.public_key().to_hex()));
    list_url.set_query(Some("limit=1"));
    let list = match server
        .authed(
            AuthAction::List,
            None,
            Operation::Probe,
            REQUEST_TIMEOUT,
            |client| Ok(client.get(list_url.clone())),
        )
        .await
        .map(|response| response.status().as_u16())
    {
        Ok(200) => Observation::Confirmed,
        Ok(404 | 405 | 501) => Observation::Contradicted,
        Ok(status) => unverifiable(format!("list probe returned HTTP {status}")),
        Err(error) => unverifiable(error),
    };

    ProbeReport {
        auth_ok: true,
        hash_short_circuit,
        mirror,
        list,
    }
}

#[cfg(test)]
mod tests {
    use super::super::http::tests::{client_for, reply, Stub};
    use super::super::{BlossomServer, ServerCapabilities};
    use super::*;

    #[tokio::test]
    async fn ditto_like_server_confirms_everything() {
        let stub = Stub::start(|seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("PUT", "/upload") => reply(200).body("{}"),
            ("DELETE", _) => reply(204),
            ("PUT", "/mirror") => reply(400),
            ("GET", path) if path.starts_with("/list/") => reply(200).body("[]"),
            _ => reply(404),
        })
        .await;
        let client = client_for(&stub, ServerCapabilities::ALL);
        let report = client.probe().await.unwrap();
        assert!(report.auth_ok);
        assert_eq!(report.hash_short_circuit, Observation::Confirmed);
        assert_eq!(report.mirror, Observation::Confirmed);
        assert_eq!(report.list, Observation::Confirmed);
        let seen = stub.seen();
        assert_eq!(seen[0].body.len(), 32, "a 32-byte probe blob");
        assert_eq!(seen[1].headers["content-length"], "0");
        assert_eq!(seen[2].method, "DELETE");
        let probe_sha = Sha256::digest(&probe_blob(&client.keeper().to_bytes()));
        assert_eq!(seen[2].path, format!("/{probe_sha}"));
    }

    #[tokio::test]
    async fn hzrd_like_server_contradicts_short_circuit_and_list() {
        let stub = Stub::start(|seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("PUT", "/upload") if seen.body.is_empty() => reply(411),
            ("PUT", "/upload") => reply(201).body("{}"),
            ("DELETE", _) => reply(204),
            ("PUT", "/mirror") => reply(400),
            _ => reply(404),
        })
        .await;
        let report = client_for(&stub, ServerCapabilities::ALL)
            .probe()
            .await
            .unwrap();
        assert_eq!(report.hash_short_circuit, Observation::Contradicted);
        assert_eq!(report.mirror, Observation::Confirmed);
        assert_eq!(report.list, Observation::Contradicted);
    }

    #[tokio::test]
    async fn refused_authorization_stops_the_probe() {
        let stub = Stub::start(|_| reply(401)).await;
        let report = client_for(&stub, ServerCapabilities::ALL)
            .probe()
            .await
            .unwrap();
        assert!(!report.auth_ok);
        // Both header encodings were tried for the first upload, nothing more.
        assert_eq!(stub.seen().len(), 2);
    }
}
