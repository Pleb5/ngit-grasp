//! Real ditto-blossom fixture. CI supplies its pinned executable explicitly.
#![allow(dead_code)]

use ngit_grasp::blossom::{server::http::HttpBlossomServer, BlossomConfig};
use nostr_sdk::prelude::{Keys, Url};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

pub struct KeeperServer {
    pub url: Url,
    child: tokio::process::Child,
    _listener: std::net::TcpListener,
    _directory: tempfile::TempDir,
}

impl KeeperServer {
    pub async fn start(keepers: &[Keys], grace: u64, features: bool) -> Option<Self> {
        Self::start_with_public_url(keepers, grace, features, None).await
    }

    pub async fn start_with_public_url(
        keepers: &[Keys],
        grace: u64,
        features: bool,
        public: Option<&str>,
    ) -> Option<Self> {
        let binary = match std::env::var_os("DITTO_BLOSSOM_BIN") {
            Some(path) if !path.is_empty() => PathBuf::from(path),
            _ => {
                assert!(
                    std::env::var_os("NGIT_REQUIRE_BLOSSOM_TEST_SERVERS").is_none(),
                    "CI requires DITTO_BLOSSOM_BIN"
                );
                eprintln!("skipping real keeper test: set DITTO_BLOSSOM_BIN to the pinned ditto-blossom executable");
                return None;
            }
        };
        let directory = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let url: Url = format!("http://{address}/").parse().unwrap();
        let public = public.unwrap_or(url.as_str());
        let keys: Vec<_> = keepers.iter().map(|k| k.public_key().to_hex()).collect();
        let config = directory.path().join("server.toml");
        std::fs::write(&config, format!(
            "data = {:?}\npublic_url = \"{public}\"\ncompress_threads = 0\n[upload]\nper_minute = 10000\n[list]\nenabled = {features}\nrequire_auth = true\n[mirror]\nenabled = {features}\nallow_private = true\n[retention]\nenabled = true\nkeepers = {keys:?}\ngrace_seconds = {grace}\nsweep_seconds = 1\n",
            directory.path().join("data")
        )).unwrap();
        let fd = listener.as_raw_fd();
        let mut command = tokio::process::Command::new("sh");
        command
            .args(["-c", "export LISTEN_PID=$$; exec \"$@\"", "ditto-fixture"])
            .arg(binary)
            .arg("-c")
            .arg(config)
            .env("LISTEN_FDS", "1")
            .kill_on_drop(true)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        // SAFETY: async-signal-safe descriptor operations only; ownership of
        // the parent's listener is retained for the entire fixture lifetime.
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(fd, 3) < 0 || libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().expect("start configured ditto-blossom");
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(300))
            .build()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "ditto exited before readiness"
                );
                if client
                    .get(url.clone())
                    .send()
                    .await
                    .is_ok_and(|r| r.status().is_success())
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("ditto becomes ready");
        Some(Self {
            url,
            child,
            _listener: listener,
            _directory: directory,
        })
    }

    pub fn config(&self, features: bool) -> BlossomConfig {
        BlossomConfig {
            enabled: true,
            server_url: Some(self.url.clone()),
            server_hash_short_circuit: features,
            server_list: features,
            server_mirror: features,
            server_per_minute: 10000,
            allow_non_global_targets: true,
            source_min_kib_per_minute: 0,
            ..BlossomConfig::default()
        }
    }

    pub fn client(&self, keys: &Keys) -> HttpBlossomServer {
        HttpBlossomServer::new(&self.config(true), keys.clone()).unwrap()
    }

    pub async fn stop(mut self) {
        self.child.kill().await.unwrap();
        self.child.wait().await.unwrap();
    }
}
