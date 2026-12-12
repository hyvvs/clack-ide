/**
 * Read-only, source-bound performance-review adjudicator. This file must run
 * from a separately trusted governance checkout, NEVER from the PR under
 * review. It does not publish CI statuses, relax hard size limits, or grant
 * permission to skip functional/security jobs.
 */
import { createHash } from "node:crypto";
import { execFileSync } from "node:child_process";
import { lstatSync, realpathSync } from "node:fs";
import { resolve, join, relative, sep } from "node:path";
import { pathToFileURL } from "node:url";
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
    insist(/^(0|[1-9][0-9]*)$/.test(record[field]), `approval-number-${field}`);
    record[field] = Number(record[field]);
    insist(natural(record[field]), `approval-number-out-of-range-${field}`);
  }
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
export function verifyOwnerReview({ facts, commentId, expected, measurement }) {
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
    run.status === "completed" && run.conclusion === "failure" &&
    natural(run.run_attempt) && run.run_attempt > 0 &&
    Array.isArray(run.pull_requests) &&
    run.pull_requests.some((pr) => pr.number === expected.prNumber),
  "ci-run-identity-or-status-invalid");
  insist(Array.isArray(jobs) && jobs.length === REQUIRED_CI_JOBS.length &&
    new Set(jobs.map((job) => job.name)).size === jobs.length &&
    REQUIRED_CI_JOBS.every((name) => jobs.some((job) => job.name === name)),
  "ci-jobs-absent-or-duplicated");
  for (const job of jobs) {
    insist(job.status === "completed" &&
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
  }
  return Object.freeze({ runId, runAttempt: run.run_attempt, onlyGrowthReviewStepFailed: true });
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
  const jobs = [];
  for (let page = 1; page <= 3; page++) {
    const response = await api(`${scope}/jobs?per_page=100&page=${page}`);
    insist(Array.isArray(response?.jobs) && response.jobs.length <= 100 &&
      natural(response.total_count) && response.total_count <= 200,
    "ci-jobs-api-invalid");
    jobs.push(...response.jobs);
    if (jobs.length === response.total_count) return { run, jobs };
    insist(jobs.length < response.total_count, "ci-jobs-pagination-invalid");
  }
  throw new Error("PERFORMANCE_REVIEW_DENIED:ci-jobs-incomplete");
}

export function githubReadOnlyApi(token, fetchImpl = fetch) {
  return async (path) => {
    insist(/^\/repos\/[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+(?:\/(?:pulls\/[1-9]\d*|issues\/[1-9]\d*\/comments\?per_page=100&page=[1-6]|actions\/runs\/[1-9]\d*(?:\/jobs\?per_page=100&page=[1-3])?))?$/.test(path),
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
  const result = verifyOwnerReview({
    facts, expected, commentId: Number(flags["--comment-id"]), measurement,
  });
  console.log(JSON.stringify({ ...result, validatedHistoricalCi: validatedCi }, null, 2));
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  main().catch((error) => {
    console.error(error instanceof Error ? error.message : "PERFORMANCE_REVIEW_DENIED");
    process.exitCode = 1;
  });
}
