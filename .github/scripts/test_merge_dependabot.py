"""Runs the merge rules against a pretend GitHub. No network."""

import base64
import copy
import os
import sys
import unittest
import unittest.mock
from datetime import datetime, timedelta, timezone

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import merge_dependabot as rules

REPO = "owner/browser"
BUILD = ".github/workflows/build.yml"
VAULT = ".github/workflows/vault.yml"
TESTS_OF_MAIN = ("/actions/workflows/build.yml/dispatches", "/actions/workflows/audit.yml/dispatches")
FIXED = {"ghsa_id": "GHSA-old", "severity": "high", "withdrawn_at": None}
OTHER = {"ghsa_id": "GHSA-new", "severity": "low", "withdrawn_at": None}


def lock(version, source=rules.CRATES_IO, checksum="abc"):
    return f'[[package]]\nname = "time"\nversion = "{version}"\nsource = "{source}"\nchecksum = "{checksum}"\n'


def ago(**time):
    return (datetime.now(timezone.utc) - timedelta(**time)).strftime("%Y-%m-%dT%H:%M:%SZ")


def test_run(**changes):
    return {
        "id": 7, "path": BUILD, "run_number": 5, "run_attempt": 1, "status": "completed", "conclusion": "success",
        "head_branch": "dependabot/cargo/time-2", "head_repository": {"full_name": REPO},
        "created_at": ago(days=2), "updated_at": ago(days=1),
    } | changes


class FakeGitHub(rules.GitHub):
    def __init__(self):
        super().__init__(REPO, "", False)
        self.pr = {
            "number": 3, "title": "Bump time from 1 to 2", "draft": False, "mergeable": True,
            "merge_commit_sha": "merged", "user": {"id": rules.DEPENDABOT_ID, "login": "dependabot[bot]"},
            "head": {"sha": "head", "ref": "dependabot/cargo/time-2", "repo": {"full_name": REPO}},
        }
        self.commits = [{
            "author": {"id": rules.DEPENDABOT_ID}, "committer": {"login": "web-flow"},
            "commit": {"verification": {"verified": True}},
        }]
        self.files = [{"filename": "Cargo.lock", "status": "modified"}]
        self.locks = {"main": lock("1"), "merged": lock("2")}
        self.main = "main"
        self.known = {"time@1": [FIXED]}
        self.malware = {}
        self.pr_runs = [test_run()]
        self.main_files = [{"path": BUILD}]
        self.main_runs = {"build.yml": [test_run(head_branch="main")]}
        self.comments = []
        self.done = []

    def call(self, method, path, body=None):
        assert method != "GET"
        self.done.append((method, path.replace("{repo}", ""), body))

    def get(self, path, **query):
        path = path.replace("{repo}", "")
        if path == "/pulls":
            return [copy.deepcopy(self.pr)]
        if path == "/advisories":
            known = self.malware if query["type"] == "malware" else self.known
            return [a for package in query["affects"].split(",") for a in known.get(package, [])]
        if path.startswith("/contents/") and path.endswith("Cargo.lock"):
            return {"content": base64.b64encode(self.locks[query["ref"]].encode()).decode()}
        if path.startswith("/actions/workflows/"):
            assert query["head_sha"] == self.main and query["branch"] == "main"
            return {"workflow_runs": self.main_runs.get(path.split("/")[3], []) if query["event"] == "push" else []}
        return {
            "/contents/.github/workflows": self.main_files,
            "/pulls/3": self.pr,
            "/pulls/3/commits": self.commits,
            "/pulls/3/files": self.files,
            "/commits/merged": {"parents": [{"sha": "main"}, {"sha": "head"}]},
            "/commits/main": {"sha": self.main},
            "/actions/runs": {"workflow_runs": self.pr_runs},
            "/issues/3/comments": self.comments,
        }[path]


class Rules(unittest.TestCase):
    def setUp(self):
        self.gh = FakeGitHub()

    def check(self, expected, *paths):
        """Runs the rules; `paths` are the only changes they may make."""
        report = rules.run(self.gh)
        self.assertIn(expected, "\n".join(report))
        self.assertEqual([path for _, path, _ in self.gh.done], list(paths))

    def refused(self, expected):
        self.check(f"#3 needs a person: {expected}", "/issues/3/comments")

    def test_merges_a_security_fix_and_tests_main(self):
        self.check("#3 merged, fixing GHSA-old", "/pulls/3/merge", *TESTS_OF_MAIN)
        self.assertEqual(self.gh.done[0][2]["sha"], "head")

    def test_trial_run_changes_nothing(self):
        self.gh.dry_run = True
        self.check("#3 would be merged")

    def test_ignores_other_people(self):
        for change in (
            {"user": {"id": 1, "login": "dependabot[bot]"}},
            {"user": {"id": rules.DEPENDABOT_ID, "login": "someone"}},
        ):
            self.gh.pr |= change
            self.check("No open pull requests from Dependabot")

    def test_ignores_forks(self):
        for repo in ({"full_name": "someone/browser"}, None):
            self.gh.pr["head"]["repo"] = repo
            self.check("No open pull requests from Dependabot")

    def test_refuses_a_commit_by_someone_else(self):
        for change in ({"author": None}, {"author": {"id": 1}}, {"committer": {"login": "someone"}}):
            self.gh.done.clear()
            self.gh.commits = [self.gh.commits[0], self.gh.commits[0] | change]
            self.refused("it has a commit")

    def test_refuses_an_unsigned_commit(self):
        self.gh.commits[0]["commit"]["verification"]["verified"] = False
        self.refused("it has a commit")

    def test_refuses_other_files(self):
        for path in ("src/main.rs", "build.rs", ".github/workflows/build.yml", "vendor/surfman/Cargo.toml", "NotCargo.lock"):
            self.gh.done.clear()
            self.gh.files = [{"filename": "Cargo.lock", "status": "modified"}, {"filename": path, "status": "modified"}]
            self.refused("it changes")

    def test_refuses_a_lock_without_tests(self):
        self.gh.files = [{"filename": "new/Cargo.lock", "status": "modified"}]
        self.refused("no tests are listed")

    def test_leaves_ordinary_updates_alone(self):
        self.gh.known = {}
        self.check("an ordinary update")

    def test_ignores_withdrawn_advisories(self):
        self.gh.known = {"time@1": [FIXED | {"withdrawn_at": "2026-01-01"}]}
        self.check("an ordinary update")

    def test_leaves_a_fix_that_does_not_fix_alone(self):
        self.gh.known["time@2"] = [FIXED]
        self.check("an ordinary update")

    def test_refuses_a_new_vulnerability(self):
        self.gh.known["time@2"] = [OTHER]
        self.refused("a new package version has a known vulnerability")

    def test_refuses_malware(self):
        self.gh.malware["time@2"] = [OTHER]
        self.refused("a new package version is listed as malware")

    def test_refuses_packages_from_elsewhere(self):
        for changed in (lock("2", source="git+https://example.com/time"), lock("2", checksum="")):
            self.gh.done.clear()
            self.gh.locks["merged"] = changed
            self.refused("`time` 2 doesn't come from crates.io")

    def test_refuses_to_replace_our_own_copy(self):
        self.gh.locks["main"] = '[[package]]\nname = "time"\nversion = "1"\n'
        self.refused("it replaces our own copy of `time`")

    def test_refuses_a_second_version_next_to_our_own_copy(self):
        ours = '[[package]]\nname = "surfman"\nversion = "1"\n'
        self.gh.locks["main"] += ours
        self.gh.locks["merged"] += ours + lock("2").replace("time", "surfman")
        self.refused("it replaces our own copy of `surfman` or adds another one")

    def test_waits_for_tests(self):
        self.gh.pr_runs = [test_run(status="in_progress", conclusion=None)]
        self.check("tests are still running")
        for runs in ([], [test_run(path="other.yml")], [test_run(head_repository={"full_name": "someone/browser"})]):
            self.gh.pr_runs = runs
            self.check("its tests haven't started")

    def test_runs_failed_tests_again_then_refuses(self):
        self.gh.pr_runs = [test_run(conclusion="failure")]
        self.check("tests failed and will run again", "/actions/runs/7/rerun-failed-jobs")
        self.gh.done.clear()
        self.gh.pr_runs = [test_run(conclusion="failure", run_attempt=3)]
        self.refused("the tests in")

    def test_waits_an_hour_before_running_failed_tests_again(self):
        self.gh.pr_runs = [test_run(conclusion="failure", updated_at=ago(minutes=50))]
        self.check("tests failed and will run again")

    def test_refuses_failed_tests_that_are_too_old_to_run_again(self):
        self.gh.pr_runs = [test_run(conclusion="failure", created_at=ago(days=31))]
        self.refused("the tests in")

    def test_does_not_need_audit(self):
        self.gh.pr_runs.append(test_run(path=".github/workflows/audit.yml", conclusion="failure", run_attempt=3))
        self.check("#3 merged", "/pulls/3/merge", *TESTS_OF_MAIN)

    def test_every_workflow_has_to_pass(self):
        self.gh.pr_runs.append(test_run(path="other.yml", conclusion="failure", run_attempt=3))
        self.refused("the tests in `other.yml` failed")

    def test_uses_the_newest_test_run(self):
        self.gh.pr_runs.append(test_run(run_number=6, conclusion="failure", run_attempt=3))
        self.refused("the tests in")

    def test_waits_when_the_pull_request_or_main_moves(self):
        self.gh.main = "newer"
        self.check("main changed just now")
        self.gh.pr["mergeable"] = False
        self.check("it conflicts with main")

    def test_waits_for_the_conflict_check(self):
        self.gh.pr["mergeable"] = None
        with unittest.mock.patch("time.sleep") as sleep:
            self.check("still checking for conflicts")
        self.assertEqual(sleep.call_count, 5)

    def test_stops_when_main_fails(self):
        self.gh.main_runs["build.yml"].append(test_run(run_number=6, conclusion="failure", run_attempt=3))
        self.check("Nothing merged: main's own tests fail", "/issues/3/comments")

    def test_every_workflow_has_to_pass_on_main(self):
        self.gh.main_files.append({"path": VAULT})
        self.gh.main_runs["vault.yml"] = [test_run(conclusion="failure", run_attempt=3)]
        self.check("Nothing merged: main's own tests fail", "/issues/3/comments")

    def test_waits_while_main_is_tested(self):
        self.gh.main_runs["build.yml"].append(test_run(run_number=6, status="queued", conclusion=None))
        self.check("Nothing merged: on main, tests are still running")

    def test_tests_main_when_its_newest_commit_was_not(self):
        self.gh.main_runs = {}
        self.check("the newest commit has to be tested first", "/actions/workflows/build.yml/dispatches")

    def test_starts_only_the_missing_tests_on_main(self):
        self.gh.main_files.append({"path": VAULT})
        self.check("the newest commit has to be tested first", "/actions/workflows/vault.yml/dispatches")

    def test_stops_when_the_build_workflow_is_gone(self):
        self.gh.main_files = []
        with self.assertRaises(SystemExit):
            rules.run(self.gh)
        self.assertEqual(self.gh.done, [])

    def test_a_vault_fix_needs_the_vault_tests(self):
        self.gh.files = [{"filename": "vault/Cargo.lock", "status": "modified"}]
        self.check("its tests haven't started")
        self.gh.pr_runs = [test_run(path=VAULT)]
        self.check("#3 merged", "/pulls/3/merge", *TESTS_OF_MAIN)

    def test_explains_once(self):
        self.gh.files = [{"filename": "build.rs", "status": "modified"}]
        self.refused("it changes")
        body = self.gh.done.pop()[2]["body"]
        self.gh.comments = [{"user": {"login": "github-actions[bot]"}, "body": body}]
        self.check("#3 needs a person")


if __name__ == "__main__":
    unittest.main()
