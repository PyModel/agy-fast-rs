#!/usr/bin/env python3
"""Offline unit tests for release and CI automation scripts."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import credit_release_contributors as credit
import notify_release_prs as notify
import release_config
from release_config import Commit
import release_github as rgh
import retry_starved_runs as retry
import update_homebrew_formula as brew


class ReleaseGithubTests(unittest.TestCase):
    def test_is_bot_login(self) -> None:
        self.assertTrue(rgh.is_bot_login("dependabot[bot]"))
        self.assertTrue(rgh.is_bot_login("pymodel-release-bot"))
        self.assertTrue(rgh.is_bot_login("github-actions"))
        self.assertTrue(rgh.is_bot_login("someone", "Bot"))
        self.assertTrue(rgh.is_bot_login(""))
        self.assertFalse(rgh.is_bot_login("elkaix", "User"))

    def test_dedupe_logins_strips_bots_and_preserves_case(self) -> None:
        got = rgh.dedupe_logins(["@Elkaix", "elkaix", "dependabot[bot]", "alice"], sort=True)
        self.assertEqual(got, ["alice", "Elkaix"])

    def test_extract_co_author_logins(self) -> None:
        msg = (
            "feat: batch edits\n\n"
            "Co-authored-by: Alice <12345+alice-dev@users.noreply.github.com>\n"
            "Co-authored-by: Bot <999+dependabot[bot]@users.noreply.github.com>\n"
            "Co-authored-by: Local <dev@example.com>\n"
        )
        self.assertEqual(rgh.extract_co_author_logins(msg), ["alice-dev"])

    def test_parse_pr_and_closing_issues(self) -> None:
        self.assertEqual(rgh.parse_pr_number_from_subject("feat(docs): add site (#8)"), 8)
        self.assertEqual(rgh.parse_pr_number_from_subject("Merge pull request #12 from PyModel/x"), 12)
        self.assertIsNone(rgh.parse_pr_number_from_subject("chore: update lockfile"))

        body = "Fixes #4, closes PyModel/agy-fast-rs#9, resolves https://github.com/PyModel/agy-fast-rs/issues/11, fixes Other/repo#99"
        self.assertEqual(rgh.parse_closing_issue_numbers(body, "PyModel/agy-fast-rs"), [4, 9, 11])


class CreditReleaseContributorsTests(unittest.TestCase):
    def test_enrich_notes_is_idempotent(self) -> None:
        raw_notes = (
            ":robot: I have created a release *beep* *boop*\n---\n\n"
            "## [0.2.0](https://github.com/PyModel/agy-fast-rs/compare/v0.1.0...v0.2.0) (2026-12-18)\n\n"
            "### Features\n\n"
            "* add docs ([0dbb86a](https://github.com/PyModel/agy-fast-rs/commit/0dbb86abcebd8a6595fdb9a934966dd56240b90b))\n\n"
            "---\nThis PR was generated with [Release Please](https://github.com/googleapis/release-please).\n"
        )
        credits_data = {
            "commitAuthors": {"0dbb86abcebd8a6595fdb9a934966dd56240b90b": "elkaix", "0dbb86a": "elkaix"},
            "newContributors": [{"login": "alice", "prNumber": 8}],
            "codeContributors": ["elkaix", "alice"],
            "reviewers": ["bob"],
            "reporters": ["carol"],
        }
        once = credit.enrich_notes(raw_notes, credits_data)
        twice = credit.enrich_notes(once, credits_data)
        self.assertEqual(once, twice)
        self.assertIn(") by @elkaix\n", once)
        self.assertIn("### New Contributors", once)
        self.assertIn("* @alice made their first contribution in #8", once)
        self.assertIn("Thanks to @alice, @bob, @carol, and @elkaix for contributing to this release!", once)
        self.assertIn("* Reviews & maintenance: @bob", once)
        self.assertIn("* Issue reports: @carol", once)
        self.assertLess(once.index(credit.BLOCK_END), once.index("This PR was generated with"))


class NotifyReleasePrsTests(unittest.TestCase):
    def test_release_comment_and_marker(self) -> None:
        comment = notify.build_release_comment(
            tag_name="v0.2.0",
            release_url="https://github.com/PyModel/agy-fast-rs/releases/tag/v0.2.0",
            recipient="alice",
            kind="pr",
        )
        self.assertIn(notify.release_marker("v0.2.0"), comment)
        self.assertIn("Thank you @alice for contributing to this release.", comment)
        self.assertTrue(notify.has_release_marker([{"body": comment}], "v0.2.0"))
        self.assertFalse(notify.has_release_marker([{"body": comment}], "v0.3.0"))


class RetryStarvedRunsTests(unittest.TestCase):
    def test_reruns_only_when_all_failures_are_starved(self) -> None:
        run = {"conclusion": "failure", "run_attempt": 1, "head_sha": "abc123"}
        jobs = [
            {"id": 1, "name": "Test (Linux)", "status": "completed", "conclusion": "success"},
            {"id": 2, "name": "Test (macOS)", "status": "completed", "conclusion": "cancelled"},
        ]
        annotations = {2: ["The job was not acquired by Runner of type hosted even after multiple attempts"]}
        decision = retry.decide_starved_rerun(
            run=run,
            jobs=jobs,
            annotations=annotations,
            max_attempts=3,
            current_head_sha="abc123",
        )
        self.assertTrue(decision["rerun"])
        self.assertEqual(decision["starved"], ["Test (macOS)"])

        # Hosted runner disconnect ("lost communication") is also an eligible infra failure
        jobs_mixed_infra = [
            {"id": 1, "name": "Install (aarch64-apple-darwin)", "status": "completed", "conclusion": "cancelled"},
            {"id": 2, "name": "Install (x86_64-apple-darwin)", "status": "completed", "conclusion": "failure"},
            {"id": 3, "name": "Install Matrix Report", "status": "completed", "conclusion": "failure"},
        ]
        annotations_mixed = {
            1: ["The job was not acquired by Runner of type hosted even after multiple attempts"],
            2: ["The hosted runner lost communication with the server."],
            3: ["Process completed with exit code 1."],
        }
        decision_mixed = retry.decide_starved_rerun(
            run=run,
            jobs=jobs_mixed_infra,
            annotations=annotations_mixed,
            aggregate_jobs=["Install Matrix Report"],
            max_attempts=3,
            current_head_sha="abc123",
        )
        self.assertTrue(decision_mixed["rerun"])
        self.assertEqual(
            decision_mixed["starved"],
            ["Install (aarch64-apple-darwin)", "Install (x86_64-apple-darwin)"],
        )

        # Real failure blocks rerun
        jobs_real_fail = [
            {"id": 1, "name": "Test (Linux)", "status": "completed", "conclusion": "failure"},
            {"id": 2, "name": "Test (macOS)", "status": "completed", "conclusion": "cancelled"},
        ]
        decision_fail = retry.decide_starved_rerun(
            run=run,
            jobs=jobs_real_fail,
            annotations=annotations,
            max_attempts=3,
            current_head_sha="abc123",
        )
        self.assertFalse(decision_fail["rerun"])

        # Attempt cap blocks rerun
        decision_cap = retry.decide_starved_rerun(
            run={**run, "run_attempt": 3},
            jobs=jobs,
            annotations=annotations,
            max_attempts=3,
            current_head_sha="abc123",
        )
        self.assertFalse(decision_cap["rerun"])

        # A job that never started gets more attempts than one whose machine was lost.
        for attempt, starved_again, lost_again in ((2, True, True), (3, True, False), (7, True, False), (8, False, False)):
            again = {**run, "run_attempt": attempt}
            for case, notes, expected in (
                (jobs, annotations, starved_again),
                (jobs_mixed_infra, annotations_mixed, lost_again),
            ):
                decision = retry.decide_starved_rerun(
                    run=again,
                    jobs=case,
                    annotations=notes,
                    aggregate_jobs=["Install Matrix Report"],
                    max_attempts=8,
                    current_head_sha="abc123",
                )
                self.assertEqual(decision["rerun"], expected, (attempt, decision["reason"]))

        # Superseded SHA blocks rerun
        decision_old = retry.decide_starved_rerun(
            run=run,
            jobs=jobs,
            annotations=annotations,
            max_attempts=3,
            current_head_sha="def456",
        )
        self.assertFalse(decision_old["rerun"])

        # Deleted branch or tag blocks rerun
        decision_missing = retry.decide_starved_rerun(
            run=run,
            jobs=jobs,
            annotations=annotations,
            max_attempts=3,
            current_head_sha=None,
            ref_exists=False,
        )
        self.assertFalse(decision_missing["rerun"])
        self.assertIn("no longer exists", decision_missing["reason"])

    def test_current_head_resolves_tag_push_branch_push_and_deleted_ref(self) -> None:
        tag_run = {
            "event": "push",
            "head_branch": "v1.2.3",
            "head_sha": "abc1234",
            "head_repository": {"full_name": "PyModel/agy-fast-rs"},
            "pull_requests": [],
        }

        def fake_tag_api(_base: str, _token: str, method: str, path: str, _payload=None):
            self.assertEqual(method, "GET")
            if path == "/repos/PyModel/agy-fast-rs/commits/refs/heads/v1.2.3":
                raise rgh.GitHubApiError(422, '{"message":"No commit found for SHA: refs/heads/v1.2.3"}')
            if path == "/repos/PyModel/agy-fast-rs/commits/refs/tags/v1.2.3":
                return {"sha": "abc1234"}
            raise rgh.GitHubApiError(404, f"unexpected path: {path}")

        with mock.patch.object(retry, "github_request", side_effect=fake_tag_api):
            self.assertEqual(
                retry._current_head("PyModel/agy-fast-rs", tag_run, "https://api.github.com", "tok"),
                ("abc1234", True),
            )

        # Matching branch resolves in a single lookup without checking tags
        branch_run = {**tag_run, "head_branch": "fix/slash-branch", "head_sha": "abc123"}
        seen_paths: list[str] = []

        def fake_branch_api(_base: str, _token: str, _method: str, path: str, _payload=None):
            seen_paths.append(path)
            if path == "/repos/PyModel/agy-fast-rs/commits/refs/heads/fix/slash-branch":
                return {"sha": "abc123"}
            raise AssertionError(f"unexpected path: {path}")

        with mock.patch.object(retry, "github_request", side_effect=fake_branch_api):
            self.assertEqual(
                retry._current_head("PyModel/agy-fast-rs", branch_run, "https://api.github.com", "tok"),
                ("abc123", True),
            )
        self.assertEqual(seen_paths, ["/repos/PyModel/agy-fast-rs/commits/refs/heads/fix/slash-branch"])

        # Same-named branch (moved) and tag (matching run SHA) resolves to the tag SHA
        def fake_collision_api(_base: str, _token: str, _method: str, path: str, _payload=None):
            if path == "/repos/PyModel/agy-fast-rs/commits/refs/heads/v1.2.3":
                return {"sha": "newer999"}
            if path == "/repos/PyModel/agy-fast-rs/commits/refs/tags/v1.2.3":
                return {"sha": "abc1234"}
            raise AssertionError(f"unexpected path: {path}")

        with mock.patch.object(retry, "github_request", side_effect=fake_collision_api):
            self.assertEqual(
                retry._current_head("PyModel/agy-fast-rs", tag_run, "https://api.github.com", "tok"),
                ("abc1234", True),
            )

        # Deleted branch and tag returns (None, False) instead of crashing or rerunning
        def fake_deleted_api(_base: str, _token: str, _method: str, _path: str, _payload=None):
            raise rgh.GitHubApiError(422, '{"message":"No commit found"}')

        with mock.patch.object(retry, "github_request", side_effect=fake_deleted_api):
            self.assertEqual(
                retry._current_head("PyModel/agy-fast-rs", tag_run, "https://api.github.com", "tok"),
                (None, False),
            )

        # Invalid ref path traversal segments are rejected without issuing API requests
        bad_run = {**tag_run, "head_branch": "../main"}
        with mock.patch.object(retry, "github_request") as mock_req:
            self.assertEqual(
                retry._current_head("PyModel/agy-fast-rs", bad_run, "https://api.github.com", "tok"),
                (None, False),
            )
            mock_req.assert_not_called()

        # Non-404/422 API errors propagate instead of being treated as a missing ref
        def fake_server_error(_base: str, _token: str, _method: str, _path: str, _payload=None):
            raise rgh.GitHubApiError(500, "Internal Server Error")

        with mock.patch.object(retry, "github_request", side_effect=fake_server_error):
            with self.assertRaises(rgh.GitHubApiError):
                retry._current_head("PyModel/agy-fast-rs", tag_run, "https://api.github.com", "tok")

        # Fully-qualified ref in head_branch resolves directly
        qualified_run = {**tag_run, "head_branch": "refs/tags/v1.2.3"}
        with mock.patch.object(retry, "github_request", side_effect=fake_tag_api):
            self.assertEqual(
                retry._current_head("PyModel/agy-fast-rs", qualified_run, "https://api.github.com", "tok"),
                ("abc1234", True),
            )

        # Missing PR returns (None, False) instead of crashing
        pr_run = {**tag_run, "event": "pull_request", "pull_requests": [{"number": 999}]}

        def fake_missing_pr(_base: str, _token: str, _method: str, _path: str, _payload=None):
            raise rgh.GitHubApiError(404, '{"message":"Not Found"}')

        with mock.patch.object(retry, "github_request", side_effect=fake_missing_pr):
            self.assertEqual(
                retry._current_head("PyModel/agy-fast-rs", pr_run, "https://api.github.com", "tok"),
                (None, False),
            )

    def test_main_reruns_starved_tag_release_run(self) -> None:
        event = {
            "workflow_run": {
                "id": 987654321,
                "event": "push",
                "head_branch": "v1.2.3",
                "head_sha": "abc1234",
                "head_repository": {"full_name": "PyModel/agy-fast-rs"},
                "pull_requests": [],
                "conclusion": "failure",
                "run_attempt": 1,
            }
        }
        posts: list[str] = []

        def fake_api(_base: str, _token: str, method: str, path: str, payload=None):
            if method == "GET" and path.startswith("/repos/PyModel/agy-fast-rs/actions/runs/987654321/attempts/1/jobs"):
                return {
                    "total_count": 4,
                    "jobs": [
                        {"id": 1, "name": "plan", "status": "completed", "conclusion": "success"},
                        {"id": 2, "name": "build-local-artifacts (aarch64-apple-darwin)", "status": "completed", "conclusion": "cancelled"},
                        {"id": 3, "name": "build-global-artifacts", "status": "completed", "conclusion": "skipped"},
                        {"id": 4, "name": "host", "status": "completed", "conclusion": "skipped"},
                    ],
                }
            if method == "GET" and path.startswith("/repos/PyModel/agy-fast-rs/check-runs/2/annotations"):
                return [{"message": "The job was not acquired by Runner of type hosted even after multiple attempts"}]
            if method == "GET" and path == "/repos/PyModel/agy-fast-rs/commits/refs/heads/v1.2.3":
                raise rgh.GitHubApiError(422, '{"message":"No commit found"}')
            if method == "GET" and path == "/repos/PyModel/agy-fast-rs/commits/refs/tags/v1.2.3":
                return {"sha": "abc1234"}
            if method == "POST":
                posts.append(path)
                self.assertEqual(payload, {})
                return None
            raise rgh.GitHubApiError(404, f"unexpected {method} {path}")

        with tempfile.TemporaryDirectory() as tmp:
            event_path = Path(tmp) / "event.json"
            event_path.write_text(json.dumps(event), encoding="utf-8")
            env = {
                "GITHUB_REPOSITORY": "PyModel/agy-fast-rs",
                "GITHUB_TOKEN": "test-token",
                "GITHUB_EVENT_PATH": str(event_path),
                "MAX_ATTEMPTS": "3",
            }
            with mock.patch.dict(os.environ, env, clear=False):
                with mock.patch.object(retry, "github_request", side_effect=fake_api):
                    self.assertEqual(retry.main(), 0)
        self.assertEqual(posts, ["/repos/PyModel/agy-fast-rs/actions/runs/987654321/rerun-failed-jobs"])

        # Deleted tag exits cleanly without requesting a rerun
        deleted_posts: list[str] = []

        def fake_deleted_tag_api(_base: str, _token: str, method: str, path: str, payload=None):
            if method == "GET" and path.startswith("/repos/PyModel/agy-fast-rs/actions/runs/987654321/attempts/1/jobs"):
                return {
                    "total_count": 1,
                    "jobs": [
                        {"id": 2, "name": "build-local-artifacts (aarch64-apple-darwin)", "status": "completed", "conclusion": "cancelled"},
                    ],
                }
            if method == "GET" and path.startswith("/repos/PyModel/agy-fast-rs/check-runs/2/annotations"):
                return [{"message": "The job was not acquired by Runner of type hosted even after multiple attempts"}]
            if method == "GET" and path.startswith("/repos/PyModel/agy-fast-rs/commits/refs/"):
                raise rgh.GitHubApiError(422, '{"message":"No commit found"}')
            if method == "POST":
                deleted_posts.append(path)
                return None
            raise rgh.GitHubApiError(404, f"unexpected {method} {path}")

        with tempfile.TemporaryDirectory() as tmp:
            event_path = Path(tmp) / "event.json"
            event_path.write_text(json.dumps(event), encoding="utf-8")
            env = {
                "GITHUB_REPOSITORY": "PyModel/agy-fast-rs",
                "GITHUB_TOKEN": "test-token",
                "GITHUB_EVENT_PATH": str(event_path),
                "MAX_ATTEMPTS": "3",
            }
            with mock.patch.dict(os.environ, env, clear=False):
                with mock.patch.object(retry, "github_request", side_effect=fake_deleted_tag_api):
                    self.assertEqual(retry.main(), 0)
        self.assertEqual(deleted_posts, [])


class RetryMainTests(unittest.TestCase):
    STARVED = ["The job was not acquired by Runner of type hosted even after multiple attempts"]
    REPORT = "Install Matrix Report"

    def reruns(self, *, head: dict | None = None, pulls: list | None = None, jobs: dict | None = None, **run) -> bool:
        """Runs main() for a failed run of commit `abc`. `head` holds the refs that GitHub knows."""
        repo = "PyModel/agy-fast-rs"
        run = {
            "id": 7, "event": "push", "head_branch": "main", "head_sha": "abc", "conclusion": "failure",
            "run_attempt": 1, "pull_requests": [], "head_repository": {"full_name": repo}, **run,
        }  # fmt: skip
        listed = [
            {"id": i, "name": name, "status": "completed", "conclusion": conclusion}
            for i, (name, conclusion) in enumerate((jobs or {"Test (macOS)": "cancelled"}).items())
        ]
        posts = []

        def api(_base, _token, method, path, _payload=None):
            path = path.removeprefix(f"/repos/{repo}/")
            if method == "POST":
                posts.append(path)
                return None
            if path.startswith("actions/runs/7/attempts/"):
                return {"total_count": len(listed), "jobs": listed}
            if "/annotations" in path:
                return [{"message": message} for message in self.STARVED]
            if path == "commits/abc/pulls":
                return pulls or []
            if path == "pulls/5":
                return pulls[0]
            ref = path.removeprefix("commits/")
            if ref in (head or {}):
                return {"sha": head[ref]}
            raise rgh.GitHubApiError(422, "No commit found")

        with tempfile.TemporaryDirectory() as tmp:
            event = Path(tmp) / "event.json"
            event.write_text(json.dumps({"workflow_run": run}), encoding="utf-8")
            env = {
                "GITHUB_REPOSITORY": repo, "GITHUB_TOKEN": "t", "GITHUB_EVENT_PATH": str(event),
                "MAX_ATTEMPTS": "3", "AGGREGATE_JOBS": self.REPORT,
            }  # fmt: skip
            with mock.patch.dict(os.environ, env), mock.patch.object(retry, "github_request", side_effect=api):
                self.assertEqual(retry.main(), 0)
        self.assertIn(posts, ([], ["actions/runs/7/rerun-failed-jobs"]))
        return bool(posts)

    def test_a_run_of_the_current_commit_is_rerun(self):
        self.assertTrue(self.reruns(head={"refs/heads/main": "abc"}))
        self.assertTrue(self.reruns(head={"refs/tags/v1.2.3": "abc"}, head_branch="v1.2.3"))

    def test_a_superseded_run_is_not_rerun(self):
        self.assertFalse(self.reruns(head={"refs/heads/main": "new"}))
        self.assertFalse(self.reruns(head={"refs/tags/v1.2.3": "new"}, head_branch="v1.2.3"))

    def test_a_pull_request_is_rerun_only_while_it_is_open(self):
        pull = {"state": "open", "head": {"sha": "abc"}}
        self.assertTrue(self.reruns(event="pull_request", pulls=[pull]))
        self.assertFalse(self.reruns(event="pull_request", pulls=[{**pull, "state": "closed"}]))
        self.assertFalse(self.reruns(event="pull_request", pulls=[{**pull, "head": {"sha": "new"}}]))
        self.assertFalse(self.reruns(event="pull_request", pulls=[]))
        listed = {"event": "pull_request", "pull_requests": [{"number": 5}]}
        self.assertTrue(self.reruns(pulls=[pull], **listed))
        self.assertFalse(self.reruns(pulls=[{**pull, "state": "closed"}], **listed))
        self.assertFalse(self.reruns(pulls=[{**pull, "head": {"sha": "new"}}], **listed))

    def test_the_third_attempt_is_the_last(self):
        self.assertTrue(self.reruns(head={"refs/heads/main": "abc"}, run_attempt=2))
        self.assertFalse(self.reruns(head={"refs/heads/main": "abc"}, run_attempt=3))

    def test_the_report_of_the_install_matrix_does_not_block_a_rerun(self):
        head, target = {"refs/heads/main": "abc"}, "Install (aarch64-apple-darwin)"
        self.assertTrue(self.reruns(head=head, jobs={target: "cancelled", self.REPORT: "failure"}))
        self.assertTrue(self.reruns(head=head, jobs={target: "success", self.REPORT: "cancelled"}))
        self.assertFalse(self.reruns(head=head, jobs={target: "failure", self.REPORT: "failure"}))
        self.assertFalse(self.reruns(head=head, jobs={target: "success", self.REPORT: "failure"}))

    def test_annotations_pagination_finds_runner_lost_past_first_page(self):
        repo = "PyModel/agy-fast-rs"
        run = {
            "id": 7, "event": "push", "head_branch": "main", "head_sha": "abc", "conclusion": "failure",
            "run_attempt": 1, "pull_requests": [], "head_repository": {"full_name": repo},
        }  # fmt: skip
        posts = []

        def api(_base, _token, method, path, _payload=None):
            if method == "POST":
                posts.append(path)
                return None
            if "/attempts/1/jobs" in path:
                return {"total_count": 1, "jobs": [{"id": 9, "name": "Test (macOS)", "status": "completed", "conclusion": "failure"}]}
            if "/check-runs/9/annotations" in path:
                if "page=1" in path:
                    return [{"message": f"warning {i}"} for i in range(50)]
                if "page=2" in path:
                    return [{"message": "The hosted runner lost communication with the server."}]
                return []
            if path.endswith("/commits/refs/heads/main"):
                return {"sha": "abc"}
            raise rgh.GitHubApiError(404, f"unexpected {method} {path}")

        with tempfile.TemporaryDirectory() as tmp:
            event = Path(tmp) / "event.json"
            event.write_text(json.dumps({"workflow_run": run}), encoding="utf-8")
            env = {
                "GITHUB_REPOSITORY": repo, "GITHUB_TOKEN": "t", "GITHUB_EVENT_PATH": str(event),
                "MAX_ATTEMPTS": "3", "AGGREGATE_JOBS": self.REPORT,
            }  # fmt: skip
            with mock.patch.dict(os.environ, env), mock.patch.object(retry, "github_request", side_effect=api):
                self.assertEqual(retry.main(), 0)
        self.assertEqual(posts, [f"/repos/{repo}/actions/runs/7/rerun-failed-jobs"])


class RetryWorkflowTests(unittest.TestCase):
    def test_the_names_in_the_retry_workflow_exist(self):
        """GitHub starts nothing, and reports nothing, for a workflow name that does not exist."""
        workflows = release_config.ROOT / ".github/workflows"
        texts = [path.read_text(encoding="utf-8") for path in workflows.glob("*.yml")]
        retry = (workflows / "ci-retry.yml").read_text(encoding="utf-8")
        watched = retry.split("workflows: [", 1)[1].split("]", 1)[0].split(", ")
        self.assertIn("Install Matrix", watched)
        for name in watched:
            self.assertTrue(any(f"\nname: {name}\n" in f"\n{text}" for text in texts), name)
        report = retry.split("AGGREGATE_JOBS: ", 1)[1].splitlines()[0]
        self.assertTrue(any(f"    name: {report}\n" in text for text in texts), report)


class ReleaseConfigTests(unittest.TestCase):
    def test_a_large_set_of_fixes_gets_a_minor_version(self):
        limit = release_config.LARGE_FIX_SET
        fixes = [Commit(s) for s in ("fix: a", "fix(install): b", "fix(doctor)!: c", "Fix: d")] * limit
        others = [Commit(s) for s in ("docs: a", "test: b", "fixup! c", "chore(main): release 0.8.2")] * limit
        self.assertEqual(release_config.choose(fixes[:limit] + others), release_config.MINOR_CONFIG)
        self.assertEqual(release_config.choose(fixes[: limit - 1] + others), release_config.DEFAULT_CONFIG)

    def test_several_big_changes_get_a_minor_version(self):
        """A squash merge makes one commit of a whole PR, so few fixes can still be a lot."""
        big = release_config.BIG_CHANGE_LINES
        minor, patch = release_config.MINOR_CONFIG, release_config.DEFAULT_CONFIG
        for kinds, lines, expected in (
            (["fix(a): x", "fix(b): y"], big, minor),
            (["perf: x", "refactor(b): y"], big, minor),
            (["fix(a): x", "fix(b): y"], big - 1, patch),
            (["fix(a): x"], big * 20, patch),
            (["fix(a): x", "test: y", "chore: z", "docs: w", "fixup! v"], big * 20, patch),
        ):
            with self.subTest(kinds=kinds, lines=lines):
                self.assertEqual(release_config.choose([Commit(s, lines) for s in kinds]), expected)

    def test_only_source_lines_make_a_change_big(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git = ["git", "-C", tmp, "-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"]

            def commit(subject, files):
                for name, content in files.items():
                    (root / name).parent.mkdir(parents=True, exist_ok=True)
                    (root / name).write_bytes(content)
                subprocess.run([*git, "add", "-A"], check=True)
                subprocess.run([*git, "commit", "-qm", subject, "--no-verify"], check=True)

            subprocess.run([*git, "init", "-q"], check=True)
            text = "".join(f"{n}\n" for n in range(40)).encode()
            commit("feat: old", {".release-please-manifest.json": b'{".": "1.2.3"}', "src/a.rs": text})
            subprocess.run([*git, "tag", "v1.2.3"], check=True)
            commit("fix: code", {"src/a.rs": text + b"new\n", "src/deep/b.rs": b"1\n2\n", "tests/a.rs": text, "src.md": text})
            commit("fix: image", {"src/logo.bin": b"\0\1\2"})
            commit("docs: only", {"README.md": text})
            subprocess.run([*git, "mv", "src/a.rs", "src/moved.rs"], check=True)
            commit("refactor: move", {})
            expected = [("refactor: move", 0), ("docs: only", 0), ("fix: image", 0), ("fix: code", 3)]
            self.assertEqual(release_config.commits_since_last_release(root), expected)

    def test_the_commits_are_counted_from_the_released_version(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / ".release-please-manifest.json").write_text('{".": "1.2.3"}', encoding="utf-8")
            git = ["git", "-C", tmp, "-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"]
            subprocess.run([*git, "init", "-q"], check=True)
            for step in (["commit", "-qm", "fix: old"], ["tag", "v1.2.3"], ["commit", "-qm", "fix: new"]):
                extra = ["--allow-empty", "--no-verify"] if step[0] == "commit" else []
                subprocess.run([*git, step[0], *extra, *step[1:]], check=True)
            self.assertEqual(release_config.commits_since_last_release(root), [("fix: new", 0)])
            # A merged release PR: the manifest has the new version, and the tag comes later.
            (root / ".release-please-manifest.json").write_text('{".": "1.3.0"}', encoding="utf-8")
            self.assertEqual(release_config.commits_since_last_release(root), [])

    def test_both_configs_differ_only_in_the_versioning(self):
        read = lambda name: json.loads((release_config.ROOT / name).read_text(encoding="utf-8"))
        minor = read(release_config.MINOR_CONFIG)
        self.assertEqual(minor.pop("versioning"), "always-bump-minor")
        self.assertEqual(minor, read(release_config.DEFAULT_CONFIG))

    def test_the_site_shows_the_released_version(self):
        """A release changes the page, which also starts its deployment (docs.yml)."""
        read = lambda name: (release_config.ROOT / name).read_text(encoding="utf-8")
        files = json.loads(read(release_config.DEFAULT_CONFIG))["packages"]["."]["extra-files"]
        self.assertIn({"type": "generic", "path": "site/index.html"}, files)
        marked = [line for line in read("site/index.html").splitlines() if "x-release-please-version" in line]
        self.assertEqual(len(marked), 1)
        version = json.loads(read("plugin.json"))["version"]
        self.assertIn(f'<span class="brand-version">v{version}</span>', marked[0])

    def test_the_site_is_deployed_with_the_changelog_and_after_the_release(self):
        workflow = (release_config.ROOT / ".github/workflows/docs.yml").read_text(encoding="utf-8")
        copy, upload = workflow.index("run: cp CHANGELOG.md site/CHANGELOG.md"), workflow.index("upload-pages-artifact")
        self.assertLess(copy, upload)
        self.assertIn('workflows: ["Release"]', workflow)
        self.assertRegex(
            workflow,
            r"(?m)^    if: >-\n"
            r"      github\.event_name != 'workflow_run' \|\|\n"
            r"      \(github\.event\.workflow_run\.conclusion == 'success' && github\.event\.workflow_run\.event == 'push'\)$",
        )
        self.assertIn("if: needs.version.outputs.deploy == 'true'", workflow)

    def test_release_please_summary_escapes_bot_token_backticks(self) -> None:
        workflow = (release_config.ROOT / ".github/workflows/release-please.yml").read_text(encoding="utf-8")
        self.assertIn(r"(\`pymodel-release-bot\`)", workflow)
        self.assertNotIn("(`pymodel-release-bot`)", workflow)

    def test_the_site_states_the_current_size_of_the_rules(self):
        root = release_config.ROOT
        budgets = json.loads((root / "site/data/benchmarks.json").read_text(encoding="utf-8"))["budgets"]
        size = len((root / "rules/AGENTS.md").read_text(encoding="utf-8").encode("utf-8"))
        self.assertEqual(budgets["rules"]["default"]["bytes"], size, "run ./evals/measure_docs_benchmarks.sh --budgets-only")
        page = (root / "site/index.html").read_text(encoding="utf-8")
        for profile in ("default", "compact"):
            tokens = budgets["rules"][profile]["estTokens"]
            self.assertIn(f'<span id="rules-{profile}-tok">{tokens}</span>', page)


class HomebrewFormulaTests(unittest.TestCase):
    def test_parse_and_render_formula(self) -> None:
        digest = "a" * 64
        sums = "\n".join(
            f"{digest}  {name}" for name in brew.REQUIRED_ARCHIVES.values()
        )
        parsed = brew.parse_checksums(sums)
        formula = brew.render_formula("v0.2.0", parsed)
        self.assertIn("class AgyFastRs < Formula", formula)
        # Homebrew scans the version from the URL; `brew audit` rejects a repeat.
        self.assertNotIn('  version "', formula)
        self.assertIn("releases/download/v0.2.0/", formula)
        self.assertIn('bin.install "agy-fast-mcp"', formula)
        self.assertIn('bin.install_symlink "agy-fast-mcp" => "agy-fast"', formula)
        self.assertIn('shell_output("#{bin}/agy-fast --version")', formula)
        caveats = formula.split("def caveats", 1)[1].split("EOS\n  end", 1)[0]
        self.assertIn("agy-fast install", caveats)
        self.assertIn("agy-fast update", caveats)

        with tempfile.TemporaryDirectory() as tmp:
            sum_path = Path(tmp) / "sha256.sum"
            out_path = Path(tmp) / "Formula" / "agy-fast-rs.rb"
            sum_path.write_text(sums + "\n", encoding="utf-8")
            self.assertEqual(brew.main(["--tag", "v0.2.0", "--checksums", str(sum_path), "--output", str(out_path)]), 0)
            self.assertTrue(out_path.exists())

    def test_missing_archive_raises(self) -> None:
        with self.assertRaises(ValueError):
            brew.render_formula("v0.2.0", {"agy-fast-rs-aarch64-apple-darwin.tar.gz": "a" * 64})

    def test_rendered_formula_passes_ruby_syntax_check(self) -> None:
        ruby_bin = shutil.which("ruby")
        if ruby_bin is None:
            self.skipTest("ruby not installed on PATH")
        digest = "b" * 64
        sums = "\n".join(f"{digest}  {name}" for name in brew.REQUIRED_ARCHIVES.values())
        with tempfile.TemporaryDirectory() as tmp:
            sum_path = Path(tmp) / "sha256.sum"
            out_path = Path(tmp) / "Formula" / "agy-fast-rs.rb"
            sum_path.write_text(sums + "\n", encoding="utf-8")
            self.assertEqual(
                brew.main(["--tag", "v0.3.0", "--checksums", str(sum_path), "--output", str(out_path)]),
                0,
            )
            proc = subprocess.run([ruby_bin, "-c", str(out_path)], check=True, capture_output=True, text=True)
            self.assertIn("Syntax OK", proc.stdout)


class StackedPrConcurrencyTests(unittest.TestCase):
    def concurrency(self, name: str) -> dict[str, str]:
        # Accept only the flat block mapping used here. Comments and job-level
        # settings must never count as workflow-level concurrency controls.
        path = release_config.ROOT / ".github/workflows" / name
        lines = [line.split("#", 1)[0].rstrip() for line in path.read_text(encoding="utf-8").splitlines()]
        self.assertEqual([line for line in lines if line.startswith("concurrency:")], ["concurrency:"], name)
        fields = {}
        for line in lines[lines.index("concurrency:") + 1:]:
            if not line:
                continue
            if not line.startswith(" "):
                break
            self.assertRegex(line, r"^  (group|cancel-in-progress): .+", name)
            key, value = line.strip().split(": ", 1)
            self.assertNotIn(key, fields, name)
            fields[key] = value
        return fields

    def test_pull_request_workflows_do_not_cancel_stacked_prs(self) -> None:
        for name in ("ci.yml", "install-matrix.yml"):
            with self.subTest(workflow=name):
                self.assertEqual(self.concurrency(name), {
                    "group": "${{ github.workflow }}-${{ github.event_name == 'pull_request' && github.base_ref != 'main' && github.run_id || github.ref }}",
                    "cancel-in-progress": "${{ github.ref != 'refs/heads/main' && (github.event_name != 'pull_request' || github.base_ref == 'main') }}",
                })
        self.assertEqual(self.concurrency("pr-title.yml"), {
            "group": "pr-title-${{ github.run_id }}",
            "cancel-in-progress": "false",
        })


if __name__ == "__main__":
    unittest.main()
