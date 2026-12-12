/**
 * Read-only, source-bound performance-review adjudicator. This file must run
 * from a separately trusted governance checkout, NEVER from the PR under
 * review. It does not publish CI statuses, relax hard size limits, or grant
 * permission to skip functional/security jobs.
 */
import { createHash } from "node:crypto";
import { execFileSync } from "node:child_process";
import { lstatSync, realpathSync, readdirSync } from "node:fs";
import { resolve, join, relative, sep } from "node:path";
import { pathToFileURL } from "node:url";
import { isDeepStrictEqual } from "node:util";
import { compare, snapshot, REVIEW_GROWTH_BYTES } from "./emitted-js-budget.mjs";

const SHA = /^[a-f0-9]{40}$/;
const REPO = /^[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+$/;
const MAX_COMMENTS = 500;
export const ABSOLUTE_TOTAL_LIMIT = 2_000_000;
export const NAMED_STARTUP_LIMIT = 540_000;
// Current public CLACK source CI workflow ID, not a check/run name or an App
// ID that could be impersonated by another workflow with write permissions.
export const SOURCE_CI_WORKFLOW_ID = 297568453;
// Review-approved source CI workflow blob from exact frozen TF4 b7c7d0a.
// Changing CI tests or gates cannot be legitimized by a performance comment;
// each new workflow blob needs an independent governance code review.
export const SOURCE_CI_WORKFLOW_BLOB = "6c7e2f8f21f13efe35f0b99be8f7e1deac63c656";
export const SOURCE_COMPARE_BLOB = "54c7e26a171c130f30f67f2a182ad9399ed35b3f";
export const REQUIRED_CI_JOBS = Object.freeze([
  "frontend", "rust", "rust-test (macos-latest)", "rust-test (windows-latest)",
  "TF4 HTTPS observer security (ubuntu-24.04)",
  "TF4 HTTPS observer security (windows-2022)",
  "T3a WASI adversarial (ubuntu-22.04)",
  "T3a WASI adversarial (macos-latest)",
  "T3a WASI adversarial (windows-latest)", "coverage",
]);
export const REQUIRED_FRONTEND_STEPS = Object.freeze([
  "Run npm ci", "Production dependency security audit (blocking)",
  "Lint", "Type-check", "Portable Node-native script suites (including TF4 HTTPS and exact FORM)",
  "Test", "Build frontend", "Size budget",
  "Record exact emitted JS and actual eager modulepreload graph",
]);
const REVIEW_STEP = "Compare emitted gzip9 growth to exact PR base";
export const LEGACY_APPROVAL = Object.freeze({
  repository: "hyvvs/clack-ide",
  repositoryId: 1272186478,
  prNumber: 46,
  commentId: 7650033228,
  ciRunId: 48958943260,
  ciRunAttempt: 1,
  bodySha256: "9c845d9c752354064f6589c163ca8fe5a7ef1bc22b4fcd2206cb1baa0c6b127e",
  headSha: "b7c7d0a5f9ba93af17642dce03df050fa436b5fa",
  baseSha: "dddab1b9c4f035362c754c5111a39e3c209178a4",
  baseTotalGzip9Bytes: 1891005,
  headTotalGzip9Bytes: 1901202,
  growthBytes: 10197,
  indexPreloadGrowthBytes: 8880,
  indexClosureGrowthBytes: 8880,
  settingsPreloadGrowthBytes: 2522,
  settingsClosureGrowthBytes: 2522,
});

function insist(condition, reason) {
  if (!condition) throw new Error(`PERFORMANCE_REVIEW_DENIED:${reason}`);
}
function sha256(body) {
  return createHash("sha256").update(body, "utf8").digest("hex");
}
function natural(value) {
  return Number.isSafeInteger(value) && value >= 0;
}
function ownerComment(comment, repository) {
  return comment?.user?.id === repository.owner.id &&
    comment.user.login === repository.owner.login &&
    comment.user.type === "User" && comment.author_association === "OWNER";
}

const FIELDS = [
  "repository", "repositoryId", "prNumber", "headSha", "baseSha",
  "ciRunId", "ciRunAttempt",
  "baseTotalGzip9Bytes", "headTotalGzip9Bytes", "growthBytes",
  "indexPreloadGrowthBytes", "indexClosureGrowthBytes",
  "settingsPreloadGrowthBytes", "settingsClosureGrowthBytes",
];

/** Strict v1 format for new decisions. Unknown/duplicate fields fail closed. */
export function parseDecision(body) {
  insist(typeof body === "string" && body.length <= 8192, "approval-body-invalid");
  const marker = "CLACK-PERFORMANCE-REVIEW-V1";
  if (!body.startsWith(`${marker}\n`)) return null;
  const rows = body.trimEnd().split("\n");
  insist(rows.length === FIELDS.length + 2, "approval-field-count");
  const record = Object.create(null);
  for (const row of rows.slice(1)) {
    const match = /^([a-zA-Z][a-zA-Z0-9]*): ([^\r\n]+)$/.exec(row);
    insist(match && !Object.hasOwn(record, match[1]), "approval-field-malformed-or-duplicate");
    record[match[1]] = match[2];
  }
  insist(["APPROVE", "REVOKE", "REJECT"].includes(record.decision), "approval-decision-invalid");
  insist(Object.keys(record).every((key) => key === "decision" || FIELDS.includes(key)), "approval-extra-field");
  for (const field of FIELDS) insist(Object.hasOwn(record, field), `approval-missing-${field}`);
  for (const field of FIELDS.filter((name) => name !== "repository" && !name.endsWith("Sha"))) {
    const signed = /[gG]rowthBytes$/.test(field);
    insist((signed ? /^(0|-?[1-9][0-9]*)$/ : /^(0|[1-9][0-9]*)$/).test(record[field]), `approval-number-${field}`);
    record[field] = Number(record[field]);
    insist(Number.isSafeInteger(record[field]) && (signed || record[field] >= 0), `approval-number-out-of-range-${field}`);
  }
  insist(record.ciRunId > 0 && record.ciRunAttempt > 0, "approval-ci-identity-invalid");
  insist(REPO.test(record.repository) && SHA.test(record.headSha) && SHA.test(record.baseSha),
    "approval-source-format");
  return record;
}

function legacyDecision(comment) {
  if (comment.id !== LEGACY_APPROVAL.commentId) return null;
  insist(sha256(comment.body) === LEGACY_APPROVAL.bodySha256,
    "legacy-owner-comment-changed");
  return { ...LEGACY_APPROVAL, decision: "APPROVE" };
}

function sameScope(decision, expected) {
  return decision.repository === expected.repository &&
    decision.repositoryId === expected.repositoryId &&
    decision.prNumber === expected.prNumber &&
    decision.headSha === expected.headSha &&
    decision.baseSha === expected.baseSha;
}

/**
 * Only the performance exception is adjudicated here. All other CI checks
 * remain independently required and cannot be made green by this return.
 * `facts` must be fetched by a trusted read-only GitHub API client.
 */
export function verifyOwnerReview({ facts, commentId, expected, measurement, validatedCi }) {
  const { repository, pull, comments } = facts;
  insist(REPO.test(expected.repository) && natural(expected.repositoryId) &&
    natural(expected.prNumber) && expected.prNumber > 0 &&
    SHA.test(expected.headSha) && SHA.test(expected.baseSha), "expected-identity-invalid");
  insist(repository?.id === expected.repositoryId &&
    repository.full_name === expected.repository &&
    repository.owner?.type === "User" &&
    natural(repository.owner.id) && repository.owner.id > 0,
  "repository-identity-mismatch");
  insist(pull?.number === expected.prNumber && pull.state === "open" &&
    pull.head?.sha === expected.headSha && pull.base?.sha === expected.baseSha &&
    pull.head?.repo?.id === expected.repositoryId && pull.head.repo.full_name === expected.repository &&
    pull.base?.repo?.full_name === expected.repository &&
    pull.base.repo.id === expected.repositoryId, "live-pr-source-mismatch");
  insist(Array.isArray(comments) && comments.length <= MAX_COMMENTS &&
    new Set(comments.map((comment) => comment.id)).size === comments.length,
  "comment-feed-invalid-or-incomplete");
  insist(natural(commentId) && commentId > 0, "approval-comment-id-invalid");
  const approval = comments.find((comment) => comment.id === commentId);
  insist(approval && ownerComment(approval, repository), "owner-identity-not-authenticated");

  const relevant = [];
  for (const comment of comments) {
    if (!ownerComment(comment, repository)) continue;
    const marked = typeof comment.body === "string" &&
      comment.body.includes("CLACK-PERFORMANCE-REVIEW-V1");
    const decision = comment.id === LEGACY_APPROVAL.commentId
      ? legacyDecision(comment)
      : marked ? parseDecision(comment.body) : null;
    if (marked) insist(decision !== null, "approval-marker-malformed");
    if (decision && sameScope(decision, expected)) {
      insist(comment.created_at === comment.updated_at,
        "owner-decision-edited");
      relevant.push({ comment, decision });
    }
  }
  // A second decision, including revoke/reject, invalidates the first. Owner
  // must explicitly issue a new unique adjudication; no "last comment wins".
  insist(relevant.length === 1 && relevant[0].comment.id === commentId &&
    relevant[0].decision.decision === "APPROVE", "owner-decision-conflicting-or-revoked");
  const decision = relevant[0].decision;
  insist(validatedCi?.onlyGrowthReviewStepFailed === true &&
    decision.ciRunId === validatedCi.runId && decision.ciRunAttempt === validatedCi.runAttempt,
  "owner-decision-ci-attempt-mismatch");
  insist(decision.baseTotalGzip9Bytes === measurement.baseTotalGzip9Bytes &&
    decision.headTotalGzip9Bytes === measurement.headTotalGzip9Bytes &&
    decision.growthBytes === measurement.growthBytes &&
    decision.indexPreloadGrowthBytes === measurement.entries["index.html"].preloadGrowthBytes &&
    decision.indexClosureGrowthBytes === measurement.entries["index.html"].staticClosureGrowthBytes &&
    decision.settingsPreloadGrowthBytes === measurement.entries["settings.html"].preloadGrowthBytes &&
    decision.settingsClosureGrowthBytes === measurement.entries["settings.html"].staticClosureGrowthBytes,
  "approved-measurement-mismatch");
  insist(measurement.headSha === expected.headSha && measurement.baseSha === expected.baseSha &&
    measurement.maxGrowthWithoutReviewBytes === REVIEW_GROWTH_BYTES &&
    measurement.reviewRequired === true &&
    measurement.growthBytes === measurement.headTotalGzip9Bytes - measurement.baseTotalGzip9Bytes,
  "actual-measurement-or-review-trigger-invalid");
  return Object.freeze({
    kind: "APPROVED_PERFORMANCE_ONLY",
    repository: expected.repository,
    repositoryId: expected.repositoryId,
    prNumber: expected.prNumber,
    headSha: expected.headSha,
    baseSha: expected.baseSha,
    approvalCommentId: commentId,
    authenticatedOwnerId: repository.owner.id,
    growthBytes: measurement.growthBytes,
    ciRunId: validatedCi.runId,
    ciRunAttempt: validatedCi.runAttempt,
    thresholdBytes: REVIEW_GROWTH_BYTES,
    otherCiChecksWaived: false,
    historicalCiReclassified: false,
  });
}

/**
 * An owner exception may adjudicate ONLY a failed performance-review step.
 * An independent trusted runner re-reads the exact Actions run and every
 * actual job/step: no other failure, missing security stage or skipped hard
 * budget may be laundered into a performance-only review result. This is not
 * a replacement for the distinct mandatory full CI check or merge policy.
 */
export function verifyExistingCi({ run, jobs }, expected, runId) {
  insist(natural(runId) && runId > 0 && run?.id === runId &&
    run.workflow_id === SOURCE_CI_WORKFLOW_ID &&
    run.path === ".github/workflows/ci.yml" &&
    run.event === "pull_request" &&
    run.head_sha === expected.headSha &&
    run.repository?.id === expected.repositoryId && run.repository.full_name === expected.repository &&
    run.head_repository?.id === expected.repositoryId && run.head_repository.full_name === expected.repository &&
    run.status === "completed" && run.conclusion === "failure" &&
    natural(run.run_attempt) && run.run_attempt > 0 &&
    Array.isArray(run.pull_requests) &&
    run.pull_requests.filter((pr) => pr.number === expected.prNumber).length === 1 &&
    run.pull_requests.some((pr) => pr.number === expected.prNumber &&
      pr.head?.sha === expected.headSha && pr.base?.sha === expected.baseSha &&
      pr.head.repo?.id === expected.repositoryId && pr.base.repo?.id === expected.repositoryId),
  "ci-run-identity-or-status-invalid");
  insist(Array.isArray(jobs) && jobs.length === REQUIRED_CI_JOBS.length &&
    new Set(jobs.map((job) => job.name)).size === jobs.length &&
    new Set(jobs.map((job) => job.id)).size === jobs.length &&
    REQUIRED_CI_JOBS.every((name) => jobs.some((job) => job.name === name)),
  "ci-jobs-absent-or-duplicated");
  let frontendJobId, reviewStep;
  for (const job of jobs) {
    insist(natural(job.id) && job.id > 0 && job.run_id === runId &&
      job.run_attempt === run.run_attempt && job.head_sha === expected.headSha && job.status === "completed" &&
      (job.name === "frontend" ? job.conclusion === "failure" : job.conclusion === "success"),
    "ci-job-failure-or-incomplete");
    if (job.name !== "frontend") continue;
    insist(Array.isArray(job.steps) &&
      new Set(job.steps.map((step) => step.name)).size === job.steps.length,
    "ci-steps-invalid-or-duplicated");
    for (const name of REQUIRED_FRONTEND_STEPS) {
      insist(job.steps.some((step) => step.name === name && step.status === "completed" &&
        step.conclusion === "success"), `ci-security-or-functional-step-not-successful-${name}`);
    }
    const review = job.steps.filter((step) => step.name === REVIEW_STEP);
    insist(review.length === 1 && review[0].status === "completed" &&
      review[0].conclusion === "failure", "ci-growth-review-not-the-failed-step");
    insist(job.steps.every((step) => step.name === REVIEW_STEP ||
      !["failure", "cancelled", "timed_out", "action_required", "startup_failure"].includes(step.conclusion)),
    "ci-other-step-failed");
    frontendJobId = job.id;
    reviewStep = review[0];
  }
  return Object.freeze({ runId, runAttempt: run.run_attempt, frontendJobId, reviewStep, onlyGrowthReviewStepFailed: true });
}

/** Require the exact failed compare report, not merely a failed step name.
 * Read the authenticated job log within its server-reported step interval.
 * An independent rebuild must reproduce every reported comparison field.
 */
export function verifyCiReviewLog(log, step, measurement) {
  const start = Date.parse(step?.started_at), end = Date.parse(step?.completed_at);
  insist(Number.isFinite(start) && Number.isFinite(end) && end >= start,
    "ci-review-step-time-invalid");
  insist(typeof log === "string" && Buffer.byteLength(log) <= 16 * 1024 * 1024,
    "ci-review-log-invalid");
  const lines = log.split(/\r?\n/).map((line) => {
    const match = /^(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?Z) (.*)$/.exec(line);
    return match ? { at: Date.parse(match[1]), text: match[2] } : null;
  });
  const inStep = (line) => line && line.at >= start && line.at < end + 1000;
  const markers = lines.flatMap((line, i) => line?.text === "PERFORMANCE_GROWTH_REVIEW_REQUIRED" ? [i] : []);
  insist(markers.length === 1, "ci-growth-review-marker-missing-or-duplicate");
  const marker = markers[0];
  insist(inStep(lines[marker]) && inStep(lines[marker + 1]) &&
    lines[marker + 1].text === "##[error]Process completed with exit code 2.", "ci-growth-review-exit-mismatch");
  let first = marker - 1;
  while (first >= 0 && marker - first <= 64 && lines[first]?.text !== "{") first--;
  const reportLines = lines.slice(first, marker);
  insist(first >= 0 && marker - first <= 64 && reportLines.every(inStep) &&
    reportLines.at(-1)?.text === "}", "ci-review-report-absent");
  let report;
  try { report = JSON.parse(reportLines.map((line) => line.text).join("\n")); }
  catch { throw new Error("PERFORMANCE_REVIEW_DENIED:ci-review-report-malformed"); }
  insist(isDeepStrictEqual(report, measurement) && report.reviewRequired === true,
    "ci-review-report-independent-measurement-mismatch");
  return true;
}

/** Recalculate from actual gzip9 assets; never trust a candidate JSON report. */
export function measureTrustedBuilds({ baseWorktree, headWorktree, baseSha, headSha }) {
  insist(SHA.test(baseSha) && SHA.test(headSha) && baseSha !== headSha,
    "source-shas-invalid");
  const checkWorktree = (root, sha) => {
    const real = realpathSync(resolve(root));
    insist(lstatSync(real).isDirectory(), "build-worktree-invalid");
    const actual = execFileSync("git", ["-C", real, "rev-parse", "HEAD"], {
      encoding: "utf8", timeout: 5000,
    }).trim();
    insist(actual === sha, "build-checkout-sha-mismatch");
    const modified = execFileSync("git", ["-C", real, "status", "--porcelain=v1", "--untracked-files=no"], {
      encoding: "utf8", timeout: 5000,
    });
    insist(modified.trim() === "", "build-checkout-modified");
    const dist = realpathSync(join(real, "dist"));
    insist(dist.startsWith(real + sep) &&
      relative(real, dist) === "dist" &&
      !lstatSync(join(real, "dist")).isSymbolicLink(),
    "build-dist-redirected");
    // The historical comparison is intentionally unchanged. Reject files
    // that would escape its flat emitted-JS scope, symlink reads or special
    // files before the privileged process ever reads artifact contents.
    let files = 0, bytes = 0;
    const walk = (dir) => {
      for (const name of readdirSync(dir)) {
        const path = join(dir, name), stat = lstatSync(path);
        insist(!stat.isSymbolicLink() && (stat.isFile() || stat.isDirectory()), "build-dist-unsafe-entry");
        insist(++files <= 4096, "build-dist-entry-limit");
        if (stat.isDirectory()) { walk(path); continue; }
        bytes += stat.size;
        insist(bytes <= 512 * 1024 * 1024, "build-dist-byte-limit");
        if (/\.js$/i.test(name)) insist(dir === join(dist, "assets") && name.endsWith(".js"), "build-js-outside-audited-scope");
      }
    };
    walk(dist);
    return dist;
  };
  insist(realpathSync(resolve(baseWorktree)) !== realpathSync(resolve(headWorktree)),
    "build-worktrees-not-isolated");
  const base = snapshot(checkWorktree(baseWorktree, baseSha), { sourceSha: baseSha });
  const head = snapshot(checkWorktree(headWorktree, headSha), { sourceSha: headSha });
  insist(head.totalJsGzip9Bytes <= ABSOLUTE_TOTAL_LIMIT &&
    head.namedStartupGzip9Bytes <= NAMED_STARTUP_LIMIT,
  "absolute-size-limit-failed");
  return compare(base, head, REVIEW_GROWTH_BYTES);
}

/** Fail if the candidate changed the CI workflow contract being attested. */
export function verifyTrustedSourceCiWorkflow(headWorktree, headSha) {
  insist(SHA.test(headSha), "ci-source-sha-invalid");
  const actual = execFileSync("git", ["-C", resolve(headWorktree),
    "rev-parse", `${headSha}:.github/workflows/ci.yml`], {
    encoding: "utf8", timeout: 5000,
  }).trim();
  verifyTrustedWorkflowBlob(actual);
  const comparison = execFileSync("git", ["-C", resolve(headWorktree),
    "rev-parse", `${headSha}:scripts/emitted-js-budget.mjs`], { encoding: "utf8", timeout: 5000 }).trim();
  insist(comparison === SOURCE_COMPARE_BLOB, "ci-comparison-contract-not-trusted");
  return actual;
}

export function verifyTrustedWorkflowBlob(blob) {
  insist(blob === SOURCE_CI_WORKFLOW_BLOB, "ci-workflow-contract-not-trusted");
  return true;
}

export async function fetchReviewFacts(api, expected) {
  insist(REPO.test(expected.repository) && natural(expected.prNumber) &&
    expected.prNumber > 0, "api-identity-invalid");
  const scope = `/repos/${expected.repository}`;
  const repository = await api(scope);
  const pull = await api(`${scope}/pulls/${expected.prNumber}`);
  const comments = [];
  for (let page = 1; page <= 6; page++) {
    const rows = await api(`${scope}/issues/${expected.prNumber}/comments?per_page=100&page=${page}`);
    insist(Array.isArray(rows) && rows.length <= 100, "owner-comments-invalid");
    comments.push(...rows);
    insist(comments.length <= MAX_COMMENTS, "owner-comments-over-capacity");
    if (rows.length < 100) return { repository, pull, comments };
  }
  throw new Error("PERFORMANCE_REVIEW_DENIED:owner-comments-pagination-incomplete");
}

export async function fetchExistingCi(api, expected, runId) {
  insist(REPO.test(expected.repository) && natural(runId) && runId > 0,
    "ci-api-input-invalid");
  const scope = `/repos/${expected.repository}/actions/runs/${runId}`;
  const run = await api(scope);
  insist(run?.id === runId && natural(run.run_attempt) && run.run_attempt > 0, "ci-api-attempt-invalid");
  const jobs = [];
  for (let page = 1; page <= 3; page++) {
    const response = await api(`${scope}/attempts/${run.run_attempt}/jobs?per_page=100&page=${page}`);
    insist(Array.isArray(response?.jobs) && response.jobs.length <= 100 &&
      natural(response.total_count) && response.total_count <= 200,
    "ci-jobs-api-invalid");
    jobs.push(...response.jobs);
    if (jobs.length === response.total_count) {
      const current = await api(scope);
      insist(current.id === run.id && current.run_attempt === run.run_attempt &&
        current.status === run.status && current.conclusion === run.conclusion, "ci-run-changed-during-read");
      return { run, jobs };
    }
    insist(jobs.length < response.total_count, "ci-jobs-pagination-invalid");
  }
  throw new Error("PERFORMANCE_REVIEW_DENIED:ci-jobs-incomplete");
}

export function githubReadOnlyApi(token, fetchImpl = fetch) {
  return async (path) => {
    insist(/^\/repos\/[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+(?:\/(?:pulls\/[1-9]\d*|issues\/[1-9]\d*\/comments\?per_page=100&page=[1-6]|actions\/runs\/[1-9]\d*(?:\/attempts\/[1-9]\d*\/jobs\?per_page=100&page=[1-3])?))?$/.test(path),
      "api-path-not-allowlisted");
    const response = await fetchImpl(`https://api.github.com${path}`, {
      method: "GET",
      redirect: "error",
      signal: AbortSignal.timeout(15_000),
      headers: {
        Accept: "application/vnd.github+json",
        "X-GitHub-Api-Version": "2022-11-28",
        "User-Agent": "clack-trusted-performance-governance",
        ...(token ? { Authorization: `Bearer ${token}` } : {}),
      },
    });
    insist(response.ok, `github-read-failed-${response.status}`);
    return response.json();
  };
}

/** GitHub's authenticated log endpoint redirects to a short-lived signed
 * Actions result blob. Never send the GitHub token to that blob or follow
 * an arbitrary redirect. Unknown storage origins fail closed. */
export async function fetchCiJobLog(token, repository, jobId, fetchImpl = fetch) {
  insist(REPO.test(repository) && natural(jobId) && jobId > 0, "ci-log-identity-invalid");
  const response = await fetchImpl(`https://api.github.com/repos/${repository}/actions/jobs/${jobId}/logs`, {
    method: "GET", redirect: "manual", signal: AbortSignal.timeout(15000),
    headers: { "X-GitHub-Api-Version": "2022-11-28", ...(token ? { Authorization: `Bearer ${token}` } : {}) },
  });
  insist(response.status === 302, "ci-log-redirect-required");
  let target;
  try { target = new URL(response.headers.get("location")); } catch { throw new Error("PERFORMANCE_REVIEW_DENIED:ci-log-location-invalid"); }
  insist(target.protocol === "https:" && !target.username && !target.password && !target.port && !target.hash &&
    /^productionresults[a-z0-9]+\.blob\.core\.windows\.net$/.test(target.hostname), "ci-log-location-untrusted");
  const log = await fetchImpl(target.href, { method: "GET", redirect: "error", signal: AbortSignal.timeout(30000) });
  insist(log.ok && log.body, "ci-log-download-failed");
  const chunks = []; let bytes = 0;
  for await (const chunk of log.body) {
    bytes += chunk.length;
    insist(bytes <= 16 * 1024 * 1024, "ci-log-size-limit");
    chunks.push(Buffer.from(chunk));
  }
  return new TextDecoder("utf-8", { fatal: true }).decode(Buffer.concat(chunks));
}

function options(argv) {
  insist(argv.length % 2 === 0, "cli-flags-invalid");
  const flags = Object.create(null);
  for (let i = 0; i < argv.length; i += 2) {
    insist(/^--[a-z-]+$/.test(argv[i]) && !Object.hasOwn(flags, argv[i]), "cli-duplicate-or-unknown");
    flags[argv[i]] = argv[i + 1];
  }
  insist(Object.keys(flags).sort().join() === [
    "--base-sha", "--base-worktree", "--comment-id", "--head-sha",
    "--head-worktree", "--pr", "--repo", "--repo-id", "--ci-run-id",
  ].sort().join(), "cli-required-flags");
  return flags;
}

async function main() {
  const flags = options(process.argv.slice(2));
  const expected = {
    repository: flags["--repo"],
    repositoryId: Number(flags["--repo-id"]),
    prNumber: Number(flags["--pr"]),
    headSha: flags["--head-sha"],
    baseSha: flags["--base-sha"],
  };
  const measurement = measureTrustedBuilds({
    baseWorktree: flags["--base-worktree"],
    headWorktree: flags["--head-worktree"],
    baseSha: expected.baseSha,
    headSha: expected.headSha,
  });
  verifyTrustedSourceCiWorkflow(flags["--head-worktree"], expected.headSha);
  const facts = await fetchReviewFacts(githubReadOnlyApi(process.env.GITHUB_TOKEN), expected);
  const ci = await fetchExistingCi(
    githubReadOnlyApi(process.env.GITHUB_TOKEN), expected, Number(flags["--ci-run-id"]),
  );
  const validatedCi = verifyExistingCi(ci, expected, Number(flags["--ci-run-id"]));
  const log = await fetchCiJobLog(process.env.GITHUB_TOKEN, expected.repository, validatedCi.frontendJobId);
  verifyCiReviewLog(log, validatedCi.reviewStep, measurement);
  // Fail closed on a moving PR, owner feed or CI attempt. This is still only
  // an observation, never an atomic merge authorization.
  const currentFacts = await fetchReviewFacts(githubReadOnlyApi(process.env.GITHUB_TOKEN), expected);
  insist(isDeepStrictEqual(facts, currentFacts), "owner-or-pr-facts-changed-during-review");
  const currentCi = await fetchExistingCi(githubReadOnlyApi(process.env.GITHUB_TOKEN), expected, Number(flags["--ci-run-id"]));
  insist(isDeepStrictEqual(ci, currentCi), "ci-facts-changed-during-review");
  const result = verifyOwnerReview({
    facts: currentFacts, expected, commentId: Number(flags["--comment-id"]), measurement, validatedCi,
  });
  console.log(JSON.stringify({ ...result, validatedHistoricalCi: validatedCi }, null, 2));
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  main().catch((error) => {
    console.error(error instanceof Error ? error.message : "PERFORMANCE_REVIEW_DENIED");
    process.exitCode = 1;
  });
}
