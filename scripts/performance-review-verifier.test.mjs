import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import {
  LEGACY_APPROVAL,
  SOURCE_CI_WORKFLOW_BLOB,
  fetchExistingCi,
  fetchCiJobLog,
  fetchReviewFacts,
  githubReadOnlyApi,
  measureTrustedBuilds,
  parseDecision,
  verifyExistingCi,
  verifyCiReviewLog,
  verifyOwnerReview,
  verifyTrustedSourceCiWorkflow,
  verifyTrustedWorkflowBlob,
} from "./performance-review-verifier.mjs";

const legacyBody = Buffer.from(readFileSync(
  new URL("./fixtures/performance-review-owner-comment-7650033228.b64", import.meta.url),
  "utf8",
).trim(), "base64").toString("utf8");
const authenticatedCi = JSON.parse(readFileSync(
  new URL("./fixtures/performance-review-ci-run-48958943260-attempt-1.json", import.meta.url),
  "utf8",
));
const ciLog = readFileSync(new URL("./fixtures/performance-review-ci-48958943260-review-step.txt", import.meta.url), "utf8");
const expected = {
  repository: LEGACY_APPROVAL.repository,
  repositoryId: LEGACY_APPROVAL.repositoryId,
  prNumber: LEGACY_APPROVAL.prNumber,
  headSha: LEGACY_APPROVAL.headSha,
  baseSha: LEGACY_APPROVAL.baseSha,
};
const owner = { login: "hyvvs", id: 212426867, type: "User" };
const ownerComment = (overrides = {}) => ({
  id: 7650033228,
  user: owner,
  author_association: "OWNER",
  body: legacyBody,
  created_at: "2026-12-12T10:34:57Z",
  updated_at: "2026-12-12T10:34:57Z",
  ...overrides,
});
const facts = () => ({
  repository: {
    id: expected.repositoryId,
    full_name: expected.repository,
    owner,
  },
  pull: {
    number: expected.prNumber,
    state: "open",
    head: { sha: expected.headSha, repo: { id: expected.repositoryId, full_name: expected.repository } },
    base: {
      sha: expected.baseSha,
      repo: { id: expected.repositoryId, full_name: expected.repository },
    },
  },
  comments: [ownerComment()],
});
const measurement = () => ({
  baseSha: expected.baseSha,
  headSha: expected.headSha,
  baseTotalGzip9Bytes: 1891005,
  headTotalGzip9Bytes: 1901202,
  growthBytes: 10197,
  maxGrowthWithoutReviewBytes: 10000,
  growthReviewRequired: true,
  eagerReviewRequired: false,
  reviewRequired: true,
  entries: {
    "index.html": { baselinePreloadGzip9Bytes: 837820, headPreloadGzip9Bytes: 846700, preloadGrowthBytes: 8880, baselineStaticClosureGzip9Bytes: 837820, headStaticClosureGzip9Bytes: 846700, staticClosureGrowthBytes: 8880 },
    "settings.html": { baselinePreloadGzip9Bytes: 476309, headPreloadGzip9Bytes: 478831, preloadGrowthBytes: 2522, baselineStaticClosureGzip9Bytes: 476309, headStaticClosureGzip9Bytes: 478831, staticClosureGrowthBytes: 2522 },
  },
});
const input = () => ({
  facts: facts(),
  expected: { ...expected },
  measurement: measurement(),
  commentId: 7650033228,
  validatedCi: verifyExistingCi(authenticatedCi, expected, 48958943260),
});

test("the pinned authentic owner approval is performance-only and not a CI waiver", () => {
  const result = verifyOwnerReview(input());
  assert.equal(result.kind, "APPROVED_PERFORMANCE_ONLY");
  assert.equal(result.growthBytes, 10197);
  assert.equal(result.otherCiChecksWaived, false);
  assert.equal(result.historicalCiReclassified, false);
  assert.equal(result.authenticatedOwnerId, owner.id);
});

test("the actual pinned source CI has only the performance-review check failed", () => {
  const result = verifyExistingCi(authenticatedCi, expected, 48958943260);
  assert.equal(result.onlyGrowthReviewStepFailed, true);
  assert.equal(result.runAttempt, 1);
  assert.equal(result.frontendJobId, 150583399809);
  assert.equal(verifyCiReviewLog(ciLog, result.reviewStep, measurement()), true);
});

test("review log requires the exact measured report, step interval and exit reason", () => {
  const { reviewStep } = verifyExistingCi(authenticatedCi, expected, 48958943260);
  for (const log of [
    ciLog.replace("exit code 2", "exit code 1"),
    ciLog.replace("PERFORMANCE_GROWTH_REVIEW_REQUIRED", "unrelated failure"),
    ciLog + ciLog,
    ciLog.replace('"growthBytes": 10197', '"growthBytes": 10198'),
    ciLog.replaceAll("2026-12-12", "2026-12-11"),
  ]) assert.throws(() => verifyCiReviewLog(log, reviewStep, measurement()), /PERFORMANCE_REVIEW_DENIED/);
  assert.throws(() => verifyCiReviewLog(ciLog, reviewStep, { ...measurement(), growthBytes: 10198 }), /PERFORMANCE_REVIEW_DENIED/);
});

test("job log redirect is constrained and never receives the GitHub credential", async () => {
  const calls = [];
  const fetcher = async (url, opts) => {
    calls.push({ url, opts });
    return calls.length === 1
      ? { status: 302, headers: { get: () => "https://productionresultssa5.blob.core.windows.net/test?fixture=1" } }
      : { ok: true, body: [Buffer.from(ciLog)] };
  };
  assert.equal(await fetchCiJobLog("fixture-token", expected.repository, 150583399809, fetcher), ciLog);
  assert.equal(calls[0].opts.headers.Authorization, "Bearer fixture-token");
  assert.equal(calls[1].opts.headers, undefined);
  assert.equal(calls[1].opts.redirect, "error");
  for (const url of ["https://evil.example/log", "https://productionresultssa5.blob.core.windows.net.evil.example/log", "http://productionresultssa5.blob.core.windows.net/log"]) {
    await assert.rejects(fetchCiJobLog("fixture-token", expected.repository, 150583399809, async () => ({
      status: 302, headers: { get: () => url },
    })), /PERFORMANCE_REVIEW_DENIED/);
  }
});

test("trusted source CI's exact workflow blob is immutable and not a candidate-provided bypass", () => {
  assert.equal(verifyTrustedWorkflowBlob(SOURCE_CI_WORKFLOW_BLOB), true);
  for (const value of ["", "a".repeat(40), null, undefined, "6c7e2f8f21f13efe35f0b99be8f7e1deac63c657"]) {
    assert.throws(() => verifyTrustedWorkflowBlob(value), /PERFORMANCE_REVIEW_DENIED/);
  }
  assert.throws(() => verifyTrustedSourceCiWorkflow(".", "not-a-sha"),
    /PERFORMANCE_REVIEW_DENIED/);
});

test("CI provenance, exact attempt, mandatory audit/tests and other jobs fail closed", () => {
  const mutations = [
    (x) => { x.run.workflow_id = 1; },
    (x) => { x.run.id = 1; },
    (x) => { x.run.event = "workflow_dispatch"; },
    (x) => { x.run.path = ".github/workflows/evil.yml"; },
    (x) => { x.run.head_sha = "a".repeat(40); },
    (x) => { x.run.conclusion = "success"; },
    (x) => { x.run.status = "in_progress"; },
    (x) => { x.run.run_attempt = 0; },
    (x) => { x.run.pull_requests = []; },
    (x) => { x.run.pull_requests[0].number = 123; },
    (x) => { x.run.pull_requests[0].base.sha = "a".repeat(40); },
    (x) => { x.run.repository.id++; },
    (x) => { x.run.head_repository.id++; },
    (x) => { x.jobs[0].run_attempt++; },
    (x) => { x.jobs[0].run_id++; },
    (x) => { x.jobs[0].head_sha = "b".repeat(40); },
    (x) => { x.jobs[0].id = x.jobs[1].id; },
    (x) => { x.jobs.pop(); },
    (x) => { x.jobs.push(structuredClone(x.jobs[0])); },
    (x) => { x.jobs.find((j) => j.name === "rust").conclusion = "failure"; },
    (x) => { x.jobs.find((j) => j.name === "coverage").conclusion = "skipped"; },
    (x) => { x.jobs.find((j) => j.name === "frontend").conclusion = "success"; },
    (x) => { const job = x.jobs.find((j) => j.name === "frontend");
      job.steps = job.steps.filter((step) => step.name !== "Test"); },
    (x) => { x.jobs.find((j) => j.name === "frontend").steps.push(
      structuredClone(x.jobs.find((j) => j.name === "frontend").steps[0])); },
    (x) => { x.jobs.find((j) => j.name === "frontend").steps.find(
      (s) => s.name === "Production dependency security audit (blocking)").conclusion = "skipped"; },
    (x) => { x.jobs.find((j) => j.name === "frontend").steps.find(
      (s) => s.name === "Type-check").conclusion = "failure"; },
    (x) => { x.jobs.find((j) => j.name === "frontend").steps.find(
      (s) => s.name === "Test").conclusion = "cancelled"; },
    (x) => { x.jobs.find((j) => j.name === "frontend").steps.find(
      (s) => s.name === "Build frontend").conclusion = "skipped"; },
    (x) => { x.jobs.find((j) => j.name === "frontend").steps.find(
      (s) => s.name === "Size budget").conclusion = "failure"; },
    (x) => { x.jobs.find((j) => j.name === "frontend").steps.find(
      (s) => s.name === "Compare emitted gzip9 growth to exact PR base").conclusion = "success"; },
  ];
  for (const [index, mutate] of mutations.entries()) {
    const changed = structuredClone(authenticatedCi);
    mutate(changed);
    assert.throws(() => verifyExistingCi(changed, expected, 48958943260),
      /PERFORMANCE_REVIEW_DENIED/, `mutation ${index}`);
  }
});

test("read-only CI run API requires complete, bounded job enumeration", async () => {
  const api = async (path) => path.includes("/jobs?")
    ? { total_count: 10, jobs: authenticatedCi.jobs }
    : authenticatedCi.run;
  const result = await fetchExistingCi(api, expected, 48958943260);
  assert.equal(result.jobs.length, 10);
  await assert.rejects(fetchExistingCi(async (path) => path.includes("/jobs?")
    ? { total_count: 11, jobs: [] } : authenticatedCi.run, expected, 48958943260),
  /PERFORMANCE_REVIEW_DENIED/);
});

test("denies absent, duplicate, non-owner, edited or revoked authenticated owner comments", () => {
  const mutations = [
    (x) => { x.facts.comments = []; },
    (x) => { x.facts.comments.push(ownerComment()); },
    (x) => { x.facts.comments[0].user = { login: "attacker", id: 100, type: "User" }; },
    (x) => { x.facts.comments[0].author_association = "COLLABORATOR"; },
    (x) => { x.facts.comments[0].user = { ...owner, type: "Bot" }; },
    (x) => { x.facts.comments[0].user = { ...owner, id: 212426868 }; },
    (x) => { x.facts.comments[0].updated_at = "2026-12-12T10:35:57Z"; },
    (x) => { x.facts.comments[0].body += "\nLater unauthorized edit"; },
    (x) => { x.facts.comments[0].body = "REVOKE"; },
    (x) => { x.commentId = 7650033229; },
    (x) => { x.validatedCi = { ...x.validatedCi, runAttempt: 2 }; },
    (x) => { x.validatedCi = { ...x.validatedCi, runId: 123 }; },
    (x) => { x.facts.comments[0].id = 7650033229; },
    (x) => { x.facts.comments[0].id = NaN; },
    (x) => { x.facts.comments = Array.from({ length: 501 }, (_, i) => ownerComment({ id: 1 + i })); },
    (x) => { x.facts.comments.push(ownerComment({ id: 7650033229, body: canonical("REVOKE") })); },
    (x) => { x.facts.comments.push(ownerComment({ id: 7650033229, body: canonical("APPROVE") })); },
  ];
  for (const [index, mutate] of mutations.entries()) {
    const data = input();
    mutate(data);
    assert.throws(() => verifyOwnerReview(data), /PERFORMANCE_REVIEW_DENIED/, `mutation ${index}`);
  }
});

test("denies repository identity, live PR head/base, state and measured totals or graph substitutions", () => {
  const mutations = [
    (x) => { x.facts.repository.id++; },
    (x) => { x.facts.repository.full_name = "evil/clack-ide"; },
    (x) => { x.facts.repository.owner = { ...owner, id: 300 }; },
    (x) => { x.facts.pull.number++; },
    (x) => { x.facts.pull.state = "closed"; },
    (x) => { x.facts.pull.head.sha = "a".repeat(40); },
    (x) => { x.facts.pull.base.sha = "a".repeat(40); },
    (x) => { x.facts.pull.base.repo.id++; },
    (x) => { x.facts.pull.base.repo.full_name = "evil/clack-ide"; },
    (x) => { x.expected.prNumber++; },
    (x) => { x.expected.headSha = "a".repeat(40); },
    (x) => { x.expected.baseSha = "a".repeat(40); },
    (x) => { x.measurement.baseSha = "a".repeat(40); },
    (x) => { x.measurement.headSha = "a".repeat(40); },
    (x) => { x.measurement.baseTotalGzip9Bytes++; },
    (x) => { x.measurement.headTotalGzip9Bytes++; },
    (x) => { x.measurement.growthBytes++; },
    (x) => { x.measurement.maxGrowthWithoutReviewBytes = 20000; },
    (x) => { x.measurement.reviewRequired = false; },
    (x) => { x.measurement.entries["index.html"].preloadGrowthBytes++; },
    (x) => { x.measurement.entries["index.html"].staticClosureGrowthBytes++; },
    (x) => { x.measurement.entries["settings.html"].preloadGrowthBytes++; },
    (x) => { x.measurement.entries["settings.html"].staticClosureGrowthBytes++; },
  ];
  for (const [index, mutate] of mutations.entries()) {
    const data = input();
    mutate(data);
    assert.throws(() => verifyOwnerReview(data), /PERFORMANCE_REVIEW_DENIED/, `mutation ${index}`);
  }
});

function canonical(decision = "APPROVE", overrides = {}) {
  const options = {
    repository: expected.repository,
    repositoryId: expected.repositoryId,
    prNumber: expected.prNumber,
    headSha: expected.headSha,
    baseSha: expected.baseSha,
    ciRunId: 48958943260,
    ciRunAttempt: 1,
    baseTotalGzip9Bytes: 1891005,
    headTotalGzip9Bytes: 1901202,
    growthBytes: 10197,
    indexPreloadGrowthBytes: 8880,
    indexClosureGrowthBytes: 8880,
    settingsPreloadGrowthBytes: 2522,
    settingsClosureGrowthBytes: 2522,
    ...overrides,
  };
  return "CLACK-PERFORMANCE-REVIEW-V1\n" +
    `decision: ${decision}\n` +
    Object.entries(options).map(([k, v]) => `${k}: ${v}\n`).join("");
}

test("canonical signed-by-GitHub owner review accepts a unique exact decision", () => {
  const data = input();
  data.facts.comments = [ownerComment({ id: 800, body: canonical() })];
  data.commentId = 800;
  assert.equal(verifyOwnerReview(data).kind, "APPROVED_PERFORMANCE_ONLY");
});

test("canonical parser denies malformed, contradictory, missing and forged performance grants", () => {
  for (const body of [
    "CLACK-PERFORMANCE-REVIEW-V1\n",
    canonical("REJECT"),
    canonical("APPROVE").replace("decision: APPROVE", "decision: MAYBE"),
    canonical().replace("growthBytes: 10197\n", ""),
    canonical() + "growthBytes: 10197\n",
    canonical() + "unexpected: 1\n",
    canonical().replace("growthBytes: 10197", "growthBytes: -197"),
    canonical().replace("growthBytes: 10197", "growthBytes: NaN"),
    canonical().replace("headSha: ", "headSha: 0"),
  ]) {
    const data = input();
    data.facts.comments = [ownerComment({ id: 800, body })];
    data.commentId = 800;
    assert.throws(() => verifyOwnerReview(data), /PERFORMANCE_REVIEW_DENIED/);
  }
  assert.equal(parseDecision("ordinary discussion"), null);
  const mismatched = input();
  mismatched.facts.comments = [ownerComment({
    id: 800, body: canonical("APPROVE", { repository: "other/clack-ide" }),
  })];
  mismatched.commentId = 800;
  assert.throws(() => verifyOwnerReview(mismatched), /PERFORMANCE_REVIEW_DENIED/);
});

test("API pagination reads all owner comments and denies unbounded/invalid feeds", async () => {
  let page2 = false;
  const api = async (path) => {
    if (path.endsWith(`/pulls/${expected.prNumber}`)) return facts().pull;
    if (path.endsWith(`/comments?per_page=100&page=1`)) return Array.from({ length: 100 }, (_, i) => ({ id: i + 1 }));
    if (path.endsWith(`/comments?per_page=100&page=2`)) { page2 = true; return [ownerComment()]; }
    return facts().repository;
  };
  const received = await fetchReviewFacts(api, expected);
  assert.equal(received.comments.length, 101);
  assert.equal(page2, true);
  await assert.rejects(fetchReviewFacts(async (path) =>
    path.includes("comments?") ? "not an array" : facts().repository, expected),
  /PERFORMANCE_REVIEW_DENIED/);
});

test("GitHub API client uses only github.com GET and refuses redirect, unauthorized status or unsafe paths", async () => {
  const seen = [];
  const api = githubReadOnlyApi("read-only-fixture-token", async (url, opts) => {
    seen.push({ url, opts });
    return { ok: true, json: async () => ({ ok: true }) };
  });
  assert.deepEqual(await api("/repos/hyvvs/clack-ide/pulls/46"), { ok: true });
  assert.equal(seen[0].opts.method, "GET");
  assert.equal(seen[0].opts.redirect, "error");
  assert.equal(seen[0].opts.headers.Authorization, "Bearer read-only-fixture-token");
  for (const path of [
    "https://evil.example/repos/hyvvs/clack-ide",
    "/repos/hyvvs/clack-ide/../admin",
    "/repos/hyvvs/clack-ide/hooks",
    "/repos/hyvvs/clack-ide/issues/46/comments?per_page=999&page=1",
    "/repos/hyvvs/clack-ide/issues/46/comments?per_page=100&page=7",
  ]) {
    await assert.rejects(api(path), /PERFORMANCE_REVIEW_DENIED/);
  }
  await assert.rejects(githubReadOnlyApi(undefined, async () => ({ ok: false, status: 403 }))
    ("/repos/hyvvs/clack-ide"), /PERFORMANCE_REVIEW_DENIED/);
});

test("independent gzip9 remeasurement uses exact clean Git commits, actual assets and hard limits", () => {
  const root = mkdtempSync(join(tmpdir(), "clack-performance-governance-"));
  try {
    const repos = [join(root, "base"), join(root, "head")];
    const [baseWorktree, headWorktree] = repos;
    const shas = [];
    for (const [index, repo] of repos.entries()) {
      mkdirSync(repo);
      const git = (...args) => execFileSync("git", ["-C", repo, ...args], { encoding: "utf8" }).trim();
      git("init", "--quiet");
      git("config", "user.name", "Governance test");
      git("config", "user.email", "test@example.invalid");
      writeFileSync(join(repo, "source.txt"), `source-${index}`);
      git("add", "source.txt");
      git("commit", "--quiet", "-m", `fixture-${index}`);
      shas.push(git("rev-parse", "HEAD"));
      mkdirSync(join(repo, "dist", "assets"), { recursive: true });
      writeFileSync(join(repo, "dist", "index.html"), '<script type="module" src="/assets/main-test.js"></script>');
      writeFileSync(join(repo, "dist", "settings.html"), '<script type="module" src="/assets/settings-test.js"></script>');
      const bytes = Array.from({ length: 800 }, (_, i) =>
        createHash("sha256").update(`fixture-${index}-${i}`).digest("hex")).join("");
      writeFileSync(join(repo, "dist", "assets", "main-test.js"),
        `export const fixture = '${index ? bytes : "small"}';`);
      writeFileSync(join(repo, "dist", "assets", "settings-test.js"), "export const s = 'x';");
    }
    const options = {
      baseWorktree, headWorktree, baseSha: shas[0], headSha: shas[1],
    };
    const result = measureTrustedBuilds(options);
    assert.equal(result.baseSha, shas[0]);
    assert.equal(result.headSha, shas[1]);
    assert.ok(result.growthBytes > 10000, "fixture triggers real gzip9 review");
    assert.equal(result.reviewRequired, true);
    assert.throws(() => measureTrustedBuilds({ ...options, headSha: shas[0] }),
      /PERFORMANCE_REVIEW_DENIED/);
    writeFileSync(join(headWorktree, "dist", "outside.js"), "export const outside = 1;");
    assert.throws(() => measureTrustedBuilds(options), /build-js-outside-audited-scope/);
    rmSync(join(headWorktree, "dist", "outside.js"));
    writeFileSync(join(headWorktree, "source.txt"), "tampered tracked source");
    assert.throws(() => measureTrustedBuilds(options), /PERFORMANCE_REVIEW_DENIED/);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});
