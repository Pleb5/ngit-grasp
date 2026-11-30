"""Import a verified relay release into the canonical ngit-docs site."""
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

REPOSITORY = "nostr://npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/relay.ngit.dev/ngit-docs"


def final_version(version):
    if not re.fullmatch(r"(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)", version):
        raise ValueError(f"Expected a final release version, got {version}")
    return tuple(map(int, version.split(".")))


def generated(path):
    return (path == "sources.lock.json" or path.startswith("content-imports/ngit-grasp/stable/")
            or path in {"docs/agents/index.md", "docs/self-host/index.md", "docs/self-host/ngit-grasp.md"}
            or (path.endswith(".md") and path.startswith(("docs/ngit-grasp/", "docs/self-host/ngit-grasp/"))))


def promote(version, commit, root, secrets):
    repo = root / "docs"
    home = root / "home"
    home.mkdir(mode=0o700)
    env = dict(os.environ, HOME=str(home), XDG_CACHE_HOME=str(home / "cache"),
               GIT_CONFIG_GLOBAL=str(root / "gitconfig"), GIT_CONFIG_NOSYSTEM="1",
               XDG_CONFIG_HOME=str(root / "config"), XDG_DATA_HOME=str(root / "data"),
               GIT_TERMINAL_PROMPT="0")
    env.pop("NGIT_CI_SECRETS_DIR", None)

    def git(*args):
        return subprocess.check_output(["git", *args], cwd=repo, env=env, text=True).rstrip("\n")

    subprocess.run(["git", "clone", "--single-branch", "--branch", "main", REPOSITORY, repo],
                   cwd=root, env=env, check=True)
    lockfile = repo / "sources.lock.json"
    before = json.loads(lockfile.read_text())
    observed = git("rev-parse", "HEAD")
    old = before["sources"]["ngit-grasp"]["stable"]
    if final_version(old["version"]) > final_version(version):
        print(f"Documentation already tracks {old['version']}")
        return
    tag = f"v{version}"
    if old["version"] == version and old["commit"] != commit:
        raise ValueError("Recorded release commit differs from tagged source")
    operator = old["operator_docs"] if old["commit"] == commit else {"ref": tag, "commit": commit}
    for command in (["npm", "ci", "--ignore-scripts"],
                    ["npm", "run", "docs:sync:ngit-grasp", "--", "--stability", "stable",
                     "--ref", tag, "--operator-ref", operator["ref"]], ["npm", "run", "nsite:build"]):
        subprocess.run(command, cwd=repo, env=env, check=True)
    after = json.loads(lockfile.read_text())
    entry = after["sources"]["ngit-grasp"]["stable"]
    if (entry["version"], entry["commit"], entry["operator_docs"]["commit"]) != (version, commit, operator["commit"]):
        raise ValueError("Generated documentation differs from the selected release")
    after["sources"]["ngit-grasp"]["stable"] = old
    if after != before:
        raise ValueError("Import modified another documentation source")
    git("add", "-A")
    paths = git("diff", "--cached", "--name-only", "-z").split("\0")
    if not any(paths):
        print(f"Documentation already synchronized at {observed}")
        return
    if any(not generated(path) for path in paths if path):
        raise ValueError(f"Unexpected files in docs import: {[p for p in paths if p and not generated(p)]}")
    git("diff", "--cached", "--check")
    git("-c", "user.name=ngit-grasp Release Bot", "-c", "user.email=release-bot@ngit.dev",
        "commit", "-m", f"docs: sync ngit-grasp {version}", "-m", f"Import the verified relay release at {commit}.")
    if git("ls-remote", "--refs", "origin", "refs/heads/main").split()[0] != observed:
        raise RuntimeError("Documentation main advanced during import; retry from its new tip")
    subprocess.run(["ngit", "--defaults", "account", "login", "--nbunksec-file",
                    str(secrets / "NGIT_PUBLISHER_NBUNKSEC"), "--secret-storage", "file",
                    "--alias", "release-ci", "--json"], cwd=repo, env=env, check=True, stdout=subprocess.DEVNULL)
    git("-c", "nostr.signer=release-ci", "push", "origin", "HEAD:refs/heads/main")
    if git("ls-remote", "--refs", "origin", "refs/heads/main").split()[0] != git("rev-parse", "HEAD"):
        raise RuntimeError("Documentation push could not be verified")


if __name__ == "__main__":
    version = os.environ["version"]
    if "-" in version:
        print("Skipping stable documentation for a prerelease")
    else:
        final_version(version)
        with tempfile.TemporaryDirectory(prefix="relay-release-docs-") as directory:
            promote(version, os.environ["release_revision"], Path(directory),
                    Path(os.environ["NGIT_CI_SECRETS_DIR"]).resolve())
