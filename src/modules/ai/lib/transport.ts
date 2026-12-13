import type { UIMessage } from "@ai-sdk/react";
import { invoke } from "@tauri-apps/api/core";
import {
  ACTIVITY_ENABLED,
  type ActivityOwner,
} from "@/modules/ai/lib/activity";
import {
  activityStream,
  type ActivityStreamContext,
} from "@/modules/ai/lib/activityStream";
import type { CustomEndpoint } from "../config";
import { runAgentStream, type AgentUsageDelta } from "./agent";
import { isManagedLocalSelectionId, resolveManagedLocalSelection } from "@/modules/ai/lib/managedLocalModels";
import { observedManagedExecutionIdentity } from "@/modules/ai/lib/managedExecutionEvidence";
import { admittedManagedLocalRoute, type ManagedLocalNativeStatus } from "@/modules/ai/lib/managedLocalRuntime";
import { acquireRemoteConnection, holdRemoteStream, remoteEndpointForModel } from "@/modules/ai/lib/remoteConnection";
import type { ProviderKeys, CustomEndpointKeys } from "./keyring";
import { native } from "./native";
import type { ToolContext } from "../tools/tools";
import type { RunStepObservation } from "./runBudget";
import type { ProviderRetryEvent } from "./providerRetry";
import {
  resolveModelTransportIdentity,
  type ModelTransportIdentity,
  type SavedProviderModel,
} from "@/modules/ai/lib/savedProviderModels";
import { resolveProviderContext } from "@/modules/ai/lib/providerContext";
import type { WorkspaceEnv } from "@/modules/workspace/env";
import { materializeAttachmentMessages } from "./attachmentMessages";
import {
  resolveModelInputCapabilities,
  type ModelInputCapabilities,
} from "./modelCapabilities";
import type { SelfHostedState } from "@/modules/ai/lib/selfHostedProfiles";
import { resolveSelfHostedSelection, endpointBackend } from "@/modules/ai/lib/selfHostedProfiles";
import { resolveModelDeployment } from "@/modules/ai/lib/localComputeFabric";
import { readSelfHostedSnapshot } from "@/modules/ai/lib/selfHostedCapabilities";
import type { InferenceScope } from "@/modules/ai/lib/inferenceLifecycle";
import {
  hasActiveDeploymentQualification,
  qualificationDispatchAuthority,
  observeDeploymentQualificationPrepared,
  observeDeploymentQualificationStream,
  qualificationMaxOutputTokens,
} from "./deploymentQualificationFlight";
import {
  createOutputWatchdog,
  watchdogInstruction,
  type OutputWatchdog,
} from "@/modules/ai/lib/outputWatchdog";
import { answerMetadataStream } from "@/modules/ai/lib/answerContinuation";
import type {
  ConversationCompactionContext,
  CompactionNotice,
} from "@/modules/ai/lib/conversationCompaction";
import {
  fallbackStream,
  safeFallbackHistory,
  type FallbackRequirements,
} from "@/modules/ai/lib/inferenceFallback";
import type { RunAgentOptions } from "@/modules/ai/lib/agent";

export type FallbackAttempt = {
  configuration: Partial<RunAgentOptions>;
  capabilities: ModelInputCapabilities;
};
export type PrepareFallback = (request: {
  primary: Partial<RunAgentOptions>;
  originals: UIMessage[];
  requirements: FallbackRequirements;
  error: unknown;
  signal?: AbortSignal;
}) => Promise<FallbackAttempt | null>;

const PROJECT_MEMORY_MAX_BYTES = 32 * 1024;

export async function readProjectMemory(
  workspaceRoot: string | null,
  workspace?: WorkspaceEnv,
): Promise<string | null> {
  if (!workspaceRoot) return null;
  for (const name of ["CLACK.md", "TERAX.md"]) {
    const path = `${workspaceRoot.replace(/\/$/, "")}/${name}`;
    try {
      const r = await native.readFile(path, workspace);
      if (r.kind !== "text") {
        continue;
      }
      const content =
        r.content.length > PROJECT_MEMORY_MAX_BYTES
          ? r.content.slice(0, PROJECT_MEMORY_MAX_BYTES)
          : r.content;
      return content;
    } catch {
      continue;
    }
  }
  return null;
}

type LiveSnapshot = {
  cwd: string | null;
  terminalPrivate: boolean;
  workspaceRoot: string | null;
  activeFile: string | null;
};

export type ShellIdentity = {
  name: string;
  syntax: string;
};

type Deps = {
  prepareFallback?: PrepareFallback;
  getActivityOwner?: () => ActivityOwner | undefined;
  onRetrieved?: import("@/modules/ai/lib/agent").RunAgentOptions["onRetrieved"];
  prepareCompactionContext?: (
    originals: UIMessage[],
  ) => Promise<ConversationCompactionContext>;
  onOptimized?: (notice: CompactionNotice) => void;
  getInferenceScope?: () => InferenceScope | undefined;
  getSelfHostedInference?: () => SelfHostedState;
  getKeys: () => ProviderKeys;
  toolContext: ToolContext;
  getModelId: () => string;
  getCustomInstructions: () => string;
  getAgentPersona: () => { name: string; instructions: string } | null;
  getLive: () => LiveSnapshot;
  getShellIdentity?: () => Promise<ShellIdentity> | ShellIdentity;
  getLmstudioBaseURL?: () => string | undefined;
  getLmstudioModelId?: () => string | undefined;
  getMlxBaseURL?: () => string | undefined;
  getMlxModelId?: () => string | undefined;
  getOllamaBaseURL?: () => string | undefined;
  getOllamaModelId?: () => string | undefined;
  getOpenaiCompatibleBaseURL?: () => string | undefined;
  getOpenaiCompatibleModelId?: () => string | undefined;
  getOpenaiCompatibleContextLimit?: () => number | undefined;
  getOpenrouterModelId?: () => string | undefined;
  getSavedProviderModels?: () => readonly SavedProviderModel[];
  getCapturedModelIdentity?: () => ModelTransportIdentity | undefined;
  getReasoning?: () =>
    | import("@/modules/ai/lib/reasoningEffort").EffortCapture
    | undefined;
  getCustomEndpoints?: () => readonly CustomEndpoint[];
  getCustomEndpointKeys?: () => CustomEndpointKeys;
  onStep?: (step: string | null) => void;
  onUsage?: (delta: AgentUsageDelta) => void;
  onCompact?: (info: { droppedCount: number }) => void;
  onBatchStart?: () => { isLogicalContinuation: boolean };
  onRunStep?: (observation: RunStepObservation) => void;
  onStepFinished?: () => void;
  getAgentRequestRecoveryCount?: () => number;
  canDispatchAgentRequestRecovery?: () => boolean;
  onFinishMeta?: (info: {
    hitStepCap: boolean;
    finishReason: string;
    steps: number;
    nativeToolImitationBlocked?: boolean;
  }) => void;
  onError?: (error: unknown) => string;
  onProviderRetry?: (event: ProviderRetryEvent) => void;
  onProviderRecovered?: () => void;
  getPlanMode?: () => boolean;
};

type SendOptions = {
  messages: UIMessage[];
  abortSignal?: AbortSignal;
  [k: string]: unknown;
};

export function createContextAwareTransport(deps: Deps) {
  let claimedAgentRequestRecoveryRunId: string | undefined;
  let fallbackCapture: { runId: string; attempt: FallbackAttempt } | undefined;
  let watchdogOwner: { runId: string; detector: OutputWatchdog } | undefined;
  let captured:
    | {
        runId: string;
        configuration: Pick<
          import("@/modules/ai/lib/agent").RunAgentOptions,
          | "keys"
          | "modelId"
          | "reasoning"
          | "selfHostedInference"
          | "customInstructions"
          | "agentPersona"
          | "lmstudioBaseURL"
          | "lmstudioModelId"
          | "mlxBaseURL"
          | "mlxModelId"
          | "ollamaBaseURL"
          | "ollamaModelId"
          | "openaiCompatibleBaseURL"
          | "openaiCompatibleModelId"
          | "openaiCompatibleContextLimit"
          | "openrouterModelId"
          | "savedProviderModels"
          | "capturedModelIdentity"
          | "customEndpoints"
          | "customEndpointKeys"
          | "planMode"
        >;
      }
    | undefined;
  let hostedCapabilities:
    | {
        identity: NonNullable<ModelTransportIdentity["selfHosted"]>;
        capabilities: ModelInputCapabilities;
      }
    | undefined;
  // Ephemeral, run-scoped evidence accepted by the production Agent guard.
  // Never replace captured settings/credentials or persist this across restart.
  let preparedHosted: { runId: string; modelId: string; state: SelfHostedState; recordId?: string; variant?: string; toolDigest?: string } | undefined;
  const run = async (
    options: SendOptions,
    activity?: ActivityStreamContext,
  ) => {
    const requestBody = options.body as { clackRecovery?: boolean; clackAgentRequestRecovery?: boolean } | undefined;
    const agentRequestFailureRecovery = requestBody?.clackAgentRequestRecovery === true;
    if (agentRequestFailureRecovery && requestBody?.clackRecovery === true)
      throw new Error("Conflicting recovery modes.");
    if (agentRequestFailureRecovery && !deps.canDispatchAgentRequestRecovery?.())
      throw new Error("Agent provider recovery has no committed same-run checkpoint and allowance.");
    const recovery = requestBody?.clackRecovery === true || agentRequestFailureRecovery;
    // Pin the existing LM2F/LM6 flight's single-use dispatch authority before
    // the first async retrieval/compaction await. A later disarm/cancel cannot
    // turn a delayed preparation into an unqualified ordinary Chat.
    const originalScope = deps.getInferenceScope?.();
    const qualificationAuthority = originalScope?.sessionId
      ? qualificationDispatchAuthority(originalScope.sessionId) : undefined;
    const scope = originalScope && qualificationAuthority
      ? { ...originalScope, isCurrent: () =>
          originalScope.isCurrent() && qualificationAuthority() }
      : originalScope;
    if (agentRequestFailureRecovery) {
      if (!scope?.runId || claimedAgentRequestRecoveryRunId === scope.runId)
        throw new Error("The one Agent provider recovery segment has already been claimed or has no owner.");
      // This Chat transport owns one admission, never an application-level
      // replay loop. The durable allowance was consumed before this call.
      claimedAgentRequestRecoveryRunId = scope.runId;
    }
    if (fallbackCapture?.runId !== scope?.runId) fallbackCapture = undefined;
    if (recovery && (!captured || captured.runId !== scope?.runId))
      throw new Error(
        "Captured request settings are unavailable after restart. Send a new instruction; the partial answer remains preserved.",
      );
    const reasoning = recovery
      ? captured?.configuration.reasoning
      : deps.getReasoning?.();
    const batch = deps.onBatchStart?.() ?? { isLogicalContinuation: false };
    if ((!batch.isLogicalContinuation && !agentRequestFailureRecovery) || preparedHosted?.runId !== scope?.runId)
      preparedHosted = undefined;
    const compaction = await deps.prepareCompactionContext?.(options.messages);
    const sourceMessages = compaction?.originals ?? options.messages;
    if (!scope || watchdogOwner?.runId !== scope.runId)
      watchdogOwner = {
        runId: scope?.runId ?? crypto.randomUUID(),
        detector: createOutputWatchdog(watchdogInstruction(sourceMessages)),
      };
    const watchdog = watchdogOwner.detector;
    const live = deps.getLive();
    const projectMemory = await readProjectMemory(
      live.workspaceRoot,
      deps.toolContext.getWorkspaceEnv?.(),
    );
    const shellIdentity = await deps.getShellIdentity?.();
    const envBlock = formatEnvBlock(live, shellIdentity);
    let hostedState = recovery
      ? captured?.configuration.selfHostedInference
      : deps.getSelfHostedInference?.();
    const managedOllamaRecovery = agentRequestFailureRecovery &&
      captured?.configuration.capturedModelIdentity?.providerId === "ollama" &&
      !!captured.configuration.capturedModelIdentity.selfHosted &&
      (!captured.configuration.reasoning ||
        captured.configuration.reasoning.choice === "automatic");
    const capturedModelId = captured?.configuration.modelId;
    const initialHostedSelection = managedOllamaRecovery && hostedState && capturedModelId
      ? resolveSelfHostedSelection(hostedState, capturedModelId) : undefined;
    const selfHostedRecovery = agentRequestFailureRecovery &&
      !!managedOllamaRecovery;
    if (selfHostedRecovery &&
        (initialHostedSelection?.status !== "available" ||
          endpointBackend(initialHostedSelection.endpoint) !== "ollama" ||
          deps.getModelId() !== capturedModelId))
      throw new Error("The selected Automatic Agent Ollama route changed before provider recovery.");
    if (selfHostedRecovery && hostedState) {
      // The first provider segment can verify native tools AFTER its immutable
      // request configuration was captured. Recover from the same-run proof
      // accepted by the production Agent guard, not that pre-verification copy.
      // Never transfer a proof to another route, model or changed override.
      const original = resolveSelfHostedSelection(hostedState, deps.getModelId());
      const prepared = preparedHosted;
      const retained = prepared && prepared.runId === scope?.runId &&
        prepared.modelId === captured?.configuration.modelId &&
        prepared.recordId
        ? resolveSelfHostedSelection(prepared.state, prepared.modelId)
        : undefined;
      if (original.status !== "available" || !retained || retained.status !== "available" ||
          !resolveModelDeployment(hostedState, original.profile) ||
          resolveModelDeployment(hostedState, original.profile)?.identity !==
            resolveModelDeployment(prepared!.state, retained.profile)?.identity ||
          original.profile.id !== retained.profile.id ||
          original.profile.transportModelId !== retained.profile.transportModelId ||
          original.profile.modelRevision !== retained.profile.modelRevision ||
          original.profile.deploymentId !== retained.profile.deploymentId ||
          JSON.stringify(original.profile.overrides) !== JSON.stringify(retained.profile.overrides) ||
          original.endpoint.id !== retained.endpoint.id ||
          original.endpoint.configurationRevision !== retained.endpoint.configurationRevision ||
          original.endpoint.baseURL !== retained.endpoint.baseURL ||
          original.endpoint.allowPrivateNetwork !== retained.endpoint.allowPrivateNetwork ||
          JSON.stringify(original.endpoint.credentialRef) !== JSON.stringify(retained.endpoint.credentialRef) ||
          JSON.stringify(original.endpoint.ssh ?? null) !== JSON.stringify(retained.endpoint.ssh ?? null) ||
          original.endpoint.transportSecurity !== retained.endpoint.transportSecurity ||
          original.endpoint.backendHint !== retained.endpoint.backendHint ||
          original.endpoint.detectedBackend !== retained.endpoint.detectedBackend ||
          endpointBackend(original.endpoint) !== endpointBackend(retained.endpoint) ||
          !prepared)
        throw new Error("The verified Automatic Agent configuration changed before provider recovery.");
      hostedState = prepared.state;
      if (!prepared.toolDigest)
        throw new Error("The accepted Automatic Agent tool schema is unavailable for provider recovery.");
    }
    if (!recovery && !batch.isLogicalContinuation && hostedState) {
      const target = resolveSelfHostedSelection(hostedState, deps.getModelId());
      if (target.status === "available" && !target.profile.overrides.workingContext && endpointBackend(target.endpoint) === "ollama") {
        const { ensureSelectedContext } = await import("@/modules/ai/lib/contextCalibrationRuntime");
        hostedState = await ensureSelectedContext(hostedState, deps.getModelId(), options.abortSignal ?? new AbortController().signal, scope);
      }
    }
    if (!recovery && batch.isLogicalContinuation && preparedHosted &&
        preparedHosted.runId === scope?.runId &&
        preparedHosted.modelId === deps.getModelId())
      hostedState = preparedHosted.state;
    if (!recovery && batch.isLogicalContinuation && preparedHosted?.recordId &&
        preparedHosted.runId === scope?.runId &&
        preparedHosted.modelId === deps.getModelId() && hostedState) {
      const selected = resolveSelfHostedSelection(hostedState, deps.getModelId());
      if (selected.status === "available" &&
          !selected.profile.overrides.workingContext &&
          endpointBackend(selected.endpoint) === "ollama") {
        const { agentCalibrationRenewalDue, renewAgentCalibrationAtBoundary } =
          await import("@/modules/ai/lib/agentCalibrationRenewal");
        if (agentCalibrationRenewalDue(selected.profile.contextCalibration?.expiresAt)) {
          const retained = [selected.profile.toolVerification,
            ...(selected.profile.agentToolTierProofs ?? []),
            ...(selected.profile.agentToolConfigurations ?? [])].find(r => r?.id === preparedHosted?.recordId);
          if (!retained) throw new Error("Retained Agent proof unavailable for calibration renewal. No inference was sent.");
          const renewed = await renewAgentCalibrationAtBoundary(hostedState, selected.profile.id,
            retained, options.abortSignal ?? new AbortController().signal, () => scope?.isCurrent() !== false);
          hostedState = renewed.state;
          preparedHosted = { ...preparedHosted, state: hostedState, recordId: renewed.proof.id,
            variant: JSON.stringify(renewed.proof.configuration ?? null) };
        }
      }
    }
    const capturedIdentity = recovery
      ? captured?.configuration.capturedModelIdentity
      : deps.getCapturedModelIdentity?.();
    const configuration =
      recovery && captured
        ? selfHostedRecovery && hostedState
          ? { ...captured.configuration, selfHostedInference: hostedState }
          : captured.configuration
        : structuredClone({
            keys: deps.getKeys(),
            modelId: deps.getModelId(),
            reasoning,
            selfHostedInference: hostedState,
            customInstructions: deps.getCustomInstructions(),
            agentPersona: deps.getAgentPersona(),
            lmstudioBaseURL: deps.getLmstudioBaseURL?.(),
            lmstudioModelId: deps.getLmstudioModelId?.(),
            mlxBaseURL: deps.getMlxBaseURL?.(),
            mlxModelId: deps.getMlxModelId?.(),
            ollamaBaseURL: deps.getOllamaBaseURL?.(),
            ollamaModelId: deps.getOllamaModelId?.(),
            openaiCompatibleBaseURL: deps.getOpenaiCompatibleBaseURL?.(),
            openaiCompatibleModelId: deps.getOpenaiCompatibleModelId?.(),
            openaiCompatibleContextLimit:
              deps.getOpenaiCompatibleContextLimit?.(),
            openrouterModelId: deps.getOpenrouterModelId?.(),
            savedProviderModels: deps.getSavedProviderModels?.(),
            capturedModelIdentity: capturedIdentity,
            customEndpoints: deps.getCustomEndpoints?.(),
            customEndpointKeys: deps.getCustomEndpointKeys?.(),
            planMode: deps.getPlanMode?.(),
          });
    if (!configuration.modelId)
      throw new Error(
        "Captured model selection is unavailable. Choose a model before sending.",
      );
    // LM2D's native epoch is intentionally ephemeral and not persisted in the
    // LM2B selection. A later logical segment has no trustworthy same-epoch
    // continuation proof; retain transcript/history but require a fresh user
    // request rather than auto-resume against a newly started llama-server.
    if (isManagedLocalSelectionId(configuration.modelId) &&
        (recovery || batch.isLogicalContinuation))
      throw new Error(
        "Managed local runtime continuation requires a new explicitly started request; no stale process epoch is inherited.",
      );
    const route =
      configuration.capturedModelIdentity ??
      resolveModelTransportIdentity(configuration.modelId, configuration);
    const providerEvidence =
      route.providerId === "openrouter"
        ? (
            await resolveProviderContext(
              route.transportModelId,
              route.providerId,
              false,
              route.providerEvidence,
            )
          ).reportedEvidence
        : undefined;
    options.abortSignal?.throwIfAborted();
    const identity = capturedIdentity?.selfHosted;
    const snapshot =
      hostedState && (!identity || hostedCapabilities?.identity !== identity)
        ? await readSelfHostedSnapshot(hostedState, configuration.modelId)
        : null;
    const capabilities =
      identity && hostedCapabilities?.identity === identity
        ? hostedCapabilities.capabilities
        : resolveModelInputCapabilities(
            configuration.modelId,
            hostedState,
            snapshot,
            { identity: route, evidence: providerEvidence },
          );
    if (identity) hostedCapabilities = { identity, capabilities };
    else hostedCapabilities = undefined;
    if (capabilities.text === "unsupported")
      throw new Error(
        "Model unavailable or not a chat model. Choose a chat model in Models & Providers.",
      );
    const messagesWithAttachments = await materializeAttachmentMessages(
      sourceMessages,
      capabilities,
    );
    if (!recovery && scope) captured = { runId: scope.runId, configuration };
    let primaryError: unknown;
    let primaryBody = false;
    let requirements: FallbackRequirements = { tools: [], output: 0 };
    const execute = (attempt?: FallbackAttempt) =>
      answerMetadataStream(async (onAnswerState) => {
        const attemptMessages = attempt
          ? await materializeAttachmentMessages(
              sourceMessages,
              attempt.capabilities,
            )
          : messagesWithAttachments;
        const qualificationSession = !attempt && scope?.sessionId &&
          hasActiveDeploymentQualification(scope.sessionId) ? scope.sessionId : undefined;
        const result = await runAgentStream({
          ...(qualificationSession ? {
            qualificationOutputLimit: qualificationMaxOutputTokens(qualificationSession),
            onQualificationPrepared: (value: import("./deploymentQualificationFlight").PreparedQualification) =>
              observeDeploymentQualificationPrepared(qualificationSession, value),
          } : {}),
          watchdog,
          onAnswerState,
          reasoning,
          compaction,
          onRetrieved: deps.onRetrieved,
          onOptimized: deps.onOptimized,
          inferenceScope: scope
            ? {
                ...(activity?.scope ?? scope),
                onResponseBody: () => {
                  primaryBody = true;
                },
              }
            : undefined,
          selfHostedInference: hostedState,
          toolContext: {
            ...deps.toolContext,
            onCustomToolActivity: (id, state, effect) =>
              activity?.customTool(id, state, effect),
          },
          onStep: (value) => {
            if (scope?.isCurrent() !== false) deps.onStep?.(value);
          },
          onUsage: (value) => {
            if (scope?.isCurrent() !== false) deps.onUsage?.(value);
          },
          onCompact: (value) => {
            if (scope?.isCurrent() !== false) deps.onCompact?.(value);
          },
          onRunStep: (value) => {
            if (scope?.isCurrent() !== false) deps.onRunStep?.(value);
          },
          onStepFinished: () => {
            if (scope?.isCurrent() !== false) deps.onStepFinished?.();
          },
          onProviderRetry: (event) => {
            if (scope?.isCurrent() === false) return;
            deps.onProviderRetry?.(event);
            activity?.retry(event);
          },
          onProviderRecovered: () => {
            if (scope?.isCurrent() === false) return;
            deps.onProviderRecovered?.();
            activity?.recovered();
          },
          onFinishMeta: (value) => {
            if (scope?.isCurrent() !== false) deps.onFinishMeta?.(value);
          },
          projectMemory,
          // A provider timeout resumes the SAME logical Agent run even when
          // no ordinary continuation prompt or budget increment was scheduled.
          // Its original native proof must undergo normal continuation checks.
          logicalContinuation: batch.isLogicalContinuation || selfHostedRecovery,
          retainedAutomaticRecordId: (batch.isLogicalContinuation || agentRequestFailureRecovery) && preparedHosted?.runId === scope?.runId &&
            preparedHosted?.modelId === configuration.modelId ? preparedHosted?.recordId : undefined,
          retainedAutomaticVariant: (batch.isLogicalContinuation || agentRequestFailureRecovery) && preparedHosted?.runId === scope?.runId &&
            preparedHosted?.modelId === configuration.modelId ? preparedHosted?.variant : undefined,
          onSelfHostedPrepared: (state, recordId, variant) => {
            if (!recovery && scope?.isCurrent() !== false && scope?.runId &&
                configuration.modelId)
              preparedHosted = { runId: scope.runId, modelId: configuration.modelId, state, recordId, variant,
                ...(preparedHosted?.runId === scope.runId &&
                  preparedHosted.modelId === configuration.modelId && preparedHosted.toolDigest
                    ? { toolDigest: preparedHosted.toolDigest } : {}) };
          },
          requiredAgentToolSetDigest: selfHostedRecovery ? preparedHosted?.toolDigest : undefined,
          onAgentToolSetPrepared: digest => {
            if (recovery || scope?.isCurrent() === false || !scope?.runId ||
                preparedHosted?.runId !== scope.runId ||
                preparedHosted.modelId !== configuration.modelId) return;
            if (preparedHosted.toolDigest && preparedHosted.toolDigest !== digest)
              throw new Error("Automatic Agent callable tool schema changed during the logical run.");
            preparedHosted = { ...preparedHosted, toolDigest: digest };
          },
          abortSignal: options.abortSignal,
          ...configuration,
          ...(attempt?.configuration ?? {}),
          onRequestPrepared: (value) => {
            requirements = value;
          },
          inputCapabilities: attempt?.capabilities ?? capabilities,
          toolSelectionMessages: attemptMessages,
          uiMessages: envBlock
            ? injectEnvIntoLastUser(attemptMessages, envBlock)
            : attemptMessages,
          recovery,
          agentRequestFailureRecovery,
          preventCompletedToolReplay: (deps.getAgentRequestRecoveryCount?.() ?? 0) > 0,
        });
        return result.toUIMessageStream({
          originalMessages: sourceMessages,
          onError: (error) => {
            if (!attempt && deps.prepareFallback) {
              primaryError = error;
              return "Primary inference failed.";
            }
            return (
              (scope?.isCurrent() === false
                ? "Cancelled or superseded run."
                : deps.onError?.(error)) ??
              "The AI run failed for an unexpected reason."
            );
          },
        });
      }, (chunk) => observeDeploymentQualificationStream(scope?.sessionId, chunk));
    if (!deps.prepareFallback || fallbackCapture)
      return execute(fallbackCapture?.attempt);
    return fallbackStream({
      primary: () => Promise.resolve(execute()),
      error: () => primaryError,
      eligible:
        !recovery &&
        !batch.isLogicalContinuation &&
        // Exact managed deployments must never silently reroute to a second
        // provider/host when their native process or artifact disappears.
        !isManagedLocalSelectionId(configuration.modelId) &&
        safeFallbackHistory(sourceMessages),
      signal: options.abortSignal,
      formatError: (error) =>
        deps.onError?.(error) ?? "The AI run failed for an unexpected reason.",
      fallback: async (error) => {
        if (primaryBody || scope?.isCurrent() === false) return null;
        const attempt = await deps.prepareFallback?.({
          primary: configuration,
          originals: sourceMessages,
          requirements,
          error,
          signal: options.abortSignal,
        });
        if (
          !attempt ||
          scope?.isCurrent() === false ||
          options.abortSignal?.aborted
        )
          return null;
        await compaction?.chargeCall();
        if (scope) fallbackCapture = { runId: scope.runId, attempt };
        return execute(attempt);
      },
    });
  };

  const connectedRun = async (options: SendOptions, activity?: ActivityStreamContext) => {
    const release=await acquireRemoteConnection(remoteEndpointForModel(deps.getModelId(),deps.getSelfHostedInference?.()),options.abortSignal,deps.getInferenceScope?.());
    try { return holdRemoteStream(await run(options,activity),release); }
    catch(error){release();throw error;}
  };
  /** The existing Chat activity metadata is the sole durable inference trace.
   * Read current managed native owner status+route on admission and terminal,
   * never persist bearer credentials and never infer actual backend from CUDA
   * hardware or a TypeScript-selected plan. Failed probes leave Unknown. */
  const captureManagedActivityExecution = async () => {
    const modelId=deps.getModelId();
    const state=deps.getSelfHostedInference?.();
    if (!state || !isManagedLocalSelectionId(modelId)) return null;
    const selected=resolveManagedLocalSelection(state,modelId);
    if (selected.status!=="available" && selected.status!=="unavailable")return null;
    const binding={
      deploymentId:selected.deployment.id,
      deploymentIdentity:selected.identity,
      artifactDigest:selected.artifact.digest??"",
      configurationRevision:selected.deployment.configurationRevision,
    };
    if (!binding.artifactDigest) return null;
    try{
      const status=await invoke<ManagedLocalNativeStatus>("managed_local_runtime_status",{
        deploymentId:binding.deploymentId,deploymentIdentity:binding.deploymentIdentity,
      });
      const route=await admittedManagedLocalRoute(binding);
      return observedManagedExecutionIdentity(state,modelId,status,Date.now(),route);
    }catch { return null; }
  };
  return {
    canRecover: (runId: string) => captured?.runId === runId,
    sendMessages: (options: SendOptions) => {
      const owner = ACTIVITY_ENABLED ? deps.getActivityOwner?.() : undefined;
      if (!owner) return connectedRun(options);
      return Promise.resolve(
        activityStream(
          options.messages,
          owner,
          deps.getInferenceScope?.(),
          (context) => connectedRun(options, context),
          (error) =>
            deps.onError?.(error) ??
            "The AI run failed for an unexpected reason.",
          isManagedLocalSelectionId(deps.getModelId())
            ? captureManagedActivityExecution : undefined,
        ),
      );
    },
    async reconnectToStream(): Promise<null> {
      return null;
    },
  };
}

function injectEnvIntoLastUser(
  messages: UIMessage[],
  envBlock: string,
): UIMessage[] {
  for (let i = messages.length - 1; i >= 0; i--) {
    const m = messages[i];
    if (m.role !== "user") continue;
    const parts = m.parts as ReadonlyArray<{ type: string; text?: string }>;
    let textIdx = -1;
    for (let j = 0; j < parts.length; j++) {
      if (parts[j].type === "text") {
        textIdx = j;
        break;
      }
    }
    const nextParts =
      textIdx === -1
        ? [{ type: "text", text: envBlock }, ...parts]
        : parts.map((p, idx) =>
            idx === textIdx
              ? { ...p, text: `${envBlock}\n\n${p.text ?? ""}` }
              : p,
          );
    const out = messages.slice();
    out[i] = { ...m, parts: nextParts } as UIMessage;
    return out;
  }
  return messages;
}

export function formatEnvBlock(
  live: LiveSnapshot,
  shellIdentity?: ShellIdentity,
): string | null {
  const lines: string[] = [];
  if (live.workspaceRoot) lines.push(`workspace_root: ${live.workspaceRoot}`);
  if (live.cwd) lines.push(`active_terminal_cwd: ${live.cwd}`);
  if (live.activeFile) lines.push(`active_file: ${live.activeFile}`);
  if (live.terminalPrivate) lines.push("active_terminal_mode: private");
  if (shellIdentity) {
    lines.push(`shell: ${shellIdentity.name}`);
    lines.push(`shell_syntax: ${shellIdentity.syntax}`);
  }
  if (lines.length === 0) return null;
  return `<env>\n${lines.join("\n")}\n</env>`;
}

export const CONTEXT_BLOCK_RE =
  /^<terminal-context[^>]*>[\s\S]*?<\/terminal-context>\n*/;

export function stripContextBlock(text: string): string {
  return text.replace(CONTEXT_BLOCK_RE, "");
}
