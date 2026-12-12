"""Read-only GitHub Actions artifact provenance and bounded dist extraction.

Run only from a separately trusted governance source, never the candidate PR.
This verifies the *transport provenance* of untrusted compiled assets. It does
not attest that npm scripts are honest, grant a CI waiver, or authorize merge.
"""

import argparse
import hashlib
import io
import json
import os
from pathlib import Path, PurePosixPath
import re
import stat
import sys
import urllib.error
import urllib.parse
import urllib.request
import zipfile

REPO = "hyvvs/clack-ide"
REPO_ID = 1272186478
SHA = re.compile(r"[a-f0-9]{40}\Z")
DIGEST = re.compile(r"sha256:[a-f0-9]{64}\Z")
ARCHIVE_HOST = re.compile(r"productionresults[a-z0-9]+\.blob\.core\.windows\.net\Z")
MAX_ARCHIVE_BYTES = 128 * 1024 * 1024
MAX_UNCOMPRESSED_BYTES = 512 * 1024 * 1024
MAX_SINGLE_FILE = 32 * 1024 * 1024
MAX_ENTRIES = 4096


class Denied(Exception):
    pass


def require(condition, reason):
    if not condition:
        raise Denied("PERFORMANCE_REVIEW_DENIED:" + reason)


def integer(value, minimum=1):
    return type(value) is int and value >= minimum


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, request, fp, code, msg, headers, newurl):
        return None


def open_without_redirect(url, headers=None):
    request = urllib.request.Request(url, headers=headers or {}, method="GET")
    opener = urllib.request.build_opener(NoRedirect())
    try:
        return opener.open(request, timeout=30)
    except urllib.error.HTTPError as error:
        if error.code == 302:
            return error
        raise Denied("PERFORMANCE_REVIEW_DENIED:github-artifact-http-failed") from error


def api_json(path, token):
    require(path.startswith("/repos/" + REPO + "/actions/runs/"), "artifact-api-path-invalid")
    require(re.fullmatch(r"/repos/hyvvs/clack-ide/actions/runs/[1-9][0-9]*(?:/artifacts\?per_page=100&page=1)?", path) is not None, "artifact-api-path-invalid")
    with open_without_redirect("https://api.github.com" + path, {
        "Authorization": "Bearer " + token,
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": "2022-11-28",
        "User-Agent": "clack-trusted-performance-governance",
    }) as response:
        require(response.status == 200, "artifact-api-response-invalid")
        return json.loads(response.read(4 * 1024 * 1024 + 1))


def check_run(run, run_id, attempt, source_sha):
    require(isinstance(run, dict) and run.get("id") == run_id and
            run.get("run_attempt") == attempt and run.get("head_sha") == source_sha and
            run.get("head_branch") == "main" and run.get("event") == "workflow_dispatch" and
            run.get("path") == ".github/workflows/performance-review-adjudication.yml" and
            run.get("repository", {}).get("id") == REPO_ID and
            run.get("repository", {}).get("full_name") == REPO and
            run.get("status") in ("in_progress", "completed"),
            "artifact-workflow-source-or-attempt-mismatch")


def check_inventory(response, run_id, attempt, source_sha, base_sha, head_sha):
    require(isinstance(response, dict) and isinstance(response.get("artifacts"), list), "artifact-inventory-invalid")
    artifacts = response["artifacts"]
    require(len(artifacts) == response.get("total_count") and len(artifacts) <= 100,
            "artifact-inventory-incomplete")
    require(len({x.get("id") for x in artifacts if isinstance(x, dict)}) == len(artifacts),
            "artifact-id-duplicate")
    names = {side: f"performance-{side}-{sha}-{run_id}-{attempt}"
             for side, sha in (("base", base_sha), ("head", head_sha))}
    chosen = {}
    for side, name in names.items():
        matching = [x for x in artifacts if isinstance(x, dict) and x.get("name") == name]
        require(len(matching) == 1, "artifact-missing-or-duplicate-" + side)
        artifact = matching[0]
        provenance = artifact.get("workflow_run") or {}
        require(integer(artifact.get("id")) and not artifact.get("expired", True) and
                integer(artifact.get("size_in_bytes")) and artifact["size_in_bytes"] <= MAX_ARCHIVE_BYTES and
                isinstance(artifact.get("digest"), str) and DIGEST.fullmatch(artifact["digest"]) and
                artifact.get("archive_download_url") ==
                f"https://api.github.com/repos/{REPO}/actions/artifacts/{artifact['id']}/zip" and
                provenance.get("id") == run_id and provenance.get("repository_id") == REPO_ID and
                provenance.get("head_sha") == source_sha,
                "artifact-origin-digest-or-source-invalid-" + side)
        chosen[side] = artifact
    return chosen


def verify_signed_location(location):
    require(isinstance(location, str), "artifact-redirect-missing")
    url = urllib.parse.urlsplit(location)
    require(url.scheme == "https" and url.hostname and ARCHIVE_HOST.fullmatch(url.hostname) and
            url.port is None and not url.username and not url.password and not url.fragment,
            "artifact-redirect-origin-untrusted")
    return location


def retrieve_zip(artifact, token):
    # Never forward GitHub's authorization header to signed blob storage.
    response = open_without_redirect(artifact["archive_download_url"], {
        "Authorization": "Bearer " + token,
        "X-GitHub-Api-Version": "2022-11-28",
    })
    with response:
        require(response.status == 302, "artifact-redirect-required")
        location = verify_signed_location(response.headers.get("Location"))
    with open_without_redirect(location) as download:
        require(download.status == 200, "artifact-download-invalid")
        data = download.read(MAX_ARCHIVE_BYTES + 1)
    require(len(data) <= MAX_ARCHIVE_BYTES and len(data) == artifact["size_in_bytes"],
            "artifact-download-size-mismatch")
    require("sha256:" + hashlib.sha256(data).hexdigest() == artifact["digest"],
            "artifact-archive-sha256-mismatch")
    return data


def inspect_zip(data):
    require(len(data) <= MAX_ARCHIVE_BYTES, "artifact-archive-too-large")
    with zipfile.ZipFile(io.BytesIO(data)) as archive:
        entries = archive.infolist()
        require(0 < len(entries) <= MAX_ENTRIES, "artifact-archive-entry-limit")
        paths = set()
        total = 0
        regular = []
        for item in entries:
            name = item.filename
            path = PurePosixPath(name)
            require(name and "\\" not in name and "\x00" not in name and ":" not in name and
                    not name.startswith("/") and not name.startswith("//") and
                    all(part not in ("", ".", "..") for part in name.rstrip("/").split("/")) and
                    path.as_posix().rstrip("/") not in paths,
                    "artifact-unsafe-or-duplicate-path")
            paths.add(path.as_posix().rstrip("/"))
            mode = (item.external_attr >> 16) & 0xFFFF
            kind = stat.S_IFMT(mode)
            require(not (item.flag_bits & 1) and item.compress_type in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED) and
                    kind in (0, stat.S_IFREG, stat.S_IFDIR) and
                    (not item.is_dir() or kind in (0, stat.S_IFDIR)),
                    "artifact-special-or-encrypted-file")
            if item.is_dir():
                require(item.file_size == 0, "artifact-directory-has-content")
                continue
            total += item.file_size
            require(item.file_size <= MAX_SINGLE_FILE and total <= MAX_UNCOMPRESSED_BYTES,
                    "artifact-uncompressed-size-limit")
            if name.endswith(".js"):
                require(len(path.parts) == 2 and path.parts[0] == "assets" and
                        re.fullmatch(r"[A-Za-z0-9_.-]+\.js", path.parts[1]),
                        "artifact-js-outside-audited-scope")
            regular.append(item)
        require("index.html" in paths and "settings.html" in paths and
                any(item.filename.startswith("assets/") and item.filename.endswith(".js") for item in regular),
                "artifact-required-emitted-assets-missing")
        return regular, total


def extract_zip(data, target):
    # Validate all names and declared sizes before writing a single byte.
    regular, declared_size = inspect_zip(data)
    destination = Path(target)
    require(not destination.exists() and not destination.is_symlink() and
            destination.parent.is_dir() and not destination.parent.is_symlink(),
            "artifact-extraction-target-not-clean")
    destination.mkdir()
    actual_size = 0
    try:
        with zipfile.ZipFile(io.BytesIO(data)) as archive:
            for entry in regular:
                file = destination.joinpath(*PurePosixPath(entry.filename).parts)
                file.parent.mkdir(parents=True, exist_ok=True)
                with archive.open(entry) as source, file.open("xb") as output:
                    while True:
                        chunk = source.read(1024 * 1024)
                        if not chunk:
                            break
                        actual_size += len(chunk)
                        require(actual_size <= declared_size, "artifact-inflation-size-mismatch")
                        output.write(chunk)
        require(actual_size == declared_size, "artifact-extracted-bytes-mismatch")
    except Exception:
        # A partial output must not be used by a later trusted measurement.
        import shutil
        shutil.rmtree(destination)
        raise
    return {"files": len(regular), "uncompressedBytes": actual_size}


def qualify_artifacts(run_id, attempt, governance_sha, base_sha, head_sha,
                      base_worktree, head_worktree, api, download):
    """One read-only verification transaction with injectable test boundaries."""
    require(integer(run_id) and integer(attempt) and all(SHA.fullmatch(sha) for sha in
            (governance_sha, base_sha, head_sha)) and base_sha != head_sha,
            "artifact-request-identity-invalid")
    run_path = f"/repos/{REPO}/actions/runs/{run_id}"
    artifact_path = run_path + "/artifacts?per_page=100&page=1"
    before_run = api(run_path)
    check_run(before_run, run_id, attempt, governance_sha)
    before = api(artifact_path)
    chosen = check_inventory(before, run_id, attempt, governance_sha, base_sha, head_sha)
    archives = {side: download(item) for side, item in chosen.items()}
    # No read of mutable candidate code from the privileged trust context.
    after_run = api(run_path)
    after = api(artifact_path)
    check_run(after_run, run_id, attempt, governance_sha)
    require({key: before_run.get(key) for key in ("id", "run_attempt", "head_sha", "head_branch", "workflow_id", "event", "path")} ==
            {key: after_run.get(key) for key in ("id", "run_attempt", "head_sha", "head_branch", "workflow_id", "event", "path")} and
            after == before, "artifact-or-workflow-changed-during-read")
    result = {}
    for side, worktree in (("base", base_worktree), ("head", head_worktree)):
        result[side] = {"sourceSha": base_sha if side == "base" else head_sha,
                        "artifactId": chosen[side]["id"],
                        "archiveSha256": hashlib.sha256(archives[side]).hexdigest(),
                        **extract_zip(archives[side], Path(worktree) / "dist")}
    return {"kind": "UNTRUSTED_EMITTED_ASSET_TRANSPORT_PROVENANCE_ONLY",
            "runId": run_id, "runAttempt": attempt,
            "governanceSha": governance_sha, "artifacts": result}


def main():
    parser = argparse.ArgumentParser()
    for field in ("run-id", "run-attempt", "governance-sha", "base-sha", "head-sha",
                  "base-worktree", "head-worktree"):
        parser.add_argument("--" + field, required=True)
    args = parser.parse_args()
    token = os.environ.get("GITHUB_TOKEN", "")
    require(bool(token), "artifact-github-read-token-unavailable")
    result = qualify_artifacts(
        int(args.run_id), int(args.run_attempt), args.governance_sha, args.base_sha, args.head_sha,
        args.base_worktree, args.head_worktree,
        lambda path: api_json(path, token), lambda artifact: retrieve_zip(artifact, token),
    )
    print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    try:
        main()
    except (Denied, ValueError, OSError, urllib.error.URLError, zipfile.BadZipFile) as error:
        print(str(error) if isinstance(error, Denied) else
              "PERFORMANCE_REVIEW_DENIED:artifact-verification-failed", file=sys.stderr)
        sys.exit(1)
