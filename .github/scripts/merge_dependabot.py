"""Merges Dependabot's security fixes for Rust dependencies into main, at most one per run.

A pull request is merged only if all of this is true:
- Dependabot opened it from a branch in this repository, and wrote and signed every commit.
- It only changes Cargo.toml and Cargo.lock files, outside vendor/.
- Every package it brings in or replaces comes from crates.io, so our copies in vendor/ stay in use.
- It removes a vulnerability listed in GitHub's advisory database, and adds none.
- All workflows that ran for its newest commit passed, except Audit.

Everything else is left open for a person. After a merge, main is tested again, and nothing
more is merged until those tests pass.
"""

import base64
import json
import os
import sys
import time
import tomllib
import urllib.parse
import urllib.request
from datetime import datetime, timedelta, timezone

DEPENDABOT_ID = 49699333
CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"
# The workflow that has to pass for each Cargo.lock.
TESTS = {
    "Cargo.lock": ".github/workflows/build.yml",
    "vault/Cargo.lock": ".github/workflows/vault.yml",
}
# Audit checks every Cargo.lock at once, so a flaw in two of them would block the fix for each.
# This script looks for known flaws itself.
NOT_NEEDED = ".github/workflows/audit.yml"
MAX_ATTEMPTS = 3


class Refuse(Exception):
    """Leave this pull request for a person, and say why on it."""


class Skip(Exception):
    """Nothing to do for this pull request now."""


class GitHub:
    def __init__(self, repo, token, dry_run):
        self.repo, self.token, self.dry_run = repo, token, dry_run

    def call(self, method, path, body=None):
        request = urllib.request.Request(
            "https://api.github.com" + path.replace("{repo}", f"/repos/{self.repo}"),
            method=method,
            data=None if body is None else json.dumps(body).encode(),
            headers={
                "Accept": "application/vnd.github+json",
                "Authorization": f"Bearer {self.token}",
                "X-GitHub-Api-Version": "2022-11-28",
            },
        )
        with urllib.request.urlopen(request, timeout=30) as response:
            data = response.read()
        return json.loads(data) if data else None

    def get(self, path, **query):
        return self.call("GET", path + ("?" + urllib.parse.urlencode(query) if query else ""))

    def change(self, what, method, path, body=None):
        if self.dry_run:
            print(f"  trial run, not done: {what}")
            return None
        print(f"  {what}")
        return self.call(method, path, body)


def complete(items):
    """Refuses a list that may continue on another page, instead of judging half of it."""
    if len(items) >= 100:
        raise Refuse("it is too large to check automatically")
    return items


def from_dependabot(gh, pr):
    head = pr["head"]
    return (
        pr["user"]["id"] == DEPENDABOT_ID
        and pr["user"]["login"] == "dependabot[bot]"
        and head["repo"] is not None  # a deleted fork
        and head["repo"]["full_name"] == gh.repo
        and head["ref"].startswith("dependabot/")
    )


def check_commits(gh, pr):
    for commit in complete(gh.get(f"{{repo}}/pulls/{pr['number']}/commits", per_page=100)):
        if (
            (commit["author"] or {}).get("id") != DEPENDABOT_ID
            or (commit["committer"] or {}).get("login") != "web-flow"  # GitHub itself, which signs for Dependabot
            or not commit["commit"]["verification"]["verified"]
        ):
            raise Refuse("it has a commit that Dependabot didn't write and sign")


def changed_locks(gh, pr):
    files = complete(gh.get(f"{{repo}}/pulls/{pr['number']}/files", per_page=100))
    for file in files:
        path = file["filename"]
        if (
            path.split("/")[-1] not in ("Cargo.toml", "Cargo.lock")
            or path.startswith("vendor/")
            or file["status"] != "modified"
        ):
            raise Refuse(f"it changes `{path}`, which needs a person")
    locks = [file["filename"] for file in files if file["filename"].endswith("Cargo.lock")]
    if not locks:
        raise Refuse("it doesn't change a Cargo.lock")
    for lock in locks:
        if lock not in TESTS:
            raise Refuse(f"no tests are listed for `{lock}`")
    return locks


def packages(gh, path, ref):
    content = gh.get(f"{{repo}}/contents/{path}", ref=ref)["content"]
    lock = tomllib.loads(base64.b64decode(content).decode())
    return {(p["name"], p["version"], p.get("source"), p.get("checksum")) for p in lock["package"]}


def advisories(gh, changed, kind="reviewed"):
    """The open advisories that affect these exact package versions."""
    affects = sorted({f"{name}@{version}" for name, version, _, _ in changed})
    found = {}
    for start in range(0, len(affects), 50):
        page = gh.get(
            "/advisories", ecosystem="rust", type=kind, per_page=100, affects=",".join(affects[start : start + 50])
        )
        found |= {a["ghsa_id"]: a for a in complete(page) if not a["withdrawn_at"]}
    return found


def check_packages(gh, pr, locks):
    """Returns the advisories that the change gets rid of. This compares main as it is now with
    main after the merge, because the branch may have started from an older main."""
    head = pr["merge_commit_sha"]
    base = gh.get(f"{{repo}}/commits/{head}")["parents"][0]["sha"]
    if base != gh.get("{repo}/commits/main")["sha"]:
        raise Skip("main changed just now")
    before, after = set(), set()
    for lock in locks:
        old, new = packages(gh, lock, base), packages(gh, lock, head)
        before |= old - new
        after |= new - old
        ours = {name for name, _, source, _ in old if source != CRATES_IO}
        for name, _, _, _ in old ^ new:
            if name in ours:
                raise Refuse(f"it replaces our own copy of `{name}` or adds another one")
    for name, version, source, checksum in after:
        if source != CRATES_IO or not checksum:
            raise Refuse(f"`{name}` {version} doesn't come from crates.io")
    if advisories(gh, after, "malware"):
        raise Refuse("a new package version is listed as malware")
    old, new = advisories(gh, before), advisories(gh, after)
    if new.keys() - old.keys():
        raise Refuse("a new package version has a known vulnerability of its own")
    fixed = [old[ghsa] for ghsa in sorted(old.keys() - new.keys())]
    if not fixed:
        raise Skip("an ordinary update, not a security fix")
    return fixed


def finished(gh, run):
    """True if a test run passed, False if it failed for good. Failed jobs get another try first,
    an hour later, because GitHub's Mac machines aren't always available."""
    if run["status"] != "completed":
        raise Skip("tests are still running")
    if run["conclusion"] == "success":
        return True
    if run["conclusion"] == "action_required":
        raise Refuse("its tests wait for someone to allow them")
    now = datetime.now(timezone.utc)
    # GitHub doesn't restart runs that are older than 30 days.
    if run["run_attempt"] >= MAX_ATTEMPTS or now - datetime.fromisoformat(run["created_at"]) > timedelta(days=30):
        return False
    if now - datetime.fromisoformat(run["updated_at"]) > timedelta(hours=1):
        gh.change("run the failed tests again", "POST", f"{{repo}}/actions/runs/{run['id']}/rerun-failed-jobs")
    raise Skip("tests failed and will run again")


def check_tests(gh, pr, locks):
    runs = gh.get("{repo}/actions/runs", head_sha=pr["head"]["sha"], event="pull_request", per_page=100)
    latest = {}
    for run in complete(runs["workflow_runs"]):
        if run["head_branch"] != pr["head"]["ref"] or run["head_repository"]["full_name"] != gh.repo:
            continue
        if run["path"] == NOT_NEEDED:
            continue
        if run["path"] not in latest or run["run_number"] > latest[run["path"]]["run_number"]:
            latest[run["path"]] = run
    needed = {TESTS[lock] for lock in locks}
    if needed - latest.keys():
        raise Skip("its tests haven't started")
    for path, run in sorted(latest.items()):
        if not finished(gh, run):
            raise Refuse(f"the tests in `{path}` failed")


def handle(gh, listed):
    """Merges one pull request, or raises Skip or Refuse."""
    for _ in range(5):
        pr = gh.get(f"{{repo}}/pulls/{listed['number']}")
        if pr["mergeable"] is not None:
            break
        time.sleep(3)  # GitHub only starts looking for conflicts when it's asked
    head = pr["head"]["sha"]
    if head != listed["head"]["sha"]:
        raise Skip("it changed just now")
    if pr["draft"]:
        raise Skip("it's still a draft")
    check_commits(gh, pr)
    if pr["mergeable"] is None:
        raise Skip("GitHub is still checking for conflicts")
    if not pr["mergeable"]:
        raise Skip("it conflicts with main, and Dependabot will redo it")
    locks = changed_locks(gh, pr)
    fixed = check_packages(gh, pr, locks)
    check_tests(gh, pr, locks)
    gh.change(
        f"merge #{pr['number']}",
        "PUT",
        f"{{repo}}/pulls/{pr['number']}/merge",
        {
            "merge_method": "squash",
            "sha": head,
            "commit_title": f"{pr['title']} (#{pr['number']})",
            "commit_message": "Fixes:\n" + "\n".join(f"- {a['ghsa_id']} ({a['severity']})" for a in fixed),
        },
    )
    # A merge by a workflow doesn't start other workflows, so test main here.
    for workflow in main_workflows(gh):
        test_main(gh, workflow)
    test_main(gh, NOT_NEEDED.split("/")[-1])  # shows a license problem, which this script doesn't look for
    return fixed


def main_workflows(gh):
    """The test workflows that main has."""
    present = {file["path"] for file in gh.get("{repo}/contents/.github/workflows", ref="main")}
    if TESTS["Cargo.lock"] not in present:
        sys.exit("main has no build.yml. If it was renamed, change TESTS here.")
    return [path.split("/")[-1] for path in TESTS.values() if path in present]


def test_main(gh, workflow):
    gh.change(f"test main with {workflow}", "POST", f"{{repo}}/actions/workflows/{workflow}/dispatches", {"ref": "main"})


def explain(gh, pr, reason):
    """Comments once for each reason, so the owner gets one message and not one for every run."""
    text = f"Not merged automatically: {reason}."
    comments = gh.get(f"{{repo}}/issues/{pr['number']}/comments", per_page=100)
    if not any(c["user"]["login"] == "github-actions[bot]" and c["body"].strip() == text for c in comments):
        gh.change("explain that on the pull request", "POST", f"{{repo}}/issues/{pr['number']}/comments", {"body": text})


def main_is_healthy(gh):
    """True if all tests passed on main's newest commit, False if they fail there."""
    sha = gh.get("{repo}/commits/main")["sha"]
    untested = False
    for workflow in main_workflows(gh):
        # Not simply every run for a branch called main: a fork can have one too.
        runs = [
            run
            for event in ("push", "workflow_dispatch")
            for run in gh.get(
                f"{{repo}}/actions/workflows/{workflow}/runs", branch="main", event=event, head_sha=sha, per_page=20
            )["workflow_runs"]
        ]
        if not runs:
            test_main(gh, workflow)
            untested = True
        elif not finished(gh, max(runs, key=lambda run: run["run_number"])):
            return False
    if untested:
        raise Skip("the newest commit has to be tested first")
    return True


def run(gh):
    """Returns the lines of the report."""
    pulls = gh.get("{repo}/pulls", state="open", base="main", sort="created", direction="asc", per_page=100)
    pulls = [pr for pr in pulls if from_dependabot(gh, pr)]
    if not pulls:
        return ["No open pull requests from Dependabot."]
    try:
        if not main_is_healthy(gh):
            explain(gh, pulls[0], "main's own tests fail")
            return ["Nothing merged: main's own tests fail."]
    except Skip as skip:
        return [f"Nothing merged: on main, {skip}."]

    report = []
    for pr in pulls:
        name = f"#{pr['number']}"
        try:
            fixed = handle(gh, pr)
        except Skip as skip:
            report.append(f"{name} waits: {skip}.")
        except Refuse as refusal:
            report.append(f"{name} needs a person: {refusal}.")
            explain(gh, pr, refusal)
        else:
            done = "would be merged" if gh.dry_run else "merged"
            report.append(f"{name} {done}, fixing {', '.join(a['ghsa_id'] for a in fixed)}.")
            break  # the others wait until main is tested
    return report


def main():
    gh = GitHub(os.environ["GITHUB_REPOSITORY"], os.environ["GITHUB_TOKEN"], bool(os.environ.get("DRY_RUN")))
    if gh.dry_run:
        # Nothing may be waiting, so try the parts that only a waiting pull request would reach.
        try:
            print("main is healthy:", main_is_healthy(gh))
        except Skip as skip:
            print(f"on main, {skip}")
        known = advisories(gh, {("time", "0.1.42", None, None)})
        if not known or advisories(gh, {("time", "0.3.55", None, None)}).keys() & known.keys():
            sys.exit("The advisory database didn't give the expected answer.")
    report = run(gh)
    print("\n".join(report))
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as summary:
        summary.write("\n".join(f"- {line}" for line in report) + "\n")


if __name__ == "__main__":
    main()
