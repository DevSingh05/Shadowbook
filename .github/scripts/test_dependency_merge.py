"""Offline policy tests. No network access or merge requests."""

import unittest

import dependency_merge as policy


class PolicyTests(unittest.TestCase):
    def setUp(self):
        self.pr = {
            "number": 67,
            "state": "open",
            "draft": False,
            "user": {"login": "dependabot[bot]"},
            "head": {"repo": {"full_name": "example/repo"}, "ref": "dependabot/cargo/updates", "sha": "H"},
            "base": {"repo": {"full_name": "example/repo"}, "ref": "main", "sha": "B"},
            "commits": 1,
            "changed_files": 1,
            "mergeable": True,
            "mergeable_state": "clean",
            "labels": [],
        }
        self.commit = {
            "sha": "H",
            "author": {"login": "dependabot[bot]"},
            "commit": {"verification": {"verified": True}},
            "parents": [{"sha": "B"}],
            "files": [{"status": "modified", "filename": "Cargo.lock"}],
        }
        self.old = """
[[package]]
name = "serde"
version = "1.0.12"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "abc"
"""
        self.new = self.old.replace("1.0.12", "1.0.13").replace("abc", "def")
        self.ci = [
            {
                "path": f".github/workflows/{name}.yml",
                "event": "pull_request",
                "head_sha": "H",
                "status": "completed",
                "conclusion": "success",
                "check_suite_id": i,
            }
            for i, name in enumerate(("ci", "audit"))
        ]
        self.checks = [
            {
                "name": n,
                "app": {"slug": "github-actions"},
                "status": "completed",
                "conclusion": "success",
                "check_suite": {"id": 0},
            }
            for n in policy.CI
        ]
        self.checks.append(
            {
                "name": "cargo audit",
                "app": {"slug": "github-actions"},
                "status": "completed",
                "conclusion": "success",
                "check_suite": {"id": 1},
            }
        )

    def test_good_patch(self):
        self.assertEqual(policy.candidate(self.pr, self.commit, "example/repo", "B"), "cargo")
        policy.cargo_patch(self.old, self.new)
        policy.check_results("cargo", "H", self.ci, self.checks, [], [])

    def test_hold_unsafe_changes(self):
        for change in ("1.1.0", "2.0.0", "1.0.11", "1.0.13-pre"):
            with self.assertRaises(policy.Hold):
                policy.cargo_patch(self.old, self.new.replace("1.0.13", change))
        for new in (
            self.new.replace("github.com", "elsewhere.invalid"),
            self.new + 'dependencies=["surprise"]\n',
            self.old,
        ):
            with self.assertRaises(policy.Hold):
                policy.cargo_patch(self.old, new)
        for old, new in [("0.3.4", "0.4.3"), ("0.0.1", "0.0.2")]:
            with self.assertRaises(policy.Hold):
                policy.patch_version(old, new)

    def test_hold_wrong_pr(self):
        for changed in (
            {"user": {"login": "someone"}},
            {"draft": True},
            {"commits": 2},
            {"mergeable_state": "blocked"},
            {"labels": [{"name": "hold"}]},
        ):
            with self.assertRaises(policy.Hold):
                policy.candidate(self.pr | changed, self.commit, "example/repo", "B")
        for changed in (
            {"parents": [{"sha": "stale"}]},
            {"sha": "new"},
            {"commit": {"verification": {"verified": False}}},
            {"files": [{"filename": ".github/workflows/ci.yml", "status": "modified"}]},
        ):
            with self.assertRaises(policy.Hold):
                policy.candidate(self.pr, self.commit | changed, "example/repo", "B")

    def test_failed_missing_stale_or_reviewed_checks_block(self):
        for checks in (
            self.checks[1:],
            self.checks[:-1],
            self.checks + [{"conclusion": "failure", "status": "completed"}],
            self.checks + [{"conclusion": None, "status": "in_progress"}],
        ):
            with self.assertRaises(policy.Hold):
                policy.check_results("cargo", "H", self.ci, checks, [], [])
        for runs in (self.ci[:1], [self.ci[0] | {"head_sha": "other"}, self.ci[1]]):
            with self.assertRaises(policy.Hold):
                policy.check_results("cargo", "H", runs, self.checks, [], [])
        with self.assertRaises(policy.Hold):
            policy.check_results("cargo", "H", self.ci, self.checks, [{"state": "pending"}], [])
        with self.assertRaises(policy.Hold):
            policy.check_results("cargo", "H", self.ci, self.checks, [], [{"state": "CHANGES_REQUESTED"}])

    def test_neutral_requires_specific_codeql_advisory_and_green_baseline(self):
        note = {
            "name": "CodeQL",
            "app": {"slug": "github-advanced-security"},
            "status": "completed",
            "conclusion": "neutral",
            "output": {"title": "4 configurations not found"},
        }
        scans = [
            {"name": name, "app": {"slug": "github-actions"}, "conclusion": "success"}
            for name in policy.ANALYSES
        ]
        policy.check_results("cargo", "H", self.ci, self.checks + [note], [], [], scans)
        for other, base in [
            (note, scans[1:]),
            (note | {"name": "Other"}, scans),
            (note | {"conclusion": "failure"}, scans),
            (note | {"app": {"slug": "unknown"}}, scans),
        ]:
            with self.assertRaises(policy.Hold):
                policy.check_results("cargo", "H", self.ci, self.checks + [other], [], [], base)

    def test_approved_head_is_pinned_and_changed_base_blocks_write(self):
        import json

        env = {
            "GITHUB_REPOSITORY": "example/repo",
            "GITHUB_EVENT_NAME": "workflow_run",
            "GITHUB_EVENT_PATH": "event.json",
            "GITHUB_SHA": "B",
        }
        payload = json.dumps(
            {
                "workflow_run": {
                    "event": "pull_request",
                    "conclusion": "success",
                    "head_sha": "H",
                    "head_repository": {"full_name": "example/repo"},
                }
            }
        )
        for last in ("B", "other"):
            with self.subTest(base=last):
                self._assert_merge(env, payload, last)

    def _assert_merge(self, env, payload, last):
        from unittest.mock import patch

        writes = []

        def request(path, *args):
            if args:
                writes.append((path, args))
                return {"merged": True, "sha": "example"}
            return {
                "git/ref/heads/main": {"object": {"sha": last if seen else "B"}},
                "commits/H/pulls?per_page=100": [self.pr],
                "commits/H": self.commit,
                "pulls/67": self.pr,
                "commits/H/check-runs?per_page=100": {
                    "total_count": len(self.checks),
                    "check_runs": self.checks,
                },
                "actions/runs?head_sha=H&event=pull_request&per_page=100": {"workflow_runs": self.ci},
                "pulls/67/reviews?per_page=100": [],
                "commits/H/status?per_page=100": {"total_count": 0, "statuses": []},
            }[path]

        seen = []

        def contents(path, ref):
            seen.append(ref)
            return self.old if ref == "B" else self.new

        with (
            patch.dict(policy.os.environ, env),
            patch.object(policy.Path, "read_text", return_value=payload),
            patch.object(policy, "api", side_effect=request),
            patch.object(policy, "content", side_effect=contents),
            patch("builtins.print"),
        ):
            if last == "B":
                policy.main()
                self.assertEqual(
                    writes,
                    [("pulls/67/merge", ("--method", "PUT", "-f", "merge_method=squash", "-f", "sha=H"))],
                )
            else:
                with self.assertRaises(policy.Hold):
                    policy.main()
                self.assertEqual(writes, [])

    def test_dashboard_patch(self):
        package = {"dependencies": {"zod": "4.6.7"}}
        lock = {
            "lockfileVersion": 3,
            "packages": {
                "": package,
                "node_modules/zod": {
                    "version": "4.6.7",
                    "resolved": "https://registry.npmjs.org/zod/-/zod-4.6.7.tgz",
                    "integrity": "sha512-old",
                },
            },
        }
        import json

        files = {policy.PACKAGE: json.dumps(package), policy.LOCK: json.dumps(lock)}
        new = {k: v.replace("4.6.7", "4.6.8").replace("sha512-old", "sha512-new") for k, v in files.items()}
        policy.npm_patch(files, new)
        for bad in (
            new[policy.LOCK].replace("npmjs.org", "example.com"),
            new[policy.LOCK].replace('"version":', '"hasInstallScript":true,"version":'),
        ):
            with self.assertRaises(policy.Hold):
                policy.npm_patch(files, new | {policy.LOCK: bad})


if __name__ == "__main__":
    unittest.main()
