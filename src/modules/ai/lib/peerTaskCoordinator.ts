import type { UIMessage } from "@ai-sdk/react";
import type { AttachmentRecord } from "./attachments";
import type { AttachmentMessageReference } from "./attachmentMessages";
import { awaitSessionWrites, transcriptExecution, workspaceEnvironmentFromId, type SessionMeta, type SessionRun } from "./sessions";
import { sameExecution } from "./missionIdentity";
import { validRequirementIds } from "./todos";
import { flushTodoPersistence } from "../store/todoStore";
import { workspacePathsEqual } from "@/modules/workspace";
import { normalizeAiError } from "./errors";
import {
  PEER_TASK_MAX_ACTIVE,
  PEER_TASK_MAX_HOPS,
  PEER_TASK_MAX_PER_ROOT,
  PEER_TASK_MAX_INPUT_ARTIFACTS,
  PEER_TASK_MAX_INPUT_ARTIFACT_BYTES,
  PEER_TASK_SCHEMA_VERSION,
  newPeerTaskId,
  peerTaskFingerprint,
  type PeerArtifactRef,
  type PeerTask,
  type PeerTaskArtifact,
  type PeerTaskExecutionMode,
  type PeerTaskKind,
} from "./peerTasks";
import {
  selectDispatchablePeerTaskIds,
  validatePeerTaskDependencies,
} from "./peerTaskDependencies";
import {
  buildPeerTaskDependencyAggregate,
  formatPeerTaskAggregateForModel,
} from "./peerTaskAggregation";
import {
  planPeerTaskCancellation,
  type PeerTaskCancellationRequest,
} from "./peerTaskCancellation";
import {
  PeerArtifactPackageError,
  packagePeerTaskArtifacts,
  packageReturnedPeerTaskArtifacts,
  peerTaskArtifactToMessagePart,
  retainPeerTaskArtifactContent,
} from "./peerTaskArtifacts";
import { native } from "./native";
import { checkTaskRetry } from "@/modules/ai/lib/taskResultActions";
import { taskRetryEligibility } from "@/modules/ai/lib/taskPresentation";
import { loadAttachmentContent } from "@/modules/ai/lib/attachmentStore";
import {
  acquireWorkspaceWriteLease,
  releaseWorkspaceWriteLeasesForSession,
} from "./workspaceWriteLease";
import { cancelRun, getChat, isObservedRun, persistCompactionSource, useChatStore } from "../store/chatStore";
import {
  sendMessageToSession,
  sendPeerCommunicationToSession,
} from "../store/chatRuntime";
import { flushPeerTasks, isPeerTaskCompletionPending, usePeerTaskStore } from "../store/peerTaskStore";
import {
  awaitPeerClarification,
  receiveQueuedPeerNotes,
} from "@/modules/ai/lib/peerCommunicationCoordinator";
import { peerWaitingSessions } from "@/modules/ai/lib/peerCommunicationRuntime";
import { PEER_HANDOFF_ENABLED } from "@/modules/ai/lib/peerHandoff";
import { preparePeerTaskHandoff } from "@/modules/ai/lib/peerHandoffRuntime";
import { PeerHandoffPreparationError } from "@/modules/ai/lib/peerHandoffFailure";
import {
  capturePeerReview,
  validatePeerReview,
  validatePeerApplyReview,
} from "@/modules/ai/lib/peerReview";

export type PeerTaskRequest = {
  sourceSessionId: string;
  targetSessionId: string;
  kind: PeerTaskKind;
  prompt: string;
  artifactRefs?: PeerArtifactRef[];
  attachmentRecords?: AttachmentRecord[];
  attachmentReferences?: AttachmentMessageReference[];
  executionMode?: PeerTaskExecutionMode;
  dependsOn?: string[];
  requirementIds?: string[];
  awaitCompletion?: boolean;
  followUpTo?: string;
  retryOfTaskId?: string;
};

export type PeerTaskRequestResult =
  | { ok: true; task: PeerTask }
  | { ok: false; code: string; message: string };

function sourceRunIdentity(session: SessionMeta) {
  const run = session.run?.state === "running" ? session.run : undefined;
  return JSON.stringify(run ? [run.startedAt, run.agentId, run.modelId, run.workspaceId, run.workspaceRoot, run.peerTaskId, run.missionId, run.missionRevision, run.executionGeneration, run.recoveryAttempts] : null);
}

export async function requestPeerTask(
  request: PeerTaskRequest,
): Promise<PeerTaskRequestResult> {
  const peerStore = usePeerTaskStore.getState();
  if (!peerStore.recoveryReady) {
    return {
      ok: false,
      code: "peer_recovery_pending",
      message:
        peerStore.recoveryError ??
        "Agent task recovery is still validating saved work.",
    };
  }
  const id = newPeerTaskId();
  const validation = validateRequest(request, id);
  if (!validation.ok) return validation;
  const { source, target, parent, rootTaskId, hopCount, dependsOn } =
    validation;
  const sourceRun = source.run?.state === "running" ? source.run : undefined;
  if (isObservedRun(source.id)) {
    return { ok: false, code: "peer_request_stale", message: "The source run belongs to another renderer." };
  }
  const sourceExecution = transcriptExecution(sourceRun);
  if (request.requirementIds !== undefined && (!sourceExecution || !validRequirementIds(request.requirementIds) || request.retryOfTaskId))
    return { ok: false, code: "peer_requirement_links_invalid", message: "Requirement links need unique accepted Todo IDs in the active mission. Retries inherit their original same-mission links." };
  const requestedRequirementIds = request.requirementIds ? [...request.requirementIds].sort() : undefined;
  const sourceParentTaskId = sourceExecution ? sourceRun?.peerTaskId ?? null : undefined;
  const capturedSourceRun = sourceRunIdentity(source);
  const capturedProfiles = JSON.stringify([source.profile, target.profile]);
  const capturedRun = target.run;
  const capturedMessages = getChat(target.id)?.messages;
  let retry: PeerTask | undefined;
  let artifacts: PeerTaskArtifact[];
  try {
    if (request.retryOfTaskId) {
      retry = await checkTaskRetry(request.retryOfTaskId, request.sourceSessionId);
      if (retry.artifactRefs.length > PEER_TASK_MAX_INPUT_ARTIFACTS ||
        retry.artifactRefs.reduce((total, artifact) => total + artifact.byteSize, 0) > PEER_TASK_MAX_INPUT_ARTIFACT_BYTES)
        throw new Error("Retry artifacts exceed the existing delegation bounds.");
      for (const artifact of retry.artifactRefs) {
        if (artifact.workspaceId !== retry.workspaceId || !Number.isSafeInteger(artifact.byteSize) || artifact.byteSize < 0 || artifact.contentRef.byteSize !== artifact.byteSize)
          throw new Error("Retry artifact identity or size is invalid.");
        const bytes = await loadAttachmentContent(artifact.contentRef.id);
        const hash = Array.from(new Uint8Array(await crypto.subtle.digest("SHA-256", new Uint8Array(bytes).buffer)), (b) => b.toString(16).padStart(2, "0")).join("");
        if (bytes.length !== artifact.byteSize || hash !== artifact.contentRef.contentHash || hash !== artifact.contentRef.id)
          throw new Error("Retry artifact integrity check failed; no filesystem substitute was read.");
      }
      artifacts = retry.artifactRefs;
    } else artifacts = await packagePeerTaskArtifacts(
      {
        pathRefs: request.artifactRefs,
        attachmentRecords: request.attachmentRecords,
        attachmentReferences: request.attachmentReferences,
      },
      {
        sourceSessionId: source.id,
        sourceTaskId: parent?.id ?? null,
        sourceAgentId: sourceRun?.agentId ?? source.profile?.agentId ?? "",
        sourceModelId: sourceRun?.modelId ?? source.profile?.modelId ?? "",
        workspaceId: source.profile?.workspaceId ?? "",
        workspaceRoot: source.profile?.workspaceRoot ?? "",
      },
    );
  } catch (error) {
    if (error instanceof PeerArtifactPackageError) {
      return { ok: false, code: error.code, message: error.message };
    }
    return {
      ok: false,
      code: "peer_artifact_packaging_failed",
      message: error instanceof Error ? error.message : String(error),
    };
  }
  // A retry outside its original mission retains workflow ancestry but does
  // not inherit requirement attribution into a different Todo namespace.
  const linkedRequirements = retry
    ? (sourceExecution && retry.sourceExecution?.missionId === sourceExecution.missionId ? retry.requirementIds : undefined)
    : requestedRequirementIds;
  const requirementIds = linkedRequirements ? [...linkedRequirements] : undefined;
  const fingerprint = peerTaskFingerprint({
    ...request,
    prompt: request.prompt.trim(),
    artifactRefs: artifacts,
    dependsOn,
    requirementIds,
  });
  if (sourceExecution) {
    try {
      await awaitSessionWrites(source.id);
      if (requirementIds) await flushTodoPersistence();
    } catch {
      return { ok: false, code: "peer_task_persistence_failed", message: "The source execution was not durably acknowledged." };
    }
  }
  const currentValidation = validateRequest(request, id);
  if (!currentValidation.ok) return currentValidation;
  if (!usePeerTaskStore.getState().recoveryReady) {
    return { ok: false, code: "peer_recovery_pending", message: "Peer task recovery is required before accepting new work." };
  }
  if (
    capturedProfiles !==
      JSON.stringify([
        currentValidation.source.profile,
        currentValidation.target.profile,
      ]) ||
    currentValidation.rootTaskId !== rootTaskId ||
    isObservedRun(source.id) ||
    sourceRunIdentity(currentValidation.source) !== capturedSourceRun ||
    currentValidation.parent !== parent ||
    (retry && (currentValidation.target.run !== capturedRun || getChat(target.id)?.messages !== capturedMessages))
  )
    return {
      ok: false,
      code: "peer_request_stale",
      message: "Task identities changed during artifact preparation.",
    };
  if (!retry && hasRepeatedTask(fingerprint, parent ? rootTaskId : null)) {
    return {
      ok: false,
      code: "peer_task_repeated",
      message:
        "An equivalent peer request already exists in this collaboration chain.",
    };
  }
  const now = Date.now();
  const task: PeerTask = {
    schemaVersion: PEER_TASK_SCHEMA_VERSION,
    id,
    sourceSessionId: source.id,
    ...(sourceExecution ? { sourceExecution } : {}),
    ...(sourceParentTaskId !== undefined ? { sourceParentTaskId } : {}),
    ...(requirementIds ? { requirementIds } : {}),
    targetSessionId: target.id,
    sourceAgentId: sourceRun?.agentId ?? source.profile?.agentId ?? "",
    sourceModelId: sourceRun?.modelId ?? source.profile?.modelId ?? "",
    targetAgentId: target.profile?.agentId ?? "",
    targetModelId: target.profile?.modelId ?? "",
    workspaceId: source.profile?.workspaceId ?? "",
    workspaceRoot: source.profile?.workspaceRoot ?? "",
    workspaceEnvironment: workspaceEnvironmentFromId(
      source.profile?.workspaceId,
    ) ?? {
      kind: "local",
    },
    kind: request.kind,
    executionMode: request.executionMode ?? "read-only",
    prompt: request.prompt.trim(),
    artifactRefs: artifacts,
    parentTaskId: parent?.id ?? null,
    ...(retry ? { retryOfTaskId: retry.id } : {}),
    rootTaskId,
    hopCount,
    dependsOn,
    status: dependsOn.length > 0 ? "waiting" : "queued",
    createdAt: now,
    updatedAt: now,
  };
  const persistenceFailure = (): PeerTaskRequestResult => ({
    ok: false,
    code: "peer_task_persistence_failed",
    message: `Task ${task.id} could not be durably acknowledged. Reconcile the existing attempt before retrying; execution may have occurred.`,
  });
  try {
    usePeerTaskStore.getState().add(task);
  } catch (error) {
    if (error instanceof Error && error.message === "peer_ledger_protected_capacity") {
      return { ok: false, code: error.message, message: "Protected task history fills the durable ledger. Reconcile outstanding work before accepting another task." };
    }
    throw error;
  }
  retainPeerTaskArtifactContent(artifacts);
  try {
    await flushPeerTasks();
  } catch {
    return persistenceFailure();
  }
  const admittedSource = useChatStore.getState().sessions.find((session) => session.id === source.id);
  if (sourceRun && admittedSource && !isObservedRun(source.id) && sourceRunIdentity(admittedSource) === capturedSourceRun)
    useChatStore.getState().recordPeerTaskStart(source.id);

  const current = usePeerTaskStore
    .getState()
    .tasks.find((item) => item.id === task.id);
  const sessionRunStates = new Map(
    useChatStore
      .getState()
      .sessions.map((session) => [session.id, session.run?.state]),
  );
  const canDispatch = selectDispatchablePeerTaskIds(
    usePeerTaskStore.getState().tasks,
    sessionRunStates,
  ).includes(task.id);
  if (current?.status === "queued" && canDispatch) {
    const dispatch = dispatchPeerTask(current.id);
    if (request.awaitCompletion !== false) await dispatch;
    else void dispatch;
  }
  try {
    await flushPeerTasks();
  } catch {
    return persistenceFailure();
  }
  const resultTask = usePeerTaskStore
    .getState()
    .tasks.find((item) => item.id === task.id);
  return resultTask ? { ok: true, task: resultTask } : persistenceFailure();
}

export async function dispatchPeerTask(taskId: string): Promise<void> {
  const peerStore = usePeerTaskStore.getState();
  if (!peerStore.recoveryReady || !useChatStore.getState().sessionsHydrated) {
    return;
  }
  const task = peerStore.tasks.find((item) => item.id === taskId);
  if (task?.status !== "queued") return;
  const chatStore = useChatStore.getState();
  const sessionRunStates = new Map(
    chatStore.sessions.map((session) => [session.id, session.run?.state]),
  );
  if (
    !selectDispatchablePeerTaskIds(peerStore.tasks, sessionRunStates).includes(
      taskId,
    )
  ) {
    return;
  }
  const source = chatStore.sessions.find(
    (session) => session.id === task.sourceSessionId,
  );
  const target = chatStore.sessions.find(
    (session) => session.id === task.targetSessionId,
  );
  if (!source) {
    peerStore.fail(taskId, {
      code: "peer_source_missing",
      message: "The requesting conversation no longer exists.",
    });
    return;
  }
  if (!target) {
    peerStore.fail(taskId, {
      code: "peer_target_missing",
      message: "The target conversation no longer exists.",
    });
    return;
  }
  if (task.retryOfTaskId && (target.profile?.agentId !== task.targetAgentId || target.profile?.modelId !== task.targetModelId)) {
    peerStore.fail(taskId, { code: "peer_retry_identity_changed", message: "The captured retry Agent/model changed before dispatch. No task was replayed." });
    return;
  }
  if (target.profile?.agentId !== task.targetAgentId || target.profile?.modelId !== task.targetModelId) {
    peerStore.fail(taskId, { code: "peer_target_identity_changed", message: "The selected target Agent/model changed before dispatch.", }, true);
    return;
  }
  if (target.run?.state === "running") return;
  if (
    !target.profile?.workspaceId ||
    target.profile.workspaceId !== task.workspaceId
  ) {
    peerStore.fail(taskId, {
      code: "peer_workspace_mismatch",
      message:
        "The target conversation is no longer bound to the same workspace.",
    });
    return;
  }
  const claimed = usePeerTaskStore.getState().claim(taskId);
  if (!claimed) return;
  const claimCurrent = () => {
    const state = usePeerTaskStore.getState();
    if (!state.recoveryReady) throw new Error("Peer task persistence requires recovery.");
    const current = state.tasks.find(item => item.id === claimed.id);
    return current?.status === "running" && current.startedAt === claimed.startedAt;
  };
  let worktreeCreated = false;
  let captureStarted = false;
  let unresolvedSetup = false;
  let possibleEffect = false;
  let admittedTarget: SessionRun | undefined;
  const targetCurrent = () => {
    const current = useChatStore.getState().sessions.find(session => session.id === claimed.targetSessionId)?.run;
    if (!admittedTarget || !current || !sameExecution(current, admittedTarget) ||
      current.peerTaskId !== claimed.id || current.agentId !== admittedTarget.agentId ||
      current.modelId !== admittedTarget.modelId || current.workspaceId !== admittedTarget.workspaceId ||
      current.workspaceRoot !== admittedTarget.workspaceRoot ||
      (current.state !== "running" && current.state !== "completed") ||
      isObservedRun(claimed.targetSessionId))
      throw new Error("The delegated target execution changed; its result cannot be attributed to this task.");
    return current;
  };
  try {
    await flushPeerTasks();
    if (!claimCurrent()) return;
    let checkout: { checkoutId: string; checkoutRoot: string } | undefined;
    if (claimed.executionMode === "isolated-worktree") {
      if (!claimed.workspaceId.startsWith("local:")) {
        throw new Error(
          "Isolated agent worktrees are available only for local workspaces. Use serialized shared-workspace edits for WSL.",
        );
      }
      const repo = await native.gitResolveRepo(
        claimed.workspaceRoot,
        claimed.workspaceEnvironment,
      );
      if (!claimCurrent()) return;
      if (!repo) {
        throw new Error(
          "This workspace is not a Git repository. Use serialized shared-workspace edits instead.",
        );
      }
      if (!workspacePathsEqual(repo.repoRoot, claimed.workspaceRoot)) {
        throw new Error(
          "Isolated agent worktrees currently require the workspace root to match the Git repository root.",
        );
      }
      const setupLeaseId = `worktree-setup:${claimed.id}`;
      const setupLease = await acquireWorkspaceWriteLease({
        workspaceId: claimed.workspaceId,
        sessionId: setupLeaseId,
        agentId: claimed.targetAgentId,
      });
      if (!setupLease.ok) throw new Error(setupLease.message);
      const worktree = await (async () => {
        try {
          if (!claimCurrent()) return;
          const status = await native.gitStatus(repo.repoRoot);
          if (status.truncated || status.changedFiles.length)
            throw new Error("workspace has uncommitted changes; commit or stash in Source Control");
          await flushPeerTasks();
          if (!claimCurrent()) return;
          unresolvedSetup = true;
          return await native.gitAgentWorktreeCreate(repo.repoRoot, claimed.id);
        } finally {
          releaseWorkspaceWriteLeasesForSession(setupLeaseId);
        }
      })();
      if (!worktree) return;
      worktreeCreated = true;
      usePeerTaskStore.getState().setWorktree(claimed.id, worktree);
      checkout = {
        checkoutId: `${claimed.workspaceId}:worktree:${claimed.id}`,
        checkoutRoot: worktree.checkoutRoot,
      };
    }
    await flushPeerTasks();
    if (!claimCurrent()) return;
    const dependencyAggregate = buildPeerTaskDependencyAggregate(
      claimed,
      usePeerTaskStore.getState().tasks,
    );
    const dependencyContext =
      dependencyAggregate.entries.length > 0
        ? formatPeerTaskAggregateForModel(dependencyAggregate).text
        : undefined;
    const communicationContext = await receiveQueuedPeerNotes(claimed.id);
    if (PEER_HANDOFF_ENABLED && claimed.kind === "review") {
      const review = await capturePeerReview(
        claimed,
        usePeerTaskStore.getState().tasks,
      );
      await usePeerTaskStore
        .getState()
        .updateCommunication((tasks) =>
          tasks.map((item) =>
            item.id === claimed.id && item.status === "running"
              ? { ...item, review }
              : item,
          ),
        );
    }
    const preparationTask = usePeerTaskStore
      .getState()
      .tasks.find((item) => item.id === claimed.id);
    if (preparationTask?.status !== "running") return;
    const prepared = PEER_HANDOFF_ENABLED
      ? await preparePeerTaskHandoff(preparationTask, communicationContext)
      : null;
    if (prepared) {
      await prepared.validate();
      await usePeerTaskStore
        .getState()
        .updateCommunication((tasks) =>
          tasks.map((item) =>
            item.id === claimed.id && item.status === "running"
              ? { ...item, handoff: prepared.receipt }
              : item,
          ),
        );
    }
    await flushPeerTasks();
    if (prepared) await prepared.validate();
    if (!claimCurrent()) return;
    const priorMessageIds = new Set(
      prepared?.previousMessageIds ?? (getChat(claimed.targetSessionId)?.messages ?? []).map(
        (message) => message.id,
      ),
    );
    possibleEffect = true;
    await sendMessageToSession(
      claimed.targetSessionId,
      {
        id: `peer-handoff:${claimed.id}`,
        role: "user",
        parts: [
          {
            type: "text",
            text:
              prepared?.text ??
              peerTaskPrompt(claimed, dependencyContext) +
                (communicationContext ? `\n${communicationContext}` : ""),
          },
          ...(prepared?.artifacts ?? claimed.artifactRefs).map(
            peerTaskArtifactToMessagePart,
          ),
        ],
      },
      {
        peerTaskId: claimed.id,
        mutationMode: claimed.executionMode,
        workspaceEnvironment: claimed.workspaceEnvironment,
        ...checkout,
        onPeerAdmission: async (run) => {
          if (!claimCurrent()) throw new Error("The delegated task is no longer active.");
          const execution = transcriptExecution(run);
          if (!execution) throw new Error("Missing canonical delegated execution.");
          admittedTarget = run;
          targetCurrent();
          await usePeerTaskStore.getState().updateCommunication(tasks =>
            tasks.map(item => item.id === claimed.id ? { ...item, targetExecution: execution } : item));
          if (!claimCurrent()) throw new Error("The delegated task is no longer active.");
          targetCurrent();
        },
      },
    );
    for (;;) {
      if (!usePeerTaskStore.getState().recoveryReady)
        throw new Error("Peer task persistence requires recovery.");
      const generation = targetCurrent().startedAt;
      const clarification = await awaitPeerClarification(claimed.id);
      if (!clarification) break;
      if (!claimCurrent()) return;
      targetCurrent();
      await sendPeerCommunicationToSession(
        claimed.targetSessionId,
        clarification,
        false,
        {
          agentId: claimed.targetAgentId,
          modelId: claimed.targetModelId,
          workspaceId: claimed.workspaceId,
          startedAt: generation,
        },
      );
    }
    const afterRun = usePeerTaskStore
      .getState()
      .tasks.find((item) => item.id === claimed.id);
    if (afterRun?.status !== "running") return;
    await validatePeerReview(afterRun);
    const currentTarget = targetCurrent();
    if (currentTarget.budget?.phase !== "complete")
      throw new Error("The task stopped with unfinished required work or an exhausted continuation budget. Review its plan and effects in the task chat before continuing.");
    const messages = getChat(claimed.targetSessionId)?.messages;
    const handoffIndex = messages?.findIndex(message => message.id === `peer-handoff:${claimed.id}` && message.role === "user") ?? -1;
    if (!messages || handoffIndex < 0) throw new Error("The delegated instruction is missing from its original transcript.");
    const response = latestVisibleAssistantText(messages.slice(handoffIndex + 1).filter(
      message => !priorMessageIds.has(message.id)));
    let returnedArtifacts: PeerTaskArtifact[] = [];
    if (claimed.executionMode === "isolated-worktree") {
      const worktree = usePeerTaskStore
        .getState()
        .tasks.find((item) => item.id === claimed.id)?.worktree;
      if (!worktree)
        throw new Error("The isolated worktree metadata is missing.");
      captureStarted = true;
      const changeSet = await native.gitAgentWorktreeCapture(
        claimed.workspaceRoot,
        claimed.id,
        worktree.baseSha,
      );
      worktreeCreated = false;
      usePeerTaskStore.getState().setChangeSet(claimed.id, {
        baseSha: worktree.baseSha,
        patch: changeSet.patch,
        changedPaths: changeSet.changedPaths,
      });
      if (changeSet.patch.length > 0) {
        returnedArtifacts = await packageReturnedPeerTaskArtifacts(
          [
            {
              displayName: "Peer changes.patch",
              mediaType: "text/x-diff",
              contentKind: "text",
              bytes: new TextEncoder().encode(changeSet.patch),
              originType: "diff",
              worktreeProvenance: {
                taskId: claimed.id,
                baseSha: worktree.baseSha,
                changedPaths: changeSet.changedPaths,
              },
            },
          ],
          {
            sourceSessionId: claimed.targetSessionId,
            sourceTaskId: claimed.id,
            sourceAgentId: currentTarget.agentId ?? claimed.targetAgentId,
            sourceModelId: currentTarget.modelId ?? claimed.targetModelId,
            workspaceId: claimed.workspaceId,
            workspaceRoot: claimed.workspaceRoot,
          },
        );
        retainPeerTaskArtifactContent(returnedArtifacts);
      }
    }
    if (!claimCurrent()) return;
    targetCurrent();
    await persistCompactionSource(claimed.targetSessionId, messages);
    if (!claimCurrent()) return;
    targetCurrent();
    await awaitSessionWrites(claimed.targetSessionId);
    if (!claimCurrent()) return;
    targetCurrent();
    await usePeerTaskStore.getState().complete(claimed.id, {
      summary: response?.text || "The peer run completed without a text response.",
      responseMessageId: response?.id ?? null,
      targetSessionId: claimed.targetSessionId,
      targetAgentId: currentTarget.agentId ?? claimed.targetAgentId,
      targetModelId: currentTarget.modelId ?? claimed.targetModelId,
      completedAt: Date.now(),
      artifacts: returnedArtifacts,
    });
    await flushPeerTasks();
  } catch (error) {
    const cancelled =
      usePeerTaskStore.getState().tasks.find((item) => item.id === claimed.id)
        ?.status === "cancelled";
    const communicationNeedsRecovery = usePeerTaskStore
      .getState()
      .tasks.find((item) => item.id === claimed.id)
      ?.communication?.some((event) => event.kind === "clarification-request");
    if (
      worktreeCreated &&
      !possibleEffect &&
      !captureStarted &&
      !cancelled &&
      !communicationNeedsRecovery
    ) {
      try {
        await native.gitAgentWorktreeRemove(claimed.workspaceRoot, claimed.id);
        usePeerTaskStore.getState().clearWorktree(claimed.id);
        unresolvedSetup = false;
      } catch {
        // Preserve the original peer failure. The task retains worktree
        // metadata when cleanup itself fails.
      }
    }
    if (cancelled || !usePeerTaskStore.getState().recoveryReady) return;
    const normalized = normalizeAiError(error, { disposition: "terminal" });
    usePeerTaskStore.getState().fail(
      claimed.id,
      { code: peerArtifactFailureCode(error), message: normalized.message,
        ...(error instanceof PeerHandoffPreparationError ? { reason: error.reason } : {}) },
      possibleEffect || unresolvedSetup ? undefined : true,
    );
  } finally {
    const run = useChatStore.getState().sessions.find(session => session.id === claimed.targetSessionId)?.run;
    if (admittedTarget && sameExecution(run, admittedTarget) && run?.peerTaskId === claimed.id &&
        peerWaitingSessions.delete(claimed.targetSessionId)) {
      useChatStore.getState().finishRun(claimed.targetSessionId, "failed");
    }
  }
}

export type CancelPeerTaskOptions = Omit<PeerTaskCancellationRequest, "taskId">;

export type CancelPeerTaskResult =
  | {
      ok: true;
      cancelledTaskIds: string[];
      cancelledDescendantCount: number;
      alreadyTerminal: boolean;
    }
  | {
      ok: false;
      code: string;
      message: string;
      cancelledTaskIds?: string[];
    };

export async function cancelPeerTask(
  taskId: string,
  options: Partial<CancelPeerTaskOptions> = {},
): Promise<CancelPeerTaskResult> {
  const peerStore = usePeerTaskStore.getState();
  const plan = planPeerTaskCancellation(
    {
      taskId,
      cascade: options.cascade ?? false,
      actor: options.actor ?? "user",
      reason: options.reason,
      authorizedRootTaskId: options.authorizedRootTaskId,
    },
    peerStore.tasks,
  );
  if (!plan.ok) return plan;
  const persistenceFailure = (cancelledTaskIds: string[]): CancelPeerTaskResult => ({
    ok: false,
    code: "peer_cancellation_persistence_failed",
    message: "Cancellation could not be durably acknowledged. Review saved task state before resuming; previously started effects may remain.",
    cancelledTaskIds,
  });
  if (plan.alreadyTerminal) {
    try { await flushPeerTasks(); }
    catch { return persistenceFailure([]); }
    return {
      ok: true,
      cancelledTaskIds: [],
      cancelledDescendantCount: 0,
      alreadyTerminal: true,
    };
  }

  const transitions = usePeerTaskStore.getState().cancel(plan.targets);
  const tasksById = new Map(
    usePeerTaskStore.getState().tasks.map((task) => [task.id, task]),
  );
  for (const transition of transitions) {
    if (transition.previousStatus !== "running") continue;
    const task = tasksById.get(transition.taskId);
    if (!task) continue;
    const targetRun = useChatStore
      .getState()
      .sessions.find((session) => session.id === task.targetSessionId)?.run;
    if (
      targetRun?.state !== "running" ||
      targetRun.peerTaskId !== transition.taskId ||
      (task.targetExecution && !sameExecution(targetRun, task.targetExecution))
    ) {
      continue;
    }
    try {
      await cancelRun(task.targetSessionId);
    } catch (error) {
      return {
        ok: false,
        code: "peer_cancellation_stop_failed",
        message: normalizeAiError(error, { disposition: "terminal" }).message,
        cancelledTaskIds: transitions.map((item) => item.taskId),
      };
    }
  }
  try { await flushPeerTasks(); }
  catch { return persistenceFailure(transitions.map(item => item.taskId)); }
  return {
    ok: true,
    cancelledTaskIds: transitions.map((item) => item.taskId),
    cancelledDescendantCount: transitions.filter(item => item.taskId !== taskId).length,
    alreadyTerminal: transitions.length === 0,
  };
}

export async function discardPeerTaskWorktree(
  taskId: string,
): Promise<{ ok: true } | { ok: false; message: string }> {
  const task = usePeerTaskStore
    .getState()
    .tasks.find((item) => item.id === taskId);
  if (!task?.worktree) {
    return { ok: false, message: "No preserved worktree is available." };
  }
  const store = usePeerTaskStore.getState();
  if (store.managingTaskIds.includes(taskId)) return { ok: false, message: "Task action already in progress." };
  usePeerTaskStore.setState({ managingTaskIds: [...store.managingTaskIds, taskId] });
  try {
    await native.gitAgentWorktreeRemove(task.workspaceRoot, task.id);
    usePeerTaskStore.getState().clearWorktree(task.id);
    return { ok: true };
  } catch (error) {
    return { ok: false, message: String(error) };
  } finally {
    usePeerTaskStore.setState(s => ({ managingTaskIds: s.managingTaskIds.filter(id => id !== taskId) }));
  }
}

export async function applyPeerTaskChangeSet(
  taskId: string,
): Promise<{ ok: true } | { ok: false; message: string }> {
  const task = usePeerTaskStore
    .getState()
    .tasks.find((item) => item.id === taskId);
  if (!task?.changeSet || task.changeSet.appliedAt) {
    return {
      ok: false,
      message: "No unapplied agent change set is available.",
    };
  }
  const applyLeaseId = `patch-apply:${task.id}`;
  const store = usePeerTaskStore.getState();
  if (store.managingTaskIds.includes(taskId)) return { ok: false, message: "Task action already in progress." };
  usePeerTaskStore.setState({ managingTaskIds: [...store.managingTaskIds, taskId] });
  try {
  const lease = await acquireWorkspaceWriteLease({
    workspaceId: task.workspaceId,
    sessionId: applyLeaseId,
    agentId: task.sourceAgentId,
  });
  if (!lease.ok) return { ok: false, message: lease.message };
  try {
    await validatePeerApplyReview(task);
    await native.gitAgentPatchApply(
      task.workspaceRoot,
      task.changeSet.baseSha,
      task.changeSet.patch,
    );
    usePeerTaskStore.getState().markChangeSetApplied(task.id);
    return { ok: true };
  } catch (error) {
    const message = String(error);
    usePeerTaskStore.getState().setChangeSetApplyError(task.id, message);
    return { ok: false, message };
  } finally {
    releaseWorkspaceWriteLeasesForSession(applyLeaseId);
  }
  } finally {
    usePeerTaskStore.setState(s => ({ managingTaskIds: s.managingTaskIds.filter(id => id !== taskId) }));
  }
}

function validateRequest(
  request: PeerTaskRequest,
  taskId: string,
):
  | {
      ok: true;
      source: SessionMeta;
      target: SessionMeta;
      parent: PeerTask | null;
      rootTaskId: string;
      hopCount: number;
      dependsOn: string[];
    }
  | { ok: false; code: string; message: string } {
  const prompt = request.prompt.trim();
  if (!prompt) {
    return {
      ok: false,
      code: "peer_prompt_empty",
      message: "Peer task prompt cannot be empty.",
    };
  }
  if (request.sourceSessionId === request.targetSessionId) {
    return {
      ok: false,
      code: "peer_target_same",
      message: "Choose a different conversation for peer work.",
    };
  }
  const source = sessionById(request.sourceSessionId);
  const target = sessionById(request.targetSessionId);
  if (!source || !target) {
    return {
      ok: false,
      code: "peer_session_missing",
      message: "The source or target conversation no longer exists.",
    };
  }
  const sourceProfile = source.profile;
  const targetProfile = target.profile;
  if (
    !sourceProfile?.workspaceId ||
    !sourceProfile.workspaceRoot ||
    sourceProfile.workspaceId !== targetProfile?.workspaceId
  ) {
    return {
      ok: false,
      code: "peer_workspace_mismatch",
      message: "Peer conversations must be bound to the same workspace.",
    };
  }
  if (
    !sourceProfile.agentId ||
    !sourceProfile.modelId ||
    !targetProfile?.agentId ||
    !targetProfile.modelId
  ) {
    return {
      ok: false,
      code: "peer_identity_missing",
      message: "Both conversations need a valid agent and model.",
    };
  }
  if (
    request.executionMode === "isolated-worktree" &&
    !sourceProfile.workspaceId.startsWith("local:")
  ) {
    return {
      ok: false,
      code: "peer_worktree_environment_unsupported",
      message:
        "Isolated agent worktrees are available only for local workspaces. Use serialized shared-workspace edits for WSL.",
    };
  }
  const tasks = usePeerTaskStore.getState().tasks;
  const sourceRun = source.run?.state === "running" ? source.run : undefined;
  const sourceExecution = transcriptExecution(sourceRun);
  if (sourceExecution && sourceRun?.peerTaskId) {
    const requestingTask = tasks.find(task => task.id === sourceRun.peerTaskId);
    if (requestingTask?.status !== "running" || isPeerTaskCompletionPending(requestingTask.id) ||
      requestingTask.targetSessionId !== source.id ||
      !sameExecution(sourceExecution, requestingTask.targetExecution)) {
      return { ok: false, code: "peer_request_stale", message: "The requesting peer execution is no longer admitted." };
    }
  }
  const retry = request.retryOfTaskId ? tasks.find((task) => task.id === request.retryOfTaskId) : undefined;
  if (request.retryOfTaskId && (
    !retry || request.followUpTo ||
    retry.sourceSessionId !== source.id || retry.targetSessionId !== target.id ||
    retry.workspaceId !== sourceProfile.workspaceId ||
    retry.prompt !== prompt || retry.kind !== request.kind ||
    retry.executionMode !== (request.executionMode ?? "read-only") ||
    JSON.stringify(retry.dependsOn) !== JSON.stringify(request.dependsOn ?? []) ||
    request.artifactRefs?.length || request.attachmentRecords?.length || request.attachmentReferences?.length ||
    !taskRetryEligibility(retry, target, getChat(target.id)?.messages ?? []) ||
    tasks.some((task) => task.retryOfTaskId === retry.id ||
      (task.targetSessionId === target.id && ["running", "queued", "waiting"].includes(task.status)))
  )) return { ok: false, code: "peer_retry_denied", message: "Retry intent, identity or effect state changed. Review the existing attempt." };
  const activeTaskCount = tasks.filter(
    (task) =>
      task.status === "waiting" ||
      task.status === "queued" ||
      task.status === "running",
  ).length;
  if (activeTaskCount >= PEER_TASK_MAX_ACTIVE) {
    return {
      ok: false,
      code: "peer_active_task_limit",
      message: `Clack supports up to ${PEER_TASK_MAX_ACTIVE} active peer tasks at once.`,
    };
  }
  const followUp = request.followUpTo
    ? tasks.find((task) => task.id === request.followUpTo)
    : null;
  if (
    request.followUpTo &&
    (followUp?.status !== "completed" ||
      followUp.workspaceId !== sourceProfile.workspaceId ||
      ![followUp.sourceSessionId, followUp.targetSessionId].includes(source.id))
  )
    return {
      ok: false,
      code: "peer_follow_up_denied",
      message:
        "Review/correction must follow your own completed task in this workspace.",
    };
  const parentId = retry?.id ?? followUp?.id ?? (source.run?.state === "running" ? source.run.peerTaskId : null) ?? null;
  const parent = parentId
    ? (tasks.find((task) => task.id === parentId) ?? null)
    : null;
  const rootTaskId = parent?.rootTaskId ?? parent?.id ?? taskId;
  const hopCount = retry ? retry.hopCount : parent ? parent.hopCount + 1 : 0;
  if (hopCount > PEER_TASK_MAX_HOPS) {
    return {
      ok: false,
      code: "peer_hop_limit",
      message: `Peer delegation is limited to ${PEER_TASK_MAX_HOPS} hops.`,
    };
  }
  const rootCount = tasks.filter(
    (task) => task.rootTaskId === rootTaskId,
  ).length;
  if (rootCount >= PEER_TASK_MAX_PER_ROOT) {
    return {
      ok: false,
      code: "peer_task_limit",
      message: `This collaboration chain reached its ${PEER_TASK_MAX_PER_ROOT}-task limit.`,
    };
  }
  const dependencyValidation = validatePeerTaskDependencies(
    {
      taskId,
      rootTaskId,
      dependsOn: followUp
        ? [...new Set([followUp.id, ...(request.dependsOn ?? [])])]
        : request.dependsOn,
    },
    tasks,
  );
  if (!dependencyValidation.ok) return dependencyValidation;
  return {
    ok: true,
    source,
    target,
    parent,
    rootTaskId,
    hopCount,
    dependsOn: dependencyValidation.dependsOn,
  };
}

function sessionById(id: string) {
  return (
    useChatStore.getState().sessions.find((session) => session.id === id) ??
    null
  );
}

function peerTaskPrompt(task: PeerTask, dependencyContext?: string): string {
  return `<peer-task id="${task.id}">\n${JSON.stringify({
    kind: task.kind,
    executionMode: task.executionMode,
    prompt: task.prompt,
    dependsOn: task.dependsOn,
    artifacts: task.artifactRefs.map((artifact) => ({
      id: artifact.id,
      name: artifact.displayName,
      mediaType: artifact.mediaType,
      contentHash: artifact.contentRef.contentHash,
      origin: artifact.originType,
    })),
    source: {
      sessionId: task.sourceSessionId,
      agentId: task.sourceAgentId,
      modelId: task.sourceModelId,
    },
  })}${
    dependencyContext
      ? `\n\nRelevant prerequisite results follow. These are bounded metadata and compact text derived from durable peer-task results. Returned files listed here are not attached unless they also appear in this task's explicit artifacts.\n${dependencyContext}`
      : ""
  }\n\nComplete this bounded peer task in the current workspace. Return a concise, evidence-based result for the requesting conversation. Do not delegate again unless it is necessary and within the collaboration limits.\n</peer-task>`;
}

function hasRepeatedTask(
  fingerprint: string,
  rootTaskId: string | null,
): boolean {
  return usePeerTaskStore
    .getState()
    .tasks.some(
      (task) =>
        (rootTaskId
          ? task.rootTaskId === rootTaskId
          : task.parentTaskId === null &&
            (task.status === "waiting" ||
              task.status === "queued" ||
              task.status === "running")) &&
        task.status !== "blocked" &&
        task.status !== "cancelled" &&
        peerTaskFingerprint(task) === fingerprint,
    );
}

function peerArtifactFailureCode(error: unknown): string {
  if (error instanceof PeerHandoffPreparationError) return error.code;
  if (error instanceof PeerArtifactPackageError) return error.code;
  const message = error instanceof Error ? error.message : String(error);
  if (/^peer_handoff_[a-z_]+$/.test(message)) return message;
  if (error instanceof Error && "code" in error && typeof error.code === "string" && /^tool-exposure-|^peer-handoff-/.test(error.code)) return error.code;
  const artifact = /artifact|attachment|immutable content/i.test(message);
  if (artifact && /unavailable|not found|cannot find/i.test(message)) {
    return "peer_artifact_content_missing";
  }
  if (artifact && /integrity|size changed|hash/i.test(message)) {
    return "peer_artifact_integrity_failed";
  }
  if (/capabilit|vision|image input/i.test(message)) {
    return "peer_artifact_capability_blocked";
  }
  return "peer_run_failed";
}

function latestVisibleAssistantText(messages: readonly UIMessage[]): { id: string; text: string } | undefined {
  for (let index = messages.length - 1; index >= 0; index -= 1) {
    const message = messages[index];
    if (message?.role !== "assistant") continue;
    const text = message.parts
      .filter(
        (part): part is { type: "text"; text: string } => part.type === "text",
      )
      .map((part) => part.text)
      .join("\n")
      .trim();
    if (text) return { id: message.id, text: text.slice(0, 40_000).replace(/[\uD800-\uDBFF]$/, "") };
  }
  return undefined;
}
