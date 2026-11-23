"""Preserve a manually tested audit archive set and check it against the release tag."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tomllib


def digest(path):
    with path.open("rb") as archive:
        return hashlib.file_digest(archive, "sha256").hexdigest()


def main(action):
    env = os.environ
    commit = env["NGIT_CI_COMMIT_SHA"]
    if subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip() != commit:
        sys.exit("Checkout differs from allocated commit")
    version = tomllib.loads(Path("grasp-audit/Cargo.toml").read_text())["package"]["version"]
    inputs = Path(env["NGIT_CI_INPUTS"])
    jobs = {"archive": "x86_64-unknown-linux-musl", "linux-arm64": "aarch64-unknown-linux-musl",
            "macos": "universal-apple-darwin"}
    preparing = action == "prepare"
    if preparing:
        if (env["NGIT_CI_TRIGGER"], env["NGIT_CI_REF_TYPE"]) != ("manual", "branch"):
            sys.exit("Manually prepare this exact branch commit before tagging")
        destination = Path(env["NGIT_CI_OUTPUT_DIR"]) / "release"
    elif action == "verify":
        destination = Path("dist")
    else:
        sys.exit("Expected prepare or verify")
    source_set = inputs / "prep.ready/artifacts/release-set"
    destination.mkdir(parents=True, exist_ok=True)
    hashes = {}
    for job, target in jobs.items():
        name = f"grasp-audit-{version}-{target}.tar.gz"
        directory = inputs / job / "artifacts/release-archive" if preparing else source_set
        archive = destination / name
        shutil.copyfile(directory / name, archive)
        hashes[name] = digest(archive)
    record = {"commit": commit, "version": version, "sha256": hashes}
    if preparing:
        (destination / "prep.json").write_text(json.dumps(record, indent=2) + "\n")
    elif json.loads((source_set / "prep.json").read_text()) != record:
        sys.exit("Prepared commit, version, or archive digest differs from release")


if __name__ == "__main__":
    main(sys.argv[1])
