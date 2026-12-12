"""Deterministic adversarial tests for trusted artifact transport provenance."""
import hashlib
import importlib.util
import io
import os
from pathlib import Path
import stat
import tempfile
import unittest
from unittest.mock import patch
import zipfile

SOURCE = Path(__file__).with_name("performance-review-artifacts.py")
spec = importlib.util.spec_from_file_location("clack_performance_artifacts", SOURCE)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

RUN = 48958943260
ATTEMPT = 1
GOVERNANCE = "a" * 40
BASE = "b" * 40
HEAD = "c" * 40


def archive(entries=None):
    entries = entries or {
        "index.html": b'<script type="module" src="/assets/main.js"></script>',
        "settings.html": b'<script type="module" src="/assets/main.js"></script>',
        "assets/main.js": b"export default 1;",
    }
    blob = io.BytesIO()
    with zipfile.ZipFile(blob, "w", zipfile.ZIP_DEFLATED) as out:
        for key, value in entries.items():
            out.writestr(key, value)
    return blob.getvalue()


def artifact(side, data):
    item_id = 100 if side == "base" else 101
    return {
        "id": item_id,
        "name": f"performance-{side}-{BASE if side == 'base' else HEAD}-{RUN}-{ATTEMPT}",
        "size_in_bytes": len(data),
        "expired": False,
        "digest": "sha256:" + hashlib.sha256(data).hexdigest(),
        "archive_download_url": f"https://api.github.com/repos/{module.REPO}/actions/artifacts/{item_id}/zip",
        "workflow_run": {"id": RUN, "repository_id": module.REPO_ID, "head_sha": GOVERNANCE},
    }


class Response:
    def __init__(self, status, data=b"", location=None):
        self.status = status
        self.data = data
        self.headers = {"Location": location}

    def read(self, n=None):
        return self.data if n is None else self.data[:n]

    def __enter__(self):
        return self

    def __exit__(self, *_):
        pass


class ArtifactSecurity(unittest.TestCase):
    def test_end_to_end_provenance_revalidates_before_extracting_any_assets(self):
        blob = archive()
        inventory = {"total_count": 2, "artifacts": [artifact(s, blob) for s in ("base", "head")]}
        run = {"id": RUN, "run_attempt": ATTEMPT, "head_sha": GOVERNANCE,
               "head_branch": "main", "event": "workflow_dispatch",
               "path": ".github/workflows/performance-review-adjudication.yml",
               "repository": {"id": module.REPO_ID, "full_name": module.REPO},
               "status": "in_progress"}
        for stale in (None, "inventory", "run"):
            calls = []

            def api(path):
                calls.append(path)
                if path.endswith("/artifacts?per_page=100&page=1"):
                    return {**inventory, "total_count": 3} if stale == "inventory" and len(calls) == 4 else inventory
                return {**run, "run_attempt": 2} if stale == "run" and len(calls) == 3 else run

            with tempfile.TemporaryDirectory() as root:
                base, head = Path(root) / "base", Path(root) / "head"
                base.mkdir()
                head.mkdir()
                if stale:
                    with self.assertRaises(module.Denied):
                        module.qualify_artifacts(RUN, ATTEMPT, GOVERNANCE, BASE, HEAD,
                                                 base, head, api, lambda _: blob)
                    self.assertFalse((base / "dist").exists())
                    self.assertFalse((head / "dist").exists())
                else:
                    result = module.qualify_artifacts(RUN, ATTEMPT, GOVERNANCE, BASE, HEAD,
                                                      base, head, api, lambda _: blob)
                    self.assertEqual(result["runAttempt"], ATTEMPT)
                    self.assertEqual(result["artifacts"]["base"]["sourceSha"], BASE)
                    self.assertEqual(result["artifacts"]["head"]["sourceSha"], HEAD)
                    self.assertTrue((base / "dist" / "index.html").is_file())
                    self.assertEqual(len(calls), 4)

    def test_exact_run_attempt_source_and_complete_inventory(self):
        run = {"id": RUN, "run_attempt": ATTEMPT, "head_sha": GOVERNANCE,
               "head_branch": "main", "event": "workflow_dispatch",
               "path": ".github/workflows/performance-review-adjudication.yml",
               "repository": {"id": module.REPO_ID, "full_name": module.REPO},
               "status": "in_progress"}
        module.check_run(run, RUN, ATTEMPT, GOVERNANCE)
        for mutation in (
            {"head_sha": HEAD}, {"run_attempt": 2}, {"head_branch": "candidate"},
            {"event": "pull_request"}, {"repository": {"id": 99, "full_name": module.REPO}},
        ):
            with self.assertRaises(module.Denied):
                module.check_run({**run, **mutation}, RUN, ATTEMPT, GOVERNANCE)
        data = archive()
        items = [artifact(side, data) for side in ("base", "head")]
        inventory = {"total_count": 2, "artifacts": items}
        self.assertEqual(len(module.check_inventory(inventory, RUN, ATTEMPT, GOVERNANCE, BASE, HEAD)), 2)
        for changed in (
            {"total_count": 3, "artifacts": items},
            {"total_count": 2, "artifacts": items[:1] * 2},
            {"total_count": 1, "artifacts": [{**items[0], "name": "unrelated"}]},
            {"total_count": 2, "artifacts": [{**items[0], "digest": "sha256:invalid"}, items[1]]},
            {"total_count": 2, "artifacts": [{**items[0], "workflow_run": {**items[0]["workflow_run"], "head_sha": HEAD}}, items[1]]},
            {"total_count": 2, "artifacts": [{**items[0], "expired": True}, items[1]]},
            {"total_count": 2, "artifacts": [{**items[0], "name": items[0]["name"].replace("-1", "-2")}, items[1]]},
        ):
            with self.assertRaises(module.Denied):
                module.check_inventory(changed, RUN, ATTEMPT, GOVERNANCE, BASE, HEAD)

    def test_signed_download_host_and_archive_digest_rejection(self):
        trusted = "https://productionresultssa11.blob.core.windows.net/signed?fixture=1"
        self.assertEqual(module.verify_signed_location(trusted), trusted)
        for url in ("https://evil.example/zip", "http://productionresultssa11.blob.core.windows.net/zip",
                    "https://productionresultssa11.blob.core.windows.net.evil.example/zip",
                    "https://user@productionresultssa11.blob.core.windows.net/zip",
                    "https://productionresultssa11.blob.core.windows.net:443/zip"):
            with self.assertRaises(module.Denied):
                module.verify_signed_location(url)
        data = archive()
        item = artifact("base", data)
        seen = []

        def fake_open(url, headers=None):
            seen.append((url, headers))
            return Response(302, location=trusted) if len(seen) == 1 else Response(200, data)

        with patch.object(module, "open_without_redirect", fake_open):
            self.assertEqual(module.retrieve_zip(item, "fixture-token"), data)
        self.assertEqual(seen[0][1]["Authorization"], "Bearer fixture-token")
        self.assertIsNone(seen[1][1])
        with patch.object(module, "open_without_redirect", fake_open):
            item["digest"] = "sha256:" + "0" * 64
            seen.clear()
            with self.assertRaises(module.Denied):
                module.retrieve_zip(item, "fixture-token")

    def test_zip_entry_confinement_symlink_and_duplicate_rejection(self):
        good = archive()
        with tempfile.TemporaryDirectory() as root:
            target = Path(root) / "dist"
            result = module.extract_zip(good, target)
            self.assertEqual(result["files"], 3)
            self.assertEqual((target / "assets" / "main.js").read_bytes(), b"export default 1;")
            with self.assertRaises(module.Denied):
                module.extract_zip(good, target)
        for name in ("../escape.js", "/absolute.js", "assets/../../escape.js", "out.js",
                     "other/missed.js", "assets/./main.js", "assets/:bad.js"):
            contents = {
                "index.html": b"x", "settings.html": b"y", "assets/main.js": b"js", name: b"bad",
            }
            # Dicts deduplicate exact keys, but each attack uses another name.
            with self.assertRaises(module.Denied, msg=name):
                module.inspect_zip(archive(contents))
        escaped = archive({"index.html": b"x", "settings.html": b"y",
                           "assets/main.js": b"js", "assets/evil.js": b"bad"}).replace(
            b"assets/evil.js", b"assets\\evil.js")
        # zipfile normalizes backslashes on Windows before exposing names.
        # On the trusted Ubuntu runner the raw uncanonical separator is denied.
        if os.name != "nt":
            with self.assertRaises(module.Denied):
                module.inspect_zip(escaped)
        buffer = io.BytesIO()
        with zipfile.ZipFile(buffer, "w") as z:
            z.writestr("index.html", b"x")
            z.writestr("settings.html", b"y")
            z.writestr("assets/main.js", b"ok")
            with __import__("warnings").catch_warnings():
                __import__("warnings").simplefilter("ignore", UserWarning)
                z.writestr("assets/main.js", b"injected")
        with self.assertRaises(module.Denied):
            module.inspect_zip(buffer.getvalue())
        symlink = zipfile.ZipInfo("assets/alias")
        symlink.create_system = 3
        symlink.external_attr = (stat.S_IFLNK | 0o777) << 16
        buffer = io.BytesIO()
        with zipfile.ZipFile(buffer, "w") as z:
            for name in ("index.html", "settings.html", "assets/main.js"):
                z.writestr(name, b"a")
            z.writestr(symlink, "../escape")
        with self.assertRaises(module.Denied):
            module.inspect_zip(buffer.getvalue())


if __name__ == "__main__":
    unittest.main()
