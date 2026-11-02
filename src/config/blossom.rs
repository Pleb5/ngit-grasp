//! Operator configuration for the optional repository blob keeper.

use super::*;
use crate::blossom::{server::descriptor::validate_server_url, RepoCoordinate};
use std::collections::HashSet;

impl Config {
    /// Public identity is configured, never inferred from request/proxy headers.
    pub fn blossom_public_origin(&self) -> Result<Url> {
        validate_server_url(
            self.blossom_public_url
                .as_ref()
                .map(Url::as_str)
                .unwrap_or(&format!("https://{}/", self.domain)),
        )
    }

    pub fn blossom_budget_policy(
        &self,
    ) -> Result<Option<crate::blossom::policy::budget::BudgetPolicy>> {
        let Some(path) = &self.blossom_budget_file else {
            return Ok(None);
        };
        anyhow::ensure!(
            fs::metadata(path)?.len() <= 1024 * 1024,
            "Blossom budget file exceeds 1 MiB"
        );
        let policy: crate::blossom::policy::budget::BudgetPolicy =
            toml::from_str(&fs::read_to_string(path)?).context("Invalid Blossom budget TOML")?;
        let repositories = self
            .blossom_repository_coordinates()?
            .iter()
            .map(RepoCoordinate::address)
            .collect();
        policy.validate(&repositories)?;
        Ok(Some(policy))
    }
    /// Exact opt-ins only: an identifier alone must never opt in another
    /// author's repository with the same name.
    pub fn blossom_repository_coordinates(&self) -> Result<Vec<RepoCoordinate>> {
        let mut seen = HashSet::new();
        self.blossom_repositories
            .iter()
            .filter(|entry| !entry.trim().is_empty())
            .map(|entry| {
                let mut parts = entry.trim().splitn(3, ':');
                let kind = parts.next();
                let owner = parts
                    .next()
                    .context("Blossom repository needs 30617:<hex-pubkey>:<identifier>")?;
                let identifier = parts
                    .next()
                    .filter(|id| !id.is_empty())
                    .context("Blossom repository needs a nonempty identifier")?;
                anyhow::ensure!(
                    kind == Some("30617"),
                    "Blossom repository coordinate must have kind 30617"
                );
                let owner = PublicKey::from_hex(owner)
                    .context("Blossom repository requires a hex public key")?;
                anyhow::ensure!(
                    seen.insert((owner, identifier.to_owned())),
                    "Duplicate Blossom repository coordinate"
                );
                Ok(RepoCoordinate {
                    kind: 30617,
                    owner,
                    identifier: identifier.to_owned(),
                    hosted: false,
                })
            })
            .collect()
    }

    pub(super) fn validate_blossom(&self) -> Result<()> {
        if let Some(backend) = &self.blossom_proxy_url {
            validate_server_url(backend.as_str())?;
            anyhow::ensure!(
                !self.private_mode,
                "Blossom forwarding is public and cannot be enabled on a private relay"
            );
            anyhow::ensure!(
                self.is_domain_root(),
                "Blossom forwarding requires NGIT_BASE_PATH=/"
            );
            let public = self.blossom_public_origin()?;
            let relay = validate_server_url(&format!("{}://{}/", public.scheme(), self.domain))?;
            anyhow::ensure!(
                public.host_str() == relay.host_str() && public.port() == relay.port(),
                "Blossom public URL must use NGIT_DOMAIN (including its explicit port)"
            );
            anyhow::ensure!(
                backend.origin() != public.origin(),
                "Blossom backend must not point at its public endpoint"
            );
            // Catch direct loops at startup; DNS aliases still require correct operator configuration.
            if let Ok(bind) = self.bind_address.parse::<std::net::SocketAddr>() {
                let ip = backend
                    .host_str()
                    .and_then(|h| h.trim_matches(['[', ']']).parse::<std::net::IpAddr>().ok());
                let local = ip.is_some_and(|ip| {
                    ip == bind.ip() || bind.ip().is_unspecified() && ip.is_loopback()
                }) || backend.host_str() == Some("localhost")
                    && (bind.ip().is_loopback() || bind.ip().is_unspecified());
                anyhow::ensure!(
                    !local || backend.port_or_known_default() != Some(bind.port()),
                    "Blossom backend points at the ngit-grasp listener"
                );
            }
            if let Some(server) = &self.blossom_server_url {
                anyhow::ensure!(server == backend, "When forwarding, omit NGIT_BLOSSOM_SERVER_URL or set it to NGIT_BLOSSOM_PROXY_URL");
            }
            if let Some(auth) = &self.blossom_auth_server {
                anyhow::ensure!(
                    Some(auth.as_str()) == public.host_str(),
                    "Blossom auth server must match the public hostname when forwarding"
                );
            }
            anyhow::ensure!(
                self.blossom_proxy_max_body_bytes > 0
                    && self.blossom_proxy_max_body_bytes <= usize::MAX as u64,
                "Blossom proxy body limit must fit a positive usize"
            );
            anyhow::ensure!(
                self.blossom_proxy_concurrency > 0
                    && self.blossom_proxy_concurrency <= tokio::sync::Semaphore::MAX_PERMITS,
                "Blossom proxy concurrency must fit a positive semaphore capacity"
            );
            anyhow::ensure!(
                self.blossom_proxy_timeout_secs > 0 && self.blossom_proxy_timeout_secs <= 86400,
                "Blossom proxy timeout must be between 1 and 86400 seconds"
            );
        } else {
            anyhow::ensure!(
                self.blossom_public_url.is_none(),
                "NGIT_BLOSSOM_PUBLIC_URL requires NGIT_BLOSSOM_PROXY_URL"
            );
        }
        self.blossom_repository_coordinates()?;
        self.blossom_budget_policy()?;
        if let Some(url) = &self.blossom_server_url {
            validate_server_url(url.as_str())?;
        }
        if self.blossom_enabled {
            anyhow::ensure!(
                self.blossom_server_url.is_some() || self.blossom_proxy_url.is_some(),
                "NGIT_BLOSSOM_SERVER_URL or NGIT_BLOSSOM_PROXY_URL is required when retention is enabled"
            );
        }
        for (name, value) in [
            ("SERVER_CONCURRENCY", self.blossom_server_concurrency as u64),
            (
                "SERVER_CONCURRENCY_MAX",
                self.blossom_server_concurrency_max as u64,
            ),
            (
                "SOURCE_HOST_CONCURRENCY",
                self.blossom_source_host_concurrency as u64,
            ),
            (
                "SOURCE_CONCURRENCY_TOTAL",
                self.blossom_source_concurrency_total as u64,
            ),
            ("TICK_INTERVAL_SECS", self.blossom_tick_interval_secs),
            ("SWEEP_BATCH", self.blossom_sweep_batch as u64),
            (
                "RECONCILE_INTERVAL_SECS",
                self.blossom_reconcile_interval_secs,
            ),
            ("VERIFY_INTERVAL_SECS", self.blossom_verify_interval_secs),
            ("VERIFY_SAMPLE", self.blossom_verify_sample as u64),
            ("AUTH_LIFETIME_SECS", self.blossom_auth_lifetime_secs),
            (
                "RETAIN_MAX_ATTEMPTS",
                self.blossom_retain_max_attempts as u64,
            ),
        ] {
            anyhow::ensure!(value > 0, "NGIT_BLOSSOM_{name} must be greater than zero");
        }
        anyhow::ensure!(
            self.blossom_server_concurrency <= self.blossom_server_concurrency_max,
            "Blossom initial concurrency exceeds its maximum"
        );
        anyhow::ensure!(
            self.blossom_auth_lifetime_secs <= 3600,
            "Blossom authorization lifetime must not exceed one hour"
        );
        Ok(())
    }

    /// Load a dedicated key without exposing its contents in logs, argv or
    /// serialized configuration. The server needs its public key only.
    pub fn blossom_keeper_keys(&self) -> Result<Keys> {
        let credential = std::env::var_os("CREDENTIALS_DIRECTORY")
            .map(PathBuf::from)
            .map(|p| p.join("blossom_keeper_nsec"));
        let keys = if let Some(path) = credential.filter(|p| p.exists()) {
            read_keeper(&path)?
        } else if let Some(nsec) = std::env::var_os("NGIT_BLOSSOM_KEEPER_NSEC") {
            parse_keeper(nsec.to_str().context("Keeper nsec is not UTF-8")?)?
        } else if let Some(path) = &self.blossom_keeper_nsec_file {
            read_keeper(path)?
        } else {
            let directory = Path::new(&self.relay_data_path);
            fs::create_dir_all(directory).context("Create keeper key directory")?;
            load_or_create_keeper(&directory.join("blossom-keeper.nsec"))?
        };
        anyhow::ensure!(
            keys.public_key() != self.relay_owner_keys()?.public_key(),
            "Blossom keeper must use a dedicated key, not the relay owner key"
        );
        Ok(keys)
    }
}

fn parse_keeper(nsec: &str) -> Result<Keys> {
    // Avoid including either the supplied secret or parser input in errors.
    let secret =
        SecretKey::from_bech32(nsec.trim()).map_err(|_| anyhow!("Invalid Blossom keeper nsec"))?;
    Ok(Keys::new(secret))
}

fn read_keeper(path: &Path) -> Result<Keys> {
    let value = fs::read_to_string(path)
        .with_context(|| format!("Read Blossom keeper key from {}", path.display()))?;
    parse_keeper(&value)
}

fn load_or_create_keeper(path: &Path) -> Result<Keys> {
    if path.exists() {
        secure_secret_file_permissions(path)?;
        return read_keeper(path);
    }
    let keys = Keys::generate();
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(mut file) => {
            file.write_all(keys.secret_key().to_bech32()?.as_bytes())?;
            file.sync_all()?;
            // Persist the directory entry before the key can own any blobs.
            if let Some(parent) = path.parent() {
                fs::File::open(parent)?.sync_all()?;
            }
            Ok(keys)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => read_keeper(path),
        Err(e) => Err(e).context("Create private Blossom keeper key"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opt_in_is_exact_and_empty_is_valid() {
        let mut cfg = Config::for_testing();
        assert!(cfg.blossom_repository_coordinates().unwrap().is_empty());
        // NixOS emits an empty environment value for the default empty list.
        cfg.blossom_repositories = vec![String::new(), " ".into()];
        assert!(cfg.blossom_repository_coordinates().unwrap().is_empty());
        let pk = Keys::generate().public_key();
        cfg.blossom_repositories = vec![format!("30617:{pk}:project:subproject")];
        let scopes = cfg.blossom_repository_coordinates().unwrap();
        assert_eq!(scopes[0].owner, pk);
        assert_eq!(scopes[0].identifier, "project:subproject");
        for invalid in [
            "project".to_owned(),
            format!("30618:{pk}:project"),
            format!("30617:{pk}:"),
        ] {
            cfg.blossom_repositories = vec![invalid];
            assert!(cfg.validate_blossom().is_err());
        }
    }

    #[test]
    fn keeper_is_persistent_private_and_invalid_keys_are_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keeper.nsec");
        let first = load_or_create_keeper(&path).unwrap();
        assert_eq!(
            first.public_key(),
            load_or_create_keeper(&path).unwrap().public_key()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        fs::write(&path, "invalid").unwrap();
        assert!(load_or_create_keeper(&path).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "invalid");
    }

    #[test]
    fn forwarding_defaults_to_public_identity_and_rejects_ambiguous_configs() {
        let mut cfg = Config::for_testing();
        cfg.domain = "relay.example".into();
        cfg.blossom_proxy_url = Some("http://127.0.0.1:8091/".parse().unwrap());
        cfg.blossom_enabled = true;
        cfg.validate_blossom().unwrap();
        assert_eq!(
            cfg.blossom_public_origin().unwrap().as_str(),
            "https://relay.example/"
        );
        assert_eq!(
            cfg.blossom_config().auth_server.as_deref(),
            Some("relay.example")
        );
        assert_eq!(cfg.blossom_config().server_url, cfg.blossom_proxy_url);
        for url in [
            "ftp://localhost/",
            "http://user:pass@localhost/",
            "http://localhost/path",
            "https://relay.example/",
        ] {
            let mut bad = cfg.clone();
            bad.blossom_proxy_url = Some(url.parse().unwrap());
            assert!(bad.validate_blossom().is_err(), "{url}");
        }
        let mut bad = cfg.clone();
        bad.private_mode = true;
        assert!(bad.validate_blossom().is_err());
        let mut bad = cfg.clone();
        bad.base_path = "/grasp".into();
        assert!(bad.validate_blossom().is_err());
        let mut bad = cfg.clone();
        bad.blossom_public_url = Some("https://different.example/".parse().unwrap());
        assert!(bad.validate_blossom().is_err());
        let mut bad = cfg.clone();
        bad.blossom_auth_server = Some("localhost".into());
        assert!(bad.validate_blossom().is_err());
        let mut bad = cfg.clone();
        bad.blossom_server_url = Some("https://external.example/".parse().unwrap());
        assert!(bad.validate_blossom().is_err());
        let mut bad = cfg.clone();
        bad.blossom_proxy_concurrency = 0;
        assert!(bad.validate_blossom().is_err());
        let mut bad = cfg.clone();
        bad.blossom_proxy_max_body_bytes = 0;
        assert!(bad.validate_blossom().is_err());
        let mut bad = cfg;
        bad.blossom_proxy_timeout_secs = 0;
        assert!(bad.validate_blossom().is_err());
    }

    #[test]
    fn config_rejects_zero_workers_and_missing_server() {
        let mut cfg = Config::for_testing();
        cfg.blossom_enabled = true;
        assert!(cfg.validate_blossom().is_err());
        cfg.blossom_server_url = Some("https://blossom.example.com".parse().unwrap());
        cfg.validate_blossom().unwrap();
        cfg.blossom_source_concurrency_total = 0;
        assert!(cfg.validate_blossom().is_err());
    }
    #[test]
    fn budget_file_validates_caps_shares_and_exact_opt_ins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("budget.toml");
        let mut cfg = Config::for_testing();
        assert!(cfg.blossom_budget_policy().unwrap().is_none());
        cfg.blossom_budget_file = Some(path.clone());
        let key = Keys::generate().public_key();
        cfg.blossom_repositories = vec![format!("30617:{key}:a"), format!("30617:{key}:b")];
        let valid = "total_bytes=100\nmember_bytes=0\nnon_member_bytes=0\nlog_bytes=80\nartifact_bytes=20\n[default_share]\nlogs=40\nartifacts=10\n";
        fs::write(&path, valid).unwrap();
        assert!(cfg.blossom_budget_policy().unwrap().is_some());
        fs::write(&path, valid.replace("logs=40", "logs=41")).unwrap();
        assert!(cfg.blossom_budget_policy().is_err());
        fs::write(&path, valid.replace("total_bytes=100", "total_bytes=99")).unwrap();
        assert!(cfg.blossom_budget_policy().is_err());
        fs::write(
            &path,
            format!("{valid}\n[repositories.\"30617:{key}:unlisted\"]\nlogs=0\nartifacts=0\n"),
        )
        .unwrap();
        assert!(cfg.blossom_budget_policy().is_err());
        fs::write(&path, format!("unknown_option=1\n{valid}")).unwrap();
        assert!(cfg.blossom_budget_policy().is_err());
    }
}
