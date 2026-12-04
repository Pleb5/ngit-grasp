//! Exercise GRASP-05 configuration through the binary in an isolated environment.

use std::time::Duration;

use tempfile::tempdir;
use tokio::process::Command;

async fn startup_error(env: &[(&str, &str)], flags: &[&str]) -> String {
    let directory = tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_ngit-grasp"));
    command
        .current_dir(directory.path())
        .env_clear()
        .envs(env.iter().copied())
        .args(flags)
        .args(["--domain", "relay.example", "--bind-address", "127.0.0.1:0"])
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(10), command.output())
        .await
        .expect("invalid configuration should fail before serving")
        .unwrap();
    assert!(!output.status.success());
    String::from_utf8(output.stderr).unwrap()
}

#[tokio::test]
async fn mirror_settings_honor_legacy_env_and_cli_precedence() {
    let error = startup_error(
        &[
            ("NGIT_ARCHIVE_GRASP_SERVICES", "upstream.example"),
            ("NGIT_ARCHIVE_ALL", "true"),
        ],
        &[],
    )
    .await;
    assert!(
        error.contains("NGIT_MIRROR_GRASP_SERVICES cannot be used with NGIT_MIRROR_ALL"),
        "{error}"
    );

    let error = startup_error(
        &[
            ("NGIT_ARCHIVE_ALL", "invalid"),
            ("NGIT_MIRROR_ALL", "false"),
            ("NGIT_ARCHIVE_WHITELIST", "project"),
            ("NGIT_MIRROR_GRASP_SERVICES", "upstream.example"),
        ],
        &["serve", "--mirror-mode", "alongside"],
    )
    .await;
    assert!(
        error.contains("NGIT_MIRROR_GRASP_SERVICES cannot be used with NGIT_MIRROR_WHITELIST"),
        "{error}"
    );

    let error = startup_error(&[("NGIT_ARCHIVE_READ_ONLY", "true")], &[]).await;
    assert!(error.contains("NGIT_MIRROR_MODE=only requires"), "{error}");

    // The explicit false reaches the next validation check.
    let error = startup_error(
        &[("NGIT_MIRROR_MODE", "only"), ("NGIT_PRIVATE_MODE", "true")],
        &["--archive-read-only", "false"],
    )
    .await;
    assert!(error.contains("NGIT_PRIVATE_MODE=true requires"), "{error}");
}

#[tokio::test]
async fn only_legacy_selections_implicitly_enable_a_dedicated_mirror() {
    const CHOOSE: &str = "Mirror selection requires an explicit NGIT_MIRROR_MODE";
    const DEDICATED: &str = "set NGIT_MIRROR_MODE=alongside";
    const HOSTING: &str = "NGIT_PRIVATE_MODE=true requires";

    for (selectors, flags, expected) in [
        (vec![], vec![], HOSTING),
        (vec![("NGIT_MIRROR_WHITELIST", "upstream")], vec![], CHOOSE),
        (
            vec![("NGIT_ARCHIVE_WHITELIST", "upstream")],
            vec![],
            DEDICATED,
        ),
        (vec![], vec!["--archive-whitelist=upstream"], DEDICATED),
        (vec![], vec!["--mirror-whitelist", "upstream"], CHOOSE),
        (
            vec![("NGIT_ARCHIVE_WHITELIST", "old")],
            vec!["--mirror-whitelist", "new"],
            CHOOSE,
        ),
        (
            vec![("NGIT_MIRROR_WHITELIST", "new")],
            vec!["--archive-whitelist", "old"],
            DEDICATED,
        ),
        (
            vec![("NGIT_ARCHIVE_ALL", "true")],
            vec!["--mirror-mode", "off"],
            HOSTING,
        ),
        (
            vec![("NGIT_ARCHIVE_ALL", "true")],
            vec!["--mirror-mode", "alongside"],
            HOSTING,
        ),
        (
            vec![("NGIT_MIRROR_ALL", "true")],
            vec!["--mirror-mode", "only"],
            DEDICATED,
        ),
    ] {
        let mut env = selectors;
        env.push(("NGIT_REPOSITORY_WHITELIST", "hosted"));
        if expected == HOSTING {
            env.push(("NGIT_PRIVATE_MODE", "true"));
        }
        let error = startup_error(&env, &flags).await;
        assert!(error.contains(expected), "{env:?} {flags:?}: {error}");
    }
}
