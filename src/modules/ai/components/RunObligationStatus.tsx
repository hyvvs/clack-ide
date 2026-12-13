import type { UIMessage } from "ai";
import { useEffect, useMemo, useState } from "react";
import { native } from "../lib/native";
import { loadMissionCompletion, type MissionCompletionReview } from "../lib/missionCompletion";
import { confirmMissionDecision, type MissionDecisionReview } from "../lib/missionDecisions";
import {
  inspectRunObligations,
  type RunObligationReport,
} from "../lib/runObligations";
import type { SessionRun } from "../lib/sessions";
import { awaitSessionWrites, workspaceEnvironmentFromId } from "../lib/sessions";
import { useChatStore } from "../store/chatStore";
import { usePeerTaskStore } from "../store/peerTaskStore";
import { flushTodoPersistence, useTodosStore } from "../store/todoStore";

const EMPTY: never[] = [];

/** Reports evidence; it never marks a Todo complete or triggers inference. */
export function RunObligationStatus({
  sessionId,
  workspaceId,
  workspaceRoot,
  run,
  messages,
  continuation,
}: {
  sessionId: string;
  workspaceId: string | null;
  workspaceRoot?: string | null;
  run: SessionRun;
  messages: UIMessage[];
  continuation:
    | "continue"
    | "explicit-limit-extension"
    | "recover"
    | "new-instruction";
}) {
  const hydrate = useTodosStore((s) => s.hydrate);
  const hydrated = useTodosStore((s) => s.hydrated.has(sessionId) &&
    s.missionBySession[sessionId] === run.missionId);
  const todos = useTodosStore((s) => s.missionBySession[sessionId] === run.missionId
    ? s.bySession[sessionId] : undefined) ?? EMPTY;
  const peerTasks = usePeerTaskStore((s) => s.tasks);
  const terminalReview = useChatStore((s) => s.runtimeBySession[sessionId]?.completionReview);
  const nativeReviewRequired = run.state === "completed" && !!run.missionId;
  const decisionScope = `${sessionId}:${run.missionId ?? ""}:${run.executionGeneration ?? ""}`;
  const [decisionInteraction, setDecisionInteraction] = useState<{
    scope: string; pending: boolean; error?: string;
  } | null>(null);
  const [decisionRefresh, setDecisionRefresh] = useState(0);
  const [completion, setCompletion] = useState<{
    run: SessionRun; messages: UIMessage[]; todos: typeof todos;
    peerTasks: typeof peerTasks; terminalReview: typeof terminalReview;
    decisionRefresh: number;
    review: MissionCompletionReview | null;
  } | null>(null);
  useEffect(() => {
    if (!nativeReviewRequired) return;
    let active = true;
    let sequence = 0;
    const refresh = () => {
      const request = ++sequence;
      setCompletion(null);
      // Re-read native authority on reopen and after any observed relevant
      // change. The terminal receipt is a wakeup, not current proof.
      void Promise.all([awaitSessionWrites(sessionId), flushTodoPersistence()])
        .then(() => loadMissionCompletion(sessionId, run))
        .catch(() => null)
        .then(review => {
          if (active && sequence === request)
            setCompletion({ run, messages, todos, peerTasks, terminalReview, decisionRefresh, review });
        });
    };
    refresh();
    const timer = window.setInterval(refresh, 30_000);
    window.addEventListener("focus", refresh);
    return () => {
      active = false;
      window.clearInterval(timer);
      window.removeEventListener("focus", refresh);
    };
  }, [nativeReviewRequired, sessionId, run, messages, todos, peerTasks, terminalReview, decisionRefresh]);
  const nativeReview = completion?.run === run && completion.messages === messages &&
    completion.todos === todos && completion.peerTasks === peerTasks &&
    completion.terminalReview === terminalReview && completion.decisionRefresh === decisionRefresh ? completion.review : null;
  const decisionPending = decisionInteraction?.scope === decisionScope && decisionInteraction.pending;
  const confirmDecision = async (decision: MissionDecisionReview) => {
    if (decisionPending || !nativeReview || run.peerTaskId != null) return;
    setDecisionInteraction({ scope: decisionScope, pending: true });
    try {
      await confirmMissionDecision(sessionId, decision);
      // Only a new native review, never the successful button click itself,
      // is evidence of recorded confirmation.
      setCompletion(null);
      setDecisionRefresh(value => value + 1);
      setDecisionInteraction(current => current?.scope === decisionScope
        ? { scope: decisionScope, pending: false } : current);
    } catch (error) {
      setDecisionInteraction(current => current?.scope === decisionScope
        ? { scope: decisionScope, pending: false, error: String(error).includes("confirmation_declined")
          ? "Decision confirmation declined." : "Confirmation could not be recorded. Refresh and review the current decision." } : current);
    }
  };
  const [witness, setWitness] = useState<{
    key: string;
    revision: string | null;
    observedAt: number;
  } | null>(null);
  const witnessKey = `${sessionId}:${run.startedAt}:${workspaceId ?? ""}:${workspaceRoot ?? ""}`;
  const hasNativeEvidence = todos.some((t) => !!t.nativeChecks?.length);
  useEffect(() => {
    let alive = true;
    let sequence = 0;
    setWitness(null);
    const refresh = () => {
      const requested = ++sequence;
      if (!workspaceRoot || !workspaceId) return;
      void native
        .agentWorkspaceFingerprint(
          workspaceRoot,
          workspaceEnvironmentFromId(workspaceId) ?? undefined,
        )
        .then((result) => {
          if (alive && requested === sequence)
            setWitness({
              key: witnessKey,
              revision: result.revision,
              observedAt: Date.now(),
            });
        })
        .catch(() => {
          if (alive && requested === sequence)
            setWitness({
              key: witnessKey,
              revision: null,
              observedAt: Date.now(),
            });
        });
    };
    if (workspaceRoot && workspaceId) {
      refresh();
    }
    // Out-of-band mutations cannot be observed solely from React/store events.
    // Poll only while an ended run has evidence to compare; refocus also checks.
    const interval = hasNativeEvidence
      ? window.setInterval(refresh, 30_000)
      : null;
    if (hasNativeEvidence) window.addEventListener("focus", refresh);
    return () => {
      alive = false;
      if (interval !== null) window.clearInterval(interval);
      if (hasNativeEvidence) window.removeEventListener("focus", refresh);
    };
  }, [witnessKey, workspaceRoot, workspaceId, hasNativeEvidence]);
  const currentRevision =
    witness?.key === witnessKey ? (witness.revision ?? undefined) : undefined;
  // Ended runs do not mount TodoStrip, and restart recovery only hydrates
  // interrupted chats. Read the accepted persisted plan for every viewed run.
  useEffect(() => {
    void hydrate(sessionId);
  }, [hydrate, sessionId]);
  const report = useMemo(
    () =>
      inspectRunObligations({
        sessionId,
        workspaceId,
        run,
        messages,
        todos,
        peerTasks,
        currentRevision,
      }),
    [sessionId, workspaceId, run, messages, todos, peerTasks, currentRevision],
  );
  if (!hydrated) {
    return (
      <section
        aria-label="Agent completion evidence"
        className="clack-ai-block px-2.5 py-2 text-[11px] text-[var(--clack-text-2)]"
      >
        Loading persisted Agent obligations; task completion is not yet
        verified.
      </section>
    );
  }
  return (
    <RunObligationEvidence
      report={report}
      nativeReviewRequired={nativeReviewRequired}
      nativeReview={nativeReview}
      onConfirmDecision={run.peerTaskId == null ? decision => void confirmDecision(decision) : undefined}
      decisionPending={decisionPending}
      decisionError={decisionInteraction?.scope === decisionScope ? decisionInteraction.error : undefined}
      continuation={continuation}
      lastSourceObservation={
        witness?.key === witnessKey ? witness.observedAt : undefined
      }
    />
  );
}

export function RunObligationEvidence({
  report,
  continuation,
  lastSourceObservation,
  nativeReviewRequired = false,
  nativeReview,
  onConfirmDecision,
  decisionPending = false,
  decisionError,
}: {
  report: RunObligationReport;
  lastSourceObservation?: number;
  nativeReviewRequired?: boolean;
  nativeReview?: MissionCompletionReview | null;
  onConfirmDecision?: (decision: MissionDecisionReview) => void;
  decisionPending?: boolean;
  decisionError?: string;
  continuation:
    | "continue"
    | "explicit-limit-extension"
    | "recover"
    | "new-instruction";
}) {
  const pending = report.obligations.filter(
    (o) => o.state !== "verified-complete" && o.state !== "superseded",
  );
  const claimed = report.obligations.filter(
    (o) => o.state === "completed-unverified",
  );
  return (
    <section
      aria-label="Agent completion evidence"
      className="clack-ai-block flex flex-col gap-1.5 px-2.5 py-2 text-[11px] text-[var(--clack-text-2)]"
    >
      <div className="font-medium text-[var(--clack-text-1)]">
        Task status:{" "}
        {nativeReviewRequired
          ? nativeReview?.outcome === "verified"
            ? nativeReview.verification?.kind === "artifact-digest-v1"
              ? "verified at native snapshot (artifact bytes only)"
              : nativeReview.verification?.kind === "artifact-criteria-v2"
              ? nativeReview.decisions?.some(decision => decision.state === "active")
                ? "verified at native snapshot (explicit artifact and confirmed decision criteria)"
                : "verified at native snapshot (explicit artifact criteria)"
              : "verified at native snapshot (exact response only)"
            : nativeReview?.outcome.replace(/-/g, " ") ?? "unverified — native review unavailable"
          : report.outcome === "verified"
          ? "independently verified"
          : report.outcome}
      </div>
      {nativeReviewRequired && nativeReview ? (
        <div>
          Native completion snapshot: transcript {nativeReview.transcriptRevision}, requirements {nativeReview.requirementRevision}, peers {nativeReview.peerRevision}.
          {" "}This is a source-bound observation, not ongoing permission or verification of later changes.
          {Array.isArray(nativeReview.reconciledEffects) ? (
            <div>
              Independently observed historical local file effects: {nativeReview.reconciledEffects.length}.
              {" "}These establish past mutations only, not current artifact correctness or requirement fulfillment.
            </div>
          ) : null}
          {nativeReview.verification?.kind === "artifact-criteria-v2" &&
            nativeReview.verification.criteria.filter(item => item.authority === "native-build-exit-observation").map(item => (
              <div key={item.criterionId} className="break-words">
                Native check {item.criterionId}: exit {item.observedExitCode}, expected {item.expectedExitCode}.
                {" "}Matched bounded source snapshots do not establish confinement or reconcile external effects.
              </div>
            ))}
          {nativeReview.obligations.filter(row => row.state !== "verified-complete").slice(0, 8).map(row => (
            <div key={`${row.kind}:${row.id}`} className="break-words">
              {row.kind} {row.id}: {row.state.replace(/-/g, " ")} — {row.reason.replace(/-/g, " ")}
            </div>
          ))}
        </div>
      ) : null}
      {nativeReviewRequired && nativeReview?.decisions?.length ? (
        <div className="flex flex-col gap-1">
          <div className="font-medium text-[var(--clack-text-1)]">Admitted decisions</div>
          <div>Native confirmation records consent to the exact statement, not identity, tool permission or verified fulfillment.</div>
          {nativeReview.decisions.map(decision => (
            <div key={decision.instructionId} className="break-words">
              <span className="font-medium">{decision.id}: </span>{decision.content}
              <div>{decision.state === "superseded"
                ? nativeReview.outcome === "verified" ? "Retired by confirmed replacement" : "Declared superseded"
                : decision.state} — {decision.acceptance === "native-user-confirmed"
                ? "confirmed in native dialog" : "not independently confirmed"}</div>
              {decision.verificationCriterionIds?.length ? (
                <div>Explicit fulfillment criteria: {decision.verificationCriterionIds.join(", ")}.
                  {" "}{nativeReview.obligations.some(row => row.kind === "decision" && row.id === decision.id && row.state === "verified-complete")
                    ? "Matched by native observation at this snapshot." : "Confirmation alone does not establish a match."}</div>
              ) : null}
              {decision.state === "active" && decision.acceptance === "not-attested" && onConfirmDecision ? (
                <button type="button" className="clack-ai-block px-2 py-1 text-[var(--clack-text-1)] disabled:opacity-50"
                  disabled={decisionPending} onClick={() => onConfirmDecision(decision)}>
                  Review and confirm decision
                </button>
              ) : null}
            </div>
          ))}
          {decisionError ? <div role="status">{decisionError}</div> : null}
        </div>
      ) : null}
      <div className="break-words">{report.terminalReason}</div>
      <div className="text-[var(--clack-text-3)]">
        Plan: {report.obligations.length} tracked; {claimed.length} marked done
        without current independent proof; {pending.length}{" "}
        outstanding/unverified. Successful workspace-write receipts:{" "}
        {report.writesObserved}.
      </div>
      {pending.length > 0 ? (
        <ul className="list-disc space-y-0.5 pl-4">
          {pending.slice(0, 8).map((o) => (
            <li key={o.id} className="break-words">
              {o.title} — {o.state.replace(/-/g, " ")}
            </li>
          ))}
          {pending.length > 8 ? (
            <li>{pending.length - 8} more tracked items</li>
          ) : null}
        </ul>
      ) : null}
      {report.checks.length ? (
        <div>
          {report.checks.map((check) => (
            <div key={check.id} className="break-words">
              {check.kind}: {check.result.replace(/-/g, " ")} —{" "}
              <code>{check.command}</code>
            </div>
          ))}
          <div className="text-[var(--clack-text-3)]">
            Command results are historical observations, not current application
            proof without a revision-scoped verifier.
          </div>
        </div>
      ) : (
        <div className="text-[var(--clack-text-3)]">
          No independently identifiable test or build execution recorded in this
          conversation.
        </div>
      )}
      {report.nativeChecks.length ? (
        <div>
          <div className="font-medium">
            Native checks explicitly associated with accepted Todos:
          </div>
          <div className="text-[var(--clack-text-3)]">
            Source freshness is sampled, not continuously guaranteed.{" "}
            {lastSourceObservation
              ? `Last source observation: ${new Date(lastSourceObservation).toISOString()}.`
              : "No current source observation available."}
          </div>
          {report.nativeChecks.map((check) => (
            <div key={check.id} className="break-words">
              {check.obligation}: {check.outcome} (
              {check.freshness.replace(/-/g, " ")}) —{" "}
              <code>{check.command}</code>
              <span className="text-[var(--clack-text-3)]">
                {" "}
                {check.reason}
              </span>
            </div>
          ))}
        </div>
      ) : null}
      {report.toolFailures.length ? (
        <div>
          {report.toolFailures.map((failure) => (
            <div key={failure.id} className="break-words">
              Tool failure ({failure.name}): {failure.reason}
            </div>
          ))}
        </div>
      ) : null}
      {report.peerOutstanding || report.peerClaimedComplete ? (
        <div>
          Related PeerTasks: {report.peerOutstanding} unresolved;{" "}
          {report.peerClaimedComplete} reported complete (not independently
          verified).
        </div>
      ) : null}
      {report.unmatchedInstructions ? (
        <div>
          <div>
            Later user instructions after the last accepted Todo plan; earlier
            completion claims need reconciliation:
          </div>
          {report.laterInstructions.map((instruction) => (
            <div key={instruction} className="break-words pl-2">
              {instruction}
            </div>
          ))}
        </div>
      ) : null}
      <div className="text-[var(--clack-text-3)]">
        {continuation === "continue"
          ? "Continue is available under the existing run policy and approval limits."
          : continuation === "explicit-limit-extension"
            ? "Autonomous budget exhausted. Only the existing explicit Continue anyway action can extend it."
            : continuation === "recover"
              ? "The existing guarded Retry/Continue Partial Answer action is available."
              : "No automatic continuation is available. Send a new instruction to request further work."}
      </div>
    </section>
  );
}
