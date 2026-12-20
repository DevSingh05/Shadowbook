"""Evaluate same-repo Dependabot patches without checking out or executing PR code.

The only mutating call uses GitHub's compare-and-merge head SHA. Running
this script outside the designated workflow is read-only.
"""

import base64
import json
import os
import re
import subprocess
import tomllib
from pathlib import Path

BOT = "dependabot[bot]"
PACKAGE = "tools/json-render-tui/package.json"
LOCK = "tools/json-render-tui/package-lock.json"
CI = {
    "fmt, clippy, test",
    "macOS tests",
    "Docker image builds",
    "Engine and server coverage",
    "SDK end to end, dashboard, backtest",
    "TLA+ models (TLC)",
    "Offline ccxt",
    "Offline typescript",
    "Offline rust",
}
ANALYSES = {"Analyze (actions)", "Analyze (javascript-typescript)", "Analyze (python)", "Analyze (rust)"}


class Hold(Exception):
    """Leave a PR open for review."""


def require(ok, reason):
    if not ok:
        raise Hold(reason)


def patch_version(old, new):
    def numbers(value):
        match = re.fullmatch(r"(\d+)\.(\d+)\.(\d+)(?:\+[a-zA-Z0-9.-]+)?", value)
        require(match, "unrecognized or prerelease version")
        return tuple(map(int, match.groups()))

    before, after = numbers(old), numbers(new)
    require(before[:2] == after[:2] != (0, 0) and before < after, "requires version review")


def cargo_patch(old, new):
    left, right = tomllib.loads(old), tomllib.loads(new)
    packages, updated = left.pop("package"), right.pop("package")
    require(left == right and len(packages) == len(updated), "Cargo graph changed")
    count = 0
    for a, b in zip(packages, updated, strict=True):
        if a == b:
            continue
        patch_version(a.pop("version"), b.pop("version"))
        require(
            a.get("source") == "registry+https://github.com/rust-lang/crates.io-index", "unknown registry"
        )
        require(a.pop("checksum", None) and b.pop("checksum", None) and a == b, "crate metadata changed")
        count += 1
    require(count, "no crate update")


def npm_patch(before, after):
    def dependencies(a, b):
        require(a.keys() == b.keys(), "dependency list changed")
        for key in a:
            if a[key] != b[key]:
                patch_version(a[key], b[key])

    def root(a, b):
        dependencies(a.pop("dependencies", {}), b.pop("dependencies", {}))
        require(a == b, "dashboard configuration changed")

    root(json.loads(before[PACKAGE]), json.loads(after[PACKAGE]))
    old, new = json.loads(before[LOCK]), json.loads(after[LOCK])
    left, right = old.pop("packages"), new.pop("packages")
    require(
        old == new and old.get("lockfileVersion") == 3 and left.keys() == right.keys(), "npm graph changed"
    )
    root(left.pop(""), right.pop(""))
    count = 0
    for path, a in left.items():
        b = right[path]
        if a == b:
            continue
        av, bv = a.pop("version"), b.pop("version")
        patch_version(av, bv)
        first, last = a.pop("resolved", ""), b.pop("resolved", "")
        require(
            first.startswith("https://registry.npmjs.org/")
            and first.endswith(f"-{av}.tgz")
            and last == first.removesuffix(f"{av}.tgz") + f"{bv}.tgz",
            "npm tarball location changed",
        )
        require(
            a.pop("integrity", "").startswith("sha512-") and b.pop("integrity", "").startswith("sha512-"),
            "unexpected npm integrity format",
        )
        require(not b.get("hasInstallScript") and a == b, "npm package metadata changed")
        count += 1
    require(count, "no npm package update")


def candidate(pr, commit, repo, base):
    head = pr["head"]
    require(
        pr["state"] == "open"
        and not pr["draft"]
        and pr["mergeable"] is True
        and pr["mergeable_state"] == "clean",
        "PR is not clean and mergeable",
    )
    require(
        pr["base"]["ref"] == "main"
        and pr["base"]["repo"]["full_name"] == repo
        and head["repo"]["full_name"] == repo
        and head["ref"].startswith("dependabot/"),
        "unexpected branch",
    )
    require(
        pr["user"]["login"] == BOT
        and pr["commits"] == 1
        and (commit["author"] or {}).get("login") == BOT
        and commit["commit"]["verification"]["verified"] is True,
        "requires one verified Dependabot commit",
    )
    require(
        head["sha"] == commit["sha"]
        and base == pr["base"]["sha"]
        and [p["sha"] for p in commit["parents"]] == [base],
        "head or base changed",
    )
    require(
        not any(
            label["name"].lower() in {"hold", "manual", "do not merge", "do-not-merge"}
            for label in pr["labels"]
        ),
        "maintainer hold",
    )
    files = commit["files"]
    require(
        len(files) == pr["changed_files"] and all(f["status"] == "modified" for f in files),
        "unexpected file operation",
    )
    names = {f["filename"] for f in files}
    if names == {"Cargo.lock"} and head["ref"].startswith("dependabot/cargo/"):
        return "cargo"
    require(
        names in ({LOCK}, {LOCK, PACKAGE}) and head["ref"].startswith("dependabot/npm_and_yarn/"),
        "outside patch allowlist",
    )
    return "npm"


def check_results(kind, sha, runs, checks, statuses, reviews, baseline=()):
    required = {"ci": CI}
    if kind == "cargo":
        required["audit"] = {"cargo audit"}
    require(all(r["state"] != "CHANGES_REQUESTED" for r in reviews), "review requested changes")
    require(all(s["state"] == "success" for s in statuses), "non-green commit status")
    for check in checks:
        require(check["status"] == "completed", "pending check")
        if check["conclusion"] == "success":
            continue
        # Default CodeQL may skip dependency-only diffs. Require a clean base
        # scan in all four languages for that one specific advisory result.
        require(
            check["conclusion"] == "neutral"
            and check["name"] == "CodeQL"
            and check["app"]["slug"] == "github-advanced-security"
            and check["output"]["title"] == "4 configurations not found"
            and ANALYSES
            <= {
                c["name"]
                for c in baseline
                if c["app"]["slug"] == "github-actions" and c["conclusion"] == "success"
            },
            "non-green check",
        )
    for workflow, names in required.items():
        run = next(
            (
                r
                for r in runs
                if r["path"] == f".github/workflows/{workflow}.yml"
                and r["event"] == "pull_request"
                and r["head_sha"] == sha
            ),
            None,
        )
        require(
            run and run["status"] == "completed" and run["conclusion"] == "success", f"waiting for {workflow}"
        )
        actual = {
            c["name"]
            for c in checks
            if c["app"]["slug"] == "github-actions"
            and c["check_suite"]["id"] == run["check_suite_id"]
            and c["conclusion"] == "success"
        }
        require(names <= actual, f"missing jobs for {workflow}")


def api(path, *options):
    repo = os.environ["GITHUB_REPOSITORY"]
    return json.loads(subprocess.check_output(["gh", "api", f"repos/{repo}/{path}", *options]))


def content(name, ref):
    file = api(f"contents/{name}?ref={ref}")
    require(file["type"] == "file" and file["encoding"] == "base64", "unexpected file type")
    return base64.b64decode(file["content"]).decode()


def check_runs(sha):
    result = api(f"commits/{sha}/check-runs?per_page=100")
    require(result["total_count"] == len(result["check_runs"]), "too many checks")
    return result["check_runs"]


def evaluate(number, sha, base):
    repo = os.environ["GITHUB_REPOSITORY"]
    commit = api(f"commits/{sha}")
    pr = api(f"pulls/{number}")
    kind = candidate(pr, commit, repo, base)
    if kind == "cargo":
        cargo_patch(content("Cargo.lock", base), content("Cargo.lock", sha))
    else:
        npm_patch(*[{path: content(path, ref) for path in (PACKAGE, LOCK)} for ref in (base, sha)])
    checks = check_runs(sha)
    runs = api(f"actions/runs?head_sha={sha}&event=pull_request&per_page=100")["workflow_runs"]
    reviews = api(f"pulls/{number}/reviews?per_page=100")
    state = api(f"commits/{sha}/status?per_page=100")
    require(
        len(reviews) < 100 and len(state["statuses"]) == state["total_count"], "too many reviews or statuses"
    )
    baseline = check_runs(base) if any(c["conclusion"] == "neutral" for c in checks) else []
    check_results(kind, sha, runs, checks, state["statuses"], reviews, baseline)
    # Re-read both refs and holds immediately before the SHA-guarded API call.
    candidate(api(f"pulls/{number}"), commit, repo, api("git/ref/heads/main")["object"]["sha"])


def main():
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
    run = event.get("workflow_run", {})
    repo = os.environ["GITHUB_REPOSITORY"]
    require(
        os.environ["GITHUB_EVENT_NAME"] == "workflow_run"
        and run.get("event") == "pull_request"
        and run["conclusion"] == "success"
        and run["head_repository"]["full_name"] == repo,
        "not a successful same-repository PR check",
    )
    sha = run["head_sha"]
    base = api("git/ref/heads/main")["object"]["sha"]
    require(base == os.environ["GITHUB_SHA"], "main changed since this run started")
    prs = api(f"commits/{sha}/pulls?per_page=100")
    matches = [p["number"] for p in prs if p["state"] == "open" and p["head"]["sha"] == sha]
    require(len(matches) == 1, "no unique open PR for this commit")
    number = matches[0]
    evaluate(number, sha, base)
    result = api(f"pulls/{number}/merge", "--method", "PUT", "-f", "merge_method=squash", "-f", f"sha={sha}")
    require(result["merged"], "GitHub declined the merge")
    print(f"Merged Dependabot #{number} at {result['sha']}")


if __name__ == "__main__":
    try:
        main()
    except Hold as reason:
        print(f"Left for review: {reason}")
