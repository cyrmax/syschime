# SPDX-FileCopyrightText: 2026 Kirill Belousov
# SPDX-License-Identifier: Apache-2.0

import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import unittest

TOOLS = Path(__file__).resolve().parent
WORKFLOW = TOOLS.parents[1] / ".github/workflows/ci.yml"
VERSION = "1.2.3"
COMMIT = "a" * 40


def run(*args, cwd, env=None):
    return subprocess.run(args, cwd=cwd, env=env, text=True, capture_output=True)


class PrepareTests(unittest.TestCase):
    def setUp(self):
        self.repo = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.git("init", "--template=", "-b", "main")
        self.git("config", "user.name", "Release Test")
        self.git("config", "user.email", "test@example.invalid")
        self.git("config", "commit.gpgsign", "false")
        self.git("config", "tag.gpgsign", "false")
        (self.repo / "Cargo.toml").write_text(f'[package]\nversion = "{VERSION}"\n')
        (self.repo / "CHANGELOG.md").write_text(f"# Changelog\n\n## {VERSION}\n\nFirst release.\n\n## Policy\n\nNot release notes.\n")
        self.git("add", ".")
        self.git("commit", "-m", "Release fixture")
        self.commit = self.git("rev-parse", "HEAD")
        self.git("update-ref", "refs/remotes/origin/main", self.commit)

    def git(self, *args):
        result = run("git", *args, cwd=self.repo)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.strip()

    def prepare(self, name, *args, sha=None):
        return run(sys.executable, TOOLS / "prepare.py", name, sha or self.commit, *args, cwd=self.repo)

    def test_exact_repeatable_archive_and_annotated_tag(self):
        self.git("tag", "--annotate", VERSION, "-m", "Release notes")
        tag_object = self.git("rev-parse", f"refs/tags/{VERSION}")
        (self.repo / "CHANGELOG.md").write_text("Uncommitted change")
        (self.repo / "not-tracked").write_text("Untracked file")
        first = self.prepare("first", "--tag", VERSION, sha=tag_object)
        rehearsal = self.prepare("rehearsal")
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertEqual(first.stdout.strip(), VERSION)
        self.assertEqual(rehearsal.returncode, 0, rehearsal.stderr)
        archive = self.repo / f"first/syschime-{VERSION}.tar.gz"
        self.assertEqual(archive.read_bytes(), (self.repo / "rehearsal" / archive.name).read_bytes())
        self.assertEqual(archive.read_bytes()[4:8], b"\x00" * 4)  # gzip -n timestamp
        with tarfile.open(archive, "r:gz") as contents:
            self.assertEqual(contents.getnames(), [f"syschime-{VERSION}{name}" for name in ("", "/CHANGELOG.md", "/Cargo.toml")])
            with contents.extractfile(f"syschime-{VERSION}/CHANGELOG.md") as changelog:
                self.assertIn(b"First release.", changelog.read())
        notes = (self.repo / "first/release-notes.md").read_text()
        self.assertIn("First release.", notes)
        self.assertIn("SHA256SUMS", notes)
        self.assertNotIn("Not release notes.", notes)

    def test_rejects_noncanonical_mismatched_and_injection_like_tags(self):
        for tag in ("v1.2.3", "01.2.3", "1.2.3-rc.1", "1.2.4", "1.2.3\ncommit=evil"):
            with self.subTest(tag=tag):
                result = self.prepare("rejected", "--tag", tag)
                self.assertNotEqual(result.returncode, 0, result)
                self.assertIn("match Cargo.toml", result.stderr)
                self.assertFalse((self.repo / "rejected").exists())

    def test_rejects_tag_off_main_and_checkout_that_does_not_match_event(self):
        self.git("commit", "--allow-empty", "-m", "Not on main")
        off_main = self.git("rev-parse", "HEAD")
        result = self.prepare("wrong-checkout", "--tag", VERSION)
        self.assertNotEqual(result.returncode, 0, result)
        self.assertIn("does not match the Git event", result.stderr)
        result = self.prepare("off-main", "--tag", VERSION, sha=off_main)
        self.assertNotEqual(result.returncode, 0, result)
        self.assertIn("reachable from origin/main", result.stderr)
        self.assertFalse((self.repo / "off-main").exists())
        self.assertEqual(self.prepare("branch-rehearsal", sha=off_main).returncode, 0)


class ManifestTests(unittest.TestCase):
    def test_metadata_binary_and_verified_toolchain_licenses_may_differ(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        stage, package = root / "stage", root / "package"
        files = (
            "usr/bin/syschime",
            "usr/lib/systemd/user/syschime.service",
            "usr/share/doc/syschime/README.md",
            "usr/share/doc/syschime/config.toml",
            "usr/share/licenses/syschime/LICENSE",
            "usr/share/licenses/syschime/NOTICE",
            "usr/share/licenses/syschime/THIRD-PARTY-NOTICES",
        )
        for directory in (stage, package):
            for file in files:
                path = directory / file
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(directory.name if file == files[0] else file)
                path.chmod(0o755 if file == files[0] else 0o644)
        for metadata in (".BUILDINFO", ".MTREE", ".PKGINFO"):
            (package / metadata).write_text(metadata)
        toolchain_files = ("COPYRIGHT-library.html", "Unicode-3.0.txt")
        license_dir = Path("usr/share/licenses/syschime")

        def reference(directory, name):
            return root / f"{directory.name}-{name}"

        for directory in (stage, package):
            for name in toolchain_files:
                contents = f"{directory.name} toolchain {name}"
                reference(directory, name).write_text(contents)
                installed = directory / license_dir / name
                installed.write_text(contents)
                installed.chmod(0o644)

        def manifest_result(directory, *args):
            return run("bash", TOOLS / "install-manifest.sh", directory,
                       *(reference(directory, name) for name in toolchain_files), *args, cwd=root)

        def manifest(directory, *args):
            result = manifest_result(directory, *args)
            self.assertEqual(result.returncode, 0, result.stderr)
            return result.stdout

        expected = manifest(stage)
        self.assertEqual(manifest(package, "--package"), expected)
        for name in toolchain_files:
            with self.subTest(name=name):
                self.assertIn(f"f 644 {license_dir / name}", expected.splitlines())
                installed = package / license_dir / name
                installed.chmod(0o600)
                self.assertNotEqual(manifest(package, "--package"), expected)
                installed.chmod(0o644)
                installed.write_bytes(reference(stage, name).read_bytes())
                self.assertNotEqual(manifest_result(package, "--package").returncode, 0)
                installed.unlink()
                self.assertNotEqual(manifest_result(package, "--package").returncode, 0)
                installed.write_bytes(reference(package, name).read_bytes())
                installed.chmod(0o644)
        config = package / files[3]
        config.chmod(0o600)
        self.assertNotEqual(manifest(package, "--package"), expected)
        config.chmod(0o644)
        (package / "unexpected").touch()
        self.assertNotEqual(manifest(package, "--package"), expected)
        (package / "unexpected").unlink()
        config.write_text("Different example config")
        self.assertNotEqual(manifest(package, "--package"), expected)


class PublishTests(unittest.TestCase):
    def setUp(self):
        self.cwd = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.source = f"syschime-{VERSION}.tar.gz"
        self.package = f"syschime-{VERSION}-1-x86_64.pkg.tar.zst"
        for name in (self.source, self.package, "release-notes.md"):
            (self.cwd / name).write_text(name)
        sums = "".join(f"{hashlib.sha256((self.cwd / name).read_bytes()).hexdigest()}  {name}\n"
                       for name in (self.source, self.package))
        (self.cwd / "SHA256SUMS").write_text(sums)
        self.env = os.environ | {
            "PATH": f"{self.cwd}{os.pathsep}{os.environ['PATH']}",
            "GITHUB_ACTOR": "cyrmax",
            "GITHUB_ACTOR_ID": "12345",
            "GITHUB_REPOSITORY": "cyrmax/syschime",
            "GITHUB_REPOSITORY_OWNER_ID": "12345",
            "GITHUB_EVENT_NAME": "push",
            "GITHUB_REF": f"refs/tags/{VERSION}",
            "TRIGGERING_ACTOR": "cyrmax",
            "TAG_DELETED": "false",
            "TAG_FORCED": "false",
            "COMMIT": COMMIT,
            "VERSION": VERSION,
        }
        self.env.pop("GH_TOKEN", None)
        mock = self.cwd / "gh"
        mock.write_text(f"#!{sys.executable}\n" + textwrap.dedent('''\
            import os
            from pathlib import Path
            import sys

            args = sys.argv[1:]
            assert args.pop(0) == 'api'
            method = 'GET'
            if args[0] == '--method':
                _, method, *args = args
            if args[0] == '--paginate':
                args.pop(0)
            endpoint = args[0]
            log = Path('requests')
            prior = log.read_text() if log.exists() else ''
            with log.open('a') as stream:
                print(f'{method} {endpoint}', file=stream)
            case = os.environ['TEST_CASE']
            commit = os.environ['COMMIT']
            releases = 'repos/cyrmax/syschime/releases'
            if method == 'GET' and endpoint == f'{releases}?per_page=100':
                if case == 'existing':
                    print('17')
                elif case == 'api_error':
                    sys.exit(1)
            elif method == 'GET' and '/compare/' in endpoint:
                print('diverged' if case == 'not_main' else 'ahead')
            elif method == 'GET' and '/git/ref/' in endpoint:
                if case == 'deleted' or (case == 'deleted_after_upload' and '/assets?' in prior):
                    sys.exit(1)
                if case == 'moved':
                    print('commit', 'b' * 40, sep='\\t')
                elif case == 'annotated':
                    print('tag', 'c' * 40, sep='\\t')
                else:
                    print('commit', commit, sep='\\t')
            elif method == 'GET' and endpoint.endswith('/git/tags/' + 'c' * 40):
                print('tag', 'd' * 40, sep='\\t')
            elif method == 'GET' and endpoint.endswith('/git/tags/' + 'd' * 40):
                print('commit', commit, sep='\\t')
            elif method == 'POST' and endpoint == releases:
                assert f'target_commitish={commit}' in args
                assert 'draft=true' in args
                print('42')
            elif method == 'POST' and endpoint.startswith(f'https://uploads.github.com/{releases}/42/assets?name='):
                assert args[args.index('--input') + 1] == endpoint.split('name=')[1]
                if case == 'upload_fails':
                    sys.exit(1)
            elif method == 'PATCH' and endpoint == f'{releases}/42':
                assert 'draft=false' in args
                print('https://example.invalid/release')
            else:
                sys.exit(f'Unexpected mock invocation: {method} {endpoint}')
            '''))
        mock.chmod(0o755)

    def publish(self, case, **extra_env):
        step = WORKFLOW.read_text().split("- name: Verify remote tag and publish release\n", 1)[1]
        shell = textwrap.dedent(step.split("        run: |\n", 1)[1])
        env = self.env | {"TEST_CASE": case} | extra_env
        result = run("bash", "-euo", "pipefail", "-c", shell, cwd=self.cwd, env=env)
        log = self.cwd / "requests"
        if log.exists():
            requests = log.read_text().splitlines()
            log.unlink()
        else:
            requests = []
        return result, requests

    def test_accepts_lightweight_and_nested_annotated_tags(self):
        for debug in ("syschime-debug", "syschime-local-debug"):
            (self.cwd / f"{debug}-{VERSION}-1-x86_64.pkg.tar.zst").touch()
        for case in ("lightweight", "annotated"):
            with self.subTest(case=case):
                result, requests = self.publish(case)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual([request.rsplit("=", 1)[1] for request in requests if "/assets?" in request],
                                 [self.source, self.package, "SHA256SUMS"])
                self.assertEqual(requests[-1], "PATCH repos/cyrmax/syschime/releases/42")
                tag_queries = [i for i, request in enumerate(requests) if "/git/ref/" in request]
                self.assertEqual(len(tag_queries), 2)
                self.assertLess(tag_queries[0], requests.index("POST repos/cyrmax/syschime/releases"))
                self.assertGreater(tag_queries[1], max(i for i, request in enumerate(requests) if "/assets?" in request))

    def test_refuses_to_create_a_draft_if_any_preflight_check_fails(self):
        for case in ("existing", "api_error", "not_main", "deleted", "moved"):
            with self.subTest(case=case):
                result, requests = self.publish(case)
                self.assertNotEqual(result.returncode, 0, result)
                self.assertTrue(requests, result.stderr)
                self.assertTrue(all(request.startswith("GET ") for request in requests), requests)

    def test_leaves_the_draft_unpublished_when_upload_or_final_recheck_fails(self):
        for case in ("upload_fails", "deleted_after_upload"):
            with self.subTest(case=case):
                result, requests = self.publish(case)
                self.assertNotEqual(result.returncode, 0, result)
                self.assertIn("POST repos/cyrmax/syschime/releases", requests)
                self.assertFalse(any(request.startswith("PATCH ") for request in requests), requests)

    def test_rehearsals_forks_and_tampered_assets_do_not_call_gh(self):
        for env in ({"GITHUB_REF": "refs/heads/distribution"}, {"GITHUB_EVENT_NAME": "pull_request"},
                    {"GITHUB_REPOSITORY": "fork/syschime"}, {"GITHUB_REF": "refs/tags/v1.2.3"}):
            with self.subTest(env=env):
                result, requests = self.publish("lightweight", **env)
                self.assertNotEqual(result.returncode, 0, result)
                self.assertIn("Invalid release context", result.stderr)
                self.assertEqual(requests, [])
        (self.cwd / self.source).write_text("tampered")
        result, requests = self.publish("lightweight")
        self.assertNotEqual(result.returncode, 0, result)
        self.assertEqual(requests, [])

    def test_only_owner_initiated_and_owner_run_unforced_pushes_call_gh(self):
        invalid_contexts = (
            {"GITHUB_ACTOR": "collaborator"},  # The owner reruns another person's push.
            {"TRIGGERING_ACTOR": "collaborator"},  # Another person reruns the owner's push.
            {"TRIGGERING_ACTOR": ""},
            {"GITHUB_ACTOR_ID": "67890"},
            {"GITHUB_ACTOR_ID": "", "GITHUB_REPOSITORY_OWNER_ID": ""},
            {"TAG_DELETED": "true"},
            {"TAG_FORCED": "true"},
            {"TAG_FORCED": ""},
        )
        for env in invalid_contexts:
            with self.subTest(env=env):
                result, requests = self.publish("lightweight", **env)
                self.assertEqual(requests, [])
                self.assertNotEqual(result.returncode, 0, result)
                self.assertIn("Invalid release context", result.stderr)


if __name__ == "__main__":
    unittest.main()
