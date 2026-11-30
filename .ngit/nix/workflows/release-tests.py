"""Exercise release guards and fan-in without network or publishing effects."""
import fnmatch
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import yaml

SCRIPTS = Path(sys.argv.pop(1))
AUDIT_MANIFEST = Path(sys.argv.pop(1))
SHA = "a" * 40


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        (self.root / "Cargo.toml").write_text('[package]\nversion = "3.0.1"\n')
        for name in ("bin", "secrets", "inputs/archive/artifacts/release-archive", "inputs/container/artifacts/layout", "inputs/container/artifacts/provenance"):
            (self.root / name).mkdir(parents=True)
        self.archive = "ngit-grasp-3.0.1-x86_64-unknown-linux-musl.tar.gz"
        (self.root / "inputs/archive/artifacts/release-archive" / self.archive).write_bytes(b"predecessor archive")
        (self.root / "inputs/container/artifacts/layout/index.json").write_text("predecessor layout")
        (self.root / "secrets/NGIT_PUBLISHER_NBUNKSEC").write_text("private-nbunksec")
        (self.root / "secrets/CARGO_REGISTRY_TOKEN").write_text("private-cargo-token")
        self.mock("git", '''case "$1" in
fetch) exit 0;;
rev-parse) if [ "$2" = HEAD ]; then echo "$NGIT_CI_COMMIT_SHA"; else echo "${TEST_TAG_SHA:-$NGIT_CI_COMMIT_SHA}"; fi;;
for-each-ref) echo 12345;;
show) cat Cargo.toml;;
esac''')
        self.mock("ngit", 'printf "%s\\n" "$@" > "$HOME/publish-args"')
        self.mock("cargo", 'test "$CARGO_REGISTRY_TOKEN" = private-cargo-token\nprintf "%s\\n" "$@" > "$HOME/publish-args"')
        self.env = dict(os.environ, PATH=str(self.root / "bin") + ":" + os.environ["PATH"],
                        HOME=str(self.root), NGIT_CI_WORKFLOW_PATH=".ngit/nix/workflows/container_backfill.yaml", NGIT_CI_TRIGGER="push", NGIT_CI_REF_TYPE="tag",
                        NGIT_CI_REF="refs/tags/v3.0.1", NGIT_CI_COMMIT_SHA=SHA,
                        NGIT_CI_INPUTS=str(self.root / "inputs"), NGIT_CI_SECRETS_DIR=str(self.root / "secrets"))

    def mock(self, name, body):
        path = self.root / "bin" / name
        path.write_text("#!" + shutil.which("bash") + "\nset -eu\n" + body + "\n")
        path.chmod(0o755)

    def run_script(self, script, package="ngit-grasp"):
        preflight = ""
        if package == "grasp-audit" and script == "publish-release.sh":
            preflight = f'python3 "{SCRIPTS / "audit-archives.py"}" verify\n'
        result = subprocess.run(["bash", "-euo", "pipefail", "-c",
                                 f"release_package={package}\n" + (SCRIPTS / "release-context.sh").read_text() + "\n" + preflight + (SCRIPTS / script).read_text()],
                                cwd=self.root, env=self.env, capture_output=True, text=True)
        self.assertNotIn("private-", result.stdout + result.stderr)
        return result

    def test_release_consumes_archive_and_passes_commit(self):
        result = self.run_script("publish-release.sh")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.root / "dist" / self.archive).read_bytes(), b"predecessor archive")
        args = (self.root / "publish-args").read_text()
        self.assertIn("--commit\n" + SHA, args)
        self.assertIn("--channel\nmain", args)
        self.assertNotIn("private-", args)

    def test_docs_job_consumes_success_and_retries_only_the_tagged_checkout(self):
        workflow = yaml.load((SCRIPTS / "release.yaml").read_text(), Loader=yaml.BaseLoader)
        job = workflow["jobs"]["update-docs"]
        self.assertEqual(job["needs"], ["publish-release"])
        self.assertEqual(job["inputs"], [])
        self.assertEqual(job["secrets"], ["NGIT_PUBLISHER_NBUNKSEC"])
        self.env.update(NGIT_CI_TRIGGER="manual", NGIT_CI_JOB_ID="update-docs",
                        NGIT_CI_WORKFLOW_PATH=".ngit/nix/workflows/release.yaml")
        command = "release_package=ngit-grasp\n" + (SCRIPTS / "release-context.sh").read_text()
        def check():
            return subprocess.run(["bash", "-euo", "pipefail", "-c", command], cwd=self.root,
                                  env=self.env, capture_output=True).returncode
        self.assertEqual(check(), 0)
        self.env["TEST_TAG_SHA"] = "b" * 40
        self.assertNotEqual(check(), 0)
        self.env.pop("TEST_TAG_SHA")
        self.env["NGIT_CI_JOB_ID"] = "publish-release"
        self.assertNotEqual(check(), 0)

    def test_docs_promotion_and_retry(self):
        spec = importlib.util.spec_from_file_location("docs", SCRIPTS / "update-docs.py")
        docs = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(docs)
        fixture = self.root / "docs-fixture"
        git = shutil.which("git")
        subprocess.run([git, "init", "-q", "-b", "main", fixture], check=True)
        stable = {"version": "3.0.0", "commit": "b" * 40, "operator_docs": {"ref": "v3.0.0", "commit": "b" * 40}}
        lock = {"sources": {"ngit-grasp": {"stable": stable}, "other": {"stable": {}}}}
        (fixture / "sources.lock.json").write_text(json.dumps(lock))
        subprocess.run([git, "add", "."], cwd=fixture, check=True)
        subprocess.run([git, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.test",
                        "commit", "-qm", "Seed docs"], cwd=fixture, check=True)
        remote = self.root / "docs.git"
        subprocess.run([git, "clone", "--quiet", "--bare", fixture, remote], check=True)
        destination = lock["sources"]["ngit-grasp"]["stable"]
        destination.update(version="3.0.1", commit=SHA, operator_docs={"ref": "v3.0.1", "commit": SHA})
        (self.root / "expected.json").write_text(json.dumps(lock))
        self.mock("npm", 'case "$2" in docs:sync:ngit-grasp) cp "$FIXTURE/expected.json" sources.lock.json;; esac')
        self.mock("ngit", 'echo login >> "$FIXTURE/logins"')
        (self.root / "bin/git").unlink()  # Exercise real local fast-forward pushes.
        with patch.object(docs, "REPOSITORY", str(remote)), patch.dict(os.environ, FIXTURE=str(self.root), PATH=self.env["PATH"]):
            for name in ["first", "retry"]:
                work = self.root / name
                work.mkdir()
                docs.promote("3.0.1", SHA, work, self.root / "secrets")
            self.assertEqual((self.root / "logins").read_text().splitlines(), ["login"])
            self.assertEqual(json.loads(subprocess.check_output([git, "show", "main:sources.lock.json"], cwd=remote)), lock)
            lock["sources"]["other"]["stable"]["unexpected"] = True
            (self.root / "expected.json").write_text(json.dumps(lock))
            work = self.root / "wrong-source"
            work.mkdir()
            with self.assertRaisesRegex(ValueError, "another documentation source"):
                docs.promote("3.0.1", SHA, work, self.root / "secrets")
            self.assertEqual((self.root / "logins").read_text().splitlines(), ["login"])

    def test_tag_pushes_select_exactly_one_product(self):
        tag_filters = {}
        for path in SCRIPTS.glob("*.yaml"):
            workflow = yaml.load(path.read_text(), Loader=yaml.BaseLoader)
            push = workflow["on"].get("push")
            if push is not None:
                self.assertTrue(push.get("tags") or push.get("branches"), path.name)
                tag_filters[path.stem] = push.get("tags", [])
        for version in ("1.2.3", "1.2.3-rc.1"):
            for tag, expected in [
                (f"grasp-audit-v{version}", {"audit_release"}),
                (f"v{version}", {"release", "crates_release"}),
            ]:
                with self.subTest(tag=tag):
                    matched = {name for name, patterns in tag_filters.items()
                               if any(fnmatch.fnmatchcase(tag, pattern) for pattern in patterns)}
                    self.assertEqual(matched, expected)

    def test_manual_audit_prep_is_the_publish_dependency(self):
        def workflow(name):
            return yaml.load((SCRIPTS / name).read_text(), Loader=yaml.BaseLoader)

        prep = workflow("audit_release_prep.yaml")
        self.assertEqual(set(prep["on"]), {"workflow_dispatch"})
        self.assertEqual(prep["reuse"], "commit")
        self.assertTrue(all("secrets" not in job for job in prep["jobs"].values()))
        self.assertEqual(set(prep["jobs"]["ready"]["needs"]), {"archive", "linux-arm64", "macos", "tests"})
        self.assertEqual(prep["jobs"]["macos"]["system"], "aarch64-darwin")
        publisher = workflow("audit_release.yaml")
        self.assertEqual(publisher["needs-workflows"], {"prep": "audit_release_prep.yaml"})
        self.assertEqual(set(publisher["jobs"]), {"publish", "publish-crates"})
        for job, secret in [("publish", "NGIT_PUBLISHER_NBUNKSEC"), ("publish-crates", "CARGO_REGISTRY_TOKEN")]:
            self.assertEqual(publisher["jobs"][job]["needs"], ["prep.ready"])
            self.assertEqual(publisher["jobs"][job]["secrets"], [secret])

    def test_audit_publishes_only_its_archive_and_manifest(self):
        version = "0.3.0-rc.1"
        tag = f"grasp-audit-v{version}"
        self.env["NGIT_CI_REF"] = f"refs/tags/{tag}"
        (self.root / "grasp-audit").mkdir()
        (self.root / "grasp-audit/Cargo.toml").write_text(f'[package]\nversion = "{version}"\n')
        release_set = self.root / "inputs/prep.ready/artifacts/release-set"
        def prepare(trigger="manual", ref_type="branch"):
            env = dict(self.env, NGIT_CI_TRIGGER=trigger, NGIT_CI_REF_TYPE=ref_type,
                       NGIT_CI_OUTPUT_DIR=str(self.root / "prepared"))
            return subprocess.run([sys.executable, SCRIPTS / "audit-archives.py", "prepare"],
                                  cwd=self.root, env=env, capture_output=True)
        archives = {}
        for job, target in [
            ("archive", "x86_64-unknown-linux-musl"),
            ("linux-arm64", "aarch64-unknown-linux-musl"),
            ("macos", "universal-apple-darwin"),
        ]:
            archive = f"grasp-audit-{version}-{target}.tar.gz"
            directory = self.root / "inputs" / job / "artifacts/release-archive"
            directory.mkdir(parents=True, exist_ok=True)
            self.assertNotEqual(prepare().returncode, 0)
            self.assertFalse((self.root / "publish-args").exists())
            archives[archive] = target.encode()
            (directory / archive).write_bytes(archives[archive])
        self.assertNotEqual(prepare("push").returncode, 0)
        self.assertNotEqual(prepare(ref_type="tag").returncode, 0)
        self.assertNotEqual(self.run_script("publish-release.sh", "grasp-audit").returncode, 0)
        ready = prepare()
        self.assertEqual(ready.returncode, 0, ready.stderr)
        shutil.copytree(self.root / "prepared/release", release_set)
        for job in ["archive", "linux-arm64", "macos"]:
            shutil.rmtree(self.root / "inputs" / job)
        record_file = release_set / "prep.json"
        record = json.loads(record_file.read_text())
        for key in ["version", "commit"]:
            record_file.write_text(json.dumps(dict(record, **{key: "different"})))
            self.assertNotEqual(self.run_script("publish-release.sh", "grasp-audit").returncode, 0)
        record_file.write_text(json.dumps(record))
        sample = release_set / next(iter(archives))
        sample.write_bytes(b"changed")
        self.assertNotEqual(self.run_script("publish-release.sh", "grasp-audit").returncode, 0)
        self.assertFalse((self.root / "publish-args").exists())
        sample.write_bytes(archives[sample.name])
        result = self.run_script("publish-release.sh", "grasp-audit")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual({p.name: p.read_bytes() for p in (self.root / "dist").iterdir()}, archives)
        with AUDIT_MANIFEST.open() as manifest_file:
            manifest = yaml.safe_load(manifest_file)
        self.assertEqual({asset["file"].format(version=version) for asset in manifest["assets"]},
                         {f"dist/{name}" for name in archives})
        platforms = {p for asset in manifest["assets"] for p in asset["platforms"]}
        self.assertEqual(platforms, {"linux-x86_64", "linux-aarch64", "darwin-x86_64", "darwin-aarch64"})
        self.assertTrue(manifest["publication"]["add_application_platforms"])
        args = (self.root / "publish-args").read_text().splitlines()
        self.assertEqual(args[:3], ["release", "publish", version])
        for flag, expected in [("--manifest", ".ngit/grasp-audit-release.yaml"),
                               ("--tag", tag), ("--channel", "rc"), ("--commit", SHA)]:
            self.assertEqual(args[args.index(flag) + 1], expected)

        self.env.update(NGIT_CI_TRIGGER="manual", NGIT_CI_WORKFLOW_PATH=".ngit/nix/workflows/audit_release.yaml")
        retry = self.run_script("publish-release.sh", "grasp-audit")
        self.assertEqual(retry.returncode, 0, retry.stderr)

    def test_audit_crate_push_and_job_retry(self):
        self.env.update(NGIT_CI_REF="refs/tags/grasp-audit-v0.3.0",
                        NGIT_CI_WORKFLOW_PATH=".ngit/nix/workflows/audit_release.yaml")
        (self.root / "grasp-audit").mkdir()
        (self.root / "grasp-audit/Cargo.toml").write_text('[package]\nversion = "0.3.0"\n')
        args = self.root / "publish-args"
        for trigger in ("push", "manual"):
            self.env["NGIT_CI_TRIGGER"] = trigger
            result = self.run_script("publish-crates.sh", "grasp-audit")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(args.read_text().splitlines(),
                             ["publish", "--locked", "--registry", "crates-io", "--package", "grasp-audit"])
            args.unlink()
        for override in ({"TEST_TAG_SHA": "b" * 40}, {"NGIT_CI_REF": "refs/tags/v0.3.0"},
                         {"NGIT_CI_REF": "refs/tags/grasp-audit-v0.4.0"}, {"NGIT_CI_REF_TYPE": "branch"},
                         {"NGIT_CI_WORKFLOW_PATH": ".ngit/nix/workflows/container_backfill.yaml"}):
            with self.subTest(override=override):
                old = self.env.copy()
                self.env.update(override)
                self.assertNotEqual(self.run_script("publish-crates.sh", "grasp-audit").returncode, 0)
                self.assertFalse(args.exists())
                self.env = old

    def test_publishers_reject_the_other_namespace(self):
        self.assertNotEqual(self.run_script("publish-release.sh", "grasp-audit").returncode, 0)
        self.env["NGIT_CI_REF"] = "refs/tags/grasp-audit-v3.0.1"
        for script in ("publish-release.sh", "publish-crates.sh", "publish-container.sh"):
            self.assertNotEqual(self.run_script(script).returncode, 0)
        (self.root / "grasp-audit").mkdir()
        (self.root / "grasp-audit/Cargo.toml").write_text('[package]\nversion = "0.2.0"\n')
        result = self.run_script("publish-release.sh", "grasp-audit")
        self.assertIn("must match grasp-audit/Cargo.toml", result.stderr)
        self.assertFalse((self.root / "publish-args").exists())

    def test_container_consumes_layout_on_manual_backfill(self):
        self.env["NGIT_CI_TRIGGER"] = "manual"
        historical = "b" * 40
        self.env["TEST_TAG_SHA"] = historical
        (self.root / "inputs/container/artifacts/provenance/provenance.json").write_text(json.dumps({
            "tag": "refs/tags/v3.0.1", "version": "3.0.1", "source_commit": historical, "workflow_commit": SHA}))
        result = self.run_script("publish-container.sh")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.root / "artifacts/ngit-grasp/index.json").read_text(), "predecessor layout")

    def test_container_rejects_changed_backfill_provenance(self):
        self.env["NGIT_CI_TRIGGER"] = "manual"
        (self.root / "inputs/container/artifacts/provenance/provenance.json").write_text(json.dumps({
            "tag": "refs/tags/v3.0.1", "version": "3.0.1", "source_commit": "b" * 40,
            "workflow_commit": SHA}))
        self.assertNotEqual(self.run_script("publish-container.sh").returncode, 0)
        self.assertFalse((self.root / "publish-args").exists())

    def test_crate_receives_secret_only_in_environment(self):
        result = self.run_script("publish-crates.sh")
        self.assertEqual(result.returncode, 0, result.stderr)
        args = (self.root / "publish-args").read_text()
        self.assertIn("--package\nngit-grasp", args)
        self.assertNotIn("private-", args)

    def test_guards_reject_before_publication(self):
        for key, value in (("NGIT_CI_REF", "refs/tags/v9.9.9"), ("NGIT_CI_REF_TYPE", "branch"),
                           ("NGIT_CI_TRIGGER", "pull_request"), ("TEST_TAG_SHA", "b" * 40)):
            with self.subTest(key=key):
                old = self.env.get(key)
                self.env[key] = value
                self.assertNotEqual(self.run_script("publish-release.sh").returncode, 0)
                self.assertFalse((self.root / "publish-args").exists())
                if old is None:
                    del self.env[key]
                else:
                    self.env[key] = old

    def test_manual_cannot_publish_crates_or_release(self):
        self.env["NGIT_CI_TRIGGER"] = "manual"
        for script in ("publish-crates.sh", "publish-release.sh"):
            self.assertNotEqual(self.run_script(script).returncode, 0)
        self.assertFalse((self.root / "publish-args").exists())

    def test_missing_predecessor_stops_publication(self):
        (self.root / "inputs/archive/artifacts/release-archive" / self.archive).unlink()
        self.assertNotEqual(self.run_script("publish-release.sh").returncode, 0)
        self.assertFalse((self.root / "publish-args").exists())


unittest.main()
